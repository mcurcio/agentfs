//! The node's hosts as the supervisor reaches them
//! (docs/csi.md): the port [`Hosts`],
//! which starts a volume's `agentfs host` (or finds the one running) and opens
//! a control connection to it, and [`SpawnedHosts`], its implementation over a
//! [`Launcher`]: each host a child of this process, which gets SIGTERM when
//! this process ends (`PR_SET_PDEATHSIG`), its control socket a listener this
//! process binds under the node state and hands the host as its standard
//! input (socket activation, `agentfs_os::listening_socket::Listener::hand_over`).
//!
//! Only the host keeper starts hosts through [`SpawnedHosts`]
//! (`crate::keeper`); the node plugin reaches them through
//! `crate::keeper_client::KeeperClient`, the port's other implementation.

use std::collections::HashMap;
use std::fs::{self, DirBuilder};
use std::future::Future;
use std::io;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use agentfs_contracts::host::DroppedRemote;
use agentfs_contracts::name::VolumeName;
use agentfs_os::file_lock::{Attempt, FileLock, Mode};
use rustix::process::Signal;
use serde::{Deserialize, Serialize};
use tokio::net::UnixStream;
use tokio::sync::{oneshot, watch};

use crate::launcher::{self, Exit, HomeHost, Launcher, PluginIdentity, RecentLog};
use crate::layout::{Layout, validate_handle};

/// One start of a host, numbered by its starter from 1 and never reused in
/// the starter's life: an exit reported for one generation is never taken
/// for a later host of the same volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Generation(pub u64);

/// What a host is started with. Typed, never a command line: the starter
/// builds the command from it with its own layout and identity
/// ([`crate::launcher::host_spec`], [`crate::launcher::home_host_spec`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostSpec {
    /// The volume's handle: its directory under the base path, and the key
    /// of its one host on the node ([`crate::layout::validate_handle`]).
    pub volume: String,
    /// The agentfs volume name the host's hello must carry.
    pub name: VolumeName,
    /// A remote-backed volume's home, cache settings and rule files; none
    /// for a node-homed volume.
    pub home: Option<HomeHost>,
    /// Where the volume's own disk is mounted; none for one without.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk: Option<PathBuf>,
    /// The mirrors the start leaves out, the host told of each
    /// (`--dropped-remote`); absent on the wire when none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dropped: Vec<DroppedRemote>,
}

/// A running host, as its starter reports it.
#[derive(Debug, Clone)]
pub struct KeptHost {
    /// The volume's handle.
    pub volume: String,
    pub generation: Generation,
    /// The host's control socket, `<node-state>/run/hosts/<generation>.sock`
    /// ([`Layout::host_socket`]): the host accepts one connection at a time
    /// on it, each opened with its hello.
    pub control: PathBuf,
    /// `Some` once the host has exited. Sent only after the host has left
    /// its starter's running hosts, so a start made after the exit is seen
    /// never gets the exited host back.
    pub exited: watch::Receiver<Option<Exit>>,
    /// The host's last lines ([`crate::launcher::RECENT_LINES`]), filled
    /// before its exit is sent.
    pub recent_log: RecentLog,
}

