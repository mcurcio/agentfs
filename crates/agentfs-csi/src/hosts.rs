//! The node's hosts as the supervisor reaches them
//! (docs/target-architecture/future/csi-hosts-pod.md): the port [`Hosts`],
//! which starts a volume's `agentfs host` (or finds the one running) and opens
//! a control connection to it, and [`SpawnedHosts`], its implementation over a
//! [`Launcher`]: each host a child of this process, which gets SIGTERM when
//! this process ends (`PR_SET_PDEATHSIG`), its control socket a listener this
//! process binds under the node state and hands the host as its standard
//! input (socket activation, `agentfs_os::listening_socket::Listener::hand_over`).
//!
//! The node plugin starts its hosts through [`SpawnedHosts`] until the hosts
//! pod is built; from then on only the host keeper does
//! (`crate::keeper`), and the plugin reaches the hosts through
//! `crate::keeper_client::KeeperClient`, the port's other implementation.
//!
//! The interface is frozen by the hosts pod's interface commit; slice S1
//! writes the bodies.
#![allow(
    dead_code,
    unused_variables,
    reason = "the hosts pod's interface commit froze the interface; slice S1 writes the bodies"
)]

use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use agentfs_contracts::name::VolumeName;
use agentfs_os::file_lock::FileLock;
use serde::{Deserialize, Serialize};
use tokio::net::UnixStream;
use tokio::sync::watch;

use crate::launcher::{Exit, HomeHost, Launcher, PluginIdentity, RecentLog};
use crate::layout::Layout;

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
/// does. The lock is held until the returned value is dropped, and the
/// kernel releases it when the holder dies.
///
/// # Errors
///
/// The lock file not opened, or the wait failed.
pub async fn take_run_lock(path: &std::path::Path) -> io::Result<FileLock> {
    todo!("slice S2")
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

/// [`Hosts`] over a [`Launcher`]: each host a child of this process.
pub struct SpawnedHosts {
    launcher: Arc<dyn Launcher>,
    layout: Layout,
    identity: PluginIdentity,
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
        todo!("slice S1")
    }

    /// Every host running now, by volume.
    pub fn running(&self) -> Vec<KeptHost> {
        todo!("slice S1")
    }

    /// SIGTERM to every running host (each drains, or exits 3 with its
    /// views left stale), and their exits awaited: the host keeper's stop.
    pub async fn terminate_all(&self) {
        todo!("slice S2")
    }
}

impl Hosts for SpawnedHosts {
    fn start(&self, spec: HostSpec) -> HostsFuture<'_, Result<KeptHost, HostsError>> {
        todo!("slice S1")
    }

    fn connect(&self, host: &KeptHost) -> HostsFuture<'_, io::Result<UnixStream>> {
        todo!("slice S1")
    }
}
