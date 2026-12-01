//! The view host (docs/library/filesystem.md, "The view host"): each view is
//! a FUSE mount of one tree, its directories, files and symbolic links with
//! their recorded modes and owners and the tree's own times, reached only
//! through its client's session (`agentfs_engine::session`), so its calls name
//! no tree and no writer. The kernel judges every permission
//! (`default_permissions`). Inode 1 is the root directory;
//! every other entry's inode is its node number + 2. Direct I/O and zero
//! TTLs; no passthrough or writeback-cache
//! negotiation. Shared mappings go through the kernel's page cache all the
//! same, so a read with no lock owner is a page fill and a write with
//! `FUSE_WRITE_CACHE` a page write; `agentfs_engine::tree_actor`'s `pages`
//! module holds their rules (R1.4).
//!
//! The tree's untracked area (docs/trees.md, "Rules and the untracked area")
//! is merged into each directory, overlayfs-style: a tracked entry wins its
//! name, and a new name goes where the operator's rules place it. The
//! untracked half is plain passthrough on real files (`untracked`); this
//! module routes each call to one half or the other.

mod save_worker;
mod untracked;

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::stale::{self, MountState};
use agentfs_contracts::TreeId;
use agentfs_contracts::clients::{Access, Binding, FileOwner};
use agentfs_contracts::forms::Serving;
use agentfs_contracts::meta::{Attrs, Kind, Meta, Perm};
use agentfs_contracts::paths::parent_of;
use agentfs_contracts::views::{MountOptions, MountPoint, ViewError, ViewId, Views};
use agentfs_engine::session::{SessionGuard, Sessions, TreeSession};
use agentfs_engine::tree_actor::stages as measured;
use agentfs_engine::tree_actor::{
    Closing, Error, FileMap, Node, PathStep, Progress, Recording, RenameMode, SavePending, Saved,
    SetTime,
};
use agentfs_rules::{NewKind, PathFacts};
use fuser::*;
use save_worker::SaveWorker;
use untracked::{Untracked, is_untracked};

const TTL: Duration = Duration::ZERO;
/// The state area's directory of stacked views' private mount points.
const STACK: &str = "stack";
/// Files listed per READDIR at most: more than a reply's buffer holds, and the
/// kernel asks again from where a reply stopped.
const READDIR_BATCH: usize = 1024;
type Result<T> = std::result::Result<T, Errno>;

/// What the view host tells its owner, from its own threads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostEvent {
    /// The view's mount is gone (unmounted, by `close` or from outside) and
    /// its session joined: every file it had open is released.
    ViewEnded(ViewId),
    /// A take landed and the kernel's pages of the files it changed were
    /// dropped.
    Landed,
    /// A take failed and none landed: its entry stays queued, and a stop's
    /// drain judges its release again.
    TakeFailed,
}

/// Where each open view is mounted, and its kernel channel.
struct Mounted {
    /// The mount point the workload sees (for a stacked view, where its
    /// layer was bind-mounted).
    at: PathBuf,
    tree: TreeId,
    notifier: Notifier,
    /// `close` has asked the kernel to unmount it.
    closing: bool,
}

type OpenViews = Arc<Mutex<BTreeMap<ViewId, Mounted>>>;

fn open_views(views: &OpenViews) -> MutexGuard<'_, BTreeMap<ViewId, Mounted>> {
    views.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Every open view's tree and channel, read out of the lock: invalidation can
/// wait on a page fill.
fn notifiers(views: &OpenViews) -> Vec<(TreeId, Notifier)> {
    open_views(views)
        .values()
        .map(|view| (view.tree, view.notifier.clone()))
        .collect()
}

/// The views of one served volume, and its take and metrics workers.
pub struct ViewHost {
    sessions: Sessions,
    /// The volume's name: every view's source is `agentfs:<volume>`.
    volume: String,
    /// The state area, canonical: no view may be inside it or hold it.
    state: PathBuf,
    metrics_output: Option<PathBuf>,
    notify: Arc<dyn Fn(HostEvent) + Send + Sync>,
    views: OpenViews,
    next: u64,
    stop: Arc<AtomicBool>,
    takes: JoinHandle<io::Result<()>>,
    metrics: Option<JoinHandle<io::Result<()>>>,
    /// Each view's thread: it joins the view's session, then `ViewEnded`.
    joins: Vec<JoinHandle<()>>,
}

impl ViewHost {
    /// Starts the take worker (takes one at a time, each decided off the
    /// actor's lock, woken by built and failed events: never a timer) and,
    /// with `metrics_output`, the metrics worker. `notify` runs on the host's
    /// threads. The output belongs outside the state area and every view; no
    /// measurement affects a decision.
    ///
    /// # Errors
    ///
    /// `InvalidInput` for a metrics output with no filename or inside the
    /// state area; a failed thread spawn.
    pub fn new(
        sessions: Sessions,
        state: &Path,
        metrics_output: Option<&Path>,
        notify: Arc<dyn Fn(HostEvent) + Send + Sync>,
    ) -> io::Result<Self> {
        let state = state.canonicalize()?;
        let volume = sessions
            .recording()
            .actor()
            .map_err(io::Error::other)?
            .identity()
            .name
            .as_str()
            .to_owned();
        let metrics_output = metrics_output
            .map(|path| {
                let filename = path.file_name().ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "metrics output needs a filename",
                    )
                })?;
                let parent = path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(Path::new("."));
                let path = parent.canonicalize()?.join(filename);
                if path.starts_with(&state) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "metrics output must be outside state and views",
                    ));
                }
                Ok(path)
            })
            .transpose()?;
        let detached = stale::clear_stack_sources(&state.join(STACK))?;
        if detached > 0 {
            eprintln!(
                "tree DetachedStale: {}: {detached} layer(s)",
                state.join(STACK).display()
            );
        }
        let views = OpenViews::default();
        let stop = Arc::new(AtomicBool::new(false));
        let takes = {
            let recording = Arc::clone(sessions.recording());
            let (views, stop, notify) =
                (Arc::clone(&views), Arc::clone(&stop), Arc::clone(&notify));
            std::thread::Builder::new()
                .name("tree-takes".into())
                .spawn(move || take_worker(&recording, &views, &stop, &*notify))?
        };
        let metrics = metrics_output
            .clone()
            .map(|output| {
                let recording = Arc::clone(sessions.recording());
                let stop = Arc::clone(&stop);
                std::thread::Builder::new()
                    .name("tree-metrics".into())
                    .spawn(move || metrics_worker(&recording, &output, &stop))
            })
            .transpose()?;
        Ok(Self {
            sessions,
            volume,
            state,
            metrics_output,
            notify,
            views,
            next: 1,
            stop,
            takes,
            metrics,
            joins: Vec::new(),
        })
    }

    /// After every view ended: stops and joins the workers. Serving ends with
    /// an error when the actor stopped (a failed journal fsync stops it off
    /// any view's thread).
    ///
    /// # Errors
    ///
    /// A worker's error or panic; the actor's [`Error::Stopped`].
    pub fn wait(self) -> io::Result<()> {
        self.stop.store(true, Ordering::Release);
        self.sessions.recording().wake_workers();
        let takes = self
            .takes
            .join()
            .map_err(|_| io::Error::other("queue worker panicked"))?;
        let metrics = self
            .metrics
            .map(|worker| {
                worker
                    .join()
                    .map_err(|_| io::Error::other("metrics worker panicked"))?
            })
            .transpose();
        for join in self.joins {
            join.join()
                .map_err(|_| io::Error::other("a view's thread panicked"))?;
        }
        takes?;
        metrics?;
        drop(
            self.sessions
                .recording()
                .actor()
                .map_err(io::Error::other)?,
        );
        Ok(())
    }

    /// The mount point checks: an existing empty directory, outside the
    /// state area, every open view and the metrics output, holding none of
    /// them.
    fn mount_point(&self, at: &MountPoint) -> Option<PathBuf> {
        let at = at.0.canonicalize().ok()?;
        let empty = std::fs::read_dir(&at).ok()?.next().is_none();
        (at.is_dir() && empty && self.placed_apart(&at)).then_some(at)
    }

    /// A stale mount point's checks: resolved through its parent (the stale
    /// mount answers `ENOTCONN`), then apart as [`Self::mount_point`]'s.
    fn stale_mount_point(&self, at: &MountPoint) -> Option<PathBuf> {
        let at = stale::resolved_mountpoint(&at.0).ok()?;
        self.placed_apart(&at).then_some(at)
    }

    /// `at` is outside the state area, every open view and the metrics
    /// output, and holds none of them.
    fn placed_apart(&self, at: &Path) -> bool {
        let apart = |other: &Path| !at.starts_with(other) && !other.starts_with(at);
        let separate = open_views(&self.views).values().all(|view| apart(&view.at));
        let metrics_apart = self
            .metrics_output
            .as_ref()
            .is_none_or(|output| !output.starts_with(at));
        apart(&self.state) && separate && metrics_apart
    }

    /// The view's source, [`view_source`] of this volume.
    fn fsname(&self, tree: TreeId) -> String {
        view_source(&self.volume, tree)
    }
}

/// A tree view's mount source: `agentfs:<volume>` for the root, and
/// `agentfs:<volume>:<tree>` for a fork. A stale mount is stacked over only
/// where its source is the one the view would mount with
/// ([`stale::stackable`]).
#[must_use]
pub fn view_source(volume: &str, tree: TreeId) -> String {
    match tree {
        TreeId::Root => format!("agentfs:{volume}"),
        fork => format!("agentfs:{volume}:{fork}"),
    }
}

impl Views for ViewHost {
    /// Mounts `binding`'s session's tree at `at`, each entry presented with
    /// its recorded owner, read-only for a read-only grant. Never waits for
    /// history: the tree must be among the actor's saved trees. A stale
    /// mount of this view's own source ([`view_source`]) at `at` is stacked
    /// over with
    /// `options.over_stale` (`ViewError::Stale` otherwise); a live or
    /// foreign mount there is `MountFailed(EBUSY)`.
    fn open(
        &mut self,
        at: MountPoint,
        binding: Binding,
        options: MountOptions,
    ) -> std::result::Result<ViewId, ViewError> {
        let session = self
            .sessions
            .session(binding.session)
            .ok_or(ViewError::UnknownSession)?;
        let errno = |e: io::Error| ViewError::MountFailed(e.raw_os_error().unwrap_or(libc::EIO));
        let tree = session.tree();
        // Where FUSE is mounted, and for a stacked view the mount point its
        // layer is bound over.
        let (at, stacked) = match stale::mount_state(&at.0).map_err(errno)? {
            MountState::NotMounted => (
                self.mount_point(&at)
                    .ok_or(ViewError::MountFailed(libc::EINVAL))?,
                false,
            ),
            MountState::Stale { source }
                if options.over_stale && stale::stackable(&source, &self.fsname(tree)) =>
            {
                (
                    self.stale_mount_point(&at)
                        .ok_or(ViewError::MountFailed(libc::EINVAL))?,
                    true,
                )
            }
            MountState::Stale { source } => return Err(ViewError::Stale { found: source }),
            MountState::Live { .. } | MountState::Foreign { .. } => {
                return Err(ViewError::MountFailed(libc::EBUSY));
            }
        };
        let saved = self
            .sessions
            .recording()
            .actor()
            .map_err(|e| ViewError::MountFailed(e.errno()))?
            .trees()
            .contains(&tree);
        if !saved {
            return Err(ViewError::MountFailed(libc::ENOENT));
        }
        let read_only = binding.grant.access() == Access::ReadOnly;
        let area = session
            .untracked_area()
            .map_err(|e| ViewError::MountFailed(e.errno()))?;
        let give = crate::privileges::Privileges::current().can_chown_new();
        let saves = Arc::new(SaveWorker::start(tree).map_err(errno)?);
        let view = View {
            saves: Arc::clone(&saves),
            session,
            handles: Arc::new(Mutex::new(Handles {
                next: 1,
                entries: BTreeMap::new(),
            })),
            untracked: Arc::new(Untracked::new(area, give)),
            notifier: Arc::default(),
            #[cfg(test)]
            in_durable: Arc::default(),
        };
        let notifier = Arc::clone(&view.notifier);
        let id = ViewId(self.next);
        // A stacked view's FUSE goes to a private directory first: the stale
        // mount point answers ENOTCONN.
        let source = if stacked {
            let source = self.state.join(STACK).join(id.0.to_string());
            stale::prepare_stack_source(&source).map_err(errno)?;
            source
        } else {
            at.clone()
        };
        let config = session_config(&options, read_only, &self.fsname(tree));
        let mounted = fuser::spawn_mount(view, &source, &config).map_err(errno)?;
        if stacked && let Err(e) = stale::stack(&source, &at) {
            // Nothing is left stacked; unmounting the source ends the session.
            let _ = mounted.umount_and_join();
            return Err(errno(e));
        }
        // A move into the tree in the instant before this drops no pages:
        // nothing of the new mount is mapped yet.
        let _ = notifier.set(mounted.notifier());
        self.next += 1;
        open_views(&self.views).insert(
            id,
            Mounted {
                at: at.clone(),
                tree,
                notifier: mounted.notifier(),
                closing: false,
            },
        );
        let (views, notify) = (Arc::clone(&self.views), Arc::clone(&self.notify));
        let join = std::thread::Builder::new()
            .name("tree-view".into())
            .spawn(move || {
                if let Err(e) = mounted.join() {
                    eprintln!("tree ViewFailed: tree={tree}: {e}");
                }
                // Every RELEASE was begun; their saves land before the
                // client's end, which `ViewEnded` leads to.
                saves.drain();
                if stacked {
                    // The stale layers this view was stacked over.
                    match stale::detach_stale_layers(&at, stale::STALE_LAYERS) {
                        Ok(n) => {
                            eprintln!("tree DetachedStale: {}: {n} layer(s)", at.display());
                        }
                        Err(e) => eprintln!("tree DetachStaleFailed: {}: {e}", at.display()),
                    }
                    let _ = std::fs::remove_dir(&source);
                }
                open_views(&views).remove(&id);
                notify(HostEvent::ViewEnded(id));
            })
            .map_err(|e| ViewError::MountFailed(e.raw_os_error().unwrap_or(libc::EIO)))?;
        self.joins.push(join);
        Ok(id)
    }

    /// A lazy unmount (`umount2(MNT_DETACH)` with the privilege, else
    /// `fusermount3 -u -z`): the mount leaves the namespace at once and its
    /// files close as the kernel releases them. Idempotent.
    fn close(&mut self, view: ViewId) {
        let at = match open_views(&self.views).get_mut(&view) {
            Some(mounted) if !mounted.closing => {
                mounted.closing = true;
                mounted.at.clone()
            }
            _ => return,
        };
        if let Err(e) = stale::detach(&at) {
            eprintln!("tree UnmountFailed: {}: {e}", at.display());
        }
    }
}

/// The take worker: takes one at a time, each decided off the actor's lock;
/// after each landed take, the kernel's pages of what it changed dropped,
/// then `Landed`; after a failed one, `TakeFailed`. Woken by built and failed events (docs/trees.md, "Takes"),
/// never a timer. A test's gate, while it lasts, takes in its place.
fn take_worker(
    recording: &Recording,
    views: &OpenViews,
    stop: &AtomicBool,
    notify: &(dyn Fn(HostEvent) + Send + Sync),
) -> io::Result<()> {
    // Once a test's gate ends, takes go on as the worker's: a stop drain
    // releases only with every queue empty.
    #[cfg(feature = "failpoints")]
    if let Some(gate) = agentfs_failpoints::take_gate() {
        run_take_gate(gate, recording, views)?;
    }
    let mut epoch = 0;
    loop {
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        loop {
            match recording.progress().map_err(io::Error::other)? {
                Progress::Landed => {
                    let changed = recording.drain_changed().map_err(io::Error::other)?;
                    // With the actor unlocked: invalidation can wait on a page fill.
                    invalidate_changed(&notifiers(views), &changed);
                    notify(HostEvent::Landed);
                }
                Progress::Failed => {
                    notify(HostEvent::TakeFailed);
                    break;
                }
                Progress::Waiting | Progress::Empty => break,
            }
        }
        epoch = recording.wait_for_work(epoch);
    }
}