/// Why [`Hosts::start`] has no host.
#[derive(Debug, thiserror::Error)]
pub enum HostsError {
    /// The spec's volume is no valid handle: never started.
    #[error(transparent)]
    BadHandle(#[from] crate::layout::LayoutError),
    /// The control socket was not bound, or the process not spawned.
    #[error("starting agentfs host: {0}")]
    Spawn(#[source] io::Error),
    /// The host keeper refused the start: it stops, or another reason it
    /// names.
    #[error("the host keeper refused the start: {0}")]
    Refused(String),
    /// The host keeper's connection is gone, and every host with it.
    #[error("the host keeper is gone")]
    KeeperGone,
}

/// Takes the lock at `path` (the node lock, `Layout::supervisor_lock`, or the
/// keeper's, `Layout::keeper_lock`), waiting while another process holds it:
/// the wait runs on a thread of its own, never the blocking pool (whose
/// threads the runtime's shutdown waits for), as the supervisor's lease wait
/// does. A lock another process holds is logged (`PATH is held by another
/// process: waiting for it`) before the wait. The lock is held until the
/// returned value is dropped, and the kernel releases it when the holder
/// dies.
///
/// # Errors
///
/// The lock file not opened, or the wait failed.
pub async fn take_run_lock(path: &Path) -> io::Result<FileLock> {
    if let Some(dir) = path.parent() {
        make_private_dir(dir)?;
    }
    let file = match FileLock::try_lock(FileLock::open(path)?, Mode::Exclusive)? {
        Attempt::Taken(lock) => return Ok(lock),
        Attempt::Busy(file) => file,
    };
    eprintln!(
        "{} is held by another process: waiting for it",
        path.display()
    );
    let (tx, rx) = oneshot::channel();
    std::thread::Builder::new()
        .name("run-lock-wait".into())
        .spawn(move || {
            // The receiver gone: nothing waits any more.
            let _ = tx.send(FileLock::wait(file, Mode::Exclusive));
        })?;
    rx.await
        .map_err(|_| io::Error::other("the lock wait ended without an answer"))?
}

/// `dir` and its parents made, `dir` itself mode 0700.
fn make_private_dir(dir: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
}

/// A future a [`Hosts`] call returns: the port is used as `Arc<dyn Hosts>`.
pub type HostsFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The supervisor's one way to the node's hosts.
pub trait Hosts: Send + Sync + 'static {
    /// Starts the host of `spec.volume`, or returns the one running
    /// (idempotent: a start repeated after a lost reply finds its host). The
    /// returned host's control socket is listening: a connect made at once
    /// queues until the host accepts it and writes its hello.
    fn start(&self, spec: HostSpec) -> HostsFuture<'_, Result<KeptHost, HostsError>>;

    /// A new control connection to `host`. The host serves one connection
    /// at a time: this one is accepted once any earlier one has ended.
    fn connect(&self, host: &KeptHost) -> HostsFuture<'_, io::Result<UnixStream>>;
}

/// A host [`SpawnedHosts`] runs.
struct Running {
    kept: KeptHost,
    pid: u32,
}

/// [`Hosts`] over a [`Launcher`]: each host a child of this process.
pub struct SpawnedHosts {
    launcher: Arc<dyn Launcher>,
    layout: Layout,
    identity: PluginIdentity,
    /// The hosts running, by volume. A host leaves it before its exit is
    /// sent on its [`KeptHost::exited`].
    running: Arc<Mutex<HashMap<String, Running>>>,
    /// The next start's generation.
    next: AtomicU64,
}

impl std::fmt::Debug for SpawnedHosts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpawnedHosts").finish_non_exhaustive()
    }
}

