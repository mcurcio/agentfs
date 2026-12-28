//! The node plugin's supervisor (docs/csi.md): one `agentfs host` per volume
//! in use on this node, each pod's view opened on it at the kubelet's
//! target, and the hosts' recovery. The hosts are started and parented by
//! the node's host keeper, in the hosts pod, which the supervisor reaches
//! through the port [`Hosts`] (docs/csi.md):
//! a restart of the plugin leaves every host running, and the next plugin
//! reconnects to them.
//!
//! - **Ensure** runs `agentfs init` for a claim's volume (Volume's ensure:
//!   it creates the tree volume or finds it) with its includes, then
//!   installs its rules ([`Supervisor::prepare`]).
//! - **Publish** allows one pod per claim: a claim published at another
//!   target is refused. It starts the volume's host when none runs, then
//!   asks it to open a view at the target with the pod's context, and
//!   records the target in `<node-state>/published/<handle>.json`.
//! - **Unpublish** asks the host to close the view (or detaches the target
//!   when no host runs), removes the record and the target directory, and
//!   stops the host once the volume is idle.
//! - **Starting a host** first prepares the volume from its claim record:
//!   it reads every remote object the record names and writes the node's
//!   copy of each (one deleted or refused since stops the start only when
//!   it is a remote-backed volume's home with no copy here: a mirror never
//!   stops a volume recording; docs/runbooks/remote-objects.md), writes
//!   the claim's composed
//!   rule files (the SQLite lines, unless its `sqlite` is off, then the
//!   claim's own) and `volume.config` (its `agentfs.patchRemote`) into the
//!   volume directory, and for a node-homed volume makes the state's
//!   includes exactly the server's settings (a server home), the home's and
//!   each mirror's copy and `volume.config`, and installs the rules
//!   (rules are read when a volume opens). Then it asks the keeper to start the host, connects to
//!   its control socket and reads its hello (another protocol version is
//!   refused, and never retried), then opens every
//!   recorded view of the volume whose target is still there (stacked over
//!   a stale mount a crashed host left) and asks the host to reconcile,
//!   which ends what no view uses any more. Only then do other calls see
//!   the host.
//! - **Stopping a host** asks it `stop`. With no view open (every stop the
//!   supervisor asks for) it drains and exits 0 once Volume has released
//!   the volume; with views open it ends its git children, exits 3 and
//!   leaves the views stale for the next host. The plugin's shutdown stops
//!   no host: it ends its connections, and the next plugin reconnects.
//! - **A host that exits unasked** is started again after a backoff while
//!   the volume is not idle, with every view replayed: no event says a
//!   crashed host would start now, and the backoff throttles a crash loop.
//!   A start that exits 75 (another process holds the volume's lease, such
//!   as a killed host's git children until they die) is tried again once
//!   the lease is free: the supervisor waits on the lease, not a timer. A
//!   start that fails otherwise is tried again with backoff. These delays
//!   are the only timers, beside the launcher's bounded wait for a child's
//!   last log lines.
//! - **Release** (DeleteVolume) starts the volume's host with no view and
//!   stops it: its exit 0 is Volume's release verdict.
//! - **Forks** (a fork claim's CreateVolume and DeleteVolume) are created
//!   and ended by key on the source volume's host, started for the call
//!   when none runs and stopped after it when the volume is idle. A fork
//!   claim's view is published on that same host.
//! - **A remote-backed volume** (docs/csi.md, docs/remotes.md) is made
//!   on its home by `agentfs init --home` in a scratch state area under the
//!   node state. Its cache is under the node state (`caches/<id>/`, the
//!   host's `--cache`), and its host (`--home`) holds the cache's phase
//!   record, which decides what a host resumes. NodePublish, and nothing
//!   else, asks the host `publish` with the pod: `ok` opens the view at the
//!   target as a node-homed volume's is opened, `unavailable` answers
//!   `UNAVAILABLE` naming its wait. NodeUnpublish asks `unpublish`: `ok` is
//!   OK (the target and its record removed), `aborted` is `ABORTED` (R1:
//!   the node is not freed before the home holds every recorded change).
//!   With no host running it reads the phase record: settled answers OK;
//!   anything else starts a host and answers `ABORTED`. A home host ends
//!   itself once its cache is removed; the plugin never stops it, and its
//!   exit with a record not settled is a crash, started again on the
//!   backoff. Once settled, the claim's record, login and settings go.
//! - **Reconcile**, at plugin start, first adopts every host the keeper
//!   runs: it connects, reads the hello (the views the host serves), opens
//!   each recorded view the host does not serve, closes each served view no
//!   record names (its NodePublish never answered), and reconciles; nothing
//!   served is opened again. Then it drops the records whose target is
//!   gone (a remote-backed claim's is kept for the kubelet's NodeUnpublish:
//!   its cache may hold what its home lacks), starts a host per volume that
//!   still has views and per remote-backed cache whose phase record is not
//!   settled, and names the recording-format volumes it never serves. The
//!   replay opens recorded views and never asks `publish`; the plugin's
//!   shutdown never asks `unpublish`. A
//!   remote-backed host whose record says serving serves the replayed views
//!   at once, whatever its home: a home that is down holds no view, and
//!   only a cache being laid out holds them until it serves.
//!
//! - **The switch at an idle node** (`crate::node_switch`): every start of
//!   a host or of a plugin child (`agentfs init`) is admitted by the node's
//!   one judge of its release, which counts what holds the node until the
//!   host's exit or the child's is seen. Once the hosts pod is outdated and
//!   nothing holds the node, no start is admitted (`UNAVAILABLE`, the
//!   kubelet asks again) and the judge names the deletes of both of the
//!   node's agentfs pods, which the plugin's caller carries out
//!   ([`Supervisor::switch_steps`]).
//!
//! Locks, each named for what it orders:
//!
//! - **A claim's lock** is held by its publish or unpublish, from the
//!   one-pod check to the record's write. A second NodePublish or
//!   NodeUnpublish of a claim whose call still runs is answered `ABORTED`
//!   at once (the CSI specification's "operation pending for volume"), and
//!   the kubelet retries; calls of other claims go on. Each runs as a task
//!   of its own to the end, so a kubelet that gives up drops only its wait.
//! - **A volume's start lock** orders its host's start and stop, the
//!   replay, every write of the volume's records and every detach of its
//!   targets. It is held across a reply only while a host starts (replay
//!   and reconcile, on a host no other call sees yet), while it stops, and
//!   for a fork's create or end. An open or close of a running host's view
//!   is never under it, so one close that waits on a held file stalls only
//!   its own claim.
//! - **`using`**, a short lock never held across an await on a host,
//!   holds each volume's claims whose open is in flight. A volume is idle
//!   when none is and it has no record; deciding that and taking the host
//!   out of service are one step under it, as are joining it and taking
//!   the host's client, so a publish never gets a host being stopped.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, DirBuilder};
use std::io;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use agentfs_contracts::host::{
    DroppedRemote, Refusal, RefusalKind, Reply, Request, TreeRef, ViewRequest,
};
use agentfs_contracts::name::{ClientLabel, ForkKey, Label, RemoteName, VolumeName};
use agentfs_contracts::phase::{Answer, Blocked, Phase, PhaseRecord};
use agentfs_contracts::pod::PodContext;
use agentfs_contracts::ports::{Found, StateArea as _};
use agentfs_contracts::tree::TreeId;
use agentfs_contracts::trees::ForkSettings;
use agentfs_contracts::volume::VolumeId;
use agentfs_engine::cache::CacheDir;
use agentfs_engine::operator_settings::{RuleFiles, install_rules};
use agentfs_engine::state_area::TreeStateArea;
use agentfs_os::open_mark::{self, HoldError};
use tokio::sync::{OwnedMutexGuard, mpsc, oneshot, watch};

use crate::bound_claim::{BoundClaims, NoBoundClaims};
use crate::error::Error;
use crate::host_client::{HostClient, HostGone, PhaseReply, StartError};
use crate::hosts::{Generation, HostSpec, Hosts, HostsError, KeptHost};
use crate::launcher::{self, Exit, HomeHost, Launcher, PluginIdentity, RecentLog, Spawned};
use crate::layout::{Layout, target_key, validate_handle};
use crate::mounter::{Mounter, detach_agentfs};
use crate::node_disk::{DiskHere, IN_USE_REASON, MountUse, NoDisks, NodeDisks};
use crate::node_switch::{Holder, NodeSwitch, SwitchEvent, SwitchState, SwitchStep};
use crate::params::{NO_PATCH_REMOTE, VolumeParams};
use crate::records::{
    self, ClaimKind, ClaimRecord, PUBLISHED_RECORD_VERSION, PublishedRecord, VolumeSettings,
};
use crate::remotes::{
    self, Change, FilesBranch, RemoteObject, RemoteSource, SourceError, object_name,
};
use crate::server_admin::write_atomic;
use crate::server_home::{Login, ServerConfig, home_settings, repo_url};
use crate::volume_locks::VolumeLocks;
use agentfs_contracts::identity::{InstallId, SERVER_REMOTE, ServerPath};
use agentfs_contracts::volume::VolumeHome;

/// Restart delays: `initial`, doubling up to `max`, back to `initial`
/// once a child has run for `reset_after`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Backoff {
    pub initial: Duration,
    pub max: Duration,
    pub reset_after: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            initial: Duration::from_secs(1),
            max: Duration::from_secs(30),
            reset_after: Duration::from_secs(60),
        }
    }
}

/// The delay before restarting a child that ran for `uptime`, after the
/// previous delay `prev` (none for a first crash).
pub fn next_backoff(prev: Option<Duration>, uptime: Duration, cfg: &Backoff) -> Duration {
    match prev {
        Some(prev) if uptime < cfg.reset_after => (prev * 2).min(cfg.max).max(cfg.initial),
        _ => cfg.initial,
    }
}

/// How long a closed view may stay in use before the log says by whom.
const VIEW_HELD_AFTER: Duration = Duration::from_secs(10);

/// The node plugin's settings.
#[derive(Debug, Clone)]
pub struct NodeConfig {
    pub node_id: String,
    pub layout: Layout,
    /// The plugin pod's own identity, given to its children.
    pub plugin: PluginIdentity,
    pub backoff: Backoff,
    /// The chart's git server, when this node plugin reaches one
    /// (`--server-url`): the home of `homeRemote: agentfs-server`.
    pub server: Option<ServerConfig>,
    /// Where the remote objects are read (`crate::remotes`): by default
    /// none, so only classes that name no remote serve.
    pub remotes: Arc<dyn RemoteSource>,
    /// Which claim a volume serves (`crate::bound_claim`), asked when a
    /// remote's object gives a claim a files branch.
    pub claims: Arc<dyn BoundClaims>,
    /// Volumes' own disks (`baseStorageClass`): by default none, so a class
    /// asking for one is refused.
    pub disks: Arc<dyn NodeDisks>,
    /// Each volume's start lock.
    pub starts: VolumeLocks,
}

impl NodeConfig {
    /// The defaults of `agentfs-csi`.
    pub fn new(node_id: impl Into<String>, layout: Layout) -> Self {
        Self {
            node_id: node_id.into(),
            layout,
            plugin: PluginIdentity::default(),
            backoff: Backoff::default(),
            server: None,
            remotes: Arc::new(remotes::NoRemotes),
            claims: Arc::new(NoBoundClaims),
            disks: Arc::new(NoDisks),
            starts: VolumeLocks::default(),
        }
    }
}

/// One pod's view, as NodePublish asks for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewSpec {
    /// The claim.
    pub handle: String,
    /// The volume directory whose host serves the view.
    pub volume: String,
    pub tree: TreeRef,
    pub target: PathBuf,
    pub read_only: bool,
    pub pod: PodContext,
}

/// What [`Supervisor::reconcile`] did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReconcileReport {
    /// Hosts started.
    pub hosts: usize,
    /// Views opened again.
    pub views: usize,
    /// Records dropped: their target was gone, or the host refused them.
    pub dropped: usize,
    /// Remote-backed caches whose phase record is not settled, each given
    /// a host.
    pub caches: usize,
    /// Running hosts the keeper reported, reconnected to.
    pub reconnected: usize,
    /// Names under the published directory that are no readable record.
    pub unreadable: Vec<String>,
}

/// A running host in service: the supervisor's connection to it, and its
/// exit as the keeper reports it.
struct Host {
    client: HostClient,
    exited: watch::Receiver<Option<Exit>>,
    recent_log: RecentLog,
    generation: Generation,
    started: Instant,
    /// The delay before this host was started, if it is a restart.
    backoff: Option<Duration>,
    /// The claim namespaces whose use of the volume's remotes was judged
    /// for this host ([`Supervisor::namespaces_of`]): at its start, or at a
    /// later NodePublish ([`Supervisor::judge_joined`]).
    judged: BTreeSet<Label>,
}

/// A NodePublish in flight, in the supervisor's `publishing` while it
/// lives: its pod's namespace judges the host it starts.
struct Publishing<'a> {
    supervisor: &'a Supervisor,
    handle: String,
}

impl<'a> Publishing<'a> {
    fn of(supervisor: &'a Supervisor, view: &ViewSpec) -> Option<Self> {
        let namespace = view.pod.namespace.clone()?;
        lock(&supervisor.publishing).insert(view.handle.clone(), (view.volume.clone(), namespace));
        Some(Self {
            supervisor,
            handle: view.handle.clone(),
        })
    }
}

impl Drop for Publishing<'_> {
    fn drop(&mut self) {
        lock(&self.supervisor.publishing).remove(&self.handle);
    }
}

/// A host just started and in service.
struct Started {
    views: usize,
    dropped: usize,
}

/// What a host that did not start waits for before its next start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Next {
    /// Nothing: trying again cannot help (another protocol version).
    Never,
    /// The volume's lease (a remote-backed volume's: its cache's lock)
    /// free: the start exited 75, so another process held it.
    Lease,
    /// A backoff delay: a failure no event ends (a crash, a full disk, PID pressure).
    Backoff,
}

impl Next {
    /// What a log line of a failed start says comes next, the backoff
    /// being `delay`.
    fn then(self, delay: Duration) -> String {
        match self {
            Self::Never => String::new(),
            Self::Lease => "; trying again once its lease is free".to_owned(),
            Self::Backoff => format!("; trying again in {delay:?}"),
        }
    }
}

/// A host to start, and what its hello must say.
struct ToStart {
    spec: HostSpec,
    name: VolumeName,
    /// `None`: whichever the state area holds.
    id: Option<VolumeId>,
    /// A remote-backed volume's.
    remote: bool,
}

/// What a claim record says of a volume on a disk of its own.
struct DiskVolume<'a> {
    name: &'a VolumeName,
    id: VolumeId,
    /// The mount it was left open on.
    opened: Option<&'a MountUse>,
}

/// A host that did not start; nothing of it runs.
struct NotStarted {
    error: Error,
    next: Next,
}

impl From<Error> for NotStarted {
    fn from(error: Error) -> Self {
        Self {
            error,
            next: Next::Backoff,
        }
    }
}

impl From<NotStarted> for Error {
    fn from(not: NotStarted) -> Self {
        not.error
    }
}

/// The reason of the event on a volume's claim whose process on a disk of
/// its own did not end cleanly.
pub const ENDED_BADLY_REASON: &str = "VolumeEndedBadly";

/// Each volume's claims whose open is in flight.
type Using = HashMap<String, BTreeSet<String>>;

/// A volume's start lock, held ([`Supervisor::hold_start`]): what a
/// create on its home runs under. A create on the chart's git server holds
/// it from its Secret's probe to its Secret's create, and hands it to the
/// init, so the lock is taken once. The lock is free once every share of
/// it is dropped: work a cancelled call left running keeps a share.
pub struct StartGuard {
    volume: String,
    _held: Arc<OwnedMutexGuard<()>>,
}

impl StartGuard {
    /// The volume whose start lock this is.
    pub fn volume(&self) -> &str {
        &self.volume
    }

    /// A share of the held lock, for work that outlives its caller.
    fn share(&self) -> Self {
        Self {
            volume: self.volume.clone(),
            _held: Arc::clone(&self._held),
        }
    }
}

impl std::fmt::Debug for StartGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StartGuard")
            .field("volume", &self.volume)
            .finish_non_exhaustive()
    }
}

pub struct Supervisor {
    cfg: NodeConfig,
    /// The plugin's own children: `agentfs init`.
    launcher: Arc<dyn Launcher>,
    /// The node's hosts: started, and connected to.
    port: Arc<dyn Hosts>,
    mounter: Arc<dyn Mounter>,
    /// The hosts in service, by volume. An entry removed is a host asked
    /// to stop: its exit is no crash.
    hosts: Mutex<HashMap<String, Host>>,
    /// Each claim's lock, by handle.
    claims: VolumeLocks,
    using: Mutex<Using>,
    shutting_down: AtomicBool,
    /// The node's judge of its release, and where its steps go.
    switch: Arc<Switch>,
    /// The remotes whose objects are watched, each while a host in
    /// service on this node uses it.
    remote_watches: Mutex<BTreeSet<RemoteName>>,
    /// Held while a node-state copy is written or removed.
    copies: Mutex<()>,
    /// Each NodePublish in flight, by handle: its volume and its pod's
    /// namespace, which the host it starts judges its remotes by before
    /// the view's record names it ([`Supervisor::namespaces_of`]).
    publishing: Mutex<HashMap<String, (String, Label)>>,
}

/// The node's judge of its release (what holds the node, and whether it
/// switches) and where its steps go once the caller asked for them.
#[derive(Debug)]
struct Switch {
    node_id: String,
    judge: Mutex<NodeSwitch>,
    steps: Mutex<Option<mpsc::UnboundedSender<SwitchStep>>>,
}

impl Switch {
    /// Feeds the judge one event, logs a change of state and sends the
    /// step it names. Sync, and awaits nothing: [`NodeHold`]'s drop calls it.
    fn on(&self, event: SwitchEvent) {
        let step = {
            let mut switch = lock(&self.judge);
            let before = switch.state().clone();
            let step = switch.on(event);
            let after = switch.state();
            if *after != before {
                match after {
                    SwitchState::Current => {}
                    SwitchState::PluginOutdated => eprintln!(
                        "this node plugin's pod is older than its DaemonSet: it is deleted, and \
                         the next plugin reconnects to the running hosts"
                    ),
                    SwitchState::Waiting { holders } => eprintln!(
                        "the hosts pod is older than its DaemonSet: node {} switches to the new \
                         release once nothing holds it; held by {}",
                        self.node_id,
                        describe_holders(holders)
                    ),
                    SwitchState::Switching => eprintln!(
                        "nothing holds node {}: it switches to the new release, its hosts pod \
                         deleted, then this plugin's pod; no start is admitted meanwhile",
                        self.node_id
                    ),
                }
            }
            step
        };
        if let Some(step) = step {
            match lock(&self.steps).as_ref() {
                Some(steps) if steps.send(step.clone()).is_ok() => {}
                _ => eprintln!("the node's switch named {step:?}, and nothing carries it out"),
            }
        }
    }
}