/// Each file carries `seq`, one more than the last: a reader that saw `n`
/// knows a file numbered `n + 2` was read after it.
fn metrics_worker(recording: &Recording, output: &Path, stop: &AtomicBool) -> io::Result<()> {
    let (mut seq, mut epoch) = (0_u64, 0);
    loop {
        let last = stop.load(Ordering::Acquire);
        seq += 1;
        let metrics = recording.actor().map_err(io::Error::other)?.metrics();
        let mut written = serde_json::to_value(&metrics)?;
        if let Some(fields) = written.as_object_mut() {
            fields.insert("seq".into(), seq.into());
        }
        let bytes = serde_json::to_vec(&written)?;
        let temporary = output.with_extension(format!("metrics-{}.tmp", std::process::id()));
        std::fs::write(&temporary, bytes)?;
        std::fs::rename(&temporary, output)?;
        if last {
            return Ok(());
        }
        // At each built or failed event, and every 100 ms between.
        epoch = recording.wait_for_event_or(epoch, Duration::from_millis(100));
    }
}

/// A test's takes in place of the worker's: one at each line (failpoints'
/// `TakeGate`), the actor locked only for that take.
#[cfg(feature = "failpoints")]
fn run_take_gate(
    mut gate: agentfs_failpoints::TakeGate,
    actor: &Recording,
    views: &OpenViews,
) -> io::Result<()> {
    while let Some(tree) = gate.next_tree()? {
        if tree == "settle" {
            let answer = match actor.settle() {
                Ok(_) => "settled".to_owned(),
                Err(e) => format!("error {e}"),
            };
            gate.answer(&answer)?;
            continue;
        }
        let took = tree
            .parse::<TreeId>()
            .map_err(|e| e.to_string())
            .and_then(|tree| actor.take_next(tree).map_err(|e| e.to_string()));
        let changed = actor.drain_changed().map_err(io::Error::other)?;
        invalidate_changed(&notifiers(views), &changed);
        let answer = match took {
            Ok(agentfs_engine::tree_actor::Took::Taken) => "taken".to_owned(),
            Ok(agentfs_engine::tree_actor::Took::Waiting) => "waiting".to_owned(),
            Ok(agentfs_engine::tree_actor::Took::Empty) => "empty".to_owned(),
            Err(e) => format!("error {e}"),
        };
        gate.answer(&answer)?;
    }
    Ok(())
}

/// Drops the kernel's pages of files a take changed. A file holds no dirty page
/// then, because takes wait for write-opens. A failure leaves old pages in
/// mappings and stops nothing: fills read the new bytes once they go.
fn invalidate_changed(notifiers: &[(TreeId, Notifier)], changed: &[(TreeId, u64)]) {
    for (tree, object) in changed {
        for (_, notifier) in notifiers.iter().filter(|(name, _)| name == tree) {
            let Ok(ino) = tracked_inode(*object) else {
                continue;
            };
            if let Err(e) = notifier.inval_inode(ino, 0, 0) {
                eprintln!("tree InvalidateFailed: tree={tree} object={object}: {e}");
            }
        }
    }
}

/// The fuser config for one view: source `fsname` and subtype `agentfs`, so
/// `/proc/self/mountinfo` shows an agentfs mount; FUSE `allow_other`
/// (`SessionACL::All`) when `options.allow_other`, else the mounting user
/// alone; permission checks by the kernel, no devices, no set-user-ID;
/// read-only for a read-only client.
fn session_config(options: &MountOptions, read_only: bool, fsname: &str) -> Config {
    let mut config = Config::default();
    config.mount_options = vec![
        MountOption::FSName(fsname.to_owned()),
        MountOption::Subtype("agentfs".into()),
        MountOption::DefaultPermissions,
        MountOption::NoDev,
        MountOption::NoSuid,
        if read_only {
            MountOption::RO
        } else {
            MountOption::RW
        },
    ];
    config.acl = if options.allow_other {
        SessionACL::All
    } else {
        SessionACL::Owner
    };
    config.n_threads = Some(1);
    config
}

#[derive(Clone)]
struct View {
    session: TreeSession,
    /// The view's save worker: it decides and lands the saves its RELEASEs
    /// began, so this view's request thread never waits for a save.
    saves: Arc<SaveWorker>,
    handles: Arc<Mutex<Handles>>,
    /// The tree's untracked half.
    untracked: Arc<Untracked>,
    /// The view's kernel channel, once mounted.
    notifier: Arc<OnceLock<Notifier>>,
    /// Tests: runs in place of the wait of [`View::durable_before_unlink`].
    #[cfg(test)]
    in_durable: Arc<Mutex<Option<DurableHook>>>,
}

#[cfg(test)]
type DurableHook = Box<dyn Fn() -> Result<()> + Send>;

struct Handles {
    next: u64,
    entries: BTreeMap<u64, Open>,
}
enum Open {
    /// A read-only open's snapshot: the saved file's map at open, read with
    /// the actor unlocked.
    Read(FileMap),
    Write {
        handle: u64,
        append: bool,
        readable: bool,
        /// `O_SYNC` or `O_DSYNC`: each write is durable before it is answered.
        sync: bool,
    },
    /// An open of an untracked file: its descriptor in the area, read and
    /// written with no lock held.
    Untracked(AreaOpen),
}

/// An open of an untracked file.
#[derive(Clone)]
struct AreaOpen {
    fd: Arc<OwnedFd>,
    append: bool,
    /// Its file moved into the tree: its writes and truncates answer
    /// `ESTALE`, its reads keep the bytes it had.
    moved: bool,
}

/// A write-open's actor handle; `None` for a read-only open.
fn open_handle(open: &Open) -> Option<u64> {
    match open {
        Open::Write { handle, .. } => Some(*handle),
        Open::Read(_) | Open::Untracked(_) => None,
    }
}

/// A save of a file no name reached any more: logged, as the core drops it.
fn orphan_dropped(tree: TreeId, handle: u64, saved: Saved) {
    if saved == Saved::OrphanDropped {
        eprintln!("tree OrphanDropped: tree={tree} open={handle}");
    }
}

fn errno(error: Error) -> Errno {
    Errno::from_i32(error.errno())
}

/// The inode of tracked node number `number`: the number + 2. Untracked
/// inodes have a range of their own ([`untracked::UNTRACKED`]); a number
/// whose inode would fall in it, or past `u64`, answers `EOVERFLOW` rather
/// than name another entry.
fn tracked_inode(number: u64) -> Result<INodeNo> {
    number
        .checked_add(2)
        .map(INodeNo)
        .filter(|ino| !is_untracked(*ino))
        .ok_or(Errno::EOVERFLOW)
}

/// The inode of a node: 1 for the root directory, else [`tracked_inode`].
fn inode(node: &Node) -> Result<INodeNo> {
    node.number.map_or(Ok(INodeNo(1)), tracked_inode)
}

/// The kind a new entry of `kind` is, as the rules take it.
fn new_kind(kind: Kind) -> NewKind {
    match kind {
        Kind::File => NewKind::File,
        Kind::Dir => NewKind::Dir,
        Kind::Symlink => NewKind::Symlink,
    }
}

/// A kind of the area's, as the rules take it.
fn area_kind(kind: FileType) -> NewKind {
    match kind {
        FileType::Directory => NewKind::Dir,
        FileType::Symlink => NewKind::Symlink,
        FileType::NamedPipe => NewKind::Fifo,
        FileType::Socket => NewKind::Socket,
        _ => NewKind::File,
    }
}

/// Where a name lives in a view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Half {
    Tracked,
    Untracked,
}

/// What a rename did.
#[derive(Debug, PartialEq, Eq)]
enum Moved {
    Done,
    /// Refused with nothing done: the whole rename is retried once this
    /// save has landed.
    Again(SavePending),
    /// A move out of the tree placed the file in the area, and the tree's
    /// name was then refused for a save begun meanwhile: the whole rename
    /// is retried once it has landed, replacing the area's copy.
    Replaced(SavePending),
}

/// What a rename does (docs/trees.md, "Moves across the halves").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Move {
    /// The engine's rename; a directory's container follows it.
    Tracked { dir: bool },
    /// A tracked file or link leaves the tree: its saved bytes are placed in
    /// the area, then its unlink is recorded.
    Export,
    /// An untracked file enters the tree: one whole-file replace, then the
    /// area's file is removed.
    Import,
    /// An untracked link enters the tree as a new link.
    ImportLink,
    /// Within the area.
    Untracked,
}

/// `dir`'s entry `name` as a tree path (`dir` `""` for the root).
fn child_path(dir: &str, name: &OsStr) -> Result<String> {
    let name = name.to_str().ok_or(Errno::EINVAL)?;
    Ok(if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    })
}

/// A time as the kernel takes it.
fn time(ns: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_nanos(ns)
}

/// What a create gives the new entry: the mode the kernel gives (its umask
/// applied), owned by the calling process.
fn create_attrs(req: &Request, mode: u32) -> Attrs {
    Attrs {
        perm: Perm::from_mode(mode),
        owner: FileOwner {
            uid: req.uid(),
            gid: req.gid(),
        },
    }
}

/// A chmod, chown or chgrp: the given mode, uid and gid over the entry's
/// current ones. The kernel has judged the caller's authority.
fn changed_attrs(meta: &Meta, mode: Option<u32>, uid: Option<u32>, gid: Option<u32>) -> Attrs {
    let now = meta.attrs();
    Attrs {
        perm: mode.map_or(now.perm, Perm::from_mode),
        owner: FileOwner {
            uid: uid.unwrap_or(now.owner.uid),
            gid: gid.unwrap_or(now.owner.gid),
        },
    }
}

/// A utimensat time as the tree takes it: `EINVAL` before the epoch.
fn set_time(time: TimeOrNow) -> Result<SetTime> {
    match time {
        TimeOrNow::Now => Ok(SetTime::Now),
        TimeOrNow::SpecificTime(at) => {
            let since = at.duration_since(UNIX_EPOCH).map_err(|_| Errno::EINVAL)?;
            u64::try_from(since.as_nanos())
                .map(SetTime::At)
                .map_err(|_| Errno::EINVAL)
        }
    }
}

/// What a setattr asks for, besides its inode and handle.
#[derive(Clone, Copy, Default)]
struct AttrChanges {
    mode: Option<u32>,
    uid: Option<u32>,
    gid: Option<u32>,
    size: Option<u64>,
    atime: Option<TimeOrNow>,
    mtime: Option<TimeOrNow>,
}

impl AttrChanges {
    /// A chmod, chown or chgrp: a step that builds a commit.
    fn meta(&self) -> bool {
        self.mode.is_some() || self.uid.is_some() || self.gid.is_some()
    }
}

/// Whether an open's writes must each be durable before they are answered.
fn sync_flags(flags: i32) -> bool {
    flags & (libc::O_SYNC | libc::O_DSYNC) != 0
}

/// An FSYNC, FSYNCDIR or `O_SYNC` write answered once its records are durable, from
/// whichever thread the durability wait ends on.
fn answer_empty(reply: ReplyEmpty) -> agentfs_engine::tree_actor::Then {
    Box::new(move |result| match result {
        Ok(()) => reply.ok(),
        Err(e) => reply.error(errno(e)),
    })
}

impl View {
    /// Runs `call` once the lag gate admits new work in this view's tree: at
    /// once on this thread, else on a gate thread, so a held tree holds no
    /// other request (docs/trees.md, "History trails the files").
    fn gated(&self, call: impl FnOnce(&View, Result<()>) + Send + 'static) {
        let view = self.clone();
        self.session.admit_then(Box::new(move |admitted| {
            call(&view, admitted.map_err(errno));
        }));
    }