impl SpawnedHosts {
    /// Hosts started through `launcher`, with `layout`'s paths and
    /// `identity` as their `--namespace`, `--pod` and `--node`. Clears
    /// `<node-state>/run/hosts/` (every socket there is a dead host's: the
    /// caller holds the lock that makes it this node's one starter) and
    /// makes `<node-state>/run/` with mode 0700.
    ///
    /// # Errors
    ///
    /// The run directory not made or not cleared.
    pub fn new(
        launcher: Arc<dyn Launcher>,
        layout: Layout,
        identity: PluginIdentity,
    ) -> io::Result<Self> {
        make_private_dir(&layout.run_dir())?;
        let hosts = layout.hosts_dir();
        match fs::remove_dir_all(&hosts) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        make_private_dir(&hosts)?;
        Ok(Self {
            launcher,
            layout,
            identity,
            running: Arc::default(),
            next: AtomicU64::new(1),
        })
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, Running>> {
        self.running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Every host running now, by volume.
    pub fn running(&self) -> Vec<KeptHost> {
        let mut hosts: Vec<KeptHost> = self.lock().values().map(|r| r.kept.clone()).collect();
        hosts.sort_by(|a, b| a.volume.cmp(&b.volume));
        hosts
    }

    /// SIGTERM to every running host (each drains, or exits 3 with its
    /// views left stale), and their exits awaited: the host keeper's stop.
    pub async fn terminate_all(&self) {
        let hosts: Vec<(u32, KeptHost)> = self
            .lock()
            .values()
            .map(|r| (r.pid, r.kept.clone()))
            .collect();
        for (pid, host) in &hosts {
            if let Err(e) = self.launcher.signal(*pid, Signal::TERM) {
                eprintln!("[host {}] SIGTERM: {e}", host.volume);
            }
        }
        for (_, mut host) in hosts {
            let exit = host
                .exited
                .wait_for(Option::is_some)
                .await
                .ok()
                .and_then(|e| *e);
            if let Some(exit) = exit {
                eprintln!("[host {}] stopped: {exit}", host.volume);
            }
        }
    }

    /// Starts the host of `spec` under `running`'s lock, so two starts of
    /// one volume never both spawn.
    fn start_now(&self, spec: HostSpec) -> Result<KeptHost, HostsError> {
        validate_handle(&spec.volume)?;
        let mut running = self.lock();
        // An exited host has left the table before its exit is sent.
        if let Some(found) = running.get(&spec.volume) {
            return Ok(found.kept.clone());
        }
        let generation = Generation(self.next.fetch_add(1, Ordering::Relaxed));
        let control = self.layout.host_socket(generation);
        let process = match &spec.home {
            None => launcher::host_spec(
                &self.layout,
                &spec.volume,
                spec.disk.as_deref(),
                &spec.name,
                &self.identity,
                &spec.dropped,
                control.clone(),
            ),
            Some(home) => launcher::home_host_spec(
                &self.layout,
                &spec.volume,
                &spec.name,
                &self.identity,
                home,
                &spec.dropped,
                control.clone(),
            ),
        };
        let spawned = self.launcher.spawn(process).map_err(HostsError::Spawn)?;
        let (sent, exited) = watch::channel(None);
        let kept = KeptHost {
            volume: spec.volume.clone(),
            generation,
            control,
            exited,
            recent_log: spawned.recent_log,
        };
        running.insert(
            spec.volume.clone(),
            Running {
                kept: kept.clone(),
                pid: spawned.pid,
            },
        );
        let table = self.running.clone();
        let mut child = spawned.exited;
        let socket = kept.control.clone();
        tokio::spawn(async move {
            let exit = child
                .wait_for(Option::is_some)
                .await
                .ok()
                .and_then(|e| *e)
                .or(*child.borrow())
                .unwrap_or(Exit::Code(-1));
            {
                let mut running = table
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if running
                    .get(&spec.volume)
                    .is_some_and(|r| r.kept.generation == generation)
                {
                    running.remove(&spec.volume);
                }
            }
            let _ = fs::remove_file(&socket);
            let _ = sent.send(Some(exit));
        });
        Ok(kept)
    }
}

impl Hosts for SpawnedHosts {
    fn start(&self, spec: HostSpec) -> HostsFuture<'_, Result<KeptHost, HostsError>> {
        Box::pin(async move { self.start_now(spec) })
    }

    fn connect(&self, host: &KeptHost) -> HostsFuture<'_, io::Result<UnixStream>> {
        let path = host.control.clone();
        Box::pin(async move { UnixStream::connect(path).await })
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::*;
    use crate::launcher::{AgentfsLauncher, ProcessSpec, Spawned};

    /// Runs `sh` in place of `agentfs`, with the spec's control socket and
    /// a script of the test's.
    struct Sh {
        inner: AgentfsLauncher,
        script: String,
    }

    impl Launcher for Sh {
        fn spawn(&self, spec: ProcessSpec) -> io::Result<Spawned> {
            self.inner.spawn(ProcessSpec {
                args: vec![OsString::from("-c"), OsString::from(&self.script)],
                ..spec
            })
        }

        fn signal(&self, pid: u32, signal: Signal) -> io::Result<()> {
            self.inner.signal(pid, signal)
        }
    }

    fn spec(volume: &str) -> HostSpec {
        HostSpec {
            volume: volume.into(),
            name: VolumeName::parse("v").unwrap(),
            home: None,
            disk: None,
            dropped: Vec::new(),
        }
    }

    fn hosts(dir: &Path, script: &str) -> SpawnedHosts {
        let layout = Layout {
            base: dir.join("base"),
            node_state: dir.join("node"),
        };
        let launcher = Arc::new(Sh {
            inner: AgentfsLauncher::new("sh"),
            script: script.into(),
        });
        SpawnedHosts::new(launcher, layout, PluginIdentity::default()).unwrap()
    }

    /// A start of a running host's volume answers that host; once it has
    /// exited (its exit sent only after it left the running hosts) a start
    /// makes a new one, of the next generation. The dead hosts' sockets are
    /// cleared at a new start.
    ///
    /// Mutation: the exit sent before the host leaves the running hosts.
    #[tokio::test]
    async fn a_start_after_an_exit_starts_a_new_host() {
        let dir = tempfile::tempdir().unwrap();
        let stale = dir.path().join("node/run/hosts/9.sock");
        fs::create_dir_all(stale.parent().unwrap()).unwrap();
        fs::write(&stale, "").unwrap();
        let hosts = hosts(dir.path(), "read line");
        assert!(!stale.exists(), "a dead host's socket is cleared");
        let first = hosts.start(spec("v1")).await.unwrap();
        assert_eq!(first.generation, Generation(1));
        assert!(first.control.ends_with("run/hosts/1.sock"));
        let again = hosts.start(spec("v1")).await.unwrap();
        assert_eq!(again.generation, first.generation, "the running host");
        assert_eq!(hosts.running().len(), 1);
        hosts.terminate_all().await;
        let mut exited = first.exited.clone();
        assert!(exited.wait_for(Option::is_some).await.unwrap().is_some());
        let next = hosts.start(spec("v1")).await.unwrap();
        assert_eq!(next.generation, Generation(2), "a new host once it exited");
        assert!(matches!(
            hosts.start(spec("../x")).await,
            Err(HostsError::BadHandle(_))
        ));
        hosts.terminate_all().await;
        assert!(hosts.running().is_empty());
    }

    /// A second `take_run_lock` waits until the first is dropped.
    ///
    /// Mutation: the lock taken with `try_take` and its answer ignored.
    #[tokio::test]
    async fn a_second_run_lock_waits_for_the_first() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run/supervisor.lock");
        let first = take_run_lock(&path).await.unwrap();
        let mut second = Box::pin(take_run_lock(&path));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(200), &mut second)
                .await
                .is_err(),
            "taken while the first holds it"
        );
        drop(first);
        second.await.unwrap();
        let mode = fs::metadata(dir.path().join("run"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
    }
}