/// One hold of the node by a holder the switch admitted (or counted as
/// running): released when dropped, and only then, so a call cancelled
/// between its admit and its release cannot keep the node held. Not
/// `Clone`: each hold is released once.
#[must_use = "the node is released when the hold is dropped"]
#[derive(Debug)]
pub(crate) struct NodeHold {
    switch: Arc<Switch>,
    holder: Holder,
}

impl Drop for NodeHold {
    fn drop(&mut self) {
        self.switch.on(SwitchEvent::Released(self.holder.clone()));
    }
}

impl std::fmt::Debug for Supervisor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Supervisor")
            .field("node_id", &self.cfg.node_id)
            .finish_non_exhaustive()
    }
}

/// Whether something is at `path`. Only `NotFound` means absent: a stale
/// FUSE mount answers `stat` with `ENOTCONN`, and it is very much there.
fn exists(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(e) => e.kind() != io::ErrorKind::NotFound,
    }
}

/// Why `agentfs init --home` failed, from its log, in words that carry no
/// URL.
pub fn create_reason(log: &str) -> &'static str {
    if log.contains("does not advertise atomic") {
        "the home does not advertise atomic pushes"
    } else if log.contains("belongs to another volume") {
        "the volume's prefix on the home belongs to another volume"
    } else if log.contains("holds refs no tree volume wrote") {
        "the volume's prefix on the home holds refs no tree volume wrote"
    } else if log.contains("cannot be a home yet") {
        "an SSH remote cannot be a home"
    } else if log.contains("the home redirected to another URL") {
        "the home redirected to another URL, which is never followed: set the home remote's URL \
         to the one it redirects to"
    } else if log.contains("making the volume on its home") {
        "the home could not be reached, or refused the create"
    } else {
        "the create was refused"
    }
}

/// The child's exit, once it has one.
async fn wait_exit(exited: &mut watch::Receiver<Option<Exit>>) -> Exit {
    let waited = exited.wait_for(Option::is_some).await.ok().and_then(|e| *e);
    waited.or(*exited.borrow()).unwrap_or(Exit::Code(-1))
}

/// Returns once `wait` has: a wait for a lease (`TreeStateArea::wait_for_lease`,
/// `CacheDir::lock`) on a std::thread of its own, answered over a tokio
/// oneshot: never `spawn_blocking`, whose pool the runtime's shutdown
/// waits for. A wait that never ends keeps its thread.
async fn lease_free(wait: impl FnOnce() -> io::Result<()> + Send + 'static) -> io::Result<()> {
    let (tx, rx) = oneshot::channel();
    std::thread::Builder::new()
        .name("lease-wait".into())
        .spawn(move || {
            // The receiver gone: the restart was dropped, nothing waits.
            let _ = tx.send(wait());
        })?;
    rx.await
        .map_err(|_| io::Error::other("the lease wait ended without an answer"))?
}

/// The error a host's refusal is to the CO.
fn refused(refusal: Refusal) -> Error {
    let Refusal { kind, message } = refusal;
    match kind {
        RefusalKind::ForkTaken
        | RefusalKind::KeyUnknown
        | RefusalKind::KeyEnded
        | RefusalKind::Stale => Error::FailedPrecondition(message),
        RefusalKind::Occupied => Error::AlreadyExists(message),
        RefusalKind::MountFailed => Error::Internal(message),
        RefusalKind::Draining | RefusalKind::Stopped | RefusalKind::NotServing => {
            Error::Unavailable(message)
        }
        // A `publish` or `unpublish` the plugin sent a node-homed host.
        RefusalKind::NotHome => Error::Internal(message),
        RefusalKind::NestedNotBuilt | RefusalKind::ApprovalNotBuilt => {
            Error::InvalidArgument(message)
        }
    }
}

/// The error a host's refusal of a view's open is to the CO: a fork
/// claim's fork that has had its writer or has ended is named by its claim.
fn open_refused(view: &ViewSpec, refusal: Refusal) -> Error {
    let TreeRef::Fork(_) = view.tree else {
        return refused(refusal);
    };
    let handle = &view.handle;
    match refusal.kind {
        RefusalKind::ForkTaken => Error::FailedPrecondition(format!(
            "the fork of claim {handle} has had its writer: a fork claim serves one pod \
             (docs/csi.md)"
        )),
        RefusalKind::KeyUnknown | RefusalKind::KeyEnded => {
            Error::FailedPrecondition(format!("the fork of claim {handle} has ended"))
        }
        _ => refused(refusal),
    }
}

/// `agentfs.patchRemote` as a volume's own settings, `volume.config`:
/// always explicit, so the engine's "the only remote" rule never applies;
/// `agentfs.livePatches = true` when its claim asked for live patches; and
/// `agentfs.loginDir` when its logins stay out of its state area.
pub fn volume_config(
    patch_remote: Option<&RemoteName>,
    live_patches: bool,
    login_dir: Option<&Path>,
) -> String {
    let value = patch_remote.map_or(NO_PATCH_REMOTE, RemoteName::as_str);
    let live = if live_patches {
        "\tlivePatches = true\n"
    } else {
        ""
    };
    let logins = login_dir.map_or_else(String::new, |dir| {
        let dir = dir.display().to_string();
        let quoted = dir.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\tloginDir = \"{quoted}\"\n")
    });
    format!("[agentfs]\n\tpatchRemote = {value}\n{live}{logins}")
}

/// What a host starts with, from its claim record: its includes in order
/// and the claim's composed rule files ([`Supervisor::prepare`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prepared {
    pub includes: Vec<PathBuf>,
    pub exclude: PathBuf,
    pub attributes: PathBuf,
    /// The mirrors the start leaves out ([`start_copies`]).
    pub dropped: Vec<DroppedRemote>,
}

/// The home a claim names, for [`Supervisor::prepare`].
#[derive(Debug, Clone, Copy)]
pub enum HomeOf<'a> {
    /// The node: no home remote.
    Node,
    /// A disk of the volume's own: no home remote, and no login on it.
    Disk,
    /// A remote; the chart's git server names the volume's repository by its
    /// `install` and `id`.
    Remote {
        remote: &'a RemoteName,
        id: VolumeId,
        install: Option<&'a str>,
    },
}

impl<'a> HomeOf<'a> {
    /// A claim's home from its identity.
    pub fn of(home: &'a VolumeHome, remote: Option<&'a RemoteName>, id: VolumeId) -> Self {
        let install = match home {
            VolumeHome::Server(repo) => Some(repo.install().as_str()),
            VolumeHome::Node | VolumeHome::Disk | VolumeHome::Remote(_) => None,
        };
        match remote {
            Some(remote) => Self::Remote {
                remote,
                id,
                install,
            },
            None if matches!(home, VolumeHome::Disk) => Self::Disk,
            None => Self::Node,
        }
    }

    /// The home's own remote object; none for the chart's git server, whose
    /// settings are the plugin's.
    fn object(&self) -> Option<&'a RemoteName> {
        match self {
            Self::Remote { remote, .. } if remote.as_str() != SERVER_REMOTE => Some(remote),
            Self::Node | Self::Disk | Self::Remote { .. } => None,
        }
    }
}

/// The first delay before a remote object's watch starts again after a
/// failure, and the longest.
const WATCH_BACKOFF_FIRST: Duration = Duration::from_secs(5);
const WATCH_BACKOFF_MOST: Duration = Duration::from_secs(300);

/// Whether a volume's includes name its remotes' node-state copies.
#[derive(Debug)]
pub enum RemoteIncludes {
    /// A start's: the copies its refresh wrote, and what it could not
    /// read.
    Copies(Refreshed),
    /// A create's init: none; the volume's first start installs them.
    Without,
}

/// The remotes a volume's host uses ([`Supervisor::remotes_of`]).
#[derive(Debug, Default)]
struct UsedRemotes {
    /// A remote-backed volume's home, unless it is the chart's git server.
    home: Option<RemoteName>,
    /// Each mirror.
    mirrors: Vec<RemoteName>,
}

impl UsedRemotes {
    /// The home, then each mirror.
    fn all(&self) -> impl Iterator<Item = &RemoteName> {
        self.home.iter().chain(&self.mirrors)
    }
}

/// What a remote is to a volume: whether its host can start without it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RemoteRole {
    /// The volume's home: its host cannot start without it.
    Home,
    /// A mirror (the patch remote is one of these two): its host records
    /// without it.
    Mirror,
}

impl std::fmt::Display for RemoteRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Home => "its home",
            Self::Mirror => "a mirror",
        })
    }
}

/// The kind of a remote whose source did not answer at a start's refresh.
const KIND_UNREACHED: &str = "unreached";
/// The kind of a remote whose node-state copy could not be written.
const KIND_COPY_FAILED: &str = "copy-failed";

/// A remote a start's refresh could not read ([`Supervisor::refresh_remote`]):
/// its kind, as the runbook names a refusal ([`remotes::RemoteRefusal::kind`])
/// or [`KIND_UNREACHED`] or [`KIND_COPY_FAILED`], and the error a start it
/// refuses answers with.
#[derive(Debug, Clone)]
struct Unread {
    kind: &'static str,
    error: Error,
    /// Whether the start may still use the node's copy of the remote:
    /// every refusal but the claim's namespace's ([`Unread::not_admitted`]).
    copy_allowed: bool,
}

impl Unread {
    fn refused(refusal: remotes::RemoteRefusal) -> Self {
        Self {
            kind: refusal.kind(),
            error: refusal.into(),
            copy_allowed: true,
        }
    }

    /// The remote, read, does not admit the namespace of a claim the host
    /// serves (`claimNamespaces`): the node's copy is not the volume's to
    /// use, whatever another volume does with it.
    fn not_admitted(refusal: remotes::RemoteRefusal) -> Self {
        Self {
            copy_allowed: false,
            ..Self::refused(refusal)
        }
    }
}

/// What a start's refresh found: each remote the volume uses that could
/// not be read. Only [`Supervisor::refresh_remotes`] makes one, so a
/// start's includes ([`RemoteIncludes::Copies`]) always follow a refresh.
#[derive(Debug)]
pub struct Refreshed {
    unread: BTreeMap<RemoteName, Unread>,
}

/// The node-state copies a start includes, and the mirrors it leaves out.
#[derive(Debug, Default, PartialEq, Eq)]
struct StartCopies {
    includes: Vec<PathBuf>,
    dropped: Vec<DroppedRemote>,
}

/// The one rule of what a start does with its remotes, from what its
/// refresh found and the node's copies (`copy`: a remote's config, when
/// node `node` holds it). The home's copy comes first, then each mirror's
/// the node holds. A home with no copy refuses the start: the host cannot
/// record without it. It answers with its refresh's error or, when its
/// object was read and its copy is gone since (a delete the watch carried),
/// `FAILED_PRECONDITION`. A mirror with no copy is left out and named in
/// `dropped`, with its refresh's kind, or `missing` when its copy is gone
/// since; the volume records without it. A remote refused with a copy
/// starts on the copy, unless it does not admit the namespace of a claim
/// the host serves ([`Unread::not_admitted`]): then a home refuses the
/// start and a mirror is left out, as with no copy.
fn start_copies(
    home: Option<&RemoteName>,
    mirrors: &[RemoteName],
    refreshed: &Refreshed,
    copy: impl Fn(&RemoteName) -> Option<PathBuf>,
    node: &str,
) -> Result<StartCopies, Error> {
    let mut copies = StartCopies::default();
    let barred = |remote: &RemoteName| {
        refreshed
            .unread
            .get(remote)
            .filter(|unread| !unread.copy_allowed)
    };
    if let Some(home) = home {
        if let Some(unread) = barred(home) {
            return Err(unread.error.clone());
        }
        let Some(at) = copy(home) else {
            return Err(match refreshed.unread.get(home) {
                Some(unread) => unread.error.clone(),
                None => Error::FailedPrecondition(format!(
                    "remote {name}, the volume's home, has no copy on node {node}: its object \
                     was removed since it was read ({})",
                    remotes::RUNBOOK,
                    name = home.as_str()
                )),
            });
        };
        copies.includes.push(at);
    }
    for mirror in mirrors {
        match copy(mirror).filter(|_| barred(mirror).is_none()) {
            Some(at) => copies.includes.push(at),
            None => {
                let kind = refreshed.unread.get(mirror).map_or(
                    remotes::RemoteRefusal::Missing {
                        remote: mirror.as_str().to_owned(),
                    }
                    .kind(),
                    |unread| unread.kind,
                );
                copies
                    .dropped
                    .push(DroppedRemote::new(mirror.clone(), kind).map_err(Error::Internal)?);
            }
        }
    }
    Ok(copies)
}

/// A scratch directory under the node state (`creating/<handle>`), made
/// empty (0700) and removed whole when dropped: CreateVolume's copies of
/// a remote's credentials never outlive the call, whichever way it ends.
struct ScratchArea {
    dir: PathBuf,
}

impl ScratchArea {
    /// `dir` made afresh, anything left there removed first.
    fn make(dir: PathBuf) -> Result<Self, Error> {
        let area = Self { dir };
        area.clear()?;
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&area.dir)
            .map_err(|e| Error::io(format!("creating {}", area.dir.display()), e))?;
        Ok(area)
    }

    /// Removes the directory, its error answered.
    fn remove(self) -> Result<(), Error> {
        self.clear()
    }

    fn clear(&self) -> Result<(), Error> {
        remove_tree(&self.dir)
    }
}

impl Drop for ScratchArea {
    fn drop(&mut self) {
        if let Err(e) = self.clear() {
            eprintln!("{e}");
        }
    }
}

/// Removes `dir` and everything under it; one already gone is done.
fn remove_tree(dir: &Path) -> Result<(), Error> {
    match fs::remove_dir_all(dir) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            Err(Error::io(format!("removing {}", dir.display()), e))
        }
        _ => Ok(()),
    }
}

/// A file the plugin writes before a host starts: written whole (a
/// temporary file, fsynced, renamed, the directory fsynced), its directory
/// made (0700).
fn write_whole(path: &Path, text: &str) -> Result<(), Error> {
    if let Some(dir) = path.parent() {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|e| Error::io(format!("creating {}", dir.display()), e))?;
    }
    write_atomic(path, text.as_bytes(), 0o600).map_err(|e| Error::Internal(e.to_string()))
}

