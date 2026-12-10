//! The node plugin's end of the host keeper's socket
//! (docs/csi.md): [`KeeperClient`], the
//! plugin's [`Hosts`]. It waits for the keeper's socket by an inotify event on
//! `<node-state>/run/` (the keeper renames its socket into place once it
//! listens), never by polling; reads the hello, refuses a keeper of another
//! release, and hands the supervisor the hosts running now. Starts are
//! requests on the connection, answered by id in any order; each host's exit
//! arrives as an event and is sent on that host's
//! [`crate::hosts::KeptHost::exited`]. A control connection to a host is a
//! connect to its socket.
//!
//! The keeper is a required dependency: when its connection ends,
//! [`KeeperClient::lost`] resolves and the plugin exits. The connection ends
//! when the keeper ends, and every host with it; the next plugin waits for
//! the next keeper and opens every view again, stacked over the stale mounts
//! (crash-only: one path for every recovery). It also ends when the keeper
//! refuses a line or could not tell every exit (`crate::keeper`), while its
//! hosts run on: the next plugin reconnects to them, as after any plugin
//! restart.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::os::fd::OwnedFd;
use std::sync::{Arc, Mutex, MutexGuard};

use rustix::fs::inotify;
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, Lines};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{mpsc, oneshot, watch};

use crate::hosts::{Generation, HostSpec, Hosts, HostsError, HostsFuture, KeptHost};
use crate::keeper_protocol::{
    Envelope, FromKeeper, KeeperHello, KeeperRefusalKind, KeeperReply, KeeperRequest, Release,
    RunningHost,
};
use crate::launcher::{Exit, RecentLog, push_line};
use crate::layout::Layout;

/// Why [`KeeperClient::connect`] has no client.
#[derive(Debug, thiserror::Error)]
pub enum KeeperClientError {
    /// The run directory not watched or made, or the connect failed with
    /// something other than "not there yet".
    #[error("the host keeper's socket {what}: {source}")]
    Io {
        what: String,
        #[source]
        source: io::Error,
    },
    /// The keeper runs another release: the plugin drives only hosts of its
    /// own release. Permanent until one of the node's two pods is replaced.
    #[error(
        "the host keeper on this node runs release {keeper}, this plugin {plugin}: the node \
         plugin and the hosts pod run one release; delete the node's hosts pod (it cuts the \
         node's open files), or bring the node plugin back to the hosts pod's release"
    )]
    OtherRelease {
        keeper: String,
        plugin: String,
        /// How many hosts that keeper runs: with none, nothing on the node
        /// is in use, and the node switches at once.
        hosts: usize,
    },
    /// The keeper wrote something that is no hello of any release.
    #[error("the host keeper wrote no hello: {0}")]
    Malformed(String),
}

/// A start waiting for its reply.
type Waiter = oneshot::Sender<Result<KeptHost, HostsError>>;

/// The hosts whose exit is watched, by volume and generation: each one's
/// sender and its last lines.
type Watched = HashMap<(String, Generation), (watch::Sender<Option<Exit>>, RecentLog)>;

/// What the reader and the writer share.
#[derive(Default)]
struct Shared {
    /// The starts written and not yet answered, by id; `None` once the
    /// keeper is gone.
    pending: Option<HashMap<u64, Waiter>>,
    watched: Watched,
}

/// The plugin's connection to its node's host keeper.
#[derive(Clone)]
pub struct KeeperClient {
    starts: mpsc::UnboundedSender<(HostSpec, Waiter)>,
    lost: watch::Receiver<bool>,
}

impl std::fmt::Debug for KeeperClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeeperClient").finish_non_exhaustive()
    }
}