    fn actor(&self) -> Result<SessionGuard<'_>> {
        self.actor_retrying(None)
    }
    /// The actor locked for the retry of a call `refused` was given: it is
    /// refused again only for a save begun before that first refusal
    /// (`TreeSession::lock_retrying`).
    fn actor_retrying(&self, refused: Option<SavePending>) -> Result<SessionGuard<'_>> {
        self.session.lock_retrying(refused).map_err(|_| Errno::EIO)
    }
    fn handles(&self) -> Result<MutexGuard<'_, Handles>> {
        self.handles.lock().map_err(|_| Errno::EIO)
    }
    /// Every record so far made durable, on this thread and never under the
    /// actor's lock: what a move into the tree waits for before it unlinks
    /// the area's file. The file's bytes are then in the journal alone, and
    /// a close no longer makes them durable, so an unlink that reached the
    /// disk before its record would lose bytes a program had fsynced
    /// (docs/trees.md, "Recording and durability").
    fn durable_before_unlink(&self) -> Result<()> {
        #[cfg(test)]
        if let Some(hook) = &*self.in_durable.lock().map_err(|_| Errno::EIO)? {
            return hook();
        }
        self.session.durable_all().map_err(errno)
    }
    /// A WRITE: `then` gets the bytes written, at once, or for an open with
    /// `O_SYNC` or `O_DSYNC` once the write's records are durable, from
    /// whichever thread that wait ends on.
    fn write_then(
        &self,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        write_flags: WriteFlags,
        then: Box<dyn FnOnce(Result<u32>) + Send>,
    ) {
        match self.untracked_fd(fh) {
            Ok(Some(open)) => {
                if open.moved {
                    return then(Err(Errno::ESTALE));
                }
                // A page write lands where the kernel says; a write of an
                // `O_APPEND` open at the file's end.
                let append = open.append && !write_flags.contains(WriteFlags::FUSE_WRITE_CACHE);
                let writing = self.untracked.writing();
                let written = untracked::write(&writing, &open.fd, offset, data, append);
                return then(written.map(|()| data.len() as u32));
            }
            Ok(None) => {}
            Err(e) => return then(Err(e)),
        }
        // The guards drop before a durability wait is queued.
        let result = (|| {
            let mut v = self.actor()?;
            let handles = self.handles()?;
            match handles.entries.get(&fh.0).ok_or(Errno::EBADF)? {
                Open::Write { handle, sync, .. }
                    if write_flags.contains(WriteFlags::FUSE_WRITE_CACHE) =>
                {
                    v.page_writeback(*handle, offset, data).map_err(errno)?;
                    Ok(sync.then_some(*handle))
                }
                Open::Write {
                    handle,
                    append,
                    sync,
                    ..
                } => {
                    v.write(*handle, offset, data, *append).map_err(errno)?;
                    Ok(sync.then_some(*handle))
                }
                _ => Err(Errno::EBADF),
            }
        })();
        let written = data.len() as u32;
        match result {
            Ok(None) => then(Ok(written)),
            Ok(Some(handle)) => self.session.durable_then(
                handle,
                Box::new(move |result| then(result.map(|()| written).map_err(errno))),
            ),
            Err(e) => then(Err(e)),
        }
    }
    /// What a FLUSH answers, with no wait for the disk.
    fn run_flush(&self, fh: FileHandle) -> Result<()> {
        let handle = self
            .handles()?
            .entries
            .get(&fh.0)
            .map(open_handle)
            .ok_or(Errno::EBADF)?;
        handle.map_or(Ok(()), |handle| self.session.flush(handle).map_err(errno))
    }
    /// A directory inode's tree path, and whether it is untracked.
    fn dir_of(&self, v: &SessionGuard<'_>, ino: INodeNo) -> Result<(String, bool)> {
        if is_untracked(ino) {
            Ok((self.untracked.path(ino)?, true))
        } else {
            Ok((self.path(v, ino)?, false))
        }
    }
    /// Where `path`, in a directory untracked or not, lives: a tracked entry
    /// wins its name, then an entry of the area; a new name goes where the
    /// rules place it as a `kind`.
    fn half(
        &self,
        v: &SessionGuard<'_>,
        path: &str,
        parent_untracked: bool,
        kind: NewKind,
    ) -> Result<Half> {
        if parent_untracked {
            return Ok(Half::Untracked);
        }
        let tracked = v.node(path).is_ok();
        if !tracked && self.untracked.exists(path)? {
            return Ok(Half::Untracked);
        }
        // The rules read these only for a new name.
        let facts = PathFacts {
            parent_untracked,
            inside_repository: !tracked && self.untracked.inside_repository(path)?,
        };
        Ok(match v.serving(path, kind, facts) {
            Serving::Journal => Half::Tracked,
            Serving::Untracked => Half::Untracked,
            // A member's reported calls are not built, and Rules place no
            // member yet.
            Serving::Reported => return Err(Errno::EINVAL),
        })
    }
    /// A call that makes the name `name` in `parent` as a `kind`: run by
    /// `make` under the actor's lock when it is untracked (never gated);
    /// `None` when it is tracked, for the caller's gated call.
    fn untracked_new<T>(
        &self,
        parent: INodeNo,
        name: &OsStr,
        kind: NewKind,
        make: impl FnOnce(&SessionGuard<'_>, &str) -> Result<T>,
    ) -> Option<Result<T>> {
        let decided = (|| {
            let v = self.actor()?;
            let (dir, up) = self.dir_of(&v, parent)?;
            let path = child_path(&dir, name)?;
            Ok((self.half(&v, &path, up, kind)?, v, path))
        })();
        match decided {
            Err(e) => Some(Err(e)),
            Ok((Half::Tracked, _, _)) => None,
            Ok((Half::Untracked, v, _)) if !v.writable() => Some(Err(Errno::EROFS)),
            Ok((Half::Untracked, v, path)) => Some(make(&v, &path)),
        }
    }
    /// An untracked open's descriptor and append flag; `None` for any other
    /// handle.
    fn untracked_fd(&self, fh: FileHandle) -> Result<Option<AreaOpen>> {
        Ok(
            match self.handles()?.entries.get(&fh.0).ok_or(Errno::EBADF)? {
                Open::Untracked(open) => Some(open.clone()),
                _ => None,
            },
        )
    }
    /// Marks every open of this view on the area's file `file` (`st_dev`,
    /// `st_ino`) moved: it moved into the tree.
    fn mark_moved(&self, file: (u64, u64)) -> Result<()> {
        for entry in self.handles()?.entries.values_mut() {
            if let Open::Untracked(open) = entry
                && rustix::fs::fstat(open.fd.as_ref())
                    .is_ok_and(|st| untracked::file_of(&st) == file)
            {
                open.moved = true;
            }
        }
        Ok(())
    }
    /// Keeps an untracked open's descriptor: its handle.
    fn keep_untracked(&self, fd: OwnedFd, flags: i32) -> Result<u64> {
        let mut handles = self.handles()?;
        let fh = handles.next;
        handles.next += 1;
        handles.entries.insert(
            fh,
            Open::Untracked(AreaOpen {
                fd: Arc::new(fd),
                append: flags & libc::O_APPEND != 0,
                moved: false,
            }),
        );
        Ok(fh)
    }
    /// The tree path of a named file, link or directory (`""` the root).
    fn path(&self, v: &SessionGuard<'_>, ino: INodeNo) -> Result<String> {
        if ino.0 == 1 {
            return Ok(String::new());
        }
        let number = ino.0.checked_sub(2).ok_or(Errno::ENOENT)?;
        v.node_at(number)
            .map(|(path, _)| path.to_owned())
            .map_err(errno)
    }
    /// The node of an inode: a named entry, or a file no name reaches (an
    /// anonymous open's, or one unlinked while open).
    fn node(&self, v: &SessionGuard<'_>, ino: INodeNo) -> Result<Node> {
        if ino.0 == 1 {
            return v.node("").map_err(errno);
        }
        let number = ino.0.checked_sub(2).ok_or(Errno::ENOENT)?;
        match v.node_at(number) {
            Ok((_, node)) => Ok(node),
            Err(Error::NotFound) => v.open_node(number).map_err(errno),
            Err(e) => Err(errno(e)),
        }
    }
    fn attr(&self, v: &SessionGuard<'_>, ino: INodeNo, fh: Option<FileHandle>) -> Result<FileAttr> {
        let node = self.node(v, ino)?;
        // First: the kernel keeps one size per inode, and an unlinked mapped
        // file's fstat has no path.
        let open_size = ino.0.checked_sub(2).and_then(|object| v.inode_size(object));
        let size: u64 = if node.meta.kind == Kind::Dir {
            0
        } else if let Some(size) = open_size {
            size
        } else if let Some(fh) = fh {
            let handles = self.handles()?;
            match handles.entries.get(&fh.0).ok_or(Errno::EBADF)? {
                Open::Read(bytes) => bytes.len(),
                Open::Write { handle, .. } => v.read_open(*handle).map_err(errno)?.len(),
                Open::Untracked(_) => return Err(Errno::EBADF),
            }
        } else if v.is_anonymous(ino.0 - 2).map_err(errno)? {
            let handles = self.handles()?;
            let handle = handles
                .entries
                .values()
                .find_map(|entry| match entry {
                    Open::Write { handle, .. }
                        if v.open_object(*handle).ok() == Some(ino.0 - 2) =>
                    {
                        Some(*handle)
                    }
                    _ => None,
                })
                .ok_or(Errno::ENOENT)?;
            v.read_open(handle).map_err(errno)?.len()
        } else {
            node.len
        };
        Ok(FileAttr {
            ino,
            size,
            blocks: size.div_ceil(512),
            atime: time(node.times.atime_ns),
            mtime: time(node.times.mtime_ns),
            ctime: time(node.times.ctime_ns),
            crtime: time(node.times.ctime_ns),
            kind: match node.meta.kind {
                Kind::Dir => FileType::Directory,
                Kind::Symlink => FileType::Symlink,
                Kind::File => FileType::RegularFile,
            },
            perm: u16::try_from(node.meta.mode.bits()).unwrap_or(0),
            nlink: node.links,
            uid: node.meta.uid,
            gid: node.meta.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        })
    }
    /// The attributes of the entry at `path`.
    fn attr_at(
        &self,
        v: &SessionGuard<'_>,
        path: &str,
        fh: Option<FileHandle>,
    ) -> Result<FileAttr> {
        let node = v.node(path).map_err(errno)?;
        self.attr(v, inode(&node)?, fh)
    }
    /// An open of `path`: its file handle, and the object it opened. A
    /// write-open or a read open may release the actor's lock to fold the
    /// client's pending saves (`SessionGuard::write_open`,
    /// `SessionGuard::open_map`), so the object is what a reply names, never
    /// `path` looked up again (a rename may come between). The view's
    /// handles are locked only after the open: their lock is taken under
    /// the actor's, never across its release.
    fn open_file(
        &self,
        v: &mut SessionGuard<'_>,
        path: &str,
        flags: i32,
        create: Option<Attrs>,
    ) -> Result<(u64, u64)> {
        // The kernel follows a link before it opens; a link reached here was
        // opened with `O_NOFOLLOW`.
        if v.node(path)
            .is_ok_and(|node| node.meta.kind == Kind::Symlink)
        {
            return Err(Errno::ELOOP);
        }
        let write = flags & libc::O_ACCMODE != libc::O_RDONLY;
        if flags & libc::O_TRUNC != 0 && !write {
            return Err(Errno::EACCES);
        }
        let entry = if write {
            let handle = if flags & libc::O_TRUNC != 0 {
                v.write_open_truncating(path, create)
            } else {
                v.write_open(path, create)
            }
            .map_err(errno)?;
            let object = v.open_object(handle).map_err(errno)?;
            let entry = Open::Write {
                handle,
                append: flags & libc::O_APPEND != 0,
                readable: flags & libc::O_ACCMODE == libc::O_RDWR,
                sync: sync_flags(flags),
            };
            (entry, object)
        } else {
            if create.is_some() && v.node(path).is_err() {
                let h = v.write_open(path, create).map_err(errno)?;
                v.close(h).map_err(errno)?;
            }
            // Read in the hold that takes the open's snapshot.
            let object = v.object_at(path).map_err(errno)?;
            // The client's own pending saves are its newest content.
            (Open::Read(v.open_map(path).map_err(errno)?), object)
        };
        let (entry, object) = entry;
        let mut handles = self.handles()?;
        let fh = handles.next;
        handles.next += 1;
        handles.entries.insert(fh, entry);
        Ok((fh, object))
    }
    /// A setattr's changes, in one order: the metadata (one `set_meta`),
    /// the size, then the times (one `set_times`, which builds no commit). A
    /// file no name reaches has no path to record metadata or times at. A
    /// path truncate or a time set of a file with a pending save is refused:
    /// `changes` is left holding what is not done, for the caller to retry
    /// once that save has landed, so its landing does not undo a time set.
    fn set_attrs(
        &self,
        v: &mut SessionGuard<'_>,
        ino: INodeNo,
        changes: &mut AttrChanges,
        fh: Option<FileHandle>,
    ) -> Result<PathStep<FileAttr>> {
        let times = (
            changes.atime.map(set_time).transpose()?,
            changes.mtime.map(set_time).transpose()?,
        );
        if changes.meta() {
            let path = self.path(v, ino).map_err(|_| Errno::EOPNOTSUPP)?;
            let meta = v.node(&path).map_err(errno)?.meta;
            let attrs = changed_attrs(&meta, changes.mode, changes.uid, changes.gid);
            v.set_meta(&path, attrs).map_err(errno)?;
            (changes.mode, changes.uid, changes.gid) = (None, None, None);
        }
        if let Some(size) = changes.size {
            if let Some(fh) = fh {
                let handles = self.handles()?;
                match handles.entries.get(&fh.0).ok_or(Errno::EBADF)? {
                    Open::Write { handle, .. } => v.truncate(*handle, size).map_err(errno)?,
                    _ => return Err(Errno::EBADF),
                }
            } else {
                let path = self.path(v, ino)?;
                if let PathStep::WaitFor(pending) = v.truncate_path(&path, size).map_err(errno)? {
                    return Ok(PathStep::WaitFor(pending));
                }
            }
            changes.size = None;
        }
        if times.0.is_some() || times.1.is_some() {
            let path = self.path(v, ino).map_err(|_| Errno::EOPNOTSUPP)?;
            if let PathStep::WaitFor(pending) =
                v.set_times(&path, times.0, times.1).map_err(errno)?
            {
                return Ok(PathStep::WaitFor(pending));
            }
        }
        self.attr(v, ino, fh).map(PathStep::Done)
    }
    /// A setattr, answered by `reply`: retried once the pending saves its
    /// path truncate or time set waits for have landed, with what it did
    /// already left out of the retry; `refused` is the retry's first
    /// refusal, None for the first try.
    fn setattr_then(
        &self,
        ino: INodeNo,
        changes: AttrChanges,
        fh: Option<FileHandle>,
        reply: ReplyAttr,
        refused: Option<SavePending>,
    ) {
        let mut rest = changes;
        let step = self
            .actor_retrying(refused)
            .and_then(|mut v| self.set_attrs(&mut v, ino, &mut rest, fh));
        match step {
            Ok(PathStep::Done(attr)) => reply.attr(&TTL, &attr),
            Ok(PathStep::WaitFor(pending)) => {
                let view = self.clone();
                self.when_saved(pending, move |saved| match saved {
                    Ok(()) => view.setattr_then(ino, rest, fh, reply, Some(pending)),
                    Err(e) => reply.error(e),
                });
            }
            Err(e) => reply.error(e),
        }
    }
    /// A symbolic link at `path` to `target`, owned by `owner`: its attributes.
    fn make_symlink(
        &self,
        v: &mut SessionGuard<'_>,
        path: &str,
        target: &Path,
        owner: FileOwner,
    ) -> Result<FileAttr> {
        let target = target.to_str().ok_or(Errno::EINVAL)?;
        v.symlink(path, target, owner).map_err(errno)?;
        self.attr_at(v, path, None)
    }
    /// A tracked directory lists its tracked children at offsets 1 on, then
    /// the area's entries no tracked child hides at offsets from
    /// [`AREA_OFFSETS`] on, each its index in the area's sorted listing, so
    /// a resume finds its place in either half. An untracked directory
    /// lists the area's entries alone.
    fn listing(&self, ino: INodeNo, offset: u64) -> Result<Vec<(INodeNo, u64, FileType, String)>> {
        let v = self.actor()?;
        let (dir, untracked) = self.dir_of(&v, ino)?;
        // `..` is the parent's inode; the root is its own parent.
        let up = if dir.is_empty() {
            INodeNo(1)
        } else {
            let parent = parent_of(&dir);
            match v.node(parent) {
                Ok(node) => inode(&node)?,
                Err(_) => self
                    .untracked
                    .lookup(parent)?
                    .map_or(INodeNo(1), |attr| attr.ino),
            }
        };
        let mut entries: Vec<(INodeNo, u64, FileType, String)> = Vec::new();
        let area_from = if offset >= AREA_OFFSETS {
            offset - AREA_OFFSETS
        } else {
            // `.` and `..` are entries 0 and 1, the entries 2 on: an
            // offset is the number of entries already read.
            let skip = usize::try_from(offset).map_err(|_| Errno::EINVAL)?;
            for (i, (name, ino)) in [(".", ino), ("..", up)].into_iter().enumerate().skip(skip) {
                entries.push((ino, i as u64 + 1, FileType::Directory, name.to_owned()));
            }
            if !untracked {
                let children = v
                    .children(&dir, skip.saturating_sub(2), READDIR_BATCH)
                    .map_err(errno)?;
                let full = children.len() == READDIR_BATCH;
                let first = skip.max(2);
                for (i, entry) in children.into_iter().enumerate() {
                    let kind = match entry.kind {
                        Kind::Dir => FileType::Directory,
                        Kind::Symlink => FileType::Symlink,
                        Kind::File => FileType::RegularFile,
                    };
                    let next = (first + i + 1) as u64;
                    entries.push((tracked_inode(entry.number)?, next, kind, entry.name));
                }
                if full {
                    return Ok(entries);
                }
            }
            0
        };
        let area_from = usize::try_from(area_from).map_err(|_| Errno::EINVAL)?;
        for (j, (name, kind)) in self
            .untracked
            .entries(&dir)?
            .into_iter()
            .enumerate()
            .skip(area_from)
        {
            let path = child_path(&dir, OsStr::new(&name))?;
            // A tracked entry wins its name.
            if !untracked && v.node(&path).is_ok() {
                continue;
            }
            let Some(ino) = self.untracked.entry_ino(&dir, &name)? else {
                continue;
            };
            entries.push((ino, AREA_OFFSETS + j as u64 + 1, kind, name));
        }
        Ok(entries)
    }
    /// A rename's source and target paths, each with whether its directory
    /// is untracked: `EROFS` for a read-only session.
    fn rename_paths(
        &self,
        v: &SessionGuard<'_>,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
    ) -> Result<(String, bool, String, bool)> {
        if !v.writable() {
            return Err(Errno::EROFS);
        }
        let (from_dir, from_up) = self.dir_of(v, parent)?;
        let (to_dir, to_up) = self.dir_of(v, newparent)?;
        Ok((
            child_path(&from_dir, name)?,
            from_up,
            child_path(&to_dir, newname)?,
            to_up,
        ))
    }
    /// What a rename of `from` to `to` does, by the source's half and kind
    /// and the target's class ([`View::half`] of `to` as the source's kind).
    fn plan_move(
        &self,
        v: &SessionGuard<'_>,
        from: &str,
        from_up: bool,
        to: &str,
        to_up: bool,
    ) -> Result<Move> {
        let tracked = if from_up {
            None
        } else {
            v.node(from).ok().map(|node| node.meta.kind)
        };
        if let Some(kind) = tracked {
            return match (kind, self.half(v, to, to_up, new_kind(kind))?) {
                (Kind::Dir, Half::Tracked) => Ok(Move::Tracked { dir: true }),
                (_, Half::Tracked) => Ok(Move::Tracked { dir: false }),
                // `mv` copies a directory across, as across filesystems.
                (Kind::Dir, Half::Untracked) => Err(Errno::EXDEV),
                (_, Half::Untracked) => Ok(Move::Export),
            };
        }
        let kind = self.untracked.lookup(from)?.ok_or(Errno::ENOENT)?.kind;
        Ok(match self.half(v, to, to_up, area_kind(kind))? {
            Half::Untracked => Move::Untracked,
            Half::Tracked => match kind {
                FileType::RegularFile => Move::Import,
                FileType::Symlink if v.node(to).is_err() => Move::ImportLink,
                _ => return Err(Errno::EXDEV),
            },
        })
    }
    /// A rename, planned again under the actor's lock and made, or refused
    /// with nothing done for a pending save of the file it would replace;
    /// `refused` is a retry's first refusal, None for the first try.
    fn run_move(
        &self,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        mode: RenameMode,
        refused: Option<SavePending>,
    ) -> Result<Moved> {
        let mut v = self.actor_retrying(refused)?;
        let (from, from_up, to, to_up) = self.rename_paths(&v, parent, name, newparent, newname)?;
        let no_replace = mode == RenameMode::NoReplace;
        match self.plan_move(&v, &from, from_up, &to, to_up)? {
            Move::Untracked => {
                let meta_of = &mut |dir: &str| v.node(dir).ok().map(|n| n.meta);
                self.untracked
                    .rename(&from, &to, no_replace, meta_of)
                    .map(|()| Moved::Done)
            }
            Move::Tracked { dir } => {
                let dir = dir && from != to;
                if dir {
                    self.untracked.clear_for_dir(&to)?;
                }
                if let PathStep::WaitFor(pending) = v.rename(&from, &to, mode).map_err(errno)? {
                    return Ok(Moved::Again(pending));
                }
                // A tracked directory's untracked children move with it.
                if dir {
                    let meta_of = &mut |dir: &str| v.node(dir).ok().map(|n| n.meta);
                    self.untracked.follow_dir(&from, &to, meta_of)?;
                }
                Ok(Moved::Done)
            }
            Move::Export => {
                if no_replace && self.untracked.exists(&to)? {
                    return Err(Errno::EEXIST);
                }
                // The content it moves is the file's once every pending save
                // of it, any client's, has landed: a retry waits for a save
                // begun after its first refusal too, or that save would land
                // on the tree's file after its name is gone.
                if let Some(pending) = v.pending_save(&from) {
                    return Ok(Moved::Again(pending));
                }
                let meta = v.node(&from).map_err(errno)?.meta;
                // The client's own failed saves are its newest content.
                let map = v.open_map(&from).map_err(errno)?;
                let meta_of = &mut |dir: &str| v.node(dir).ok().map(|n| n.meta);
                let writing = self.untracked.writing();
                writing.containers(&to, meta_of).map_err(untracked::io)?;
                // Read with the actor unlocked, as a read open's snapshot is.
                drop(v);
                // The area's copy and its directory entry are fsynced before
                // the tracked name's removal is recorded (`AreaWrite::place`).
                self.untracked
                    .place(&writing, &to, &mut map.reader(), map.len(), meta)?;
                // The actor's lock is never taken under the area's hold. A
                // save of the file begun while the copy was made refuses the
                // unlink, a retry's too (no retry bound): the copy is stale,
                // and the whole move is retried.
                drop(writing);
                Ok(match self.actor()?.unlink(&from).map_err(errno)? {
                    PathStep::Done(()) => Moved::Done,
                    PathStep::WaitFor(pending) => Moved::Replaced(pending),
                })
            }
            Move::Import => {
                if let Ok(node) = v.node(&to) {
                    match node.meta.kind {
                        _ if no_replace => return Err(Errno::EEXIST),
                        Kind::Dir => return Err(Errno::EISDIR),
                        Kind::Symlink => return Err(Errno::EXDEV),
                        Kind::File => {}
                    }
                }
                let (mut file, st) = self.untracked.open_source(&from)?;
                let attrs = Attrs {
                    perm: Perm::from_mode(u32::from(st.st_mode)),
                    owner: FileOwner {
                        uid: st.st_uid,
                        gid: st.st_gid,
                    },
                };
                let len = u64::try_from(st.st_size).map_err(|_| Errno::EIO)?;
                // One step under the actor's lock: the volume's calls wait
                // while the bytes are copied into the journal.
                if let PathStep::WaitFor(pending) =
                    v.replace_file(&to, attrs, &mut file, len).map_err(errno)?
                {
                    return Ok(Moved::Again(pending));
                }
                let object = v.object_at(&to).map_err(errno)?;
                drop(v);
                self.durable_before_unlink()?;
                self.untracked.unlink(&from)?;
                self.mark_moved(untracked::file_of(&st))?;
                self.invalidate(object);
                Ok(Moved::Done)
            }
            Move::ImportLink => {
                let target = self.untracked.readlink_at(&from)?;
                let target = String::from_utf8(target).map_err(|_| Errno::EINVAL)?;
                let attr = self.untracked.lookup(&from)?.ok_or(Errno::ENOENT)?;
                let owner = FileOwner {
                    uid: attr.uid,
                    gid: attr.gid,
                };
                v.symlink(&to, &target, owner).map_err(errno)?;
                drop(v);
                self.durable_before_unlink()?;
                self.untracked.unlink(&from).map(|()| Moved::Done)
            }
        }
    }
    /// A rename, answered by `reply`: refused for a pending save of the
    /// file it would replace or move out of the tree, the whole request is
    /// retried once the saves begun before the refusal have landed. A retry
    /// after a move out placed its copy may replace that copy. `refused` is
    /// the retry's first refusal, None for the first try.
    fn rename_then(
        &self,
        parent: INodeNo,
        names: (OsString, OsString),
        newparent: INodeNo,
        mode: RenameMode,
        reply: ReplyEmpty,
        refused: Option<SavePending>,
    ) {
        match self.run_move(parent, &names.0, newparent, &names.1, mode, refused) {
            Ok(Moved::Done) => reply.ok(),
            Ok(Moved::Again(pending)) => {
                let view = self.clone();
                self.when_saved(pending, move |saved| match saved {
                    Ok(()) => {
                        view.rename_then(parent, names, newparent, mode, reply, Some(pending))
                    }
                    Err(e) => reply.error(e),
                });
            }
            Ok(Moved::Replaced(pending)) => {
                let view = self.clone();
                self.when_saved(pending, move |saved| match saved {
                    Ok(()) => view.rename_then(
                        parent,
                        names,
                        newparent,
                        RenameMode::Replace,
                        reply,
                        Some(pending),
                    ),
                    Err(e) => reply.error(e),
                });
            }
            Err(e) => reply.error(e),
        }
    }
    /// UNLINK of a tracked name, answered by `reply`: a file with a pending
    /// save waits for it (the owner, 2026-11-23), and the whole request is
    /// retried from the thread that lands the last save begun before the
    /// refusal. `refused` is the retry's first refusal, None for the first
    /// try.
    fn unlink_tracked(
        &self,
        parent: INodeNo,
        name: OsString,
        reply: ReplyEmpty,
        refused: Option<SavePending>,
    ) {
        let step = self.actor_retrying(refused).and_then(|mut v| {
            let path = child_path(&self.path(&v, parent)?, &name)?;
            v.unlink(&path).map_err(errno)
        });
        match step {
            Ok(PathStep::Done(())) => reply.ok(),
            Ok(PathStep::WaitFor(pending)) => {
                let view = self.clone();
                self.when_saved(pending, move |saved| match saved {
                    Ok(()) => view.unlink_tracked(parent, name, reply, Some(pending)),
                    Err(e) => reply.error(e),
                });
            }
            Err(e) => reply.error(e),
        }
    }
    /// Drops the kernel's pages of tracked file `object` in this view, off
    /// the calling thread: invalidation can wait on a page fill, which this
    /// view's thread serves.
    fn invalidate(&self, object: u64) {
        let Some(notifier) = self.notifier.get().cloned() else {
            return;
        };
        let tree = self.session.tree();
        let spawned = std::thread::Builder::new()
            .name("tree-inval".into())
            .spawn(move || invalidate_changed(&[(tree, notifier)], &[(tree, object)]));
        if let Err(e) = spawned {
            eprintln!("tree InvalidateFailed: tree={tree} object={object}: {e}");
        }
    }
    fn finish(&self, fh: FileHandle) -> Result<()> {
        if self.untracked_fd(fh)?.is_some() {
            // Closing the descriptor is all an untracked release does.
            self.handles()?.entries.remove(&fh.0);
            return Ok(());
        }
        // The handles' lock, then the actor's, never both. The close is
        // begun here, under the lock, so this view's later requests find it
        // begun; its save is decided and landed on the view's save worker.
        let entry = self.handles()?.entries.remove(&fh.0).ok_or(Errno::EBADF)?;
        let Open::Write { handle, .. } = entry else {
            return Ok(());
        };
        let tree = self.session.tree();
        match self.session.start_close(handle).map_err(errno)? {
            Closing::Saved(saved) => orphan_dropped(tree, handle, saved),
            Closing::Decide(save) => self.saves.submit(Box::new(move || match save.finish() {
                Ok(saved) => orphan_dropped(tree, handle, saved),
                Err(e) => {
                    eprintln!("tree SaveFailed: tree={tree} open={handle}: {e}; it stays pending")
                }
            })),
        }
        Ok(())
    }
    /// Runs `retry` once `pending`'s save has landed or failed: on this
    /// thread when it already has, else on the thread that lands it.
    fn when_saved(&self, pending: SavePending, retry: impl FnOnce(Result<()>) + Send + 'static) {
        self.session
            .when_saved_then(pending, Box::new(move |saved| retry(saved.map_err(errno))));
    }
}