/// Runs `work` to its end as a task of its own: a CO call that gives up
/// (a provisioner timeout, a kubelet deadline) drops only its wait, never
/// the work half done, and its retry finds the work finished. A panic in
/// the task is `INTERNAL`, named `what`.
async fn detached<T: Send + 'static>(
    what: String,
    work: impl Future<Output = Result<T, Error>> + Send + 'static,
) -> Result<T, Error> {
    tokio::spawn(work).await.map_err(|e| {
        eprintln!("{what} panicked: {e}");
        Error::Internal(format!("{what}: {e}"))
    })?
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The holders of a node, as a log line names them.
fn describe_holders(holders: &BTreeSet<Holder>) -> String {
    holders
        .iter()
        .map(|holder| match holder {
            Holder::Host(volume) => format!("the host of volume {volume}"),
            Holder::Child(label) => format!("`agentfs {label}`"),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// What a start the port refused is to the CO.
fn not_started(volume: &str, e: HostsError) -> NotStarted {
    match e {
        HostsError::BadHandle(e) => NotStarted {
            error: Error::InvalidArgument(e.to_string()),
            next: Next::Never,
        },
        HostsError::Spawn(e) => {
            Error::io(format!("starting the host of volume {volume}"), e).into()
        }
        HostsError::Refused(message) => Error::Unavailable(format!(
            "the host of volume {volume} was not started: {message}"
        ))
        .into(),
        HostsError::KeeperGone => Error::Unavailable(format!(
            "the host of volume {volume} was not started: the host keeper is gone; the node \
             plugin starts again"
        ))
        .into(),
    }
}

/// A volume's includes and rules into its state area: only while no
/// process serves it, as rules are read at open.
fn install(volume: &str, state: &Path, prepared: &Prepared) -> Result<(), Error> {
    agentfs_engine::operator_settings::write_includes(state, &prepared.includes)
        .map_err(|e| Error::Internal(format!("volume {volume}: writing its includes: {e}")))?;
    install_rules(
        state,
        RuleFiles {
            exclude: Some(&prepared.exclude),
            attributes: Some(&prepared.attributes),
        },
    )
    .map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => Error::FailedPrecondition(format!(
            "volume {volume}: installing its claim's rules: {e}"
        )),
        _ => Error::io(format!("volume {volume}: installing its claim's rules"), e),
    })
}

/// Work on a volume's own disk, which may not answer for long: off the
/// runtime's threads, the disk held open meanwhile
/// ([`agentfs_os::open_mark`]).
async fn on_disk<T: Send + 'static>(
    volume: &str,
    disk: &Path,
    work: impl FnOnce(&Path) -> Result<T, Error> + Send + 'static,
) -> Result<T, OnDisk> {
    let (volume, disk) = (volume.to_owned(), disk.to_path_buf());
    tokio::task::spawn_blocking(move || {
        let _open = open_mark::hold(&crate::helper::mark_of(&disk)).map_err(|e| {
            let failed = matches!(e, HoldError::Io { .. });
            let error = Error::Unavailable(format!("volume {volume}: {e}"));
            if failed {
                OnDisk::Broken(error)
            } else {
                OnDisk::NotDone(error)
            }
        })?;
        work(&disk).map_err(OnDisk::NotDone)
    })
    .await
    .map_err(|e| OnDisk::NotDone(Error::Internal(e.to_string())))?
}

/// Why [`on_disk`] did nothing, or not all.
enum OnDisk {
    /// The mount answers an error to a mere open for writing, as one does
    /// that the kernel turned read-only or shut down: it stays so until the
    /// disk is mounted afresh.
    Broken(Error),
    NotDone(Error),
}

impl From<OnDisk> for Error {
    fn from(why: OnDisk) -> Self {
        match why {
            OnDisk::Broken(e) | OnDisk::NotDone(e) => e,
        }
    }
}

impl Supervisor {
    /// The supervisor of `config`'s node: `launcher` runs its `agentfs
    /// init`, `hosts` starts and reaches its hosts.
    pub fn new(
        config: NodeConfig,
        launcher: Arc<dyn Launcher>,
        hosts: Arc<dyn Hosts>,
        mounter: Arc<dyn Mounter>,
    ) -> Arc<Self> {
        let node_id = config.node_id.clone();
        Arc::new(Self {
            cfg: config,
            launcher,
            port: hosts,
            mounter,
            hosts: Mutex::new(HashMap::new()),
            claims: VolumeLocks::default(),
            using: Mutex::new(HashMap::new()),
            publishing: Mutex::new(HashMap::new()),
            shutting_down: AtomicBool::new(false),
            switch: Arc::new(Switch {
                node_id,
                judge: Mutex::new(NodeSwitch::new(BTreeSet::new())),
                steps: Mutex::new(None),
            }),
            remote_watches: Mutex::new(BTreeSet::new()),
            copies: Mutex::new(()),
        })
    }

    // ----- the switch at an idle node -------------------------------------

    /// The steps the node's switch names from now on: the deletes of its
    /// agentfs pods, for the caller to carry out, reporting a failure as
    /// [`SwitchEvent::DeleteFailed`] ([`Supervisor::on_switch`]).
    pub fn switch_steps(&self) -> mpsc::UnboundedReceiver<SwitchStep> {
        let (sender, steps) = mpsc::unbounded_channel();
        *lock(&self.switch.steps) = Some(sender);
        steps
    }

    /// Feeds the node's switch one event (a rollout state, a failed
    /// delete), and sends the step it names.
    pub fn on_switch(&self, event: SwitchEvent) {
        self.switch.on(event);
    }

    /// Where the node's switch stands.
    pub fn switch_state(&self) -> SwitchState {
        lock(&self.switch.judge).state().clone()
    }

    /// Admits a start that holds the node, under `using`: refused
    /// (`UNAVAILABLE`) while the node switches.
    fn admit(&self, holder: Holder) -> Result<NodeHold, Error> {
        let _using = self.using();
        lock(&self.switch.judge)
            .admit(holder.clone(), &self.cfg.node_id)
            .map_err(|e| Error::Unavailable(e.to_string()))?;
        Ok(NodeHold {
            switch: Arc::clone(&self.switch),
            holder,
        })
    }

    /// A hold of a holder that runs already, whatever the switch says (a
    /// host the keeper kept across a plugin restart): counted, not admitted.
    fn hold_running(&self, holder: Holder) -> NodeHold {
        self.switch.on(SwitchEvent::Held(holder.clone()));
        NodeHold {
            switch: Arc::clone(&self.switch),
            holder,
        }
    }

    /// `hold` lasts until the exit of its process is seen: a sender dropped
    /// with no exit (the keeper gone) ends it too.
    fn hold_until_exit(hold: NodeHold, mut exited: watch::Receiver<Option<Exit>>) {
        tokio::spawn(async move {
            let _ = exited.wait_for(Option::is_some).await;
            drop(hold);
        });
    }

    pub fn config(&self) -> &NodeConfig {
        &self.cfg
    }

    fn layout(&self) -> &Layout {
        &self.cfg.layout
    }

    /// Whether a host serves `volume` on this node now.
    pub fn serves(&self, volume: &str) -> bool {
        self.hosts().contains_key(volume)
    }

    fn hosts(&self) -> MutexGuard<'_, HashMap<String, Host>> {
        // A panic while holding it leaves a plain map; keep going.
        self.hosts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The claim's lock, for its publish or unpublish: `ABORTED` while
    /// another call of the claim holds it.
    fn lock_claim(&self, handle: &str) -> Result<OwnedMutexGuard<()>, Error> {
        self.claims.try_hold(handle).ok_or_else(|| {
            Error::Aborted(format!(
                "a publish or unpublish of claim {handle} is still running on this node; it is \
                 finished first"
            ))
        })
    }

    /// The volume's start lock.
    async fn lock_start(&self, volume: &str) -> OwnedMutexGuard<()> {
        self.cfg.starts.hold(volume).await
    }

    /// The volume's start lock, held for a create on its home
    /// ([`Self::create_on_home`]).
    pub async fn hold_start(&self, volume: &str) -> StartGuard {
        StartGuard {
            volume: volume.to_owned(),
            _held: Arc::new(self.lock_start(volume).await),
        }
    }

    /// Each volume's claims whose open is in flight. Taken before `hosts`
    /// when both are, and never held across an await.
    fn using(&self) -> MutexGuard<'_, Using> {
        self.using
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether `volume` is idle: no open of it in flight and no record of
    /// it. Read under `using` (the caller's guard).
    fn idle(&self, using: &Using, volume: &str) -> bool {
        using.get(volume).is_none_or(BTreeSet::is_empty) && self.records_of(volume).is_empty()
    }

    /// Joins `using` with the claim's open of `volume`, and takes the
    /// client of the host in service, if one is: one step, so the host is
    /// not stopped while the open is in flight.
    fn join(&self, volume: &str, handle: &str) -> Option<(HostClient, Generation)> {
        let mut using = self.using();
        using
            .entry(volume.to_owned())
            .or_default()
            .insert(handle.to_owned());
        self.hosts()
            .get(volume)
            .map(|h| (h.client.clone(), h.generation))
    }

    /// The claim's open of `volume` is no longer in flight.
    fn leave(&self, volume: &str, handle: &str) {
        let mut using = self.using();
        if let Some(claims) = using.get_mut(volume) {
            claims.remove(handle);
            if claims.is_empty() {
                using.remove(volume);
            }
        }
    }

    fn shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Relaxed)
    }

    /// The client and generation of the host in service.
    fn host_of(&self, volume: &str) -> Option<(HostClient, Generation)> {
        self.hosts()
            .get(volume)
            .map(|h| (h.client.clone(), h.generation))
    }

    fn recent(&self, volume: &str) -> String {
        self.hosts()
            .get(volume)
            .map(|h| launcher::recent(&h.recent_log))
            .unwrap_or_default()
    }

    /// The published records of `volume`.
    /// The namespaces of the pods `volume`'s host serves or is about to:
    /// each recorded view's, and each NodePublish's in flight
    /// (`publishing`). A pod without one (the CSIDriver's `podInfoOnMount`
    /// off) adds none. A claim is namespaced, so every view of one volume
    /// is of one namespace; a set, so nothing rests on it.
    fn namespaces_of(&self, volume: &str) -> BTreeSet<Label> {
        let mut namespaces: BTreeSet<Label> = self
            .records_of(volume)
            .into_iter()
            .filter_map(|r| r.pod.namespace)
            .collect();
        namespaces.extend(
            lock(&self.publishing)
                .values()
                .filter(|(of, _)| of == volume)
                .map(|(_, namespace)| namespace.clone()),
        );
        namespaces
    }

    fn records_of(&self, volume: &str) -> Vec<PublishedRecord> {
        records::load_published(self.layout())
            .0
            .into_iter()
            .filter(|r| r.volume == volume)
            .collect()
    }

    /// What a host gone mid-call is to the CO. A remote-backed host's log
    /// can name its home's URL: it stays in this plugin's log.
    fn gone(&self, volume: &str) -> Error {
        let log = self.recent(volume);
        if matches!(self.remote_id(volume), Ok(Some(_))) {
            eprintln!("[host {volume}] is gone:\n{log}");
            return Error::Unavailable(format!(
                "the host of volume {volume} is gone; it is started again; the node plugin's \
                 log has the details"
            ));
        }
        Error::Unavailable(format!(
            "the host of volume {volume} is gone; it is started again:\n{log}"
        ))
    }

    /// Detaches every agentfs mount at `path`, on the blocking pool:
    /// `statfs` on a hung FUSE mount can block.
    async fn detach(&self, path: &Path) -> Result<(), Error> {
        let mounter = self.mounter.clone();
        let p = path.to_path_buf();
        tokio::task::spawn_blocking(move || detach_agentfs(mounter.as_ref(), &p))
            .await
            .map_err(io::Error::other)
            .and_then(|r| r)
            .map(|_| ())
            .map_err(|e| Error::io(format!("detaching {}", path.display()), e))
    }

    // ----- remote objects -------------------------------------------------

    /// The object of `remote`, read afresh ([`RemoteSource::read`]) and
    /// parsed: CreateVolume's read, which writes no copy. `of_namespace`:
    /// the remote is the one a class's `{pvcNamespace}` named, so no object
    /// (404) or no grant (403) says the claim's namespace has no remote of
    /// its own ([`remotes::RemoteRefusal::NoNamespaceRemote`]).
    ///
    /// # Errors
    ///
    /// Its [`remotes::RemoteRefusal`] (`FAILED_PRECONDITION`): a name no
    /// object can carry, no object (404), no grant (403), a refused
    /// object; `UNAVAILABLE` when the API is not reached.
    async fn read_remote(
        &self,
        remote: &RemoteName,
        of_namespace: bool,
    ) -> Result<RemoteObject, Error> {
        let object = object_name(remote)?;
        let absent = |refusal: remotes::RemoteRefusal| {
            if of_namespace {
                remotes::RemoteRefusal::NoNamespaceRemote {
                    namespace: remote.as_str().to_owned(),
                    why: match refusal {
                        remotes::RemoteRefusal::Missing { .. } => "no such Secret",
                        _ => "no grant names it",
                    },
                }
            } else {
                refusal
            }
        };
        let refused = |e| match e {
            SourceError::NotGranted(_) => Error::from(absent(remotes::RemoteRefusal::NotGranted {
                remote: remote.as_str().to_owned(),
            })),
            SourceError::Unreached(why) => Error::Unavailable(format!(
                "remote {}'s object {object} was not read: {why}",
                remote.as_str()
            )),
        };
        match self.cfg.remotes.read(&object).await.map_err(refused)? {
            Some(data) => Ok(RemoteObject::parse(remote, &data)?),
            None => Err(absent(remotes::RemoteRefusal::Missing {
                remote: remote.as_str().to_owned(),
            })
            .into()),
        }
    }

    /// The objects of the remotes `params` names
    /// ([`VolumeParams::definitions`]), in their order, each read afresh
    /// ([`Self::read_remote`]); the one its class's `{pvcNamespace}` named
    /// ([`VolumeParams::namespace_remote`]) refused, when absent, as the
    /// claim's namespace having no remote.
    ///
    /// # Errors
    ///
    /// The first refusal.
    pub async fn read_remotes(&self, params: &VolumeParams) -> Result<Vec<RemoteObject>, Error> {
        let names = params.definitions();
        let mut objects = Vec::with_capacity(names.len());
        for name in &names {
            let of_namespace = params.namespace_remote.as_ref() == Some(name);
            objects.push(self.read_remote(name, of_namespace).await?);
        }
        Ok(objects)
    }

    /// Checks each object's config as a node-state copy would hold it,
    /// writing only the config under the node state's `checking/`, removed
    /// after: CreateVolume's check, which writes no copy.
    ///
    /// # Errors
    ///
    /// The first refusal, as [`remotes::check`].
    pub fn check_remotes(&self, objects: &[RemoteObject]) -> Result<(), Error> {
        let layout = self.layout();
        for object in objects {
            let name = object.remote.as_str();
            let mut nonce = [0u8; 8];
            getrandom::fill(&mut nonce).map_err(|e| Error::io("drawing a scratch name", e))?;
            let scratch = layout.checking_dir().join(format!(
                "{name}.{}",
                nonce.iter().map(|b| format!("{b:02x}")).collect::<String>()
            ));
            remotes::check(object, &layout.remote_copy(name), &scratch)?;
        }
        Ok(())
    }

    /// The remotes `volume`'s host uses, from its claim record: a
    /// remote-backed volume's home (never the chart's git server), and
    /// each mirror. A volume with no record uses none.
    fn remotes_of(&self, volume: &str) -> UsedRemotes {
        let layout = self.layout();
        if let Ok(Some(ClaimRecord {
            claim: ClaimKind::Remote { home, settings, .. },
            ..
        })) = records::load_claim(layout, volume)
        {
            return UsedRemotes {
                home: (home.as_str() != SERVER_REMOTE).then_some(home),
                mirrors: settings.mirrors,
            };
        }
        UsedRemotes {
            home: None,
            mirrors: match records::load_volume_claim(layout, volume) {
                Ok(Some((_, settings))) => settings.mirrors,
                _ => Vec::new(),
            },
        }
    }

    /// Before a host's start, each remote it uses read and written as its
    /// node-state copy ([`Self::refresh_remote`]), and each that could not
    /// be read kept with its refusal. What the start does with them is
    /// [`start_copies`]'s: the remote's watch, which runs while the host
    /// does, reads the object again (docs/runbooks/remote-objects.md).
    /// Each remote read is judged by `namespaces`, the namespaces of the
    /// claims the host serves ([`Self::namespaces_of`]).
    async fn refresh_remotes(&self, volume: &str, namespaces: &BTreeSet<Label>) -> Refreshed {
        let mut unread = BTreeMap::new();
        for remote in self.remotes_of(volume).all() {
            let read = self.refresh_remote(remote, namespaces).await;
            self.settle_files_branch(volume, remote, read.as_ref().ok())
                .await;
            if let Err(e) = read {
                unread.insert(remote.clone(), e);
            }
        }
        Refreshed { unread }
    }

    /// The files branch `remote` gives `volume`'s claim at this start,
    /// written for it to include ([`Layout::files_branch`]) or removed:
    /// `object`'s, or, where it was not read, the one it last gave. It is
    /// given to the claim it names and to no other: the one the volume is
    /// bound to now, or, where that is not read, the one it was given to at
    /// this node's last start. Whatever is wrong costs the branch alone.
    async fn settle_files_branch(
        &self,
        volume: &str,
        remote: &RemoteName,
        object: Option<&RemoteObject>,
    ) {
        let at = self.layout().files_branch(volume, remote.as_str());
        let had = fs::read_to_string(&at)
            .ok()
            .and_then(|text| FilesBranch::read(&text));
        let say = |what: String| {
            eprintln!(
                "volume {volume}: the files branch on remote {}: {what} \
                 (docs/runbooks/remote-objects.md)",
                remote.as_str()
            );
        };
        let offered = match object {
            None => had.clone(),
            Some(object) => object
                .files_branch(
                    &self.layout().remote_copy(remote.as_str()),
                    &self.layout().files_branch_scratch(volume),
                )
                .unwrap_or_else(|why| {
                    say(format!("no claim is given it: {why}"));
                    None
                }),
        };
        let given = match offered {
            None => None,
            Some(offered) => {
                let claim = &offered.claim;
                let theirs = match self.cfg.claims.claim_of(volume).await {
                    Ok(Some(bound)) if bound == *claim => true,
                    Ok(bound) => {
                        let bound = bound.map_or("none".to_owned(), |b| b.to_string());
                        say(format!(
                            "it is claim {claim}'s, and this volume's is {bound}"
                        ));
                        false
                    }
                    Err(e) => {
                        let kept = had.as_ref().is_some_and(|had| had.claim == *claim);
                        say(format!(
                            "it is claim {claim}'s; this volume's claim was not read, so it {}: \
                             {e}",
                            if kept { "keeps it" } else { "goes without" }
                        ));
                        kept
                    }
                };
                theirs.then_some(offered)
            }
        };
        let done = match given {
            Some(branch) => write_whole(&at, &branch.text()),
            None => match fs::remove_file(&at) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => {
                    Err(Error::io(format!("removing {}", at.display()), e))
                }
                _ => Ok(()),
            },
        };
        if let Err(e) = done {
            say(e.to_string());
        }
    }

    /// `remote`'s node-state copy brought up to its object, read now: the
    /// copy written ([`remotes::lay_out`]). No object (404) removes the
    /// copy, as the watch does at a delete, and is
    /// [`remotes::RemoteRefusal::Missing`]; no grant (403) or a refused
    /// object is its refusal and keeps the copy, so a passing 403 never
    /// wipes live credentials; an API not reached is `UNAVAILABLE`, kind
    /// `unreached`, the copy kept; a copy not written is `INTERNAL`, kind
    /// `copy-failed`. The object read, its `claimNamespaces` must admit
    /// each of `namespaces`, or it is [`Unread::not_admitted`]: the copy is
    /// still written, for the node's other volumes. What a refusal does to
    /// the start is [`start_copies`]'s.
    async fn refresh_remote(
        &self,
        remote: &RemoteName,
        namespaces: &BTreeSet<Label>,
    ) -> Result<RemoteObject, Unread> {
        let object = object_name(remote).map_err(Unread::refused)?;
        let name = remote.as_str();
        match self.cfg.remotes.read(&object).await {
            Ok(Some(data)) => {
                let parsed = RemoteObject::parse(remote, &data).map_err(Unread::refused)?;
                let _copies = lock(&self.copies);
                remotes::lay_out(&parsed, &self.layout().remote_copy(name)).map_err(
                    |e| match e {
                        remotes::LayOutError::Refused(refusal) => Unread::refused(refusal),
                        remotes::LayOutError::Io(why) => Unread {
                            kind: KIND_COPY_FAILED,
                            error: Error::Internal(format!("remote {name}'s copy: {why}")),
                            copy_allowed: true,
                        },
                    },
                )?;
                for namespace in namespaces {
                    parsed
                        .admits(Some(namespace))
                        .map_err(Unread::not_admitted)?;
                }
                Ok(parsed)
            }
            Ok(None) => {
                let missing = remotes::RemoteRefusal::Missing {
                    remote: name.to_owned(),
                };
                self.remove_copy(remote).map_err(|error| Unread {
                    kind: missing.kind(),
                    error,
                    copy_allowed: true,
                })?;
                Err(Unread::refused(missing))
            }
            Err(SourceError::NotGranted(_)) => {
                Err(Unread::refused(remotes::RemoteRefusal::NotGranted {
                    remote: name.to_owned(),
                }))
            }
            Err(SourceError::Unreached(why)) => Err(Unread {
                kind: KIND_UNREACHED,
                error: Error::Unavailable(format!(
                    "remote {name}'s object {object} was not read: {why}"
                )),
                copy_allowed: true,
            }),
        }
    }

    /// Removes `remote`'s node-state copy: only when its object is gone.
    fn remove_copy(&self, remote: &RemoteName) -> Result<(), Error> {
        let _copies = lock(&self.copies);
        let dir = self.layout().remote_copy(remote.as_str());
        if dir.exists() {
            eprintln!(
                "remote {}'s object is gone: its copy on this node is removed",
                remote.as_str()
            );
        }
        Ok(remotes::remove_copy(&dir)?)
    }

    /// Whether a host in service on this node uses `remote`.
    fn uses_remote(&self, remote: &RemoteName) -> bool {
        let volumes: Vec<String> = self.hosts().keys().cloned().collect();
        volumes
            .iter()
            .any(|volume| self.remotes_of(volume).all().any(|used| used == remote))
    }

    /// Watches `remote`'s object while a host in service on this node uses
    /// it, on a task of its own, unless one watches it already: each change
    /// a watch round sees is written to the copy (a delete removes it), and
    /// a round that fails keeps the copy and starts again on a backoff.
    /// Once no host uses the remote, the watch ends after its round; the
    /// copy stays until the next start reads the object.
    fn watch_remote(self: &Arc<Self>, remote: RemoteName) {
        if !lock(&self.remote_watches).insert(remote.clone()) {
            return;
        }
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let Ok(object) = object_name(&remote) else {
                lock(&this.remote_watches).remove(&remote);
                return;
            };
            let name = remote.as_str().to_owned();
            let mut version = None;
            let mut delay = WATCH_BACKOFF_FIRST;
            loop {
                if this.retire_watch(&remote) {
                    return;
                }
                match this.cfg.remotes.next_change(&object, &mut version).await {
                    Ok(Change::Object(data)) => {
                        let laid = RemoteObject::parse(&remote, &data)
                            .map_err(remotes::LayOutError::from)
                            .and_then(|parsed| {
                                let _copies = lock(&this.copies);
                                remotes::lay_out(&parsed, &this.layout().remote_copy(&name))
                            });
                        if let Err(e) = laid {
                            eprintln!("remote {name}'s object changed and its copy is kept: {e}");
                        }
                    }
                    Ok(Change::Deleted) => {
                        if let Err(e) = this.remove_copy(&remote) {
                            eprintln!("remote {name}'s copy: {e}");
                        }
                    }
                    Ok(Change::Quiet) => {}
                    Err(e) => {
                        eprintln!(
                            "the watch of remote {name}'s object {object} stopped: {e}; its copy \
                             is kept, and the watch starts again in {delay:?}"
                        );
                        version = None;
                        tokio::time::sleep(delay).await;
                        delay = (delay * 2).min(WATCH_BACKOFF_MOST);
                        continue;
                    }
                }
                delay = WATCH_BACKOFF_FIRST;
            }
        });
    }

    /// Ends `remote`'s watch when no host in service uses it, under the
    /// watches' lock, so a host put in service meanwhile finds it either
    /// running or ended.
    fn retire_watch(&self, remote: &RemoteName) -> bool {
        let mut watches = lock(&self.remote_watches);
        if self.shutting_down() || !self.uses_remote(remote) {
            watches.remove(remote);
            return true;
        }
        false
    }

    // ----- volumes --------------------------------------------------------

    /// `agentfs init` for the claim's volume with its includes, then its
    /// rules installed ([`Self::prepare`]). Under the volume's start lock.
    /// Runs to the end as a task of its own ([`detached`]).
    pub async fn ensure(
        self: &Arc<Self>,
        handle: &str,
        params: &VolumeParams,
    ) -> Result<(), Error> {
        let this = Arc::clone(self);
        let (handle, params) = (handle.to_owned(), params.clone());
        detached(format!("the init of volume {handle}"), async move {
            this.ensure_now(&handle, &params).await
        })
        .await
    }

    async fn ensure_now(&self, handle: &str, params: &VolumeParams) -> Result<(), Error> {
        let _start = self.lock_start(handle).await;
        let layout = self.layout();
        if self.hosts().contains_key(handle) {
            return Err(Error::Unavailable(format!(
                "volume {handle} is served on this node: its settings change only while it is not"
            )));
        }
        for dir in [&layout.base, &layout.volume_dir(handle)] {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .map_err(|e| Error::io(format!("creating {}", dir.display()), e))?;
        }
        let home = params.home().remote();
        // The remotes' copies are written by the volume's first start, not
        // by its create: the start installs its includes again.
        let prepared = self.prepare(
            handle,
            HomeOf::of(params.home(), home.as_ref(), params.id()),
            &params.settings(),
            RemoteIncludes::Without,
        )?;
        let spec = launcher::init_spec(
            layout,
            handle,
            None,
            params.name(),
            params.id(),
            &prepared.includes,
            &self.cfg.plugin,
        );
        let (exit, recent_log) = self.run_child(spec).await?;
        match exit {
            Exit::Code(0) => {}
            Exit::Code(75) => {
                return Err(Error::Unavailable(format!(
                    "volume {handle} is busy: another process holds its state area"
                )));
            }
            exit => {
                return Err(Error::FailedPrecondition(format!(
                    "agentfs init of volume {handle} failed ({exit}):\n{}",
                    launcher::recent(&recent_log)
                )));
            }
        }
        install(handle, &layout.state(handle), &prepared)
    }

    /// `agentfs init --home` for a remote-backed volume: made, or adopted,
    /// on its home, in a scratch state area under the node state that is
    /// removed after (a cache of the volume on this node is never touched).
    /// Its id, from the `home created <id>` or `home adopted <id>` line. An
    /// unreachable home, or one that does not advertise `atomic`, is
    /// `FAILED_PRECONDITION`.
    ///
    /// On the chart's git server (`server`: its repository and the volume's
    /// writer login), the scratch area holds the login and the volume's own
    /// settings ([`home_settings`]), included first. Every remote object
    /// the claim names is read afresh and written into the scratch area,
    /// never as a node-state copy: one missing, refused or unread is
    /// refused ([`Self::read_remotes`]).
    ///
    /// The volume is `start`'s, whose start lock its caller holds
    /// ([`Self::hold_start`]).
    ///
    /// Runs to the end as a task of its own ([`detached`]) holding a share
    /// of the start lock, so a cancelled call leaves no scratch area and no
    /// child behind it, and its retry waits for it.
    pub async fn create_on_home(
        self: &Arc<Self>,
        start: &StartGuard,
        params: &VolumeParams,
        home: &RemoteName,
        server: Option<(&ServerPath, &Login)>,
    ) -> Result<VolumeId, Error> {
        let this = Arc::clone(self);
        let start = start.share();
        let (params, home) = (params.clone(), home.clone());
        let server = server.map(|(path, login)| (path.clone(), login.clone()));
        let what = format!("the create of volume {} on its home {home}", start.volume());
        detached(what, async move {
            let server = server.as_ref().map(|(path, login)| (path, login));
            this.create_on_home_now(&start, &params, &home, server)
                .await
        })
        .await
    }

    async fn create_on_home_now(
        &self,
        start: &StartGuard,
        params: &VolumeParams,
        home: &RemoteName,
        server: Option<(&ServerPath, &Login)>,
    ) -> Result<VolumeId, Error> {
        let handle = start.volume();
        let layout = self.layout();
        let objects = self.read_remotes(params).await?;
        let scratch = Layout {
            base: layout.creating_dir(),
            ..layout.clone()
        };
        // Removed on every exit, the call's error and the task's drop (a
        // plugin stopping) included; one a killed plugin left is swept at
        // its next start ([`Self::sweep_scratch`]).
        let area = ScratchArea::make(scratch.volume_dir(handle))?;
        let dir = area.dir.clone();
        let first = match server {
            None => None,
            Some((repo, login)) => {
                let server = self.server()?;
                let ca = server.ca_present().map_err(Error::Unavailable)?;
                let login_file = dir.join("login");
                write_atomic(&login_file, login.credentials_file().as_bytes(), 0o600)
                    .map_err(|e| Error::Internal(e.to_string()))?;
                let settings = dir.join("home.config");
                write_atomic(
                    &settings,
                    home_settings(&repo_url(&server.url, repo), &login_file, ca).as_bytes(),
                    0o600,
                )
                .map_err(|e| Error::Internal(e.to_string()))?;
                Some(settings)
            }
        };
        let definitions = objects
            .iter()
            .map(|object| {
                remotes::lay_out(object, &dir.join("remotes").join(object.remote.as_str()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let settings = dir.join("volume.config");
        write_whole(
            &settings,
            &volume_config(params.patch_remote.as_ref(), params.live_patches, None),
        )?;
        let includes: Vec<PathBuf> = first
            .into_iter()
            .chain(definitions)
            .chain([settings])
            .collect();
        let spec =
            launcher::home_init_spec(&scratch, handle, params, home, &self.cfg.plugin, &includes);
        let made = match self.run_child(spec).await {
            Ok((exit, recent_log)) => match exit {
                Exit::Code(0) => home_made(&launcher::recent(&recent_log)).ok_or_else(|| {
                    eprintln!(
                        "agentfs init of volume {handle} on its home {home} named no volume \
                         id:\n{}",
                        launcher::recent(&recent_log)
                    );
                    Error::Internal(format!(
                        "agentfs init of volume {handle} on its home {home} named no volume id; \
                         the node plugin's log has the details"
                    ))
                }),
                exit => {
                    let log = launcher::recent(&recent_log);
                    eprintln!(
                        "agentfs init of volume {handle} on its home {home} ({exit}):\n{log}"
                    );
                    Err(Error::FailedPrecondition(format!(
                        "agentfs init of volume {handle} on its home {home} failed ({exit}): {}; \
                         the node plugin's log has the details",
                        create_reason(&log)
                    )))
                }
            },
            Err(e) => Err(e),
        };
        area.remove()?;
        made
    }

    /// Runs a plugin child (`agentfs init`) to its exit, admitted by the
    /// node's switch and holding the node meanwhile: its exit and its last
    /// lines.
    async fn run_child(&self, spec: launcher::ProcessSpec) -> Result<(Exit, RecentLog), Error> {
        let hold = self.admit(Holder::Child(spec.label.clone()))?;
        let Spawned {
            mut exited,
            recent_log,
            ..
        } = self
            .launcher
            .spawn(spec)
            .map_err(|e| Error::io("starting agentfs init", e))?;
        // The child holds the node until it exits, even when this call is
        // cancelled meanwhile.
        Self::hold_until_exit(hold, exited.clone());
        Ok((wait_exit(&mut exited).await, recent_log))
    }

    /// The chart's git server this plugin reaches; `FAILED_PRECONDITION`
    /// when it reaches none.
    fn server(&self) -> Result<&ServerConfig, Error> {
        self.cfg.server.as_ref().ok_or_else(|| {
            Error::FailedPrecondition(
                "homeRemote agentfs-server is the chart's git server, and this node plugin \
                 reaches none: set homeServer.url, or server.enabled (docs/helm.md)"
                    .into(),
            )
        })
    }

    /// The node-state copies' configs `volume`'s start includes
    /// ([`start_copies`], over this node's copies), each remote its
    /// refresh could not read logged with what the start does about it:
    /// on the node's copy, or, for a mirror with none, without it.
    fn copies(
        &self,
        volume: &str,
        home: Option<&RemoteName>,
        mirrors: &[RemoteName],
        refreshed: &Refreshed,
    ) -> Result<StartCopies, Error> {
        let layout = self.layout();
        let copy = |name: &RemoteName| {
            let at = layout.remote_config(name.as_str());
            at.is_file().then_some(at)
        };
        let mut copies = start_copies(home, mirrors, refreshed, copy, &self.cfg.node_id)?;
        // The engine leaves out a second remote that names a files branch,
        // its mirror with it: the history's mirror is worth more than the
        // branch. The first is chosen before any is dropped: a start
        // without it would else move the volume to another's branch.
        let mut branches = home
            .into_iter()
            .chain(mirrors)
            .map(|remote| (remote, layout.files_branch(volume, remote.as_str())))
            .filter(|(_, at)| at.is_file());
        if let Some((first, at)) = branches.next() {
            if !copies.dropped.iter().any(|d| d.remote == *first) {
                copies.includes.push(at);
            }
            for (remote, _) in branches {
                eprintln!(
                    "volume {volume}: remote {} gives its claim a second files branch: a \
                     volume has one, {}'s, so this one is not kept",
                    remote.as_str(),
                    first.as_str()
                );
            }
        }
        for dropped in &copies.dropped {
            let name = dropped.remote.as_str();
            let unread = refreshed.unread.get(&dropped.remote);
            let why = unread.map_or_else(
                || "its copy was removed since".to_owned(),
                |u| u.error.to_string(),
            );
            let without = if unread.is_some_and(|u| !u.copy_allowed) {
                "the volume's claim may not use it, so the host starts without it, whatever \
                 copy this node holds"
            } else {
                "this node holds no copy of it, so the host starts without it"
            };
            eprintln!(
                "volume {volume}: remote {name} (a mirror) at this start: {why}; {without}: the \
                 volume records, pushes nothing to {name} and runs no patch from it, and \
                 exports agentfs.remote.dropped (reason {}), until the object is fixed and its \
                 host starts again",
                dropped.kind
            );
        }
        for (remote, unread) in &refreshed.unread {
            if copies.dropped.iter().any(|d| &d.remote == remote) {
                continue;
            }
            let role = if home == Some(remote) {
                RemoteRole::Home
            } else {
                RemoteRole::Mirror
            };
            eprintln!(
                "volume {volume}: remote {name} ({role}) at this start: {e}; the host starts \
                 on this node's copy of it, and the remote's watch reads its object again",
                name = remote.as_str(),
                e = unread.error
            );
        }
        Ok(copies)
    }

    /// Prepares a volume's start from its claim: its composed rule files
    /// (`rules/exclude`, `rules/attributes`) and `volume.config` written
    /// whole into its volume directory, and its includes in order: on the
    /// chart's git server, as its home or its server mirror, its own
    /// settings ([`Self::server_includes`]; a server mirror's only once
    /// NodePublish has brought its login), with [`RemoteIncludes::Copies`]
    /// the home's node-state copy and each mirror's this node holds
    /// (`copies`, which names the mirrors left out), its claim's files
    /// branch on one of them, then `volume.config`.
    pub fn prepare(
        &self,
        volume: &str,
        home: HomeOf<'_>,
        settings: &VolumeSettings,
        remotes: RemoteIncludes,
    ) -> Result<Prepared, Error> {
        let layout = self.layout();
        let StartCopies {
            includes: definitions,
            dropped,
        } = match &remotes {
            RemoteIncludes::Copies(refreshed) => {
                self.copies(volume, home.object(), &settings.mirrors, refreshed)?
            }
            RemoteIncludes::Without => StartCopies::default(),
        };
        let mut includes = Vec::new();
        if let HomeOf::Remote {
            remote,
            id,
            install,
        } = home
            && remote.as_str() == SERVER_REMOTE
        {
            includes.push(self.server_includes(volume, id, install)?);
        } else if let Some(repo) = &settings.server_mirror {
            // A server mirror is fed once NodePublish has brought its
            // login: before (CreateVolume's init, or the release of a claim
            // never published here) the volume starts without it.
            if layout.login(volume).is_file() {
                let repo = ServerPath::parse(repo).map_err(|e| {
                    Error::Internal(format!("volume {volume}'s server mirror: {e}"))
                })?;
                includes.push(self.server_includes(
                    volume,
                    repo.volume(),
                    Some(repo.install().as_str()),
                )?);
            } else {
                eprintln!(
                    "volume {volume}: its server mirror {repo} is not fed by this start: \
                     NodePublish has not brought its login"
                );
            }
        }
        includes.extend(definitions);
        let logins = matches!(home, HomeOf::Disk).then(|| layout.disk_logins(volume));
        if let Some(dir) = &logins {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .map_err(|e| Error::io(format!("creating {}", dir.display()), e))?;
        }
        let config = layout.volume_settings(volume);
        write_whole(
            &config,
            &volume_config(
                settings.patch_remote.as_ref(),
                settings.live_patches,
                logins.as_deref(),
            ),
        )?;
        includes.push(config);
        let rules = layout.rules_dir(volume);
        let exclude = rules.join("exclude");
        let attributes = rules.join("attributes");
        write_whole(&exclude, &settings.claim.exclude_file())?;
        write_whole(&attributes, &settings.claim.attributes_file())?;
        Ok(Prepared {
            includes,
            exclude,
            attributes,
            dropped,
        })
    }

    /// Stores a server-homed volume's login as NodePublish brings it, in
    /// `<node_state>/logins/<handle>` (directory 0700, file 0600): its host
    /// pushes with it, and a restarted host reads it there.
    ///
    /// # Errors
    ///
    /// `INTERNAL` when it cannot be written.
    pub fn store_login(&self, handle: &str, login: &Login) -> Result<(), Error> {
        let layout = self.layout();
        let dir = layout.logins_dir();
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .map_err(|e| Error::io(format!("creating {}", dir.display()), e))?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
            .map_err(|e| Error::io(format!("setting the mode of {}", dir.display()), e))?;
        write_atomic(
            &layout.login(handle),
            login.credentials_file().as_bytes(),
            0o600,
        )
        .map_err(|e| Error::Internal(e.to_string()))
    }

    /// A server-homed or server-mirrored volume's own settings (the
    /// remote `agentfs-server`), written again at each start
    /// from this plugin's flags: the includes its host starts with.
    fn server_includes(
        &self,
        volume: &str,
        id: VolumeId,
        install: Option<&str>,
    ) -> Result<PathBuf, Error> {
        let layout = self.layout();
        let server = self.server()?;
        let ca = server.ca_present().map_err(Error::Unavailable)?;
        let install = install.ok_or_else(|| {
            Error::FailedPrecondition(format!(
                "volume {volume}'s claim record names no install: its PV's context lacks \
                 `install`"
            ))
        })?;
        let repo = ServerPath::of(
            InstallId::parse(install).map_err(|e| Error::FailedPrecondition(e.to_string()))?,
            id,
        );
        let login = layout.login(volume);
        if !login.is_file() {
            return Err(Error::FailedPrecondition(format!(
                "volume {volume}'s login {} is missing: NodePublish brings it from the Secret its \
                 PV names (nodePublishSecretRef)",
                login.display()
            )));
        }
        let settings = layout.home_settings(volume);
        if let Some(dir) = settings.parent() {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .map_err(|e| Error::io(format!("creating {}", dir.display()), e))?;
        }
        write_atomic(
            &settings,
            home_settings(&repo_url(&server.url, &repo), &login, ca).as_bytes(),
            0o600,
        )
        .map_err(|e| Error::Internal(e.to_string()))?;
        Ok(settings)
    }

    // ----- hosts ----------------------------------------------------------

    /// Starts the volume's host: its rules installed, its hello read, then
    /// (`replay`) every recorded view of the volume opened again, then a
    /// reconcile; only then is it in service (in `hosts`, watched). A host
    /// that fails before is stopped, its exit awaited. A remote-backed
    /// volume's host is in service once its hello is read: it holds the
    /// views' opens until it serves, so its replay and reconcile run as a
    /// task of their own ([`Supervisor::replay_remote`]). The caller holds
    /// the volume's start lock and has seen no host in service.
    async fn start_host(
        self: &Arc<Self>,
        volume: &str,
        replay: bool,
        backoff: Option<Duration>,
    ) -> Result<Started, NotStarted> {
        let judged = self.namespaces_of(volume);
        let refreshed = self.refresh_remotes(volume, &judged).await;
        let ToStart {
            spec,
            name,
            id,
            remote,
        } = self.host_spec_of(volume, refreshed).await?;
        let disk = spec.disk.is_some();
        let hold = match self.admit(Holder::Host(volume.to_owned())) {
            Ok(hold) => hold,
            Err(e) => {
                self.note_opened(volume, None);
                return Err(e.into());
            }
        };
        // A refused start, or a call cancelled before the keeper answered,
        // drops the hold.
        let kept = match self.port.start(spec).await {
            Ok(kept) => kept,
            Err(e) => return Err(not_started(volume, e)),
        };
        Self::hold_until_exit(hold, kept.exited.clone());
        let KeptHost {
            mut exited,
            recent_log,
            ..
        } = kept.clone();
        let started = match self.port.connect(&kept).await {
            Ok(stream) => HostClient::start(stream).await,
            Err(e) => {
                eprintln!("[host {volume}] its control socket: {e}");
                Err(StartError::Gone(HostGone))
            }
        };
        let (client, hello) = match started {
            Ok(started) => started,
            Err(StartError::Version { host, plugin }) => {
                // Its connection is closed; it goes on running until its
                // hosts pod is replaced, with the node plugin's release.
                return Err(NotStarted {
                    error: Error::FailedPrecondition(format!(
                        "the host of volume {volume} speaks host protocol v{host}, this plugin \
                         v{plugin}: the node plugin's image and its agentfs binary must be of \
                         one release; not tried again"
                    )),
                    next: Next::Never,
                });
            }
            Err(StartError::Gone(HostGone)) => {
                let exit = wait_exit(&mut exited).await;
                self.ended(volume, exit);
                let log = launcher::recent(&recent_log);
                if exit == Exit::Code(75) {
                    return Err(NotStarted {
                        error: Error::Unavailable(format!(
                            "volume {volume} is busy: another process holds its {}",
                            if remote { "cache" } else { "state area" }
                        )),
                        // A wait on the lease of a volume's own disk would
                        // itself keep the disk on this node.
                        next: if disk { Next::Backoff } else { Next::Lease },
                    });
                }
                // A remote-backed host's log can name the home's URL, refs
                // and the git server's words: it stays in this plugin's
                // log, and the CO (the pod's events) gets only why.
                let told = if remote {
                    eprintln!("[host {volume}] exited before it served ({exit}):\n{log}");
                    "; the node plugin's log has the details".to_owned()
                } else {
                    format!(":\n{log}")
                };
                return Err(match exit {
                    Exit::Code(1 | 2) => Error::FailedPrecondition(format!(
                        "the host of volume {volume} refused to start ({exit}){told}"
                    )),
                    _ => Error::Unavailable(format!(
                        "the host of volume {volume} exited before it served ({exit}){told}"
                    )),
                }
                .into());
            }
        };
        let mismatch = if hello.volume != name {
            Some(format!("agentfs volume {}, not {name}", hello.volume))
        } else {
            id.filter(|id| *id != hello.id)
                .map(|id| format!("volume id {}, not {}", hello.id.0, id.0))
        };
        let served = match (mismatch, remote) {
            (Some(other), _) => Err(Error::Internal(format!(
                "the host of volume {volume} serves {other}"
            ))),
            (None, true) => Ok((0, 0)),
            (None, false) => {
                self.serve(
                    volume,
                    &client,
                    kept.generation,
                    replay,
                    &BTreeSet::new(),
                    &recent_log,
                )
                .await
            }
        };
        let (views, dropped) = match served {
            Ok(counts) => counts,
            Err(error) => {
                let _ = client.stop().await;
                client.close();
                let exit = wait_exit(&mut exited).await;
                self.ended(volume, exit);
                return Err(error.into());
            }
        };
        if remote {
            let views = if replay {
                self.records_of(volume)
            } else {
                Vec::new()
            };
            tokio::spawn(Arc::clone(self).replay_remote(
                volume.to_owned(),
                client.clone(),
                kept.generation,
                views,
            ));
        }
        self.keep(volume, client, kept, backoff, judged);
        Ok(Started { views, dropped })
    }

    /// Puts a host in service: in `hosts`, its exit watched.
    fn keep(
        self: &Arc<Self>,
        volume: &str,
        client: HostClient,
        kept: KeptHost,
        backoff: Option<Duration>,
        judged: BTreeSet<Label>,
    ) {
        let KeptHost {
            exited,
            recent_log,
            generation,
            ..
        } = kept;
        self.hosts().insert(
            volume.to_owned(),
            Host {
                client,
                exited: exited.clone(),
                recent_log,
                generation,
                started: Instant::now(),
                backoff,
                judged,
            },
        );
        self.watch(volume.to_owned(), generation, exited);
        for remote in self.remotes_of(volume).all().cloned().collect::<Vec<_>>() {
            self.watch_remote(remote);
        }
    }

    /// Reconnects to a host the keeper runs, at plugin start: its hello
    /// read (the views it serves), each served view no record names closed
    /// (its NodePublish never answered: the kubelet asks again), each
    /// recorded view it does not serve opened (a remote-backed host's as a
    /// task of its own, as [`Supervisor::replay_remote`] does), then the
    /// reconcile; nothing it serves is opened again. Then in service, and
    /// stopped if the volume is idle.
    async fn adopt(self: &Arc<Self>, kept: KeptHost) -> Result<usize, Error> {
        let volume = kept.volume.clone();
        let _start = self.lock_start(&volume).await;
        let gone = |what: &str| {
            Error::Unavailable(format!(
                "the running host of volume {volume}: {what}; it is started again"
            ))
        };
        let stream = self
            .port
            .connect(&kept)
            .await
            .map_err(|e| gone(&format!("its control socket: {e}")))?;
        let (client, hello) = HostClient::start(stream)
            .await
            .map_err(|e| gone(&e.to_string()))?;
        let remote = self.remote_id(&volume)?;
        let records = self.records_of(&volume);
        let named: BTreeSet<PathBuf> = records.iter().map(|r| r.target.clone()).collect();
        let mut served = BTreeSet::new();
        for view in hello.views {
            if named.contains(&view.at) {
                served.insert(view.at);
                continue;
            }
            match client
                .call(Request::Close {
                    at: view.at.clone(),
                })
                .await
            {
                Ok(Reply::Closed) => eprintln!(
                    "volume {volume}: closed the view at {}: no record names it",
                    view.at.display()
                ),
                Ok(other) => eprintln!(
                    "volume {volume}: the host answered the close of {} with {other:?}",
                    view.at.display()
                ),
                Err(HostGone) => return Err(gone("it ended")),
            }
        }
        let views = if remote.is_some() {
            let missing: Vec<PublishedRecord> = records
                .into_iter()
                .filter(|r| !served.contains(&r.target))
                .collect();
            tokio::spawn(Arc::clone(self).replay_remote(
                volume.clone(),
                client.clone(),
                kept.generation,
                missing,
            ));
            served.len()
        } else {
            let (opened, _) = self
                .serve(
                    &volume,
                    &client,
                    kept.generation,
                    true,
                    &served,
                    &kept.recent_log,
                )
                .await?;
            served.len() + opened
        };
        eprintln!(
            "reconnected to the host of volume {volume} (generation {}): {views} view(s) served",
            kept.generation.0
        );
        // Its start judged the namespaces of the views recorded then; a
        // later NodePublish of another is judged when it joins.
        let judged = self.namespaces_of(&volume);
        self.keep(&volume, client, kept, None, judged);
        self.stop_if_idle(&volume).await;
        Ok(views)
    }

    /// Makes a volume's own disk ready for a host to start on: mounted here,
    /// on a mount no process ended badly on (else a fresh one is asked for
    /// and the start waits), the volume made on it when none ever was, and
    /// its includes and rules installed. Answers the disk's directory. From
    /// here on the mount counts as opened, until [`Self::ended`] says it was
    /// left clean.
    async fn ready_disk(
        &self,
        volume: &str,
        disk: DiskVolume<'_>,
        prepared: Prepared,
    ) -> Result<PathBuf, Error> {
        let DiskHere { dir, mount, made } = self.cfg.disks.here(volume).await?;
        if disk.opened == Some(&mount) {
            self.cfg.disks.fresh_mount(volume, &mount).await?;
            return Err(Error::Unavailable(format!(
                "volume {volume}: its last host did not end cleanly, so its disk is mounted \
                 afresh before the next one starts"
            )));
        }
        let found = on_disk(volume, &dir, |disk| {
            TreeStateArea::at(&disk.join("state"))
                .inspect()
                .map_err(|e| Error::Internal(e.to_string()))
        })
        .await;
        let found = match found {
            Ok(found) => found,
            Err(OnDisk::Broken(e)) => {
                self.record_opened(volume, Some(mount))?;
                return Err(e);
            }
            Err(e) => return Err(e.into()),
        };
        let refuse =
            |why: String| Err(Error::FailedPrecondition(format!("volume {volume}: {why}")));
        let blank = match found {
            Found::Volume(v) if v.name == *disk.name && v.id == disk.id => false,
            Found::Volume(v) => {
                return refuse(format!(
                    "its disk holds agentfs volume {} ({})",
                    v.name,
                    v.id.0.hyphenated()
                ));
            }
            Found::Other => return refuse("its disk holds no volume of this driver's".into()),
            Found::Nothing if made => {
                return refuse(
                    "a volume was made on its disk once, and the disk is blank: nothing is made \
                     in its place (docs/runbooks/disk-volumes.md)"
                        .into(),
                );
            }
            Found::Nothing => true,
        };
        self.record_opened(volume, Some(mount))?;
        if blank {
            self.init_on_disk(volume, &dir, &disk, &prepared).await?;
        }
        if !made && let Err(e) = self.cfg.disks.mark_made(volume).await {
            self.note_opened(volume, None);
            return Err(e);
        }
        let name = volume.to_owned();
        on_disk(volume, &dir, move |disk| {
            install(&name, &disk.join("state"), &prepared)
        })
        .await?;
        Ok(dir)
    }

    /// `agentfs init` on the volume's own disk, mounted at `dir`.
    async fn init_on_disk(
        &self,
        volume: &str,
        dir: &Path,
        disk: &DiskVolume<'_>,
        prepared: &Prepared,
    ) -> Result<(), Error> {
        let spec = launcher::init_spec(
            self.layout(),
            volume,
            Some(dir),
            disk.name,
            disk.id,
            &prepared.includes,
            &self.cfg.plugin,
        );
        let (exit, recent_log) = match self.run_child(spec).await {
            Ok(ended) => ended,
            Err(e) => {
                self.note_opened(volume, None);
                return Err(e);
            }
        };
        if exit == Exit::Code(0) {
            eprintln!(
                "made volume {volume} on its disk (agentfs volume {})",
                disk.name
            );
            return Ok(());
        }
        self.ended(volume, exit);
        Err(Error::Unavailable(format!(
            "agentfs init of volume {volume} on its disk failed ({exit}):\n{}",
            launcher::recent(&recent_log)
        )))
    }

    /// Writes down which mount of its own disk `volume` is opened on, or
    /// that it was left clean; no work for a volume without one.
    fn record_opened(&self, volume: &str, mount: Option<MountUse>) -> Result<(), Error> {
        let mut record = records::load_claim(self.layout(), volume)?;
        let Some(ClaimRecord {
            claim: ClaimKind::Disk { opened, .. },
            ..
        }) = &mut record
        else {
            return match mount {
                None => Ok(()),
                // Its disk left this node meanwhile.
                Some(_) => Err(Error::Unavailable(format!(
                    "volume {volume}: this node holds no record of it to open its disk under"
                ))),
            };
        };
        if *opened == mount {
            return Ok(());
        }
        *opened = mount;
        match &record {
            Some(record) => records::store_claim(self.layout(), volume, record),
            None => Ok(()),
        }
    }

    /// [`Self::record_opened`] where a failure costs only a fresh mount.
    fn note_opened(&self, volume: &str, mount: Option<MountUse>) {
        if let Err(e) = self.record_opened(volume, mount) {
            eprintln!("volume {volume}: {e}; its disk will be mounted afresh");
        }
    }

    /// A process of the volume ended with `exit`. A clean end leaves the
    /// mount of its own disk usable: 0, all of it written, or 75, the volume
    /// never opened. After any other the kernel may have dropped writes and
    /// told nobody, so the mount is not used again, and the volume's claim is
    /// told: its pod may be leaving, and nothing else would say so.
    fn ended(&self, volume: &str, exit: Exit) {
        if matches!(exit, Exit::Code(0 | 75)) {
            self.note_opened(volume, None);
            return;
        }
        if !matches!(
            records::load_claim(self.layout(), volume),
            Ok(Some(ClaimRecord {
                claim: ClaimKind::Disk { .. },
                ..
            }))
        ) {
            return;
        }
        let message = format!(
            "volume {volume}: its process on node {} ended badly ({exit}). Every change an fsync \
             confirmed is on its disk; what was written after the last one may be lost \
             (docs/runbooks/disk-volumes.md)",
            self.cfg.node_id
        );
        eprintln!("{message}");
        let (disks, volume) = (Arc::clone(&self.cfg.disks), volume.to_owned());
        tokio::spawn(async move { disks.tell(&volume, ENDED_BADLY_REASON, &message).await });
    }

    /// The host to start for `volume`, its start prepared from its claim
    /// record ([`Self::prepare`]): a volume with a state area of its own has
    /// its includes and rules installed; a remote-backed volume's host is
    /// handed them, as the plugin never installs into a cache.
    async fn host_spec_of(&self, volume: &str, refreshed: Refreshed) -> Result<ToStart, Error> {
        let layout = self.layout();
        if let Some(record) = records::load_claim(layout, volume)?
            && let ClaimKind::Remote {
                name,
                settings,
                home,
                id,
                install,
            } = record.claim
        {
            let prepared = self.prepare(
                volume,
                HomeOf::Remote {
                    remote: &home,
                    id,
                    install: install.as_deref(),
                },
                &settings,
                RemoteIncludes::Copies(refreshed),
            )?;
            let host = HomeHost {
                home,
                id,
                includes: prepared.includes,
                exclude: Some(prepared.exclude),
                attributes: Some(prepared.attributes),
            };
            let spec = HostSpec {
                volume: volume.to_owned(),
                name: name.clone(),
                home: Some(host),
                disk: None,
                dropped: prepared.dropped,
            };
            return Ok(ToStart {
                spec,
                name,
                id: Some(id),
                remote: true,
            });
        }
        if let Some(record) = records::load_claim(layout, volume)?
            && let ClaimKind::Disk {
                name,
                settings,
                id,
                opened,
            } = record.claim
        {
            let prepared = self.prepare(
                volume,
                HomeOf::Disk,
                &settings,
                RemoteIncludes::Copies(refreshed),
            )?;
            let dropped = prepared.dropped.clone();
            let disk = DiskVolume {
                name: &name,
                id,
                opened: opened.as_ref(),
            };
            let dir = self.ready_disk(volume, disk, prepared).await?;
            let spec = HostSpec {
                volume: volume.to_owned(),
                name: name.clone(),
                home: None,
                disk: Some(dir),
                dropped,
            };
            return Ok(ToStart {
                spec,
                name,
                id: Some(id),
                remote: false,
            });
        }
        let Some((name, settings)) = records::load_volume_claim(layout, volume)? else {
            return Err(Error::NotFound(format!(
                "no claim of volume {volume} under {}",
                layout.base.display()
            )));
        };
        let prepared = self.prepare(
            volume,
            HomeOf::Node,
            &settings,
            RemoteIncludes::Copies(refreshed),
        )?;
        install(volume, &layout.state(volume), &prepared)?;
        let spec = HostSpec {
            volume: volume.to_owned(),
            name: name.clone(),
            home: None,
            disk: None,
            dropped: prepared.dropped,
        };
        Ok(ToStart {
            spec,
            name,
            id: None,
            remote: false,
        })
    }

    /// A new or adopted host's first calls: (`replay`) the recorded views
    /// but those at `served`, then the reconcile.
    async fn serve(
        self: &Arc<Self>,
        volume: &str,
        client: &HostClient,
        generation: Generation,
        replay: bool,
        served: &BTreeSet<PathBuf>,
        recent_log: &RecentLog,
    ) -> Result<(usize, usize), Error> {
        let gone = || {
            Error::Unavailable(format!(
                "the host of volume {volume} is gone; it is started again:\n{}",
                launcher::recent(recent_log)
            ))
        };
        let counts = if replay {
            self.replay(volume, client, generation, served)
                .await
                .map_err(|e| match e {
                    Replay::Gone => gone(),
                    Replay::Record(e) => e,
                })?
        } else {
            (0, 0)
        };
        match client.call(Request::Reconcile).await {
            Ok(Reply::Reconciled { ended }) if ended > 0 => {
                eprintln!("volume {volume}: {ended} client(s) no view used were ended");
            }
            Ok(Reply::Reconciled { .. }) => {}
            Ok(other) => {
                return Err(Error::Internal(format!(
                    "the host of volume {volume} answered a reconcile with {other:?}"
                )));
            }
            Err(HostGone) => return Err(gone()),
        }
        Ok(counts)
    }

    /// Opens every recorded view of `volume` again but those at `served`
    /// (which the host serves): its target still there (a stale mount of it
    /// included), else its record dropped (the kubelet removes a target
    /// only once NodeUnpublish answered). A record is the kubelet's wish,
    /// which only NodeUnpublish ends: a view the host refuses keeps it, and
    /// one refused for a reason that can pass is opened again with backoff
    /// ([`Supervisor::retry_unserved`]). The caller holds the volume's start
    /// lock.
    async fn replay(
        self: &Arc<Self>,
        volume: &str,
        client: &HostClient,
        generation: Generation,
        served: &BTreeSet<PathBuf>,
    ) -> Result<(usize, usize), Replay> {
        let mut views = 0;
        let mut dropped = 0;
        let mut unserved = BTreeSet::new();
        let delay = self.cfg.backoff.initial;
        for record in self.records_of(volume) {
            if served.contains(&record.target) {
                continue;
            }
            if !exists(&record.target) {
                eprintln!(
                    "volume {volume}: dropped the view of {} at {}: its target is gone",
                    record.handle,
                    record.target.display()
                );
                records::remove_published(self.layout(), &record.handle).map_err(Replay::Record)?;
                dropped += 1;
                continue;
            }
            match reopen(volume, client, &record, delay).await {
                Ok(Reopened::Served) => views += 1,
                Ok(Reopened::Retry) => {
                    unserved.insert(record.target.clone());
                }
                Ok(Reopened::Held) => {}
                Err(HostGone) => return Err(Replay::Gone),
            }
        }
        if !unserved.is_empty() {
            tokio::spawn(Arc::clone(self).retry_unserved(
                volume.to_owned(),
                generation,
                unserved,
                delay,
            ));
        }
        Ok((views, dropped))
    }

    /// Opens again, on the host of `generation`, the recorded views at
    /// `pending` its first open was refused for a reason that can pass:
    /// after `delay`, doubled to the backoff's cap each round, until none is
    /// left. A view NodeUnpublish ended, or whose target is gone, is
    /// dropped from the round; one whose claim a publish or unpublish holds
    /// is left for the next round; a host stopped or replaced ends it (the
    /// new host replays every record itself).
    async fn retry_unserved(
        self: Arc<Self>,
        volume: String,
        generation: Generation,
        mut pending: BTreeSet<PathBuf>,
        mut delay: Duration,
    ) {
        let mut attempts = 1;
        loop {
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(self.cfg.backoff.max);
            attempts += 1;
            let _start = self.lock_start(&volume).await;
            let Some((client, now)) = self.host_of(&volume) else {
                return;
            };
            if now != generation || self.shutting_down() {
                return;
            }
            let records: Vec<PublishedRecord> = self
                .records_of(&volume)
                .into_iter()
                .filter(|r| pending.contains(&r.target) && exists(&r.target))
                .collect();
            pending = records.iter().map(|r| r.target.clone()).collect();
            for record in &records {
                // A publish or unpublish of the claim runs: the unpublish
                // may have closed the view already and wait for the start
                // lock to remove its record, so an open now would leave
                // the host serving a target the plugin detaches. Its next
                // round sees what that call left.
                let Ok(_claim) = self.lock_claim(&record.handle) else {
                    continue;
                };
                match reopen(&volume, &client, record, delay).await {
                    Ok(Reopened::Served) => {
                        eprintln!(
                            "volume {volume}: the view of {} at {} is served again after \
                             {attempts} attempt(s)",
                            record.handle,
                            record.target.display()
                        );
                        pending.remove(&record.target);
                    }
                    Ok(Reopened::Held) => {
                        pending.remove(&record.target);
                    }
                    Ok(Reopened::Retry) => {}
                    // Its exit is watched: the next host replays.
                    Err(HostGone) => return,
                }
            }
            if pending.is_empty() {
                return;
            }
        }
    }

    /// A remote-backed volume's new host's first calls, as a task of its
    /// own: each of `views` (the records when it started) whose target is
    /// there opened again, then the reconcile. The host holds them until it
    /// serves. Never a `publish`: only NodePublish asks one. A record is
    /// never dropped here: its cache may hold what its home lacks, and the
    /// kubelet's NodeUnpublish settles it.
    async fn replay_remote(
        self: Arc<Self>,
        volume: String,
        client: HostClient,
        generation: Generation,
        views: Vec<PublishedRecord>,
    ) {
        let delay = self.cfg.backoff.initial;
        let mut unserved = BTreeSet::new();
        for record in views {
            let at = record.target.display().to_string();
            if !exists(&record.target) {
                eprintln!(
                    "volume {volume}: the view of {} at {at} is not opened again: its target is \
                     gone; its record is kept for the kubelet's NodeUnpublish",
                    record.handle
                );
                continue;
            }
            match reopen(&volume, &client, &record, delay).await {
                Ok(Reopened::Served) => {
                    eprintln!("volume {volume}: opened the view at {at} again");
                }
                Ok(Reopened::Retry) => {
                    unserved.insert(record.target.clone());
                }
                Ok(Reopened::Held) => {}
                Err(HostGone) => return,
            }
        }
        match client.call(Request::Reconcile).await {
            Ok(Reply::Reconciled { ended }) if ended > 0 => {
                eprintln!("volume {volume}: {ended} client(s) no view used were ended");
            }
            Ok(Reply::Reconciled { .. }) | Err(HostGone) => {}
            Ok(Reply::Refused(refusal)) => {
                eprintln!("volume {volume}: its reconcile: {}", refusal.message);
            }
            Ok(other) => eprintln!("volume {volume}: the host answered a reconcile with {other:?}"),
        }
        if !unserved.is_empty() {
            tokio::spawn(self.retry_unserved(volume, generation, unserved, delay));
        }
    }

    /// Watches a host's exit: an exit nobody asked for is a crash.
    fn watch(
        self: &Arc<Self>,
        volume: String,
        generation: Generation,
        mut exited: watch::Receiver<Option<Exit>>,
    ) {
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let exit = wait_exit(&mut exited).await;
            this.exited(volume, generation, exit).await;
        });
    }

    async fn exited(self: Arc<Self>, volume: String, generation: Generation, exit: Exit) {
        let delay = {
            let _start = self.lock_start(&volume).await;
            let host = {
                let mut hosts = self.hosts();
                if hosts
                    .get(&volume)
                    .is_none_or(|h| h.generation != generation)
                {
                    // Asked to stop, or replaced.
                    return;
                }
                hosts.remove(&volume)
            };
            let Some(host) = host else { return };
            self.ended(&volume, exit);
            if self.shutting_down() {
                return;
            }
            if !self.wanted(&volume) {
                // A home host whose cache settled ends itself.
                eprintln!("[host {volume}] exited: {exit}");
                self.forget_if_settled(&volume);
                return;
            }
            let delay = next_backoff(host.backoff, host.started.elapsed(), &self.cfg.backoff);
            eprintln!("[host {volume}] exited: {exit}; restarting in {delay:?}");
            delay
        };
        self.restart(volume, Next::Backoff, delay).await;
    }

    /// Starts the volume's host again once `next` allows (after `delay`, or
    /// once its lease is free) while it is wanted ([`Supervisor::wanted`]), and keeps
    /// trying while that fails, as each failed start says, unless trying
    /// again cannot help. The lease is awaited outside the start lock: an
    /// unpublish never waits on another process.
    async fn restart(self: Arc<Self>, volume: String, mut next: Next, mut delay: Duration) {
        loop {
            match next {
                Next::Never => return,
                Next::Backoff => tokio::time::sleep(delay).await,
                Next::Lease => {
                    if let Err(e) = lease_free(self.lease_wait(&volume)).await {
                        eprintln!(
                            "volume {volume}: waiting for its lease: {e}; trying again in \
                             {delay:?}"
                        );
                        tokio::time::sleep(delay).await;
                    }
                }
            }
            let _start = self.lock_start(&volume).await;
            if self.shutting_down() || self.hosts().contains_key(&volume) || !self.wanted(&volume) {
                return;
            }
            match self.start_host(&volume, true, Some(delay)).await {
                Ok(_) => {
                    self.stop_if_idle(&volume).await;
                    return;
                }
                Err(not) => {
                    next = not.next;
                    if next == Next::Backoff {
                        delay = next_backoff(Some(delay), Duration::ZERO, &self.cfg.backoff);
                    }
                    eprintln!(
                        "starting the host of volume {volume} again: {}{}",
                        not.error,
                        next.then(delay)
                    );
                }
            }
        }
    }

    /// Stops a host out of service: asked `stop` (with no view open it
    /// drains), its connection ended, its exit awaited.
    async fn stop(host: Host) -> (Exit, RecentLog) {
        let Host {
            client,
            mut exited,
            recent_log,
            ..
        } = host;
        if client.stop().await.is_err() {
            eprintln!("a host asked to stop did not answer: its exit is awaited");
        }
        client.close();
        (wait_exit(&mut exited).await, recent_log)
    }

    /// Stops the volume's host. The caller holds the volume's start lock.
    async fn stop_host(&self, volume: &str) -> Option<(Exit, RecentLog)> {
        let host = self.hosts().remove(volume)?;
        let (exit, log) = Self::stop(host).await;
        self.ended(volume, exit);
        Some((exit, log))
    }

    /// Stops the volume's host when the volume is idle: the decision and
    /// taking the host out of service are one step under `using`. The
    /// caller holds the volume's start lock. A remote-backed volume's host
    /// is never stopped: its end of input never releases its line, and it
    /// ends itself once its cache is removed.
    async fn stop_if_idle(self: &Arc<Self>, volume: &str) {
        if matches!(self.remote_id(volume), Ok(Some(_))) {
            return;
        }
        let host = {
            let using = self.using();
            if !self.idle(&using, volume) {
                return;
            }
            self.hosts().remove(volume)
        };
        if let Some(host) = host {
            let (exit, _) = Self::stop(host).await;
            self.ended(volume, exit);
        }
    }

    /// Whether `volume`'s host is to run: a remote-backed volume's while
    /// its cache's phase record is not settled, any other's while the
    /// volume is not idle.
    fn wanted(&self, volume: &str) -> bool {
        match self.remote_id(volume) {
            Ok(Some(id)) => !self.settled(id),
            _ => {
                let using = self.using();
                !self.idle(&using, volume)
            }
        }
    }

    /// Whether the cache of the remote-backed volume `id` on this node is
    /// settled (`PhaseRecord::settled`): none, settled or being removed. An
    /// unreadable record is not.
    fn settled(&self, id: VolumeId) -> bool {
        match CacheDir::read_phase(self.layout().cache_root(), id) {
            Ok(record) => PhaseRecord::settled(record.as_ref()),
            Err(e) => {
                eprintln!("the cache of volume {}: {e}", id.0);
                false
            }
        }
    }

    /// What a start that exited 75 waits for: the volume's lease, or a
    /// remote-backed volume's cache's lock, free.
    fn lease_wait(&self, volume: &str) -> impl FnOnce() -> io::Result<()> + Send + 'static {
        let remote = self.remote_id(volume).ok().flatten();
        let state = self.layout().state(volume);
        let root = self.layout().cache_root().to_path_buf();
        let node = self.node_label();
        move || match (remote, node) {
            (Some(id), Ok(node)) => CacheDir::at(&root, id, node)
                .lock()
                .map(drop)
                .map_err(io::Error::other),
            (Some(_), Err(e)) => Err(e),
            (None, _) => TreeStateArea::at(&state).wait_for_lease(),
        }
    }

    /// This node's id as a label (a cache's records are stamped with it).
    fn node_label(&self) -> io::Result<Label> {
        Label::parse(&self.cfg.node_id).map_err(io::Error::other)
    }

    // ----- views ----------------------------------------------------------

    /// NodePublish: one pod per claim; the view opened at the target on the
    /// volume's host, started when none runs. `ABORTED` while another call
    /// of the claim runs. Runs to the end as a task of its own: a caller
    /// that gives up drops only its wait.
    pub async fn publish(self: &Arc<Self>, view: ViewSpec) -> Result<(), Error> {
        let claim = self.lock_claim(&view.handle)?;
        let this = Arc::clone(self);
        detached(
            format!("the publish of volume {}", view.handle),
            async move {
                let _claim = claim;
                this.publish_claimed(&view).await
            },
        )
        .await
    }

    /// Publish, under the claim's lock.
    async fn publish_claimed(self: &Arc<Self>, view: &ViewSpec) -> Result<(), Error> {
        let handle = view.handle.as_str();
        let published = records::load_published(self.layout())
            .0
            .into_iter()
            .find(|r| r.handle == handle);
        if let Some(record) = published {
            if record.target != view.target {
                return Err(Error::FailedPrecondition(format!(
                    "volume {handle} is published at {} on this node: one pod per volume; \
                     several pods on one volume are not built (docs/csi.md)",
                    record.target.display()
                )));
            }
            if record.read_only == view.read_only {
                return Ok(());
            }
            return Err(Error::AlreadyExists(format!(
                "volume {handle} is published at {} with read_only={}, not read_only={}",
                record.target.display(),
                record.read_only,
                view.read_only
            )));
        }
        let _publishing = Publishing::of(self, view);
        let result = match self.remote_id(&view.volume)? {
            Some(_) => {
                let event = PublishEvent {
                    pod: view.pod.clone(),
                };
                self.open_remote(view, event).await
            }
            None => self.open(view).await,
        };
        if result.is_err() {
            let _start = self.lock_start(&view.volume).await;
            self.leave(&view.volume, handle);
            self.stop_if_idle(&view.volume).await;
        }
        result
    }

    /// A NodePublish joining a host in service whose start did not judge
    /// its pod's namespace (a host started for no pod, or adopted at
    /// plugin start): each remote the volume uses is read now and judged
    /// as a start judges it ([`Self::refresh_remote`]). Admitted, or not
    /// read (the start's rule: a host keeps what it started with), the
    /// namespace is judged for the host. Refused, the publish is: a home
    /// with its refusal (`PERMISSION_DENIED`); a mirror the running host
    /// pushes to with `UNAVAILABLE`, once the host stops when idle (the
    /// caller's error path), the kubelet's next try starts one without it.
    async fn judge_joined(&self, view: &ViewSpec) -> Result<(), Error> {
        let Some(namespace) = &view.pod.namespace else {
            return Ok(());
        };
        let judged = |hosts: &HashMap<String, Host>| {
            hosts
                .get(&view.volume)
                .is_none_or(|h| h.judged.contains(namespace))
        };
        if judged(&self.hosts()) {
            return Ok(());
        }
        let used = self.remotes_of(&view.volume);
        for remote in used.all() {
            let Ok(object) = object_name(remote) else {
                continue;
            };
            let Ok(Some(data)) = self.cfg.remotes.read(&object).await else {
                continue;
            };
            let Ok(parsed) = RemoteObject::parse(remote, &data) else {
                continue;
            };
            if let Err(refusal) = parsed.admits(Some(namespace)) {
                if used.home.as_ref() == Some(remote) {
                    return Err(refusal.into());
                }
                return Err(Error::Unavailable(format!(
                    "volume {}'s host was started for no pod of namespace {} and mirrors to \
                     remote {}, which that namespace may not use ({refusal}): it stops once \
                     idle, and the kubelet's next try starts it without that mirror",
                    view.volume,
                    namespace.as_str(),
                    remote.as_str()
                )));
            }
        }
        if let Some(host) = self.hosts().get_mut(&view.volume) {
            host.judged.insert(namespace.clone());
        }
        Ok(())
    }

    /// The host in service for the claim's open, which joins `using`; one
    /// is started when none is.
    async fn attach(self: &Arc<Self>, view: &ViewSpec) -> Result<(HostClient, Generation), Error> {
        loop {
            if let Some(host) = self.join(&view.volume, &view.handle) {
                self.judge_joined(view).await?;
                return Ok(host);
            }
            let _start = self.lock_start(&view.volume).await;
            if !self.hosts().contains_key(&view.volume) {
                self.start_host(&view.volume, true, None).await?;
            }
        }
    }

    /// Opens the view and records it; the claim leaves `using` once its
    /// record is written. On an error the caller leaves.
    async fn open(self: &Arc<Self>, view: &ViewSpec) -> Result<(), Error> {
        let (client, generation) = self.attach(view).await?;
        self.open_on(view, &client, generation).await
    }

    /// A remote-backed volume's NodePublish: its host asked `publish` with
    /// the pod (the take grant of its uid); once it answers `ok` (serving)
    /// the view is opened as [`Supervisor::open`] opens it, and while it
    /// answers otherwise the CO is told `UNAVAILABLE`, naming the wait, and
    /// the kubelet asks again. On an error the caller leaves.
    async fn open_remote(
        self: &Arc<Self>,
        view: &ViewSpec,
        event: PublishEvent,
    ) -> Result<(), Error> {
        let (client, generation) = self.attach(view).await?;
        let handle = &view.handle;
        match client.publish(event.pod).await {
            Ok(PhaseReply::Phase {
                answer: Answer::Ok, ..
            }) => self.open_on(view, &client, generation).await,
            Ok(PhaseReply::Phase {
                record,
                answer: Answer::Unavailable(blocked) | Answer::Aborted(blocked),
            }) => Err(Error::Unavailable(format!(
                "volume {handle} is not served on this node yet: {}; the kubelet asks again",
                waiting(record.as_deref(), blocked)
            ))),
            Ok(PhaseReply::Refused(refusal)) => Err(refused(refusal)),
            Ok(PhaseReply::Other(other)) => Err(Error::Internal(format!(
                "the host of volume {} answered a publish with {other:?}",
                view.volume
            ))),
            Err(HostGone) => Err(self.gone(&view.volume)),
        }
    }

    /// Opens the view on the host of `generation` and records it.
    async fn open_on(
        self: &Arc<Self>,
        view: &ViewSpec,
        client: &HostClient,
        generation: Generation,
    ) -> Result<(), Error> {
        let target = &view.target;
        fs::create_dir_all(target).or_else(|e| {
            // A stale mount there: `mkdir` fails with EEXIST, and
            // create_dir_all then cannot stat it (ENOTCONN, or ECONNABORTED
            // while the connection is being aborted).
            if e.kind() == io::ErrorKind::AlreadyExists
                || agentfs_fuse::stale::is_disconnected_io(&e)
            {
                Ok(())
            } else {
                Err(Error::io(format!("creating {}", target.display()), e))
            }
        })?;
        let label = ClientLabel::parse(&format!("csi-{}", target_key(target)))
            .map_err(|e| Error::Internal(e.to_string()))?;
        let record = PublishedRecord {
            v: PUBLISHED_RECORD_VERSION,
            handle: view.handle.clone(),
            volume: view.volume.clone(),
            tree: view.tree.clone(),
            target: target.clone(),
            read_only: view.read_only,
            pod: view.pod.clone(),
            label,
        };
        match client.call(Request::Open(view_request(&record))).await {
            Ok(Reply::Opened { stacked, .. }) => {
                self.record(&record, client, generation).await?;
                eprintln!(
                    "published volume {} at {}{}",
                    view.handle,
                    target.display(),
                    if stacked { ", over a stale mount" } else { "" }
                );
                Ok(())
            }
            Ok(Reply::Refused(refusal)) => Err(open_refused(view, refusal)),
            Ok(other) => Err(Error::Internal(format!(
                "the host of volume {} answered an open with {other:?}",
                view.volume
            ))),
            Err(HostGone) => Err(self.gone(&view.volume)),
        }
    }

    /// Writes the record of a view the host of `generation` opened, under
    /// the volume's start lock, and leaves `using`. A host started since
    /// then replayed the records before this one was written: the view is
    /// opened on it too. Any later start replays the record. Should that
    /// host refuse it (its reconcile ended the client of the open in
    /// flight, and a fork's writer outlives its client), the record goes
    /// and the publish fails with the refusal: no host serves the view, and
    /// a replay would be refused the same way.
    async fn record(
        &self,
        record: &PublishedRecord,
        client: &HostClient,
        generation: Generation,
    ) -> Result<(), Error> {
        let current = {
            let start = self.lock_start(&record.volume).await;
            if let Err(e) = records::store_published(self.layout(), record) {
                drop(start);
                let _ = client
                    .call(Request::Close {
                        at: record.target.clone(),
                    })
                    .await;
                return Err(e);
            }
            self.leave(&record.volume, &record.handle);
            self.host_of(&record.volume)
        };
        if let Some((current, newer)) = current
            && newer != generation
        {
            match current.call(Request::Open(view_request(record))).await {
                Ok(Reply::Opened { .. }) => {}
                Ok(Reply::Refused(refusal)) => {
                    let start = self.lock_start(&record.volume).await;
                    let removed = records::remove_published(self.layout(), &record.handle);
                    drop(start);
                    removed?;
                    return Err(refused(refusal));
                }
                other => eprintln!(
                    "volume {}: opening the view of {} at {} on the restarted host: {other:?}; \
                     the next start replays it",
                    record.volume,
                    record.handle,
                    record.target.display()
                ),
            }
        }
        Ok(())
    }

    /// NodeUnpublish: the view closed (or the target detached when no host
    /// runs), the record and the target directory removed, and the host
    /// stopped once the volume is idle. `ABORTED` while another call of
    /// the claim runs. Runs to the end as a task of its own: a caller that
    /// gives up drops only its wait.
    pub async fn unpublish(self: &Arc<Self>, handle: &str, target: &Path) -> Result<(), Error> {
        let claim = self.lock_claim(handle)?;
        let this = Arc::clone(self);
        let (handle, target) = (handle.to_owned(), target.to_path_buf());
        detached(format!("the unpublish of volume {handle}"), async move {
            let _claim = claim;
            this.unpublish_claimed(&handle, &target).await
        })
        .await
    }

    /// Unpublish, under the claim's lock. The close is asked of the host in
    /// service without the start lock; the record's removal, any detach
    /// and the stop are under it. A host started since the close was asked
    /// (its replay reopened the view) is asked again. A remote-backed
    /// claim's is [`Supervisor::unpublish_remote`].
    async fn unpublish_claimed(self: &Arc<Self>, handle: &str, target: &Path) -> Result<(), Error> {
        if let Some(id) = self.remote_id(handle)? {
            return self.unpublish_remote(handle, id, target).await;
        }
        let found = records::load_published(self.layout())
            .0
            .into_iter()
            .find(|r| r.handle == handle && r.target == target);
        let Some(record) = found else {
            // Nothing of ours is published there: done already, but an
            // agentfs mount left there goes, and so does the directory.
            let _start = self.lock_start(handle).await;
            self.detach(target).await?;
            return remove_target(target);
        };
        let volume = record.volume.clone();
        loop {
            let tried = self.host_of(&volume);
            if let Some((client, _)) = &tried {
                match self.close_view(client, &volume, target).await {
                    Ok(Reply::Closed) => {}
                    Ok(Reply::Refused(refusal)) => return Err(refused(refusal)),
                    Ok(other) => {
                        return Err(Error::Internal(format!(
                            "the host of volume {volume} answered a close with {other:?}"
                        )));
                    }
                    // The plugin stops: the view is left for the next.
                    Err(HostGone) if self.shutting_down() => return Err(self.gone(&volume)),
                    Err(HostGone) => {}
                }
            }
            let _start = self.lock_start(&volume).await;
            let now = self.hosts().get(&volume).map(|h| h.generation);
            if now.is_some() && now != tried.map(|(_, generation)| generation) {
                continue;
            }
            // A closed view leaves no mount; a view the host did not serve
            // (a replay it refused, or no host) can leave a stale one.
            self.detach(target).await?;
            records::remove_published(self.layout(), handle)?;
            remove_target(target)?;
            eprintln!("unpublished volume {handle} at {}", target.display());
            self.stop_if_idle(&volume).await;
            return Ok(());
        }
    }

    /// Asks `client` to close the view at `target`. It answers once the
    /// kernel has let the view go, so another container's private copy of
    /// the node's mounts holds the answer back: after [`VIEW_HELD_AFTER`] the
    /// log says who has one, and so does the claim of a volume on a disk of
    /// its own, whose disk waits too.
    async fn close_view(
        &self,
        client: &HostClient,
        volume: &str,
        target: &Path,
    ) -> Result<Reply, HostGone> {
        let filesystem = self.mounter.filesystem(target);
        let closed = client.call(Request::Close { at: target.into() });
        tokio::pin!(closed);
        tokio::select! {
            answer = &mut closed => return answer,
            () = tokio::time::sleep(VIEW_HELD_AFTER) => {}
        }
        let mounter = Arc::clone(&self.mounter);
        let holders = tokio::task::spawn_blocking(move || {
            filesystem.map_or_else(Vec::new, |f| mounter.holders(&f))
        });
        let holders: Vec<String> = holders
            .await
            .unwrap_or_default()
            .iter()
            .map(ToString::to_string)
            .collect();
        let who = if holders.is_empty() {
            "a process outside the pod has a file of it open".into()
        } else {
            holders.join("; ")
        };
        let message = format!(
            "volume {volume}: its pod on node {} is gone, and its view at {} is still in use: \
             {who} (docs/runbooks/csi-recovery.md)",
            self.cfg.node_id,
            target.display()
        );
        eprintln!("{message}");
        self.cfg.disks.tell(volume, IN_USE_REASON, &message).await;
        closed.await
    }

    /// A remote-backed claim's NodeUnpublish: its host asked `unpublish`,
    /// whose `ok` is OK (the view's record and target removed, then the
    /// claim's own files once its cache has settled), `aborted` is
    /// `ABORTED` and `unavailable` is `UNAVAILABLE`, each naming the wait.
    /// The host closes the view itself. With no host running the cache's
    /// phase record answers: settled is OK, anything else starts a host
    /// and is `ABORTED`.
    async fn unpublish_remote(
        self: &Arc<Self>,
        handle: &str,
        id: VolumeId,
        target: &Path,
    ) -> Result<(), Error> {
        let answered = match self.host_of(handle) {
            Some((client, _)) => Some(client.unpublish().await),
            None => None,
        };
        let _start = self.lock_start(handle).await;
        match answered {
            Some(Ok(PhaseReply::Phase {
                answer: Answer::Ok, ..
            })) => {}
            Some(Ok(PhaseReply::Phase {
                record,
                answer: Answer::Aborted(blocked),
            })) => {
                return Err(Error::Aborted(format!(
                    "volume {handle} does not leave this node yet: {}; the kubelet asks again",
                    waiting(record.as_deref(), blocked)
                )));
            }
            Some(Ok(PhaseReply::Phase {
                record,
                answer: Answer::Unavailable(blocked),
            })) => {
                return Err(Error::Unavailable(format!(
                    "volume {handle} does not leave this node yet: {}; the kubelet asks again",
                    waiting(record.as_deref(), blocked)
                )));
            }
            Some(Ok(PhaseReply::Refused(refusal))) => return Err(refused(refusal)),
            Some(Ok(PhaseReply::Other(other))) => {
                return Err(Error::Internal(format!(
                    "the host of volume {handle} answered an unpublish with {other:?}"
                )));
            }
            // Its exit is the watcher's: the kubelet asks again.
            Some(Err(HostGone)) => return Err(self.gone(handle)),
            None if self.hosts().contains_key(handle) => {
                return Err(Error::Aborted(format!(
                    "the host of volume {handle} was started meanwhile; the kubelet asks again"
                )));
            }
            None if !self.settled(id) => {
                self.start_host(handle, true, None).await?;
                return Err(Error::Aborted(format!(
                    "volume {handle}'s cache on this node is not settled: its host is started \
                     and settles it before the node is freed; the kubelet asks again"
                )));
            }
            None => {}
        }
        records::remove_published(self.layout(), handle)?;
        self.detach(target).await?;
        remove_target(target)?;
        eprintln!("unpublished volume {handle} at {}", target.display());
        self.forget_if_settled(handle);
        Ok(())
    }

    /// The id of `volume`'s remote-backed claim, if its claim record names
    /// one.
    fn remote_id(&self, volume: &str) -> Result<Option<VolumeId>, Error> {
        Ok(match records::load_claim(self.layout(), volume)? {
            Some(ClaimRecord {
                claim: ClaimKind::Remote { id, .. },
                ..
            }) => Some(id),
            _ => None,
        })
    }

    /// A remote-backed claim whose cache has settled, with no record and no
    /// open in flight, leaves this node: its login and settings on the
    /// chart's git server first (a node the volume left holds no way to
    /// push to it), then its volume directory (its claim record). The
    /// caller holds the volume's start lock.
    fn forget_if_settled(&self, volume: &str) {
        let Ok(Some(id)) = self.remote_id(volume) else {
            return;
        };
        let busy = {
            let using = self.using();
            !self.idle(&using, volume)
        };
        if busy || !self.settled(id) {
            return;
        }
        let layout = self.layout();
        let dir = layout.volume_dir(volume);
        let removed = [layout.login(volume), layout.home_settings(volume)]
            .iter()
            .try_for_each(|file| match fs::remove_file(file) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => {
                    Err(Error::io(format!("removing {}", file.display()), e))
                }
                _ => Ok(()),
            })
            .and_then(|()| match fs::remove_dir_all(&dir) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => {
                    Err(Error::io(format!("removing {}", dir.display()), e))
                }
                _ => Ok(()),
            });
        match removed {
            Ok(()) => eprintln!(
                "volume {volume} left this node: its cache settled, and its claim {} is removed",
                dir.display()
            ),
            Err(e) => eprintln!("volume {volume} left this node, but {e}"),
        }
    }

    /// The first published record using `volume`, if any.
    pub async fn in_use(&self, volume: &str) -> Option<PublishedRecord> {
        let _start = self.lock_start(volume).await;
        self.records_of(volume).into_iter().next()
    }

    /// What this node serves `volume` for: a claim's view, or the pod a
    /// remote-backed volume's cache is laid out for and which waits for it.
    /// `None` for one no host serves, or whose host is on its way out
    /// (leaving, fenced): the next start waits for its end.
    pub async fn served_for(&self, volume: &str) -> Option<String> {
        if let Some(user) = self.in_use(volume).await {
            return Some(format!("volume {}", user.handle));
        }
        let id = self.remote_id(volume).ok().flatten()?;
        let record = CacheDir::read_phase(self.layout().cache_root(), id)
            .ok()
            .flatten()?;
        match record.phase {
            Phase::LayingOut { pod, .. } | Phase::Serving { hold: pod, .. }
                if self.serves(volume) =>
            {
                Some(format!("pod {pod}, which waits for it"))
            }
            _ => None,
        }
    }

    /// The published record of the claim `handle`, whose view is on
    /// `volume`'s host, if any.
    pub async fn claim_in_use(&self, volume: &str, handle: &str) -> Option<PublishedRecord> {
        let _start = self.lock_start(volume).await;
        self.records_of(volume)
            .into_iter()
            .find(|r| r.handle == handle)
    }

    /// One call on the volume's host, started for it when none runs (its
    /// recorded views replayed) and stopped after it when the volume is
    /// idle. The whole call is under the volume's start lock.
    async fn call_on_host(
        self: &Arc<Self>,
        volume: &str,
        request: Request,
    ) -> Result<Reply, Error> {
        let _start = self.lock_start(volume).await;
        let client = match self.host_of(volume) {
            Some((client, _)) => Ok(client),
            None => match self.start_host(volume, true, None).await {
                Ok(_) => self
                    .host_of(volume)
                    .map(|(client, _)| client)
                    .ok_or_else(|| self.gone(volume)),
                Err(not) => Err(not.into()),
            },
        };
        let reply = match client {
            Ok(client) => client
                .call(request)
                .await
                .map_err(|HostGone| self.gone(volume)),
            Err(e) => Err(e),
        };
        self.stop_if_idle(volume).await;
        reply
    }

    /// On the volume's host, started for the call if none runs and stopped
    /// after it if the volume is idle: the open fork under `key`, or a new
    /// fork of `upstream` under it.
    pub async fn create_fork(
        self: &Arc<Self>,
        volume: &str,
        upstream: TreeRef,
        key: ForkKey,
        settings: ForkSettings,
    ) -> Result<TreeId, Error> {
        let request = Request::ForkCreate {
            upstream,
            key,
            settings,
        };
        let this = Arc::clone(self);
        let volume = volume.to_owned();
        let what = format!("a fork create on volume {volume}");
        let reply = detached(what, {
            let volume = volume.clone();
            async move { this.call_on_host(&volume, request).await }
        })
        .await?;
        match reply {
            Reply::Forked { tree } => Ok(tree),
            Reply::Refused(Refusal {
                kind: RefusalKind::KeyEnded,
                message,
            }) => Err(Error::AlreadyExists(message)),
            Reply::Refused(refusal) => Err(refused(refusal)),
            other => Err(Error::Internal(format!(
                "the host of volume {volume} answered a fork create with {other:?}"
            ))),
        }
    }

    /// Ends the fork under `key` on the volume's host, started for the call
    /// if none runs and stopped after it if the volume is idle. Ended, or
    /// no fork under the key, are both Ok (idempotent DeleteVolume).
    pub async fn end_fork(self: &Arc<Self>, volume: &str, key: ForkKey) -> Result<(), Error> {
        let this = Arc::clone(self);
        let reply = detached(format!("a fork end on volume {volume}"), {
            let volume = volume.to_owned();
            async move { this.call_on_host(&volume, Request::ForkEnd { key }).await }
        })
        .await?;
        match reply {
            Reply::Ended
            | Reply::Refused(Refusal {
                kind: RefusalKind::KeyUnknown | RefusalKind::KeyEnded,
                ..
            }) => Ok(()),
            Reply::Refused(refusal) => Err(refused(refusal)),
            other => Err(Error::Internal(format!(
                "the host of volume {volume} answered a fork end with {other:?}"
            ))),
        }
    }

    /// Starts the volume's host and stops it: Ok once it exits 0 (Volume
    /// released). Refused while a host serves the volume or it is not
    /// idle.
    pub async fn release(self: &Arc<Self>, volume: &str) -> Result<(), Error> {
        let this = Arc::clone(self);
        let volume = volume.to_owned();
        detached(format!("the release of volume {volume}"), async move {
            this.release_now(&volume).await
        })
        .await
    }

    async fn release_now(self: &Arc<Self>, volume: &str) -> Result<(), Error> {
        let _start = self.lock_start(volume).await;
        let busy = {
            let using = self.using();
            !self.idle(&using, volume)
        };
        if busy || self.hosts().contains_key(volume) {
            return Err(Error::FailedPrecondition(format!(
                "volume {volume} is in use on this node"
            )));
        }
        self.start_host(volume, false, None).await?;
        match self.stop_host(volume).await {
            Some((Exit::Code(0), _)) => Ok(()),
            Some((exit, log)) => Err(Error::Unavailable(format!(
                "the host of volume {volume} did not release it ({exit}):\n{}",
                launcher::recent(&log)
            ))),
            None => Err(Error::Internal(format!(
                "the host of volume {volume} was stopped meanwhile"
            ))),
        }
    }

    /// At plugin start, before any call is served: every scratch area a
    /// plugin killed during a CreateVolume left (`creating/`, `checking/`),
    /// removed with the remote credentials it may hold.
    fn sweep_scratch(&self) {
        for dir in [self.layout().creating_dir(), self.layout().checking_dir()] {
            if dir.exists() {
                eprintln!("removing {}, left by an earlier plugin", dir.display());
            }
            if let Err(e) = remove_tree(&dir) {
                eprintln!("{e}");
            }
        }
    }

    /// At plugin start: scratch areas swept (`sweep_scratch`);
    /// `running`, the keeper's hosts, adopted first
    /// ([`Supervisor::adopt`]: connect, hello, open the recorded views they
    /// do not serve, close the served views no record names, reconcile);
    /// then records whose target is gone dropped (a remote-backed claim's
    /// kept for the kubelet's NodeUnpublish), one host per volume that still
    /// has views and no host, and per remote-backed cache whose phase record
    /// is not settled (`caches/<id>/phase.json`), a settled remote-backed
    /// claim no record names forgotten, unreadable records and
    /// recording-format volumes named and left alone.
    pub async fn reconcile(self: &Arc<Self>, running: Vec<KeptHost>) -> ReconcileReport {
        self.sweep_scratch();
        // The running hosts hold the node from before the first rollout
        // state: the caller starts the switch's watch after the reconcile.
        for kept in &running {
            // Not admitted: it runs already, whatever the switch says.
            let hold = self.hold_running(Holder::Host(kept.volume.clone()));
            Self::hold_until_exit(hold, kept.exited.clone());
        }
        let mut reconnected = 0;
        for kept in running {
            let volume = kept.volume.clone();
            match self.adopt(kept).await {
                Ok(_) => reconnected += 1,
                Err(e) => eprintln!("volume {volume}: reconnecting to its host: {e}"),
            }
        }
        let layout = self.layout().clone();
        let (found, unreadable) = records::load_published(&layout);
        for bad in &unreadable {
            eprintln!("node record {bad} is not this driver's: left as it is");
        }
        let mut report = ReconcileReport {
            unreadable,
            reconnected,
            ..ReconcileReport::default()
        };
        let named: BTreeSet<String> = found.iter().map(|r| r.volume.clone()).collect();
        let mut volumes = BTreeSet::new();
        for record in found {
            let remote = match self.remote_id(&record.volume) {
                Ok(remote) => remote,
                Err(e) => {
                    // Its kind unknown: the record is kept, for a later start.
                    eprintln!("volume {}: {e}; its view's record is kept", record.handle);
                    continue;
                }
            };
            if let Some(id) = remote {
                // Its host runs while its cache is not settled; a settled
                // one's record waits for the kubelet's NodeUnpublish.
                if !self.settled(id) {
                    volumes.insert(record.volume);
                }
                continue;
            }
            if exists(&record.target) {
                volumes.insert(record.volume);
                continue;
            }
            let _start = self.lock_start(&record.volume).await;
            eprintln!(
                "volume {}: dropped the view at {}: its target is gone",
                record.handle,
                record.target.display()
            );
            if let Err(e) = records::remove_published(&layout, &record.handle) {
                eprintln!("{e}");
            }
            report.dropped += 1;
        }
        for id in cache_ids(&layout) {
            if self.settled(id) {
                continue;
            }
            // A remote-backed claim's handle is its volume's id.
            let handle = id.0.hyphenated().to_string();
            let claimed = records::load_claim(&layout, &handle)
                .ok()
                .flatten()
                .is_some_and(|r| matches!(r.claim, records::ClaimKind::Remote { .. }));
            match claimed.then_some(handle) {
                Some(handle) => {
                    eprintln!(
                        "volume {handle}: its cache on this node is not settled; its host is \
                         started, and settles it before the node is freed"
                    );
                    volumes.insert(handle);
                    report.caches += 1;
                }
                None => eprintln!(
                    "the cache of volume {} under {} is not settled and no claim on this node \
                     names it: it is left as it is",
                    id.0,
                    layout.cache_root().display()
                ),
            }
        }
        for handle in remote_claims(&layout) {
            if !named.contains(&handle) && !volumes.contains(&handle) {
                let _start = self.lock_start(&handle).await;
                self.forget_if_settled(&handle);
            }
        }
        for volume in volumes {
            let _start = self.lock_start(&volume).await;
            if self.hosts().contains_key(&volume) {
                continue;
            }
            match self.start_host(&volume, true, None).await {
                Ok(started) => {
                    report.hosts += 1;
                    report.views += started.views;
                    report.dropped += started.dropped;
                    self.stop_if_idle(&volume).await;
                }
                Err(NotStarted { error, next }) => {
                    let delay = self.cfg.backoff.initial;
                    eprintln!(
                        "starting the host of volume {volume}: {error}{}",
                        next.then(delay)
                    );
                    tokio::spawn(Arc::clone(self).restart(volume.clone(), next, delay));
                }
            }
        }
        for (handle, dir) in recording_volumes(&layout) {
            eprintln!(
                "recording-format volume {handle} at {} is not served by this driver: move it \
                 with docs/runbooks/moving.md",
                dir.display()
            );
        }
        report
    }

    /// Stops no host: ends each control connection, whatever clones the
    /// tasks still running hold. Every host goes on serving its views, and
    /// the next plugin reconnects to it.
    pub async fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::Relaxed);
        let hosts: Vec<(String, Host)> = self.hosts().drain().collect();
        for (_, host) in &hosts {
            host.client.close();
        }
        eprintln!(
            "the node plugin stops: {} host(s) left running for the next plugin",
            hosts.len()
        );
    }
}