fn lock(shared: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
    shared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A host the keeper reported, its exit watched from now on (once per
/// generation).
fn kept(shared: &Mutex<Shared>, host: RunningHost) -> KeptHost {
    let mut shared = lock(shared);
    let key = (host.volume.clone(), host.generation);
    let (sender, recent) = shared
        .watched
        .entry(key)
        .or_insert_with(|| (watch::channel(None).0, RecentLog::default()));
    KeptHost {
        volume: host.volume,
        generation: host.generation,
        control: host.control,
        exited: sender.subscribe(),
        recent_log: recent.clone(),
    }
}

impl KeeperClient {
    /// Waits until `layout`'s keeper socket answers (an inotify event on
    /// the run directory, then a connect), reads the hello and checks its
    /// release against `release` (this binary's). Returns the client and
    /// every host the keeper runs, each with its exit watched. The caller
    /// holds the node lock.
    ///
    /// # Errors
    ///
    /// [`KeeperClientError`].
    pub async fn connect(
        layout: &Layout,
        release: &Release,
    ) -> Result<(Self, Vec<KeptHost>), KeeperClientError> {
        let io = |what: &str| {
            let what = what.to_owned();
            move |source| KeeperClientError::Io { what, source }
        };
        let run = layout.run_dir();
        std::fs::create_dir_all(&run).map_err(io("directory not made"))?;
        let events = inotify::init(inotify::CreateFlags::CLOEXEC | inotify::CreateFlags::NONBLOCK)
            .map_err(|e| io("directory not watched")(e.into()))?;
        inotify::add_watch(
            &events,
            &run,
            inotify::WatchFlags::CREATE | inotify::WatchFlags::MOVED_TO,
        )
        .map_err(|e| io("directory not watched")(e.into()))?;
        let events = AsyncFd::new(events).map_err(io("directory not watched"))?;
        let socket = layout.keeper_socket();
        let mut told = false;
        let stream = loop {
            match UnixStream::connect(&socket).await {
                Ok(stream) => break stream,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    if !told {
                        eprintln!(
                            "waiting for the host keeper's socket {} (the node's hosts pod)",
                            socket.display()
                        );
                        told = true;
                    }
                    next_event(&events)
                        .await
                        .map_err(io("directory not watched"))?;
                }
                Err(e) => return Err(io("did not answer")(e)),
            }
        };
        let (read, write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        let line = lines
            .next_line()
            .await
            .map_err(io("ended before its hello"))?
            .ok_or_else(|| KeeperClientError::Malformed("the connection ended".into()))?;
        let hello: KeeperHello = serde_json::from_str(&line)
            .map_err(|e| KeeperClientError::Malformed(format!("{e}: {line}")))?;
        if hello.release != *release {
            return Err(KeeperClientError::OtherRelease {
                keeper: hello.release.0,
                plugin: release.0.clone(),
                hosts: hello.hosts.len(),
            });
        }
        let shared = Arc::new(Mutex::new(Shared {
            pending: Some(HashMap::new()),
            watched: HashMap::new(),
        }));
        let running = hello
            .hosts
            .into_iter()
            .map(|host| kept(&shared, host))
            .collect();
        let (starts, queue) = mpsc::unbounded_channel();
        let (lost_tx, lost) = watch::channel(false);
        tokio::spawn(write_starts(write, queue, shared.clone()));
        tokio::spawn(read_lines(lines, shared, lost_tx));
        Ok((Self { starts, lost }, running))
    }

    /// Resolves once the keeper's connection has ended: every host is gone.
    /// `'static`, so the plugin's main selects on it beside the CSI server.
    pub fn lost(&self) -> impl Future<Output = ()> + Send + 'static {
        let mut lost = self.lost.clone();
        async move {
            // The reader gone is the keeper gone too.
            let _ = lost.wait_for(|lost| *lost).await;
        }
    }
}

/// The next inotify event on the run directory, its queue drained.
async fn next_event(events: &AsyncFd<OwnedFd>) -> io::Result<()> {
    let mut buffer = [0u8; 4096];
    loop {
        let mut ready = events.readable().await?;
        match rustix::io::read(events.get_ref(), &mut buffer) {
            Ok(_) => {
                // Drain the rest without waiting.
                while rustix::io::read(events.get_ref(), &mut buffer).is_ok() {}
                ready.clear_ready();
                return Ok(());
            }
            Err(rustix::io::Errno::AGAIN) => ready.clear_ready(),
            Err(e) => return Err(e.into()),
        }
    }
}

/// The writer: each start given the next id, made pending and written,
/// until the keeper is gone or every client is.
async fn write_starts(
    mut write: OwnedWriteHalf,
    mut queue: mpsc::UnboundedReceiver<(HostSpec, Waiter)>,
    shared: Arc<Mutex<Shared>>,
) {
    let mut next: u64 = 1;
    while let Some((spec, waiter)) = queue.recv().await {
        let id = next;
        next += 1;
        {
            let mut shared = lock(&shared);
            let Some(pending) = shared.pending.as_mut() else {
                let _ = waiter.send(Err(HostsError::KeeperGone));
                continue;
            };
            pending.insert(id, waiter);
        }
        let mut line = match serde_json::to_vec(&Envelope {
            id,
            body: KeeperRequest::Start(spec),
        }) {
            Ok(line) => line,
            Err(_) => break,
        };
        line.push(b'\n');
        if write.write_all(&line).await.is_err() {
            break;
        }
    }
}

/// The reader: each reply handed to its start, each exit sent on its
/// host's watch, until the connection ends: then the keeper is lost, and
/// every start waiting fails.
async fn read_lines(
    mut lines: Lines<BufReader<OwnedReadHalf>>,
    shared: Arc<Mutex<Shared>>,
    lost: watch::Sender<bool>,
) {
    while let Ok(Some(line)) = lines.next_line().await {
        let message = match serde_json::from_str::<FromKeeper>(&line) {
            Ok(message) => message,
            Err(e) => {
                eprintln!("the host keeper wrote a line not in its protocol ({e}): {line}");
                break;
            }
        };
        match message {
            FromKeeper::Reply(Envelope { id, body }) => {
                let result = match body {
                    KeeperReply::Started(host) => Ok(kept(&shared, host)),
                    KeeperReply::Refused(refusal) => Err(match refusal.kind {
                        KeeperRefusalKind::Spawn => {
                            HostsError::Spawn(io::Error::other(refusal.message))
                        }
                        KeeperRefusalKind::BadHandle | KeeperRefusalKind::Stopping => {
                            HostsError::Refused(refusal.message)
                        }
                    }),
                };
                let waiter = lock(&shared).pending.as_mut().and_then(|p| p.remove(&id));
                match waiter {
                    Some(waiter) => {
                        let _ = waiter.send(result);
                    }
                    None => {
                        eprintln!("the host keeper answered id {id}, which no start has");
                        break;
                    }
                }
            }
            FromKeeper::Exited(exited) => {
                let watched = lock(&shared)
                    .watched
                    .remove(&(exited.volume.clone(), exited.generation));
                if let Some((sender, recent)) = watched {
                    for line in exited.recent {
                        push_line(&recent, line);
                    }
                    let _ = sender.send(Some(exited.exit));
                }
            }
        }
    }
    let waiting = lock(&shared).pending.take();
    for (_, waiter) in waiting.into_iter().flatten() {
        let _ = waiter.send(Err(HostsError::KeeperGone));
    }
    let _ = lost.send(true);
}

impl Hosts for KeeperClient {
    fn start(&self, spec: HostSpec) -> HostsFuture<'_, Result<KeptHost, HostsError>> {
        Box::pin(async move {
            let (waiter, reply) = oneshot::channel();
            self.starts
                .send((spec, waiter))
                .map_err(|_| HostsError::KeeperGone)?;
            reply.await.map_err(|_| HostsError::KeeperGone)?
        })
    }

    fn connect(&self, host: &KeptHost) -> HostsFuture<'_, io::Result<UnixStream>> {
        let path = host.control.clone();
        Box::pin(async move { UnixStream::connect(path).await })
    }
}