impl Filesystem for View {
    fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> io::Result<()> {
        // Keeps RELEASE ahead of a later OPEN, short of thousands outstanding: the
        // kernel queues background requests past this and an OPEN skips that
        // queue. It clamps the value to `max_user_bgreq`.
        config
            .set_max_background(u16::MAX)
            .map_err(|nearest| io::Error::other(format!("max_background: {nearest}")))?;
        for flag in [
            InitFlags::FUSE_ATOMIC_O_TRUNC,
            InitFlags::FUSE_DIRECT_IO_ALLOW_MMAP,
        ] {
            if config.capabilities().contains(flag) {
                config.add_capabilities(flag).map_err(|missing| {
                    io::Error::other(format!("unsupported FUSE capabilities: {missing:?}"))
                })?;
            }
        }
        Ok(())
    }
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let _request = measured::request(measured::Op::Lookup);
        let result = (|| {
            let v = self.actor()?;
            let (dir, up) = self.dir_of(&v, parent)?;
            let path = child_path(&dir, name)?;
            if !up && let Ok(node) = v.node(&path) {
                return self.attr(&v, inode(&node)?, None);
            }
            self.untracked.lookup(&path)?.ok_or(Errno::ENOENT)
        })();
        match result {
            Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
            Err(e) => reply.error(e),
        }
    }
    fn getattr(&self, _req: &Request, ino: INodeNo, fh: Option<FileHandle>, reply: ReplyAttr) {
        let _request = measured::request(measured::Op::Getattr);
        if is_untracked(ino) {
            let result = fh
                .map(|fh| self.untracked_fd(fh))
                .transpose()
                .and_then(|fd| {
                    let open = fd.flatten();
                    self.untracked
                        .getattr(ino, open.as_ref().map(|open| open.fd.as_ref()))
                });
            return match result {
                Ok(attr) => reply.attr(&TTL, &attr),
                Err(e) => reply.error(e),
            };
        }
        match self.actor().and_then(|v| self.attr(&v, ino, fh)) {
            Ok(attr) => reply.attr(&TTL, &attr),
            Err(e) => reply.error(e),
        }
    }
    fn open(&self, _req: &Request, ino: INodeNo, flags: OpenFlags, reply: ReplyOpen) {
        let _request = measured::request(measured::Op::Open);
        if is_untracked(ino) {
            let changes =
                flags.0 & libc::O_ACCMODE != libc::O_RDONLY || flags.0 & libc::O_TRUNC != 0;
            let result = (|| {
                if changes && !self.actor()?.writable() {
                    return Err(Errno::EROFS);
                }
                let fd = self.untracked.open(&self.untracked.path(ino)?, flags.0)?;
                self.keep_untracked(fd, flags.0)
            })();
            return match result {
                Ok(fh) => reply.opened(FileHandle(fh), FopenFlags::FOPEN_DIRECT_IO),
                Err(e) => reply.error(e),
            };
        }
        let open = move |view: &View, admitted: Result<()>| {
            let result = admitted.and_then(|()| {
                let mut v = view.actor()?;
                let path = view.path(&v, ino)?;
                view.open_file(&mut v, &path, flags.0, None)
                    .map(|(fh, _)| fh)
            });
            match result {
                Ok(fh) => reply.opened(FileHandle(fh), FopenFlags::FOPEN_DIRECT_IO),
                Err(e) => reply.error(e),
            }
        };
        // A write-open starts new work, so the lag gate stands before it.
        if flags.0 & libc::O_ACCMODE == libc::O_RDONLY {
            open(self, Ok(()));
        } else {
            self.gated(open);
        }
    }
    fn create(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        flags: i32,
        reply: ReplyCreate,
    ) {
        let _request = measured::request(measured::Op::Create);
        let owner = (req.uid(), req.gid());
        let untracked = self.untracked_new(parent, name, NewKind::File, |v, path| {
            let meta_of = &mut |dir: &str| v.node(dir).ok().map(|n| n.meta);
            let (fd, attr) = self.untracked.create(path, flags, mode, owner, meta_of)?;
            Ok((self.keep_untracked(fd, flags)?, attr))
        });
        if let Some(result) = untracked {
            return match result {
                Ok((fh, attr)) => reply.created(
                    &TTL,
                    &attr,
                    Generation(0),
                    FileHandle(fh),
                    FopenFlags::FOPEN_DIRECT_IO,
                ),
                Err(e) => reply.error(e),
            };
        }
        let name = name.to_owned();
        let attrs = create_attrs(req, mode);
        self.gated(move |view, admitted| {
            let result = admitted.and_then(|()| {
                (|| {
                    let mut v = view.actor()?;
                    let path = child_path(&view.path(&v, parent)?, &name)?;
                    if flags & libc::O_EXCL != 0 && v.node(&path).is_ok() {
                        return Err(Errno::EEXIST);
                    }
                    let (fh, object) = view.open_file(&mut v, &path, flags, Some(attrs))?;
                    let attr = view.attr(&v, tracked_inode(object)?, Some(FileHandle(fh)))?;
                    Ok((fh, attr))
                })()
            });
            match result {
                Ok((fh, attr)) => reply.created(
                    &TTL,
                    &attr,
                    Generation(0),
                    FileHandle(fh),
                    FopenFlags::FOPEN_DIRECT_IO,
                ),
                Err(e) => reply.error(e),
            }
        });
    }
    fn tmpfile(
        &self,
        req: &Request,
        parent: INodeNo,
        mode: u32,
        _umask: u32,
        flags: i32,
        reply: ReplyCreate,
    ) {
        let _request = measured::request(measured::Op::Create);
        // An anonymous file becomes tracked by its first link; one in an
        // untracked directory would have nowhere to go.
        if is_untracked(parent) {
            let writable = self.actor().map(|v| v.writable());
            return reply.error(match writable {
                Ok(true) => Errno::EOPNOTSUPP,
                Ok(false) => Errno::EROFS,
                Err(e) => e,
            });
        }
        let attrs = create_attrs(req, mode);
        self.gated(move |view, admitted| {
            let result = admitted.and_then(|()| {
                (|| {
                    let mut v = view.actor()?;
                    if view.node(&v, parent)?.meta.kind != Kind::Dir {
                        return Err(Errno::ENOTDIR);
                    }
                    let handle = v.anonymous_open(attrs).map_err(errno)?;
                    let object = v.open_object(handle).map_err(errno)?;
                    let mut handles = view.handles()?;
                    let fh = handles.next;
                    handles.next += 1;
                    handles.entries.insert(
                        fh,
                        Open::Write {
                            handle,
                            append: flags & libc::O_APPEND != 0,
                            readable: flags & libc::O_ACCMODE == libc::O_RDWR,
                            sync: sync_flags(flags),
                        },
                    );
                    drop(handles);
                    let ino = tracked_inode(object)?;
                    Ok((fh, view.attr(&v, ino, Some(FileHandle(fh)))?))
                })()
            });
            match result {
                Ok((fh, attr)) => reply.created(
                    &TTL,
                    &attr,
                    Generation(0),
                    FileHandle(fh),
                    FopenFlags::FOPEN_DIRECT_IO,
                ),
                Err(e) => reply.error(e),
            }
        });
    }
    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let _request = measured::request(measured::Op::Read);
        let result = (|| {
            if let Some(open) = self.untracked_fd(fh)? {
                return untracked::read(&open.fd, offset, size);
            }
            // The map is cloned under the locks and read after them: a read
            // holds no other request (docs/trees.md, "File maps").
            let map = {
                let mut v = self.actor()?;
                // A descriptor read on direct I/O always names a lock owner; a page
                // fill never does.
                if owner.is_none() {
                    let object = ino.0.checked_sub(2).ok_or(Errno::EBADF)?;
                    match v.page_fill(object, offset, size) {
                        Err(Error::NotFound) => {}
                        filled => return filled.map_err(errno),
                    }
                }
                let handles = self.handles()?;
                match handles.entries.get(&fh.0).ok_or(Errno::EBADF)? {
                    Open::Read(map) => map.clone(),
                    Open::Write {
                        handle,
                        readable: true,
                        ..
                    } => v.read_open(*handle).map_err(errno)?.clone(),
                    Open::Write { .. } | Open::Untracked(_) => return Err(Errno::EBADF),
                }
            };
            let wanted = u64::from(size).min(map.len().saturating_sub(offset));
            let mut bytes = vec![0; usize::try_from(wanted).map_err(|_| Errno::EFBIG)?];
            let read = map
                .read(offset, &mut bytes)
                .map_err(|e| Errno::from_i32(e.raw_os_error().unwrap_or(libc::EIO)))?;
            bytes.truncate(read);
            Ok(bytes)
        })();
        match result {
            Ok(bytes) => reply.data(&bytes),
            Err(e) => reply.error(e),
        }
    }
    fn write(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        write_flags: WriteFlags,
        _flags: OpenFlags,
        _owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let _request = measured::request(measured::Op::Write);
        self.write_then(
            fh,
            offset,
            data,
            write_flags,
            Box::new(move |written| match written {
                Ok(written) => reply.written(written),
                Err(e) => reply.error(e),
            }),
        );
    }
    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<BsdFileFlags>,
        reply: ReplyAttr,
    ) {
        let _request = measured::request(measured::Op::Other);
        let changes = AttrChanges {
            mode,
            uid,
            gid,
            size,
            atime,
            mtime,
        };
        if is_untracked(ino) {
            let result = (|| {
                if !self.actor()?.writable() {
                    return Err(Errno::EROFS);
                }
                let open = fh.map(|fh| self.untracked_fd(fh)).transpose()?.flatten();
                if changes.size.is_some() && open.as_ref().is_some_and(|open| open.moved) {
                    return Err(Errno::ESTALE);
                }
                self.untracked
                    .setattr(ino, changes, open.as_ref().map(|open| open.fd.as_ref()))
            })();
            return match result {
                Ok(attr) => reply.attr(&TTL, &attr),
                Err(e) => reply.error(e),
            };
        }
        let setattr = move |view: &View, admitted: Result<()>| match admitted {
            Ok(()) => view.setattr_then(ino, changes, fh, reply, None),
            Err(e) => reply.error(e),
        };
        // A path truncate is a write-open, a truncate and a close, and a
        // chmod or chown a step: new work. A utimensat builds no commit.
        if (size.is_some() && fh.is_none()) || changes.meta() {
            self.gated(setattr);
        } else {
            setattr(self, Ok(()));
        }
    }
    /// close(2) of a write-open: answered at once. Each of the open's calls
    /// was appended to the journal before it returned, and a close waits for
    /// no fsync and returns no journal fsync's error: `EIO` only once a
    /// failed fsync has stopped the actor. fsync, FSYNCDIR and each write of
    /// an `O_SYNC` or `O_DSYNC` open still wait for the disk; a power cut
    /// can lose every change since the last of them, or since the builder's
    /// last batch (docs/trees.md, "Recording and durability").
    fn flush(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _owner: LockOwner,
        reply: ReplyEmpty,
    ) {
        let _request = measured::request(measured::Op::Flush);
        match self.run_flush(fh) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }
    /// Every record so far made durable, as FSYNCDIR does; a write-open's
    /// fsync first checks the open is live.
    fn fsync(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        datasync: bool,
        reply: ReplyEmpty,
    ) {
        let _request = measured::request(measured::Op::Other);
        match self.untracked_fd(fh) {
            Ok(Some(open)) => {
                let synced = if datasync {
                    rustix::fs::fdatasync(open.fd.as_ref())
                } else {
                    rustix::fs::fsync(open.fd.as_ref())
                };
                return match synced {
                    Ok(()) => reply.ok(),
                    Err(e) => reply.error(untracked::io(e)),
                };
            }
            Ok(None) => {}
            Err(e) => return reply.error(e),
        }
        let handle = match self
            .handles()
            .map(|h| h.entries.get(&fh.0).map(open_handle))
        {
            Ok(Some(handle)) => handle,
            Ok(None) => return reply.error(Errno::EBADF),
            Err(e) => return reply.error(e),
        };
        match handle {
            Some(handle) => self.session.durable_then(handle, answer_empty(reply)),
            None => self.session.durable_all_then(answer_empty(reply)),
        }
    }
    /// The directory's names: every record durable (renames, unlinks and
    /// creates included).
    fn fsyncdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        let _request = measured::request(measured::Op::Other);
        // The area's directory at the same path holds the untracked names.
        let synced = self
            .actor()
            .and_then(|v| self.dir_of(&v, ino))
            .and_then(|(dir, _)| self.untracked.fsync_dir(&dir));
        if let Err(e) = synced {
            return reply.error(e);
        }
        self.session.durable_all_then(answer_empty(reply));
    }
    fn release(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        let _request = measured::request(measured::Op::Release);
        match self.finish(fh) {
            Ok(()) => reply.ok(),
            Err(e) => {
                eprintln!(
                    "tree SaveFailed: tree={} errno={e:?}; preserve state and restart",
                    self.session.tree()
                );
                reply.error(e);
            }
        }
    }
    /// A hard link: within the untracked half, a link there; to a tracked
    /// anonymous file, its first name; a named tracked file `EPERM`; across
    /// the halves `EXDEV`.
    fn link(&self, _req: &Request, ino: INodeNo, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let _request = measured::request(measured::Op::Other);
        let untracked = (|| {
            let v = self.actor()?;
            if !v.writable() {
                return Err(Errno::EROFS);
            }
            let (dir, up) = self.dir_of(&v, parent)?;
            let path = child_path(&dir, name)?;
            if is_untracked(ino) {
                let from = self.untracked.path(ino)?;
                let kind = self.untracked.lookup(&from)?.ok_or(Errno::ENOENT)?.kind;
                if kind == FileType::Directory {
                    return Err(Errno::EPERM);
                }
                return match self.half(&v, &path, up, area_kind(kind))? {
                    Half::Untracked => {
                        let meta_of = &mut |dir: &str| v.node(dir).ok().map(|n| n.meta);
                        self.untracked.link(&from, &path, meta_of).map(Some)
                    }
                    Half::Tracked => Err(Errno::EXDEV),
                };
            }
            let object = ino.0.checked_sub(2).ok_or(Errno::EPERM)?;
            // Existing named-object hard links retain fuser's default EPERM.
            if !v.is_anonymous(object).map_err(errno)? {
                return Err(Errno::EPERM);
            }
            match self.half(&v, &path, up, NewKind::File)? {
                Half::Tracked => Ok(None),
                Half::Untracked => Err(Errno::EXDEV),
            }
        })();
        match untracked {
            Ok(None) => {}
            Ok(Some(attr)) => return reply.entry(&TTL, &attr, Generation(0)),
            Err(e) => return reply.error(e),
        }
        let name = name.to_owned();
        self.gated(move |view, admitted| {
            let result = admitted.and_then(|()| {
                (|| {
                    let object = ino.0.checked_sub(2).ok_or(Errno::EPERM)?;
                    let mut v = view.actor()?;
                    let path = child_path(&view.path(&v, parent)?, &name)?;
                    if !v.is_anonymous(object).map_err(errno)? {
                        return Err(Errno::EPERM);
                    }
                    v.first_link(object, &path).map_err(errno)?;
                    view.attr(&v, ino, None)
                })()
            });
            match result {
                Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
                Err(e) => reply.error(e),
            }
        });
    }
    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let _request = measured::request(measured::Op::Other);
        let untracked = (|| {
            let v = self.actor()?;
            let (dir, up) = self.dir_of(&v, parent)?;
            let path = child_path(&dir, name)?;
            if !up && v.node(&path).is_ok() {
                return Ok(None);
            }
            if !v.writable() {
                return Err(Errno::EROFS);
            }
            self.untracked.unlink(&path).map(Some)
        })();
        match untracked {
            Ok(None) => {}
            Ok(Some(())) => return reply.ok(),
            Err(e) => return reply.error(e),
        }
        let name = name.to_owned();
        self.gated(move |view, admitted| match admitted {
            Ok(()) => view.unlink_tracked(parent, name, reply, None),
            Err(e) => reply.error(e),
        });
    }
    fn symlink(
        &self,
        req: &Request,
        parent: INodeNo,
        link_name: &OsStr,
        target: &Path,
        reply: ReplyEntry,
    ) {
        let _request = measured::request(measured::Op::Other);
        let untracked = self.untracked_new(parent, link_name, NewKind::Symlink, |v, path| {
            let meta_of = &mut |dir: &str| v.node(dir).ok().map(|n| n.meta);
            self.untracked
                .symlink(path, target, (req.uid(), req.gid()), meta_of)
        });
        if let Some(result) = untracked {
            return match result {
                Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
                Err(e) => reply.error(e),
            };
        }
        let (name, target) = (link_name.to_owned(), target.to_owned());
        let owner = FileOwner {
            uid: req.uid(),
            gid: req.gid(),
        };
        self.gated(move |view, admitted| {
            let result = admitted.and_then(|()| {
                let mut v = view.actor()?;
                let path = child_path(&view.path(&v, parent)?, &name)?;
                view.make_symlink(&mut v, &path, &target, owner)
            });
            match result {
                Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
                Err(e) => reply.error(e),
            }
        });
    }
    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        let _request = measured::request(measured::Op::Other);
        if is_untracked(ino) {
            return match self.untracked.readlink(ino) {
                Ok(target) => reply.data(&target),
                Err(e) => reply.error(e),
            };
        }
        let result = (|| {
            let v = self.actor()?;
            let path = self.path(&v, ino)?;
            v.readlink(&path).map_err(errno)
        })();
        match result {
            Ok(target) => reply.data(&target),
            Err(e) => reply.error(e),
        }
    }
    /// A regular file's mknod is a create and a close; a FIFO or a socket
    /// (a unix socket's `bind`) is made in the untracked area, never
    /// recorded; a device is refused.
    fn mknod(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        _rdev: u32,
        reply: ReplyEntry,
    ) {
        let _request = measured::request(measured::Op::Other);
        let special = match mode & libc::S_IFMT {
            libc::S_IFREG => None,
            libc::S_IFIFO => Some(NewKind::Fifo),
            libc::S_IFSOCK => Some(NewKind::Socket),
            _ => return reply.error(Errno::EPERM),
        };
        if let Some(kind) = special {
            let made = self.untracked_new(parent, name, kind, |v, path| {
                let meta_of = &mut |dir: &str| v.node(dir).ok().map(|n| n.meta);
                self.untracked
                    .mknod(path, mode, (req.uid(), req.gid()), meta_of)
            });
            return match made {
                Some(Ok(attr)) => reply.entry(&TTL, &attr, Generation(0)),
                Some(Err(e)) => reply.error(e),
                // A tracked entry holds the name.
                None => reply.error(Errno::EEXIST),
            };
        }
        let untracked = self.untracked_new(parent, name, NewKind::File, |v, path| {
            let meta_of = &mut |dir: &str| v.node(dir).ok().map(|n| n.meta);
            let flags = libc::O_WRONLY | libc::O_EXCL;
            let (_, attr) =
                self.untracked
                    .create(path, flags, mode, (req.uid(), req.gid()), meta_of)?;
            Ok(attr)
        });
        if let Some(result) = untracked {
            return match result {
                Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
                Err(e) => reply.error(e),
            };
        }
        let name = name.to_owned();
        let attrs = create_attrs(req, mode);
        self.gated(move |view, admitted| {
            let result = admitted.and_then(|()| {
                let mut v = view.actor()?;
                let path = child_path(&view.path(&v, parent)?, &name)?;
                if v.node(&path).is_ok() {
                    return Err(Errno::EEXIST);
                }
                let h = v.write_open(&path, Some(attrs)).map_err(errno)?;
                v.close(h).map_err(errno)?;
                view.attr_at(&v, &path, None)
            });
            match result {
                Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
                Err(e) => reply.error(e),
            }
        });
    }
    fn mkdir(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        reply: ReplyEntry,
    ) {
        let _request = measured::request(measured::Op::Other);
        let untracked = self.untracked_new(parent, name, NewKind::Dir, |v, path| {
            if v.node(path).is_ok() {
                return Err(Errno::EEXIST);
            }
            let meta_of = &mut |dir: &str| v.node(dir).ok().map(|n| n.meta);
            self.untracked
                .mkdir(path, mode, (req.uid(), req.gid()), meta_of)
        });
        if let Some(result) = untracked {
            return match result {
                Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
                Err(e) => reply.error(e),
            };
        }
        let name = name.to_owned();
        let attrs = create_attrs(req, mode);
        self.gated(move |view, admitted| {
            let result = admitted.and_then(|()| {
                (|| {
                    let mut v = view.actor()?;
                    let path = child_path(&view.path(&v, parent)?, &name)?;
                    v.mkdir(&path, attrs).map_err(errno)?;
                    view.attr_at(&v, &path, None)
                })()
            });
            match result {
                Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
                Err(e) => reply.error(e),
            }
        });
    }
    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let _request = measured::request(measured::Op::Other);
        let untracked = (|| {
            let v = self.actor()?;
            let (dir, up) = self.dir_of(&v, parent)?;
            let path = child_path(&dir, name)?;
            if !up && v.node(&path).is_ok() {
                return Ok(None);
            }
            if !v.writable() {
                return Err(Errno::EROFS);
            }
            self.untracked.rmdir(&path, false).map(Some)
        })();
        match untracked {
            Ok(None) => {}
            Ok(Some(())) => return reply.ok(),
            Err(e) => return reply.error(e),
        }
        let name = name.to_owned();
        self.gated(move |view, admitted| {
            let result = admitted.and_then(|()| {
                (|| {
                    let mut v = view.actor()?;
                    let path = child_path(&view.path(&v, parent)?, &name)?;
                    // Its untracked entries are its children too; its empty
                    // container goes with it.
                    if v.node(&path).is_ok_and(|node| node.meta.kind == Kind::Dir)
                        && !view.untracked.entries(&path)?.is_empty()
                    {
                        return Err(Errno::ENOTEMPTY);
                    }
                    v.rmdir(&path).map_err(errno)?;
                    view.untracked.rmdir(&path, true)
                })()
            });
            match result {
                Ok(()) => reply.ok(),
                Err(e) => reply.error(e),
            }
        });
    }
    /// A rename within either half, or across them (docs/trees.md, "Moves
    /// across the halves"): only a move within the untracked half is made
    /// at once; every other waits at the lag gate.
    fn rename(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        reply: ReplyEmpty,
    ) {
        let _request = measured::request(measured::Op::Other);
        // RENAME_EXCHANGE and RENAME_WHITEOUT are not supported.
        let mode = if flags.is_empty() {
            RenameMode::Replace
        } else if flags == RenameFlags::RENAME_NOREPLACE {
            RenameMode::NoReplace
        } else {
            return reply.error(Errno::EINVAL);
        };
        let names = (name.to_owned(), newname.to_owned());
        let planned = (|| {
            let v = self.actor()?;
            let (from, from_up, to, to_up) =
                self.rename_paths(&v, parent, name, newparent, newname)?;
            self.plan_move(&v, &from, from_up, &to, to_up)
        })();
        match planned {
            Err(e) => reply.error(e),
            Ok(Move::Untracked) => self.rename_then(parent, names, newparent, mode, reply, None),
            Ok(_) => self.gated(move |view, admitted| match admitted {
                Ok(()) => view.rename_then(parent, names, newparent, mode, reply, None),
                Err(e) => reply.error(e),
            }),
        }
    }
    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let _request = measured::request(measured::Op::Readdir);
        let result = self.listing(ino, offset);
        match result {
            Ok(entries) => {
                for (ino, next, kind, name) in entries {
                    if reply.add(ino, next, kind, name) {
                        break;
                    }
                }
                reply.ok();
            }
            Err(e) => reply.error(e),
        }
    }
}