/// Why a replay stopped.
enum Replay {
    /// The host is gone.
    Gone,
    /// A record could not be removed.
    Record(Error),
}

/// What a replayed open of a recorded view came to. Its record is kept
/// whichever: only NodeUnpublish ends it.
enum Reopened {
    /// The host serves the view again.
    Served,
    /// Refused for a reason that can pass: opened again after a delay.
    Retry,
    /// Refused for a reason asking again does not change: held until the
    /// kubelet's NodeUnpublish.
    Held,
}

/// The pod a record names, `<namespace>/<pod>`, for the plugin's log.
fn pod_of(record: &PublishedRecord) -> String {
    let part = |l: &Option<Label>| l.as_ref().map_or("?", |l| l.as_str()).to_owned();
    format!("{}/{}", part(&record.pod.namespace), part(&record.pod.pod))
}

/// Opens a recorded view again on its host, and logs a refusal: one
/// refused for a reason that can pass is tried again in `delay`.
async fn reopen(
    volume: &str,
    client: &HostClient,
    record: &PublishedRecord,
    delay: Duration,
) -> Result<Reopened, HostGone> {
    let at = record.target.display();
    let handle = &record.handle;
    let pod = pod_of(record);
    match client.call(Request::Open(view_request(record))).await? {
        Reply::Opened { .. } => Ok(Reopened::Served),
        Reply::Refused(Refusal { kind, message }) if kind.is_transient() => {
            eprintln!(
                "volume {volume}: the view of {handle} at {at} (pod {pod}) is not served again: \
                 {kind:?}: {message}; its record is kept and the open is tried again in \
                 {delay:?}"
            );
            Ok(Reopened::Retry)
        }
        Reply::Refused(Refusal { kind, message }) => {
            eprintln!(
                "volume {volume}: the view of {handle} at {at} (pod {pod}) cannot be served \
                 again: {kind:?}: {message}; its record is kept until the kubelet's \
                 NodeUnpublish: delete the pod to publish it afresh \
                 (docs/runbooks/csi-recovery.md \"A view not served after a restart\")"
            );
            Ok(Reopened::Held)
        }
        other => {
            eprintln!(
                "volume {volume}: the view of {handle} at {at} (pod {pod}) cannot be served \
                 again: the host answered its open with {other:?}; its record is kept until the \
                 kubelet's NodeUnpublish"
            );
            Ok(Reopened::Held)
        }
    }
}

