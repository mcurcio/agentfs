//! The host keeper, `agentfs-csi hosts` (docs/target-architecture/future/csi-hosts-pod.md):
//! the one process of the hosts pod, which starts and parents every
//! volume's `agentfs host` on its node and reports their exits, so a
//! restart of the node plugin leaves every host, and every file a pod holds
//! open through one, as it was. The long-lived side is kept small: it holds
//! no node record, no Kubernetes API token and no CSI concept; the
//! supervisor in the plugin decides every start and stop.
//!
//! At start it takes `<node-state>/run/keeper.lock` (waiting while an older
//! keeper of the node lives), clears the dead hosts' sockets
//! ([`crate::hosts::SpawnedHosts::new`]), binds its socket under a
//! temporary name and renames it to `run/keeper.sock` once it listens, so a
//! supervisor that sees the name can connect. It serves one connection at a
//! time ([`crate::keeper_protocol`]). On SIGTERM (its pod deleted) it starts
//! nothing more, sends SIGTERM to every host (each drains, or exits 3 with
//! its views left stale for the next host to stack over) and exits 0 once
//! every host has exited. Each host gets SIGTERM should the keeper die
//! first (`PR_SET_PDEATHSIG`): a host never outlives its hosts pod.

use std::collections::BTreeSet;
use std::future::Future;
use std::io;
use std::sync::{Arc, Mutex};

use agentfs_os::listening_socket::Listener;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::UnixStream;
use tokio::sync::{broadcast, mpsc};
use tokio_stream::StreamExt as _;

use crate::hosts::{Generation, Hosts as _, HostsError, KeptHost, SpawnedHosts, take_run_lock};
use crate::keeper_protocol::{
    Envelope, FromKeeper, HostExited, KeeperHello, KeeperRefusal, KeeperRefusalKind, KeeperReply,
    KeeperRequest, Release, RunningHost,
};
use crate::launcher::{Exit, Launcher, PluginIdentity};
use crate::layout::Layout;

/// What the keeper runs with.
pub struct KeeperConfig {
    /// The node's paths: the same `--base-path`, `--node-state` and
    /// `--profiles-dir` as the node plugin's.
    pub layout: Layout,
    /// The hosts pod's own name, namespace and node: every host's
    /// `--namespace`, `--pod` and `--node`.
    pub identity: PluginIdentity,
    /// How hosts are spawned (`crate::launcher::AgentfsLauncher`).
    pub launcher: Arc<dyn Launcher>,
}

impl std::fmt::Debug for KeeperConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeeperConfig")
            .field("layout", &self.layout)
            .field("identity", &self.identity)
            .finish_non_exhaustive()
    }
}

/// Why the keeper stopped before it served, or while it did.
#[derive(Debug, thiserror::Error)]
pub enum KeeperError {
    /// The run directory, the lock or the socket.
    #[error("{what}: {source}")]
    Io {
        what: String,
        #[source]
        source: io::Error,
    },
}

/// Runs the keeper until `shutdown` resolves (SIGTERM or SIGINT), then
/// stops every host and returns once each has exited.
///
/// # Errors
///
/// [`KeeperError::Io`]: the run directory, the lock or the socket.
pub async fn serve(
    config: KeeperConfig,
    shutdown: impl Future<Output = ()> + Send,
) -> Result<(), KeeperError> {
    let io = |what: &str| {
        let what = what.to_owned();
        move |source| KeeperError::Io { what, source }
    };
    let layout = config.layout;
    let _lock = take_run_lock(&layout.keeper_lock())
        .await
        .map_err(io("taking the host keeper's lock"))?;
    let hosts = SpawnedHosts::new(config.launcher, layout.clone(), config.identity)
        .map_err(io("clearing the hosts' sockets"))?;
    let release = Release::of_this_binary().map_err(io("reading this binary's release"))?;
    let socket = layout.keeper_socket();
    let temporary = layout
        .run_dir()
        .join(format!("keeper.sock.{}", std::process::id()));
    match std::fs::remove_file(&temporary) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            return Err(io("removing a stale socket")(e));
        }
        _ => {}
    }
    let listener = Listener::bind(&temporary).map_err(io("binding the keeper's socket"))?;
    // The name appears only once the socket listens: its appearance is the
    // readiness a supervisor waits for.
    std::fs::rename(&temporary, &socket).map_err(io("renaming the keeper's socket"))?;
    let mut incoming = listener
        .into_async()
        .map_err(io("listening on the keeper's socket"))?;
    let keeper = Keeper {
        hosts,
        release,
        exits: broadcast::channel(1024).0,
        watched: Mutex::default(),
    };
    eprintln!(
        "host keeper serving {} host(s) on {}",
        keeper.hosts.running().len(),
        socket.display()
    );
    tokio::pin!(shutdown);
    loop {
        let stream = tokio::select! {
            () = &mut shutdown => break,
            next = incoming.next() => match next {
                Some(Ok(stream)) => stream,
                Some(Err(e)) => {
                    eprintln!("host keeper: accepting a connection: {e}");
                    continue;
                }
                None => break,
            },
        };
        tokio::select! {
            () = &mut shutdown => break,
            () = keeper.serve_connection(stream) => {}
        }
    }
    drop(incoming);
    let _ = std::fs::remove_file(&socket);
    let running = keeper.hosts.running().len();
    eprintln!("host keeper stopping: SIGTERM to {running} host(s), each awaited");
    keeper.hosts.terminate_all().await;
    Ok(())
}