/// The first readdir offset of a tracked directory's untracked entries.
const AREA_OFFSETS: u64 = 1 << 62;

#[cfg(test)]
mod tests {
    use super::*;
    use agentfs_contracts::caps::{ClientCap, Minter};
    use agentfs_contracts::clients::{ClientId, Consistency, Grant, Ordinal, SessionId};
    use agentfs_contracts::name::{ClientLabel, LauncherId, VolumeName};
    use agentfs_contracts::pod::{PodContext, WriterAt};
    use agentfs_contracts::ports::{SessionAuthority, SessionBinder};
    use agentfs_contracts::volume::{VolumeId, VolumeIdentity};
    use agentfs_engine::tree_actor::SaveToDecide;

    fn new_actor(dir: &Path) -> Arc<Recording> {
        new_named(dir, "test")
    }

    fn new_named(dir: &Path, name: &str) -> Arc<Recording> {
        let identity = VolumeIdentity {
            name: VolumeName::parse(name).unwrap(),
            id: VolumeId(uuid::Uuid::from_u128(1)),
        };
        Recording::create(dir, &identity, None, &PodContext::default()).unwrap()
    }

    const OWNER: FileOwner = FileOwner {
        uid: 10000,
        gid: 10001,
    };

    /// What a test's create gives a file: mode 0644, owned by [`OWNER`].
    const ATTRS: Attrs = Attrs {
        perm: Perm::from_mode(0o644),
        owner: OWNER,
    };