/// The open request of a recorded view.
fn view_request(record: &PublishedRecord) -> ViewRequest {
    ViewRequest {
        tree: record.tree.clone(),
        at: record.target.clone(),
        label: record.label.clone(),
        read_only: record.read_only,
        pod: record.pod.clone(),
    }
}

/// The plugin's one source of a home host's `publish`: made only by
/// [`Supervisor::publish`], NodePublish's handler, for its pod. A replay,
/// a restart or a reconcile has none, so none of them grants a take.
struct PublishEvent {
    pod: PodContext,
}

/// Why a remote-backed volume's publish or unpublish waits, from its
/// cache's phase: words that carry no URL.
fn waiting(record: Option<&PhaseRecord>, blocked: Option<Blocked>) -> String {
    let phase = match record.map(|r| &r.phase) {
        None => "no cache of it is on this node yet",
        Some(Phase::LayingOut { .. }) => {
            "its host takes its line and lays its cache out from its home"
        }
        Some(Phase::Serving { .. }) => "its view is served",
        Some(Phase::Leaving { .. }) => {
            "it is leaving this node: its host releases its line once its home holds every \
             recorded change"
        }
        Some(Phase::Settled { .. }) => "its cache has settled",
        Some(Phase::Fenced { .. }) => {
            "another pod took its line: its view closes and every recorded change is saved on \
             its home first"
        }
        Some(Phase::Removing) => "its cache is being removed",
    };
    let why = match blocked {
        None => return phase.to_owned(),
        Some(Blocked::Building) => "its journal is being built",
        Some(Blocked::ForksLive) => "a fork of it is still open",
        Some(Blocked::HomeUnreachable) => "its home cannot be reached",
        Some(Blocked::Refused) => "its home refused the write",
    };
    format!("{phase} ({why})")
}