/// The keeper's state while it serves.
struct Keeper {
    hosts: SpawnedHosts,
    release: Release,
    /// Every host's exit, as it happens: the connection served then gets it.
    exits: broadcast::Sender<HostExited>,
    /// The generations whose exit is watched.
    watched: Mutex<BTreeSet<Generation>>,
}

impl Keeper {
    /// One connection, to its end: the hello, then each request answered
    /// and each host's exit told, until the supervisor ends it.
    async fn serve_connection(&self, stream: UnixStream) {
        // Subscribed before the hello's list is read: an exit after it is
        // told, one before it is in no hello.
        let mut exits = self.exits.subscribe();
        let hello = KeeperHello {
            release: self.release.clone(),
            hosts: self.hosts.running().iter().map(running_host).collect(),
        };
        let (read, mut write) = stream.into_split();
        if write_line(&mut write, &hello).await.is_err() {
            return;
        }
        let (out, mut lines_out) = mpsc::unbounded_channel::<FromKeeper>();
        let writer = tokio::spawn(async move {
            while let Some(line) = lines_out.recv().await {
                if write_line(&mut write, &line).await.is_err() {
                    return;
                }
            }
        });
        let mut lines = BufReader::new(read).lines();
        loop {
            tokio::select! {
                line = lines.next_line() => {
                    let Ok(Some(line)) = line else { break };
                    let request = match serde_json::from_str::<Envelope<KeeperRequest>>(&line) {
                        Ok(request) => request,
                        Err(e) => {
                            eprintln!("host keeper: a line that is no request ({e}): the connection is ended");
                            break;
                        }
                    };
                    let reply = self.answer(request.body).await;
                    if out.send(FromKeeper::Reply(Envelope { id: request.id, body: reply })).is_err() {
                        break;
                    }
                }
                exit = exits.recv() => match exit {
                    Ok(exit) => {
                        if out.send(FromKeeper::Exited(exit)).is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        eprintln!("host keeper: {n} exit(s) were not told: the connection is ended");
                        break;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
            }
        }
        drop(out);
        let _ = writer.await;
    }

    /// A start: the volume's host started, or the one running.
    async fn answer(&self, request: KeeperRequest) -> KeeperReply {
        let KeeperRequest::Start(spec) = request;
        let volume = spec.volume.clone();
        match self.hosts.start(spec).await {
            Ok(host) => {
                self.watch(&host);
                KeeperReply::Started(running_host(&host))
            }
            Err(e) => {
                let kind = match e {
                    HostsError::BadHandle(_) => KeeperRefusalKind::BadHandle,
                    HostsError::Spawn(_) => KeeperRefusalKind::Spawn,
                    HostsError::Refused(_) | HostsError::KeeperGone => KeeperRefusalKind::Stopping,
                };
                eprintln!("host keeper: the start of volume {volume} was refused: {e}");
                KeeperReply::Refused(KeeperRefusal {
                    kind,
                    message: e.to_string(),
                })
            }
        }
    }

    /// The host's exit told, once, to whichever connection is served then.
    fn watch(&self, host: &KeptHost) {
        let new = self
            .watched
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(host.generation);
        if !new {
            return;
        }
        let exits = self.exits.clone();
        let host = host.clone();
        tokio::spawn(async move {
            let mut exited = host.exited.clone();
            let exit = exited
                .wait_for(Option::is_some)
                .await
                .ok()
                .and_then(|e| *e)
                .unwrap_or(Exit::Code(-1));
            let recent = host
                .recent_log
                .lock()
                .map(|l| l.iter().cloned().collect())
                .unwrap_or_default();
            // No connection served: the exit is not kept.
            let _ = exits.send(HostExited {
                volume: host.volume,
                generation: host.generation,
                exit,
                recent,
            });
        });
    }
}

fn running_host(host: &KeptHost) -> RunningHost {
    RunningHost {
        volume: host.volume.clone(),
        generation: host.generation,
        control: host.control.clone(),
    }
}

async fn write_line(
    write: &mut tokio::net::unix::OwnedWriteHalf,
    value: &impl serde::Serialize,
) -> io::Result<()> {
    let mut line = serde_json::to_vec(value).map_err(io::Error::from)?;
    line.push(b'\n');
    write.write_all(&line).await
}