    /// A session bound to write the root as client `label`.
    #[allow(
        clippy::disallowed_methods,
        reason = "a test is its own composition root"
    )]
    fn writing(sessions: &mut Sessions, label: &str) -> TreeSession {
        let id = writing_id(sessions, label);
        sessions.session(id).unwrap()
    }

    /// The id of a session bound to write the root as client `label`.
    #[allow(
        clippy::disallowed_methods,
        reason = "a test is its own composition root"
    )]
    fn writing_id(sessions: &mut Sessions, label: &str) -> SessionId {
        let client = ClientId {
            launcher: LauncherId::parse("cli").unwrap(),
            tree: TreeId::Root,
            label: ClientLabel::parse(label).unwrap(),
            n: Ordinal(1),
        };
        let writes_as = WriterAt {
            writer: client.writer(),
            at: PodContext::default(),
        };
        let id = sessions.open();
        let cap = ClientCap::mint(&Minter::new(), client, TreeId::Root, writes_as);
        sessions.bind(id, SessionAuthority::Write(cap));
        id
    }

    fn view(session: TreeSession) -> View {
        let area = session.untracked_area().unwrap();
        View {
            saves: Arc::new(SaveWorker::start(session.tree()).unwrap()),
            session,
            handles: Arc::new(Mutex::new(Handles {
                next: 1,
                entries: BTreeMap::new(),
            })),
            untracked: Arc::new(Untracked::new(area, false)),
            notifier: Arc::default(),
            in_durable: Arc::default(),
        }
    }

    fn host(sessions: &Sessions, state: &Path) -> ViewHost {
        ViewHost::new(sessions.clone(), state, None, Arc::new(|_| {})).unwrap()
    }

    fn binding(session: SessionId, tree: TreeId) -> Binding {
        Binding {
            client: ClientId {
                launcher: LauncherId::parse("cli").unwrap(),
                tree,
                label: ClientLabel::parse("c").unwrap(),
                n: Ordinal(1),
            },
            session,
            grant: Grant::live_read_only(tree, Consistency::PerFile),
        }
    }

    /// Tracked and untracked inodes never meet: a directory or file a take
    /// adds has bit 63 set in its number (`taken_number`: bit 63, a file's
    /// bit 62, its step's number below 2^41 shifted by 20, its index), and
    /// its inode is still tracked; a number whose inode would be untracked,
    /// or past `u64`, is refused.
    #[test]
    fn tracked_inodes_stay_out_of_the_untracked_range() {
        let taken_dir = (1_u64 << 63) | (7 << 20) | 3;
        let taken_file = (3_u64 << 62) | (7 << 20) | 3;
        let last_taken_file = (3_u64 << 62) | (((1 << 41) - 1) << 20) | ((1 << 20) - 1);
        for number in [taken_dir, taken_file, last_taken_file] {
            let ino = tracked_inode(number).unwrap();
            assert!(!is_untracked(ino), "{ino:?}");
        }
        assert!(!is_untracked(tracked_inode(0).unwrap()));
        assert_eq!(
            tracked_inode(untracked::UNTRACKED - 2),
            Err(Errno::EOVERFLOW)
        );
        assert_eq!(tracked_inode(u64::MAX - 1), Err(Errno::EOVERFLOW));
        assert!(is_untracked(INodeNo(untracked::UNTRACKED | 1)));
    }

    const OPTIONS: MountOptions = MountOptions {
        allow_other: true,
        over_stale: false,
    };

    /// Every view is an agentfs mount of its volume: `probe` and stale
    /// detection read its source.
    #[test]
    fn a_view_is_mounted_as_its_volume() {
        let config = session_config(&OPTIONS, false, "agentfs:t");
        assert!(
            config
                .mount_options
                .contains(&MountOption::FSName("agentfs:t".into()))
        );
        assert!(
            config
                .mount_options
                .contains(&MountOption::Subtype("agentfs".into()))
        );
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let sessions = Sessions::new(new_named(&state, "t"));
        let host = host(&sessions, &state);
        assert_eq!(host.fsname(TreeId::Root), "agentfs:t");
        assert_eq!(host.fsname(TreeId::Fork(3)), "agentfs:t:fork/3");
        host.wait().unwrap();
    }

    #[test]
    fn session_config_allows_other_by_default() {
        let config = session_config(&OPTIONS, false, "agentfs:t");
        assert_eq!(config.acl, SessionACL::All);
        assert!(
            config
                .mount_options
                .contains(&MountOption::DefaultPermissions)
        );
        assert!(config.mount_options.contains(&MountOption::RW));
        let config = session_config(
            &MountOptions {
                allow_other: false,
                ..OPTIONS
            },
            true,
            "agentfs:t",
        );
        assert_eq!(config.acl, SessionACL::Owner);
        assert!(config.mount_options.contains(&MountOption::RO));
    }

    /// A view is refused before any mount: an unbound session, a mount point
    /// that would expose the state area, and a tree the actor has not saved.
    #[test]
    fn every_view_is_checked_before_its_mount_can_expose_state() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let mut sessions = Sessions::new(new_actor(&state));
        let mut host = host(&sessions, &state);
        let options = OPTIONS;
        let outside = tmp.path().join("valid");
        std::fs::create_dir(&outside).unwrap();
        let unbound = sessions.open();
        assert_eq!(
            host.open(
                MountPoint(outside.clone()),
                binding(unbound, TreeId::Root),
                options
            ),
            Err(ViewError::UnknownSession)
        );
        let root = sessions.open();
        sessions.bind(root, SessionAuthority::Read(TreeId::Root));
        for invalid in ["state", "state/inside", ".", "missing"] {
            let invalid = tmp.path().join(invalid);
            if !invalid.ends_with("missing") {
                std::fs::create_dir_all(&invalid).unwrap();
            }
            assert_eq!(
                host.open(MountPoint(invalid), binding(root, TreeId::Root), options),
                Err(ViewError::MountFailed(libc::EINVAL))
            );
        }
        let fork = sessions.open();
        sessions.bind(fork, SessionAuthority::Read(TreeId::Fork(9)));
        assert_eq!(
            host.open(MountPoint(outside), binding(fork, TreeId::Fork(9)), options),
            Err(ViewError::MountFailed(libc::ENOENT))
        );
        host.wait().unwrap();
    }

    #[test]
    fn anonymous_inode_attributes_are_available_without_a_file_handle() {
        let tmp = tempfile::tempdir().unwrap();
        let mut sessions = Sessions::new(new_actor(tmp.path()));
        let view = view(writing(&mut sessions, "client"));
        let mut volume = view.actor().unwrap();
        let handle = volume.anonymous_open(ATTRS).unwrap();
        let ino = tracked_inode(volume.open_object(handle).unwrap()).unwrap();
        volume.write(handle, 0, b"private", false).unwrap();
        view.handles().unwrap().entries.insert(
            1,
            Open::Write {
                handle,
                append: false,
                readable: true,
                sync: false,
            },
        );
        let attr = view.attr(&volume, ino, None).unwrap();
        assert_eq!(attr.size, 7);
        assert_eq!(attr.nlink, 0);
        assert_eq!((attr.uid, attr.gid), (OWNER.uid, OWNER.gid));
    }

    #[test]
    fn a_readers_snapshot_survives_a_later_save_and_readonly_truncation_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let mut sessions = Sessions::new(new_actor(tmp.path()));
        let view = view(writing(&mut sessions, "client"));
        let mut volume = view.actor().unwrap();
        let h = volume.write_open("a", Some(ATTRS)).unwrap();
        volume.write(h, 0, b"old", false).unwrap();
        volume.close(h).unwrap();
        let (reader, _) = view
            .open_file(&mut volume, "a", libc::O_RDONLY, None)
            .unwrap();
        let h = volume.write_open("a", None).unwrap();
        volume.truncate(h, 0).unwrap();
        volume.write(h, 0, b"new", false).unwrap();
        volume.close(h).unwrap();
        assert_eq!(volume.read("a").unwrap(), b"new");
        match &view.handles().unwrap().entries[&reader] {
            Open::Read(map) => assert_eq!(map.to_vec().unwrap(), b"old"),
            _ => panic!("read-only open acquired a writer"),
        }
        assert_eq!(
            view.open_file(&mut volume, "a", libc::O_RDONLY | libc::O_TRUNC, None),
            Err(Errno::EACCES)
        );
        assert_eq!(volume.read("a").unwrap(), b"new");
    }

    /// RELEASE is answered once its close is begun: with the view's save
    /// worker busy, the release returns with the save pending, the client's
    /// read-only open reads the new bytes and a stat of another file
    /// answers; the drain lands the save.
    #[test]
    fn a_release_is_answered_before_its_save_lands() {
        let tmp = tempfile::tempdir().unwrap();
        let mut sessions = Sessions::new(new_actor(tmp.path()));
        let view = view(writing(&mut sessions, "client"));
        let recording = Arc::clone(sessions.recording());
        let fh = {
            let mut volume = view.actor().unwrap();
            for (name, bytes) in [("a", b"old!"), ("b", b"bbbb")] {
                let h = volume.write_open(name, Some(ATTRS)).unwrap();
                volume.write(h, 0, bytes, false).unwrap();
                volume.close(h).unwrap();
            }
            let (fh, _) = view
                .open_file(&mut volume, "a", libc::O_RDWR, None)
                .unwrap();
            let handle = match &view.handles().unwrap().entries[&fh] {
                Open::Write { handle, .. } => *handle,
                _ => panic!("a write-open"),
            };
            volume.write(handle, 0, b"new!", false).unwrap();
            fh
        };
        let (release, released) = std::sync::mpsc::channel::<()>();
        view.saves
            .submit(Box::new(move || released.recv().unwrap()));
        assert_eq!(view.finish(FileHandle(fh)), Ok(()));
        assert_eq!(recording.actor().unwrap().metrics().pending_saves, 1);
        {
            let mut volume = view.actor().unwrap();
            let (reader, _) = view
                .open_file(&mut volume, "a", libc::O_RDONLY, None)
                .unwrap();
            match &view.handles().unwrap().entries[&reader] {
                Open::Read(map) => assert_eq!(map.to_vec().unwrap(), b"new!"),
                _ => panic!("a read-only open"),
            }
            let b = inode(&volume.node("b").unwrap()).unwrap();
            assert_eq!(view.attr(&volume, b, None).unwrap().size, 4);
            assert_eq!(volume.read("a").unwrap(), b"old!");
        }
        release.send(()).unwrap();
        view.saves.drain();
        assert_eq!(recording.actor().unwrap().metrics().pending_saves, 0);
        assert_eq!(view.actor().unwrap().read("a").unwrap(), b"new!");
    }

    /// A file's attributes carry its recorded owner, whoever mounted.
    #[test]
    fn attr_presents_the_recorded_owner() {
        let tmp = tempfile::tempdir().unwrap();
        let mut sessions = Sessions::new(new_actor(tmp.path()));
        let view = view(writing(&mut sessions, "client"));
        let mut volume = view.actor().unwrap();
        let attrs = Attrs {
            perm: Perm::from_mode(0o640),
            owner: FileOwner {
                uid: 4242,
                gid: 4343,
            },
        };
        let h = volume.write_open("a", Some(attrs)).unwrap();
        volume.close(h).unwrap();
        let attr = view.attr_at(&volume, "a", None).unwrap();
        assert_eq!((attr.uid, attr.gid, attr.perm), (4242, 4343, 0o640));
    }

    /// A chgrp keeps the mode and the owner it does not name.
    #[test]
    fn setattr_with_only_gid_keeps_mode_and_uid() {
        let tmp = tempfile::tempdir().unwrap();
        let mut sessions = Sessions::new(new_actor(tmp.path()));
        let view = view(writing(&mut sessions, "client"));
        let mut volume = view.actor().unwrap();
        let h = volume.write_open("a", Some(ATTRS)).unwrap();
        volume.close(h).unwrap();
        let ino = inode(&volume.node("a").unwrap()).unwrap();
        let mut changes = AttrChanges {
            gid: Some(77),
            ..AttrChanges::default()
        };
        let PathStep::Done(attr) = view
            .set_attrs(&mut volume, ino, &mut changes, None)
            .unwrap()
        else {
            panic!("refused");
        };
        assert_eq!((attr.perm, attr.uid, attr.gid), (0o644, OWNER.uid, 77));
        let meta = volume.node("a").unwrap().meta;
        assert_eq!(
            (meta.mode.bits(), meta.uid, meta.gid),
            (0o644, OWNER.uid, 77)
        );
    }

    /// `path` saved as `old`, then overwritten in place as `new` by
    /// `session` and its close begun: a pending save, held until finished.
    fn pending_save(session: &TreeSession, path: &str, old: &[u8], new: &[u8]) -> SaveToDecide {
        let handle = {
            let mut v = session.lock().unwrap();
            let h = v.write_open(path, Some(ATTRS)).unwrap();
            v.write(h, 0, old, false).unwrap();
            v.close(h).unwrap();
            let h = v.write_open(path, None).unwrap();
            v.write(h, 0, new, false).unwrap();
            h
        };
        match session.start_close(handle).unwrap() {
            Closing::Decide(save) => save,
            Closing::Saved(saved) => panic!("saved at its start: {saved:?}"),
        }
    }

    /// A time set of a file with a pending save waits for it, with nothing
    /// done and the times left to retry: the save's landing, which moves
    /// the modification time, does not undo it.
    #[test]
    fn a_time_set_of_a_pending_file_waits_for_its_save() {
        let tmp = tempfile::tempdir().unwrap();
        let mut sessions = Sessions::new(new_actor(tmp.path()));
        let view = view(writing(&mut sessions, "client"));
        let save = pending_save(&view.session, "a", b"old!", b"new!");
        let ino = inode(&view.actor().unwrap().node("a").unwrap()).unwrap();
        let at = UNIX_EPOCH + Duration::new(1_000_000_000, 5);
        let mut changes = AttrChanges {
            mode: Some(0o600),
            mtime: Some(TimeOrNow::SpecificTime(at)),
            ..AttrChanges::default()
        };
        {
            let mut volume = view.actor().unwrap();
            let step = view
                .set_attrs(&mut volume, ino, &mut changes, None)
                .unwrap();
            assert!(matches!(step, PathStep::WaitFor(_)), "the time set ran");
        }
        assert!(changes.mode.is_none(), "the mode, done, is not retried");
        assert!(changes.mtime.is_some(), "the time is retried");
        save.finish().unwrap();
        let mut volume = view.actor().unwrap();
        let PathStep::Done(attr) = view
            .set_attrs(&mut volume, ino, &mut changes, None)
            .unwrap()
        else {
            panic!("refused after the landing");
        };
        assert_eq!(attr.mtime, at);
        assert_eq!(
            volume.node("a").unwrap().times.mtime_ns,
            1_000_000_000_000_000_005
        );
        assert_eq!(volume.read("a").unwrap(), b"new!");
    }

    /// A move out of the tree of a file another client has a pending save
    /// of waits for that save, with nothing placed, and then moves its
    /// content: the newest closed content is never left only in history.
    #[test]
    fn a_move_out_of_a_pending_file_waits_and_moves_its_saved_content() {
        let tmp = tempfile::tempdir().unwrap();
        drop(new_actor(tmp.path()));
        let info = tmp.path().join("history.git/info");
        std::fs::create_dir_all(&info).unwrap();
        std::fs::write(info.join("exclude"), "*.log\n").unwrap();
        let recording = Recording::open(tmp.path(), &PodContext::default()).unwrap();
        let mut sessions = Sessions::new(recording);
        let other = writing(&mut sessions, "other");
        let view = view(writing(&mut sessions, "client"));
        let area = view.session.untracked_area().unwrap();
        let save = pending_save(&other, "notes.md", b"old\n", b"new\n");
        let root = INodeNo(1);
        let (from, to) = (OsStr::new("notes.md"), OsStr::new("kept.log"));
        let moved = view.run_move(root, from, root, to, RenameMode::Replace, None);
        assert!(matches!(moved, Ok(Moved::Again(_))), "{moved:?}");
        assert!(!area.path().join("kept.log").exists(), "nothing placed");
        save.finish().unwrap();
        assert_eq!(
            view.run_move(root, from, root, to, RenameMode::Replace, None),
            Ok(Moved::Done)
        );
        assert_eq!(
            std::fs::read(area.path().join("kept.log")).unwrap(),
            b"new\n"
        );
        assert!(matches!(
            view.actor().unwrap().node("notes.md"),
            Err(Error::NotFound)
        ));
    }

    /// A refused move out waits for every save of the file, a save begun
    /// after its refusal too: the moved-out file carries the other
    /// client's later close, which is never left to land on a tree file
    /// with no name.
    #[test]
    fn a_retried_move_out_waits_for_a_save_begun_after_its_refusal() {
        let tmp = tempfile::tempdir().unwrap();
        drop(new_actor(tmp.path()));
        let info = tmp.path().join("history.git/info");
        std::fs::create_dir_all(&info).unwrap();
        std::fs::write(info.join("exclude"), "*.log\n").unwrap();
        let recording = Recording::open(tmp.path(), &PodContext::default()).unwrap();
        let mut sessions = Sessions::new(recording);
        let other = writing(&mut sessions, "other");
        let view = view(writing(&mut sessions, "client"));
        let area = view.session.untracked_area().unwrap();
        let save = pending_save(&other, "notes.md", b"old\n", b"new\n");
        let root = INodeNo(1);
        let (from, to) = (OsStr::new("notes.md"), OsStr::new("kept.log"));
        let Ok(Moved::Again(refused)) =
            view.run_move(root, from, root, to, RenameMode::Replace, None)
        else {
            panic!("the move out ran over a pending save");
        };
        // The other client closes the file again after the refusal.
        let handle = {
            let mut v = other.lock().unwrap();
            let h = v.write_open("notes.md", None).unwrap();
            v.write(h, 0, b"two\n", false).unwrap();
            h
        };
        let Closing::Decide(later) = other.start_close(handle).unwrap() else {
            panic!("the later close saved at its start");
        };
        save.finish().unwrap();
        assert!(
            matches!(
                view.run_move(root, from, root, to, RenameMode::Replace, None),
                Ok(Moved::Again(_))
            ),
            "a first try waits for the later save"
        );
        assert!(
            matches!(
                view.run_move(root, from, root, to, RenameMode::Replace, Some(refused)),
                Ok(Moved::Again(_))
            ),
            "a retry waits for the later save too"
        );
        later.finish().unwrap();
        assert_eq!(
            view.run_move(root, from, root, to, RenameMode::Replace, Some(refused)),
            Ok(Moved::Done)
        );
        assert_eq!(
            std::fs::read(area.path().join("kept.log")).unwrap(),
            b"two\n"
        );
        assert!(matches!(
            view.actor().unwrap().node("notes.md"),
            Err(Error::NotFound)
        ));
    }

    /// `Now` is the step's time and a specific time is kept to the
    /// nanosecond; a time before the epoch is refused.
    #[test]
    fn utimens_now_and_specific_times_map_to_set_times() {
        let tmp = tempfile::tempdir().unwrap();
        let mut sessions = Sessions::new(new_actor(tmp.path()));
        let view = view(writing(&mut sessions, "client"));
        let mut volume = view.actor().unwrap();
        let h = volume.write_open("a", Some(ATTRS)).unwrap();
        volume.close(h).unwrap();
        let ino = inode(&volume.node("a").unwrap()).unwrap();
        let before = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let at = UNIX_EPOCH + Duration::new(1_000_000_000, 5);
        let mut changes = AttrChanges {
            atime: Some(TimeOrNow::Now),
            mtime: Some(TimeOrNow::SpecificTime(at)),
            ..AttrChanges::default()
        };
        let PathStep::Done(attr) = view
            .set_attrs(&mut volume, ino, &mut changes, None)
            .unwrap()
        else {
            panic!("refused");
        };
        assert_eq!(attr.mtime, at);
        let times = volume.node("a").unwrap().times;
        assert_eq!(times.mtime_ns, 1_000_000_000_000_000_005);
        assert!(u128::from(times.atime_ns) >= before, "{times:?}");
        assert_eq!(set_time(TimeOrNow::Now), Ok(SetTime::Now));
        let early = UNIX_EPOCH - Duration::from_secs(1);
        assert_eq!(set_time(TimeOrNow::SpecificTime(early)), Err(Errno::EINVAL));
    }

    /// A symlink's reply is a link whose size is its target's length, and
    /// its target reads back.
    #[test]
    fn a_symlink_reply_carries_kind_symlink_and_its_target_length() {
        let tmp = tempfile::tempdir().unwrap();
        let mut sessions = Sessions::new(new_actor(tmp.path()));
        let view = view(writing(&mut sessions, "client"));
        let mut volume = view.actor().unwrap();
        let attr = view
            .make_symlink(&mut volume, "l", Path::new("dir/target"), OWNER)
            .unwrap();
        assert_eq!(attr.kind, FileType::Symlink);
        assert_eq!(attr.size, 10);
        assert_eq!(
            (attr.uid, attr.gid, attr.perm),
            (OWNER.uid, OWNER.gid, 0o777)
        );
        assert_eq!(volume.readlink("l").unwrap(), b"dir/target");
        assert_eq!(
            view.open_file(&mut volume, "l", libc::O_RDONLY, None),
            Err(Errno::ELOOP)
        );
    }

    /// A tracked entry wins its name: the area's entry under it stays hidden,
    /// and the area's other entries follow the tracked children at their own
    /// offsets, from which a listing resumes.
    #[test]
    fn a_listing_merges_the_area_and_a_tracked_entry_hides_its_name() {
        let tmp = tempfile::tempdir().unwrap();
        let mut sessions = Sessions::new(new_actor(tmp.path()));
        let view = view(writing(&mut sessions, "client"));
        let area = view.session.untracked_area().unwrap();
        for name in ["hidden", "z-area"] {
            std::fs::write(area.path().join(name), b"area").unwrap();
        }
        let tracked = {
            let mut volume = view.actor().unwrap();
            let h = volume.write_open("hidden", Some(ATTRS)).unwrap();
            volume.close(h).unwrap();
            inode(&volume.node("hidden").unwrap()).unwrap()
        };
        let listing = view.listing(INodeNo(1), 0).unwrap();
        let names: Vec<(&str, bool)> = listing
            .iter()
            .map(|(ino, _, _, name)| (name.as_str(), is_untracked(*ino)))
            .collect();
        assert_eq!(
            names,
            [
                (".", false),
                ("..", false),
                ("hidden", false),
                ("z-area", true)
            ]
        );
        assert_eq!(listing[2].0, tracked);
        let (_, next, kind, _) = &listing[3];
        assert!(*next > AREA_OFFSETS, "{next}");
        assert_eq!(*kind, FileType::RegularFile);
        assert!(view.listing(INodeNo(1), *next).unwrap().is_empty());
        let resumed = view.listing(INodeNo(1), 3).unwrap();
        assert_eq!(resumed.len(), 1, "{resumed:?}");
        assert_eq!(resumed[0].3, "z-area");
        // Looked up, the hidden name is the tracked file.
        let v = view.actor().unwrap();
        assert_eq!(
            view.half(&v, "hidden", false, NewKind::File).unwrap(),
            Half::Tracked
        );
        assert_eq!(
            view.half(&v, "z-area", false, NewKind::File).unwrap(),
            Half::Untracked
        );
    }

    /// close(2) through the view waits for no fsync, and a write waits for
    /// one exactly when its open has `O_SYNC` or `O_DSYNC`: the write is
    /// answered once the journal's mark covers it. The opens stay open, so
    /// the builder has no step to make durable.
    #[test]
    fn a_close_waits_for_no_fsync_and_a_sync_opens_write_waits() {
        let tmp = tempfile::tempdir().unwrap();
        let mut sessions = Sessions::new(new_actor(tmp.path()));
        let view = view(writing(&mut sessions, "client"));
        let durability = Arc::clone(sessions.recording().actor().unwrap().durability());
        let open = |name: &str, flags: i32| {
            let mut volume = view.actor().unwrap();
            let flags = libc::O_WRONLY | libc::O_CREAT | flags;
            FileHandle(
                view.open_file(&mut volume, name, flags, Some(ATTRS))
                    .unwrap()
                    .0,
            )
        };
        let write = |fh: FileHandle| {
            let (answered, answer) = std::sync::mpsc::channel();
            let mark = Arc::clone(&durability);
            view.write_then(
                fh,
                0,
                b"bytes",
                WriteFlags::empty(),
                Box::new(move |written| answered.send((written, mark.mark())).unwrap()),
            );
            answer.recv_timeout(Duration::from_secs(10)).unwrap()
        };
        let plain = open("plain", 0);
        let (written, mark) = write(plain);
        assert_eq!(written, Ok(5));
        assert!(mark < durability.appended(), "a plain write waited");
        view.run_flush(plain).unwrap();
        assert!(
            durability.mark() < durability.appended(),
            "the close made an fsync"
        );
        for (name, flags) in [("sync", libc::O_SYNC), ("dsync", libc::O_DSYNC)] {
            let fh = open(name, flags);
            let (written, mark) = write(fh);
            assert_eq!(written, Ok(5), "{name}");
            assert_eq!(
                mark,
                durability.appended(),
                "{name}: answered before the disk"
            );
            view.run_flush(fh).unwrap();
        }
        assert_eq!(view.run_flush(FileHandle(99)), Err(Errno::EBADF));
    }

    /// A move into the tree unlinks the area's file only once its record is
    /// durable: the file is there while the wait runs, and stays when the
    /// wait fails, for a file and for a link.
    #[test]
    fn a_move_into_the_tree_keeps_the_area_file_until_its_record_is_durable() {
        let tmp = tempfile::tempdir().unwrap();
        drop(new_actor(tmp.path()));
        let info = tmp.path().join("history.git/info");
        std::fs::create_dir_all(&info).unwrap();
        std::fs::write(info.join("exclude"), "*.tmp\n").unwrap();
        let recording = Recording::open(tmp.path(), &PodContext::default()).unwrap();
        let mut sessions = Sessions::new(recording);
        let view = view(writing(&mut sessions, "client"));
        let area = view.session.untracked_area().unwrap();
        std::fs::write(area.path().join("a.tmp"), b"edited\n").unwrap();
        std::os::unix::fs::symlink("target", area.path().join("l.tmp")).unwrap();
        let root = INodeNo(1);
        // A link moves only to a new name, so its second move has another.
        for (from, to, again) in [
            ("a.tmp", "notes.md", "notes.md"),
            ("l.tmp", "link", "link2"),
        ] {
            let source = area.path().join(from);
            // The wait finds the tree's entry recorded and the area's file
            // still there, and fails.
            let seen = Arc::new(Mutex::new(Vec::new()));
            let (waits, there, session) = (Arc::clone(&seen), source.clone(), view.session.clone());
            *view.in_durable.lock().unwrap() = Some(Box::new(move || {
                let recorded = session.lock().is_ok_and(|v| v.node(to).is_ok());
                waits
                    .lock()
                    .unwrap()
                    .push((recorded, there.symlink_metadata().is_ok()));
                Err(Errno::EIO)
            }));
            let moved = view.run_move(
                root,
                OsStr::new(from),
                root,
                OsStr::new(to),
                RenameMode::Replace,
                None,
            );
            assert!(matches!(moved, Err(Errno::EIO)), "{from}");
            assert_eq!(*seen.lock().unwrap(), [(true, true)], "{from}");
            assert!(source.symlink_metadata().is_ok(), "{from} stays");
            // The real wait: the move's record durable, then the unlink.
            *view.in_durable.lock().unwrap() = None;
            let durability = Arc::clone(sessions.recording().actor().unwrap().durability());
            let before = durability.appended();
            view.run_move(
                root,
                OsStr::new(from),
                root,
                OsStr::new(again),
                RenameMode::Replace,
                None,
            )
            .unwrap();
            assert!(source.symlink_metadata().is_err(), "{from} is gone");
            assert!(durability.mark() > before, "{from}'s record is durable");
        }
        let v = view.actor().unwrap();
        assert_eq!(v.read("notes.md").unwrap(), b"edited\n");
        assert_eq!(v.readlink("link").unwrap(), b"target");
        assert_eq!(v.readlink("link2").unwrap(), b"target");
    }

    /// A rename's plan follows its source's half and kind and its target's
    /// class; moving a file in replaces the tracked one and marks the opens
    /// of the area's file moved, and moving it out places its bytes and
    /// records its removal.
    #[test]
    fn moves_across_the_halves_follow_the_source_and_the_target_class() {
        let tmp = tempfile::tempdir().unwrap();
        drop(new_actor(tmp.path()));
        let info = tmp.path().join("history.git/info");
        std::fs::create_dir_all(&info).unwrap();
        std::fs::write(info.join("exclude"), "*.log\n").unwrap();
        let recording = Recording::open(tmp.path(), &PodContext::default()).unwrap();
        let mut sessions = Sessions::new(recording);
        let view = view(writing(&mut sessions, "client"));
        let area = view.session.untracked_area().unwrap();
        {
            let mut v = view.actor().unwrap();
            let h = v.write_open("notes.md", Some(ATTRS)).unwrap();
            v.write(h, 0, b"old\n", false).unwrap();
            v.close(h).unwrap();
            v.mkdir("d", ATTRS).unwrap();
        }
        std::fs::write(area.path().join("a.log"), b"new\n").unwrap();
        std::fs::create_dir(area.path().join("u.log")).unwrap();
        let plan = |from: &str, to: &str| {
            let v = view.actor().unwrap();
            view.plan_move(&v, from, false, to, false)
        };
        assert_eq!(plan("notes.md", "x.log"), Ok(Move::Export));
        assert_eq!(plan("notes.md", "y.md"), Ok(Move::Tracked { dir: false }));
        assert_eq!(plan("d", "e"), Ok(Move::Tracked { dir: true }));
        assert_eq!(plan("d", "d.log"), Err(Errno::EXDEV));
        assert_eq!(plan("a.log", "b.log"), Ok(Move::Untracked));
        assert_eq!(plan("a.log", "notes.md"), Ok(Move::Import));
        assert_eq!(plan("u.log", "u"), Err(Errno::EXDEV));
        assert_eq!(plan("missing.log", "m"), Err(Errno::ENOENT));

        // In: the tracked file's bytes are the area file's, which is gone, and
        // an open of it writes no more.
        let fd = view.untracked.open("a.log", libc::O_WRONLY).unwrap();
        let fh = view.keep_untracked(fd, libc::O_WRONLY).unwrap();
        let root = INodeNo(1);
        let (from, to) = (OsStr::new("a.log"), OsStr::new("notes.md"));
        view.run_move(root, from, root, to, RenameMode::Replace, None)
            .unwrap();
        assert_eq!(view.actor().unwrap().read("notes.md").unwrap(), b"new\n");
        assert!(!area.path().join("a.log").exists());
        assert!(view.untracked_fd(FileHandle(fh)).unwrap().unwrap().moved);

        // Out: the area holds the saved bytes, and the tree no longer has it.
        let (from, to) = (OsStr::new("notes.md"), OsStr::new("kept.log"));
        view.run_move(root, from, root, to, RenameMode::Replace, None)
            .unwrap();
        assert_eq!(
            std::fs::read(area.path().join("kept.log")).unwrap(),
            b"new\n"
        );
        assert!(matches!(
            view.actor().unwrap().node("notes.md"),
            Err(Error::NotFound)
        ));
    }

    /// A tracked directory renamed onto a tracked directory that holds
    /// untracked entries answers `ENOTEMPTY`, as Linux does for a directory
    /// whose listing is not empty; an empty container there is replaced.
    #[test]
    fn a_directory_renamed_onto_one_with_untracked_entries_is_not_empty() {
        let tmp = tempfile::tempdir().unwrap();
        drop(new_actor(tmp.path()));
        let info = tmp.path().join("history.git/info");
        std::fs::create_dir_all(&info).unwrap();
        std::fs::write(info.join("exclude"), "*.log\n").unwrap();
        let recording = Recording::open(tmp.path(), &PodContext::default()).unwrap();
        let mut sessions = Sessions::new(recording);
        let view = view(writing(&mut sessions, "client"));
        let area = view.session.untracked_area().unwrap();
        {
            let mut v = view.actor().unwrap();
            for dir in ["d", "e", "f"] {
                v.mkdir(dir, ATTRS).unwrap();
            }
        }
        std::fs::create_dir(area.path().join("e")).unwrap();
        std::fs::write(area.path().join("e/x.log"), b"kept").unwrap();
        std::fs::create_dir(area.path().join("f")).unwrap();
        let root = INodeNo(1);
        let rename = |from: &str, to: &str| {
            view.run_move(
                root,
                OsStr::new(from),
                root,
                OsStr::new(to),
                RenameMode::Replace,
                None,
            )
        };
        assert_eq!(rename("d", "e"), Err(Errno::ENOTEMPTY));
        assert!(area.path().join("e/x.log").exists());
        assert_eq!(rename("d", "f"), Ok(Moved::Done));
    }

    /// New names go where the rules and the built-ins place them.
    #[test]
    fn new_names_go_where_the_rules_place_them() {
        let tmp = tempfile::tempdir().unwrap();
        drop(new_actor(tmp.path()));
        let info = tmp.path().join("history.git/info");
        std::fs::create_dir_all(&info).unwrap();
        std::fs::write(info.join("exclude"), "*.log\n").unwrap();
        std::fs::write(info.join("attributes"), "*.db -agentfs\n").unwrap();
        let recording = Recording::open(tmp.path(), &PodContext::default()).unwrap();
        let mut sessions = Sessions::new(recording);
        let view = view(writing(&mut sessions, "client"));
        let area = view.session.untracked_area().unwrap();
        let v = view.actor().unwrap();
        let half = |path: &str, kind| view.half(&v, path, false, kind).unwrap();
        assert_eq!(half("a.log", NewKind::File), Half::Untracked);
        assert_eq!(half("s.db", NewKind::File), Half::Untracked);
        assert_eq!(half(".git", NewKind::Dir), Half::Untracked);
        assert_eq!(half("notes.md", NewKind::File), Half::Tracked);
        assert_eq!(half("repo", NewKind::Dir), Half::Tracked);
        // Inside a nested repository: the area holds `repo/.git`.
        std::fs::create_dir_all(area.path().join("repo/.git")).unwrap();
        assert_eq!(half("repo/x", NewKind::File), Half::Untracked);
        assert_eq!(
            view.half(&v, "x", true, NewKind::File).unwrap(),
            Half::Untracked
        );
    }

    /// A read-only client's view answers `EROFS` to every write, whatever the
    /// kernel lets through.
    #[test]
    fn a_read_only_view_refuses_writes() {
        let tmp = tempfile::tempdir().unwrap();
        let mut sessions = Sessions::new(new_actor(tmp.path()));
        let id = sessions.open();
        sessions.bind(id, SessionAuthority::Read(TreeId::Root));
        let view = view(sessions.session(id).unwrap());
        let mut volume = view.actor().unwrap();
        for flags in [libc::O_WRONLY, libc::O_RDWR, libc::O_RDONLY] {
            assert_eq!(
                view.open_file(&mut volume, "a", flags, Some(ATTRS)),
                Err(Errno::EROFS)
            );
        }
        assert_eq!(
            volume.anonymous_open(ATTRS).map_err(errno),
            Err(Errno::EROFS)
        );
    }

    /// Set in a worker process: `<state>\n<mount point>`.
    const STALE_WORKER: &str = "AGENTFS_STALE_VIEW_WORKER";
    /// What a worker prints once its view is up and written.
    const STALE_READY: &str = "agentfs-stale-view-ready";

    /// Fails loudly unless this process may mount and stack.
    fn needs_root_and_fuse() {
        // SAFETY: a plain call.
        assert_eq!(unsafe { libc::geteuid() }, 0, "this test needs root");
        assert!(Path::new("/dev/fuse").exists(), "this test needs /dev/fuse");
    }

    /// In a worker: serves the volume at `state` with a writable root view
    /// at the mount point, writes `kept`, says so, and waits to be killed.
    /// Outside one: nothing.
    fn stale_worker() {
        let Ok(spec) = std::env::var(STALE_WORKER) else {
            return;
        };
        let (state, at) = spec.split_once('\n').unwrap();
        let mut sessions =
            Sessions::new(Recording::open(Path::new(state), &PodContext::default()).unwrap());
        let mut host = host(&sessions, Path::new(state));
        let session = writing_id(&mut sessions, "worker");
        let mut binding = binding(session, TreeId::Root);
        binding.grant = Grant::live_read_write(TreeId::Root, Consistency::PerFile);
        host.open(MountPoint(PathBuf::from(at)), binding, OPTIONS)
            .unwrap();
        std::fs::write(Path::new(at).join("kept"), b"kept\n").unwrap();
        println!("{STALE_READY}");
        loop {
            std::thread::park();
        }
    }

    /// Leaves a stale view of the volume at `state` on `at`: a worker
    /// process serves it, and is killed once it said it wrote.
    fn leave_stale_view(test: &str, state: &Path, at: &Path) {
        use std::io::BufRead as _;
        let mut worker = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                test,
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(
                STALE_WORKER,
                format!("{}\n{}", state.display(), at.display()),
            )
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let out = std::io::BufReader::new(worker.stdout.take().unwrap());
        let ready = out
            .lines()
            .map_while(io::Result::ok)
            .any(|l| l.contains(STALE_READY));
        worker.kill().unwrap();
        worker.wait().unwrap();
        assert!(ready, "the worker never served its view");
        assert!(
            matches!(stale::mount_state(at).unwrap(), MountState::Stale { .. }),
            "the killed worker's view is stale"
        );
        let answer = rustix::fs::statfs(at).map(|_| ());
        assert!(
            answer.is_err_and(stale::is_disconnected),
            "the stale view answers as a dead connection: {answer:?}"
        );
    }

    /// A view host restarted after its predecessor died stacks over the
    /// stale view: the file reads through the original path; once the view
    /// ends, no agentfs layer is left there. Without `over_stale` it is
    /// refused.
    #[test]
    #[ignore = "needs root and /dev/fuse: ci/fuse-tests.sh"]
    fn stale_view_is_stacked_over_and_its_layers_detached() {
        stale_worker();
        needs_root_and_fuse();
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let at = tmp.path().join("mnt");
        std::fs::create_dir(&at).unwrap();
        drop(new_named(&state, "test"));
        leave_stale_view(
            "tree_view::tests::stale_view_is_stacked_over_and_its_layers_detached",
            &state,
            &at,
        );

        let mut sessions = Sessions::new(Recording::open(&state, &PodContext::default()).unwrap());
        let (ended, events) = std::sync::mpsc::channel();
        let ended = Mutex::new(ended);
        let mut host = ViewHost::new(
            sessions.clone(),
            &state,
            None,
            Arc::new(move |event| {
                if let HostEvent::ViewEnded(id) = event {
                    let _ = ended.lock().unwrap().send(id);
                }
            }),
        )
        .unwrap();
        let reader = sessions.open();
        sessions.bind(reader, SessionAuthority::Read(TreeId::Root));
        assert_eq!(
            host.open(
                MountPoint(at.clone()),
                binding(reader, TreeId::Root),
                OPTIONS
            ),
            Err(ViewError::Stale {
                found: "agentfs:test".into()
            })
        );
        let id = host
            .open(
                MountPoint(at.clone()),
                binding(reader, TreeId::Root),
                MountOptions {
                    over_stale: true,
                    ..OPTIONS
                },
            )
            .unwrap();
        assert_eq!(std::fs::read(at.join("kept")).unwrap(), b"kept\n");
        assert_eq!(stale::agentfs_layers(&at).unwrap(), 2);
        host.close(id);
        assert_eq!(events.recv().unwrap(), id);
        assert_eq!(stale::agentfs_layers(&at).unwrap(), 0);
        host.wait().unwrap();
    }

    /// A dead layer a crash left under `<state>/stack/<id>` (a stacked view's
    /// private source, mounted and never bound) is detached when the next
    /// view host starts, whichever view ids it opens.
    #[test]
    #[ignore = "needs root and /dev/fuse: ci/fuse-tests.sh"]
    fn stale_view_left_under_the_stack_is_detached_at_start() {
        stale_worker();
        needs_root_and_fuse();
        let tmp = tempfile::tempdir().unwrap();
        let other = tmp.path().join("other");
        let state = tmp.path().join("state");
        drop(new_named(&other, "other"));
        drop(new_named(&state, "test"));
        let source = state.join(STACK).join("2");
        std::fs::create_dir_all(&source).unwrap();
        leave_stale_view(
            "tree_view::tests::stale_view_left_under_the_stack_is_detached_at_start",
            &other,
            &source,
        );
        assert_eq!(stale::agentfs_layers(&source).unwrap(), 1);
        let sessions = Sessions::new(Recording::open(&state, &PodContext::default()).unwrap());
        let host = host(&sessions, &state);
        let layers = stale::agentfs_layers(&source).unwrap();
        stale::detach_stale_layers(&source, stale::STALE_LAYERS).unwrap();
        assert_eq!(layers, 0, "the dead layer under the stack was left");
        assert!(!source.exists(), "the empty stack entry was left");
        host.wait().unwrap();
    }

    /// A stale mount of another volume is never stacked over: refused with
    /// nothing mounted.
    #[test]
    #[ignore = "needs root and /dev/fuse: ci/fuse-tests.sh"]
    fn stale_view_of_another_volume_is_refused() {
        stale_worker();
        needs_root_and_fuse();
        let tmp = tempfile::tempdir().unwrap();
        let other = tmp.path().join("other");
        let at = tmp.path().join("mnt");
        std::fs::create_dir(&at).unwrap();
        drop(new_named(&other, "other"));
        leave_stale_view(
            "tree_view::tests::stale_view_of_another_volume_is_refused",
            &other,
            &at,
        );

        let state = tmp.path().join("state");
        let mut sessions = Sessions::new(new_named(&state, "test"));
        let mut host = host(&sessions, &state);
        let reader = sessions.open();
        sessions.bind(reader, SessionAuthority::Read(TreeId::Root));
        let refused = host.open(
            MountPoint(at.clone()),
            binding(reader, TreeId::Root),
            MountOptions {
                over_stale: true,
                ..OPTIONS
            },
        );
        let layers = stale::agentfs_layers(&at).unwrap();
        stale::detach_stale_layers(&at, stale::STALE_LAYERS).unwrap();
        assert_eq!(
            refused,
            Err(ViewError::Stale {
                found: "agentfs:other".into()
            })
        );
        assert_eq!(layers, 1, "nothing was mounted");
        host.wait().unwrap();
    }
}