/// The volume id in `agentfs init --home`'s output: its `home created
/// <id>` or `home adopted <id>` line.
fn home_made(output: &str) -> Option<VolumeId> {
    output.lines().find_map(|line| {
        let line = line.trim();
        let id = line
            .strip_prefix("home created ")
            .or_else(|| line.strip_prefix("home adopted "))?;
        id.trim().parse().ok()
    })
}

/// Removes the target directory; a missing one is fine.
fn remove_target(target: &Path) -> Result<(), Error> {
    match fs::remove_dir(target) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            Err(Error::io(format!("removing {}", target.display()), e))
        }
        _ => Ok(()),
    }
}

/// The ids of the remote-backed caches under the node state
/// (`caches/<id>/`), by id.
pub(crate) fn cache_ids(layout: &Layout) -> Vec<VolumeId> {
    let Ok(entries) = fs::read_dir(layout.cache_root().join("caches")) else {
        return Vec::new();
    };
    let mut out: Vec<VolumeId> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .collect();
    out.sort_by_key(|id| id.0);
    out
}

/// The handles under the base path whose claim record is a remote-backed
/// claim, by name.
fn remote_claims(layout: &Layout) -> Vec<String> {
    let Ok(entries) = fs::read_dir(&layout.base) else {
        return Vec::new();
    };
    let mut out: Vec<String> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
        .filter(|handle| validate_handle(handle).is_ok())
        .filter(|handle| {
            matches!(
                records::load_claim(layout, handle),
                Ok(Some(ClaimRecord {
                    claim: ClaimKind::Remote { .. },
                    ..
                }))
            )
        })
        .collect();
    out.sort();
    out
}

/// The volume directories under the base path whose state area holds
/// another format: the recording driver's.
fn recording_volumes(layout: &Layout) -> Vec<(String, PathBuf)> {
    let Ok(entries) = fs::read_dir(&layout.base) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let Some(handle) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if validate_handle(&handle).is_err() || !entry.path().is_dir() {
            continue;
        }
        if matches!(
            TreeStateArea::at(&layout.state(&handle)).inspect(),
            Ok(Found::Other)
        ) {
            out.push((handle, entry.path()));
        }
    }
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a start does with its remotes, on its own: a home with no copy
    /// refuses it, with its refresh's error or, read and gone since,
    /// `FAILED_PRECONDITION`; a mirror with no copy is dropped with its
    /// refresh's kind, or `missing`; a remote refused with a copy starts on
    /// it.
    ///
    /// Mutation: start a home with no copy → the first case is `Ok`.
    #[test]
    fn a_start_refuses_a_home_without_a_copy_and_drops_such_a_mirror() {
        let name = |text: &str| RemoteName::parse(text).unwrap();
        let held = ["home", "backup"];
        let copy = |remote: &RemoteName| {
            held.contains(&remote.as_str())
                .then(|| PathBuf::from(format!("/r/{}", remote.as_str())))
        };
        let refreshed = |unread: &[(&str, Unread)]| Refreshed {
            unread: unread
                .iter()
                .map(|(remote, u)| (name(remote), u.clone()))
                .collect(),
        };
        let unreached = Unread {
            kind: KIND_UNREACHED,
            error: Error::Unavailable("not read".into()),
            copy_allowed: true,
        };

        // A home read, its copy gone since: refused on its own.
        let gone = name("gone");
        let e = start_copies(Some(&gone), &[], &refreshed(&[]), copy, "n1").unwrap_err();
        assert!(
            matches!(&e, Error::FailedPrecondition(m)
                if m.contains("remote gone, the volume's home, has no copy on node n1")),
            "{e:?}"
        );
        // A home not read, no copy: its refresh's error.
        let e = start_copies(
            Some(&gone),
            &[],
            &refreshed(&[("gone", unreached.clone())]),
            copy,
            "n1",
        )
        .unwrap_err();
        assert_eq!(e, Error::Unavailable("not read".into()));

        // A home and a mirror refused with copies start on them; mirrors
        // with none are dropped.
        let mirrors = [name("backup"), name("audit"), name("old")];
        let not_granted = Unread::refused(remotes::RemoteRefusal::NotGranted {
            remote: "audit".into(),
        });
        let copies = start_copies(
            Some(&name("home")),
            &mirrors,
            &refreshed(&[
                ("home", unreached.clone()),
                ("backup", unreached),
                ("audit", not_granted),
            ]),
            copy,
            "n1",
        )
        .unwrap();
        assert_eq!(
            copies.includes,
            [PathBuf::from("/r/home"), PathBuf::from("/r/backup")]
        );
        let dropped: Vec<String> = copies.dropped.iter().map(ToString::to_string).collect();
        assert_eq!(dropped, ["audit=not-granted", "old=missing"]);
    }

    /// A remote that does not admit the namespace of a claim the host
    /// serves is never used from the node's copy: a home refuses the start
    /// with its refusal (`PERMISSION_DENIED`), a mirror is left out with
    /// the kind `claim-namespace`, though the node holds both copies.
    ///
    /// Mutation: let a not-admitted remote start on its copy → the home
    /// starts, and the mirror is included.
    #[test]
    fn a_remote_that_does_not_admit_the_claim_is_never_used_from_a_copy() {
        let name = |text: &str| RemoteName::parse(text).unwrap();
        let copy = |remote: &RemoteName| Some(PathBuf::from(format!("/r/{}", remote.as_str())));
        let refusal = |remote: &str| {
            Unread::not_admitted(remotes::RemoteRefusal::ClaimNamespace {
                remote: remote.into(),
                namespace: "team-b".into(),
                allowed: "apps".into(),
            })
        };
        let refreshed = |remote: &str| Refreshed {
            unread: BTreeMap::from([(name(remote), refusal(remote))]),
        };
        let e = start_copies(Some(&name("home")), &[], &refreshed("home"), copy, "n1").unwrap_err();
        assert!(
            matches!(&e, Error::PermissionDenied(m)
                if m.contains("claim namespace team-b may not use remote home")),
            "{e:?}"
        );
        let copies = start_copies(
            Some(&name("home")),
            &[name("backup"), name("audit")],
            &refreshed("audit"),
            copy,
            "n1",
        )
        .unwrap();
        assert_eq!(
            copies.includes,
            [PathBuf::from("/r/home"), PathBuf::from("/r/backup")]
        );
        let dropped: Vec<String> = copies.dropped.iter().map(ToString::to_string).collect();
        assert_eq!(dropped, ["audit=claim-namespace"]);
    }

    /// A hold is released by its drop, once per hold: two holds of one
    /// holder need two drops before the node is free.
    #[test]
    fn a_dropped_hold_releases_once() {
        use crate::node_switch::{NodePod, PodUid, RolloutState};
        let switch = Arc::new(Switch {
            node_id: "n".into(),
            judge: Mutex::new(NodeSwitch::new(BTreeSet::new())),
            steps: Mutex::new(None),
        });
        let hold = || NodeHold {
            switch: Arc::clone(&switch),
            holder: Holder::Child("init v".into()),
        };
        let pod = |name: &str, outdated| NodePod {
            name: name.into(),
            uid: PodUid(name.into()),
            outdated,
            image: None,
        };
        let (a, b) = (hold(), hold());
        for _ in 0..2 {
            switch.on(SwitchEvent::Held(Holder::Child("init v".into())));
        }
        switch.on(SwitchEvent::Rollout(RolloutState {
            plugin: pod("plugin", false),
            hosts: Some(pod("hosts", true)),
            hosts_pending: false,
        }));
        drop(a);
        assert!(matches!(
            lock(&switch.judge).state(),
            SwitchState::Waiting { .. }
        ));
        drop(b);
        assert_eq!(*lock(&switch.judge).state(), SwitchState::Switching);
    }

    /// What reaches the CO of a create that failed, or of a remote-backed
    /// volume's wait, names why and never the home's URL or the git
    /// server's words.
    #[test]
    fn reasons_to_the_co_carry_no_url() {
        let url = "https://user@git.example.com/acme/home.git";
        let redirect = format!(
            "error: making the volume on its home: the home redirected to another URL, which is \
             never followed: set the home remote's URL to the one it redirects to: fatal: unable \
             to access '{url}/': The requested URL returned error: 301\n"
        );
        assert!(create_reason(&redirect).starts_with("the home redirected"));
        let create = format!(
            "error: making the volume on its home: {url}: the remote does not advertise atomic \
             pushes, so it cannot be a volume's home"
        );
        assert_eq!(
            create_reason(&create),
            "the home does not advertise atomic pushes"
        );
        let unreachable = format!("error: making the volume on its home: {url}: timed out");
        assert!(!create_reason(&unreachable).contains("example.com"));
        assert_eq!(
            waiting(None, Some(Blocked::HomeUnreachable)),
            "no cache of it is on this node yet (its home cannot be reached)"
        );
    }

    #[test]
    fn backoff_doubles_to_its_cap_and_resets_after_a_long_run() {
        let cfg = Backoff::default();
        let first = next_backoff(None, Duration::ZERO, &cfg);
        assert_eq!(first, cfg.initial);
        let second = next_backoff(Some(first), Duration::ZERO, &cfg);
        assert_eq!(second, cfg.initial * 2);
        assert_eq!(
            next_backoff(Some(cfg.max), Duration::ZERO, &cfg),
            cfg.max,
            "capped"
        );
        assert_eq!(
            next_backoff(Some(cfg.max), cfg.reset_after, &cfg),
            cfg.initial,
            "a long run resets it"
        );
    }

    #[test]
    fn a_fork_claims_refused_open_names_its_claim() {
        let view = |tree| ViewSpec {
            handle: "f".into(),
            volume: "v".into(),
            tree,
            target: "/t".into(),
            read_only: false,
            pod: PodContext::default(),
        };
        let refusal = |kind| Refusal {
            kind,
            message: "m".into(),
        };
        let fork = view(TreeRef::Fork(ForkKey::parse("f").unwrap()));
        assert_eq!(
            open_refused(&fork, refusal(RefusalKind::ForkTaken)),
            Error::FailedPrecondition(
                "the fork of claim f has had its writer: a fork claim serves one pod \
                 (docs/csi.md)"
                    .into()
            )
        );
        for kind in [RefusalKind::KeyUnknown, RefusalKind::KeyEnded] {
            assert_eq!(
                open_refused(&fork, refusal(kind)),
                Error::FailedPrecondition("the fork of claim f has ended".into())
            );
        }
        assert_eq!(
            open_refused(&fork, refusal(RefusalKind::Draining)),
            Error::Unavailable("m".into())
        );
        assert_eq!(
            open_refused(&view(TreeRef::Root), refusal(RefusalKind::KeyEnded)),
            Error::FailedPrecondition("m".into())
        );
    }

    #[test]
    fn every_refusal_kind_has_its_code() {
        let code = |kind| {
            format!(
                "{:?}",
                refused(Refusal {
                    kind,
                    message: "m".into()
                })
            )
        };
        for (kind, want) in [
            (RefusalKind::ForkTaken, "FailedPrecondition"),
            (RefusalKind::KeyUnknown, "FailedPrecondition"),
            (RefusalKind::KeyEnded, "FailedPrecondition"),
            (RefusalKind::Stale, "FailedPrecondition"),
            (RefusalKind::Occupied, "AlreadyExists"),
            (RefusalKind::MountFailed, "Internal"),
            (RefusalKind::Draining, "Unavailable"),
            (RefusalKind::Stopped, "Unavailable"),
            (RefusalKind::NotServing, "Unavailable"),
            (RefusalKind::NotHome, "Internal"),
            (RefusalKind::NestedNotBuilt, "InvalidArgument"),
            (RefusalKind::ApprovalNotBuilt, "InvalidArgument"),
        ] {
            assert!(code(kind).starts_with(want), "{kind:?}: {}", code(kind));
        }
    }
}
