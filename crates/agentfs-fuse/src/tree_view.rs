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
//! module routes each call to one half or the other. A database group's
//! members are files of the area whose changing calls run on their group's
//! worker (`members`; docs/trees.md, "Members and points").

mod answered;
mod members;
mod save_worker;
mod untracked;

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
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
    Closing, Error, FileMap, Node, PathStep, Recording, RenameMode, SavePending, Saved, SetTime,
};
use agentfs_rules::{NewKind, PathFacts};
use answered::Answered;
use fuser::*;
use members::MemberJobs;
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
}

/// Files open across every view of one host: counted at each OPEN that
/// returns a handle and each RELEASE of one (a view that ends with handles
/// left releases them). A moment the count falls to zero is a quiet one: no
/// file of the host is open then, the measure of how often its node could
/// switch to a new release (docs/telemetry.md).
#[derive(Debug, Default)]
pub struct OpenFiles {
    open: AtomicI64,
    quiet: AtomicU64,
}

impl OpenFiles {
    /// A handle returned.
    pub fn open(&self) {
        self.open.fetch_add(1, Ordering::AcqRel);
    }

    /// A handle released; a quiet moment counted when it was the last.
    pub fn release(&self) {
        if self.open.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.quiet.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Files open now.
    pub fn now(&self) -> i64 {
        self.open.load(Ordering::Acquire)
    }

    /// Times the open files fell to zero.
    pub fn quiet(&self) -> u64 {
        self.quiet.load(Ordering::Acquire)
    }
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

/// The views of one served volume, and its metrics worker. The takes that
/// land forks are the service's worker's (`agentfs_service`); the host
/// gives it [`ViewHost::page_dropper`], which drops the kernel's pages of
/// the files a take changed.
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
    metrics: Option<JoinHandle<io::Result<()>>>,
    /// Each view's thread: it joins the view's session, then `ViewEnded`.
    joins: Vec<JoinHandle<()>>,
    /// Files open across every view.
    files: Arc<OpenFiles>,
}

impl ViewHost {
    /// Starts, with `metrics_output`, the metrics worker. `notify` runs on the host's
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
            metrics,
            joins: Vec::new(),
            files: Arc::default(),
        })
    }

    /// Counts the files open across every view it opens from now on in
    /// `files`, shared with its owner's telemetry.
    #[must_use]
    pub fn with_open_files(mut self, files: Arc<OpenFiles>) -> Self {
        self.files = files;
        self
    }

    /// The files open across every view.
    pub fn open_files(&self) -> Arc<OpenFiles> {
        Arc::clone(&self.files)
    }

    /// After every view ended: stops and joins the metrics worker and each
    /// view's thread. Serving ends with an error when the actor stopped (a
    /// failed journal fsync stops it off any view's thread).
    ///
    /// # Errors
    ///
    /// A worker's error or panic; the actor's [`Error::Stopped`].
    pub fn wait(self) -> io::Result<()> {
        self.stop.store(true, Ordering::Release);
        self.sessions.recording().wake_workers();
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

    /// What drops the kernel's pages of the files a take changed, each as
    /// its tree and object number, in every open view of that tree: the
    /// service's take worker calls it at each `TakeEvent::Changed`
    /// (docs/library/service.md, "Reading history and landing forks"),
    /// before the take's `Landed`. A file holds no dirty page then, because
    /// takes wait for write-opens.
    pub fn page_dropper(&self) -> impl Fn(&[(TreeId, u64)]) + Send + Sync + 'static {
        let views = Arc::clone(&self.views);
        move |changed| invalidate_changed(&notifiers(&views), changed)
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
        let members = Arc::new(MemberJobs::default());
        let view = View {
            saves: Arc::clone(&saves),
            members: Arc::clone(&members),
            session,
            handles: Arc::new(Mutex::new(Handles::new(Arc::clone(&self.files)))),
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
                drain_view(&saves, &members);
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

/// What a view's thread waits for once its session ended: every RELEASE
/// was begun, and their saves land and every member call it queued runs
/// before the client's end, which `HostEvent::ViewEnded` leads to.
fn drain_view(saves: &SaveWorker, members: &MemberJobs) {
    saves.drain();
    members.wait();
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
    /// The member calls this view queued on their groups' workers: its end
    /// waits for them.
    members: Arc<MemberJobs>,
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
    /// The host's count of open files: every entry is one.
    files: Arc<OpenFiles>,
}

impl Handles {
    fn new(files: Arc<OpenFiles>) -> Self {
        Self {
            next: 1,
            entries: BTreeMap::new(),
            files,
        }
    }

    /// Keeps `entry` under a new handle, counted open.
    fn add(&mut self, entry: Open) -> u64 {
        let fh = self.next;
        self.next += 1;
        if self.entries.insert(fh, entry).is_none() {
            self.files.open();
        }
        fh
    }

    /// The entry of handle `fh`, taken out and counted released.
    fn take(&mut self, fh: u64) -> Option<Open> {
        let entry = self.entries.remove(&fh);
        if entry.is_some() {
            self.files.release();
        }
        entry
    }
}

impl Drop for Handles {
    /// A view's end releases what it still held.
    fn drop(&mut self) {
        for _ in 0..self.entries.len() {
            self.files.release();
        }
    }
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
    /// A write-open of a database group's member: its descriptor in the
    /// area, read here and written on its group's worker, and the
    /// engine's handle its calls report through (docs/trees.md, "Members
    /// and points").
    Member {
        area: AreaOpen,
        handle: u64,
        /// `O_SYNC` or `O_DSYNC`: each write is synced and reported, and
        /// answered once durable.
        sync: bool,
        /// The name it was opened at: its calls' group once an unlink
        /// while open has left its inode no path.
        name: String,
    },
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
        Open::Read(_) | Open::Untracked(_) | Open::Member { .. } => None,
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
    /// A name of a database group's member, present or free
    /// (`SessionGuard::is_member`): its calls run on the group's worker.
    Member,
}

/// Where a new name goes ([`View::untracked_new`]).
enum New<T> {
    /// Made in the untracked half: its answer.
    Made(Result<T>),
    /// The tracked half's: the caller's gated call.
    Tracked,
    /// A member's name, as a tree path: the caller's member call.
    Member(String),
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
    /// A retry found a member's move: made by the group's call.
    Member {
        from: String,
        to: String,
    },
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
    /// A member onto a member's name: the group's call
    /// (`MemberCall::rename`).
    Member,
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

/// A CREATE's answer from whichever thread the call ends on.
fn answer_created(
    reply: Answered<ReplyCreate>,
) -> impl FnOnce(Result<(u64, FileAttr)>) + Send + 'static {
    move |result| match result {
        Ok((fh, attr)) => reply.created(
            &TTL,
            &attr,
            Generation(0),
            FileHandle(fh),
            FopenFlags::FOPEN_DIRECT_IO,
        ),
        Err(e) => reply.error(e),
    }
}

/// An entry's answer (MKNOD) from whichever thread the call ends on.
fn answer_entry(reply: Answered<ReplyEntry>) -> impl FnOnce(Result<FileAttr>) + Send + 'static {
    move |result| match result {
        Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
        Err(e) => reply.error(e),
    }
}

/// An empty reply's answer from whichever thread the call ends on.
fn answer_unit(reply: Answered<ReplyEmpty>) -> impl FnOnce(Result<()>) + Send + 'static {
    move |result| match result {
        Ok(()) => reply.ok(),
        Err(e) => reply.error(e),
    }
}

/// An FSYNC, FSYNCDIR or `O_SYNC` write answered once its records are durable, from
/// whichever thread the durability wait ends on.
fn answer_empty(reply: Answered<ReplyEmpty>) -> agentfs_engine::tree_actor::Then {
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
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        write_flags: WriteFlags,
        then: Box<dyn FnOnce(Result<u32>) + Send>,
    ) {
        match self.member_fd(fh.0) {
            Ok(Some(_)) => return self.member_write(ino, fh.0, offset, data, write_flags, then),
            Ok(None) => {}
            Err(e) => return then(Err(e)),
        }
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
    /// Where `path`, in a directory untracked or not, lives: a member's
    /// name is a member's, present or free; then a tracked entry wins its
    /// name, then an entry of the area; a new name goes where the rules
    /// place it as a `kind`.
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
        if v.is_member(path) {
            return Ok(Half::Member);
        }
        let tracked = v.node(path).is_ok();
        if !tracked && self.untracked.exists(path)? {
            return Ok(Half::Untracked);
        }
        let facts = PathFacts { parent_untracked };
        Ok(match v.serving(path, kind, facts) {
            Serving::Journal => Half::Tracked,
            // A name of a group that is not adoptable: an untracked file.
            Serving::Untracked | Serving::Reported => Half::Untracked,
        })
    }
    /// A call that makes the name `name` in `parent` as a `kind`: run by
    /// `make` under the actor's lock when it is untracked (never gated);
    /// [`New::Tracked`] for the caller's gated call; [`New::Member`] for a
    /// member's name, which only a regular file may take (`EINVAL` for any
    /// other kind).
    fn untracked_new<T>(
        &self,
        parent: INodeNo,
        name: &OsStr,
        kind: NewKind,
        make: impl FnOnce(&SessionGuard<'_>, &str) -> Result<T>,
    ) -> New<T> {
        let decided = (|| {
            let v = self.actor()?;
            let (dir, up) = self.dir_of(&v, parent)?;
            let path = child_path(&dir, name)?;
            Ok((self.half(&v, &path, up, kind)?, v, path))
        })();
        match decided {
            Err(e) => New::Made(Err(e)),
            Ok((Half::Tracked, _, _)) => New::Tracked,
            Ok((_, v, _)) if !v.writable() => New::Made(Err(Errno::EROFS)),
            Ok((Half::Member, _, path)) if kind == NewKind::File => New::Member(path),
            Ok((Half::Member, _, _)) => New::Made(Err(Errno::EINVAL)),
            Ok((Half::Untracked, v, path)) => New::Made(make(&v, &path)),
        }
    }
    /// The area descriptor of an untracked open or a member's write-open,
    /// for what the view's thread does with it (a read, an fstat); `None`
    /// for a tracked open.
    fn area_fd(&self, fh: FileHandle) -> Result<Option<AreaOpen>> {
        Ok(
            match self.handles()?.entries.get(&fh.0).ok_or(Errno::EBADF)? {
                Open::Untracked(open) | Open::Member { area: open, .. } => Some(open.clone()),
                _ => None,
            },
        )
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
        Ok(self.handles()?.add(Open::Untracked(AreaOpen {
            fd: Arc::new(fd),
            append: flags & libc::O_APPEND != 0,
            moved: false,
        })))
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
                Open::Untracked(_) | Open::Member { .. } => return Err(Errno::EBADF),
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
        let fh = self.handles()?.add(entry);
        Ok((fh, object))
    }
    /// A setattr's changes, in one order: the metadata (one `set_meta`),
    /// the size, then the times (one `set_times`, which builds no commit). A
    /// file no name reaches has no path to record metadata or times at. A
    /// path truncate of a file with a pending save is refused: `changes` is
    /// left holding what is not done, for the caller to retry once that
    /// save has landed. A time set does not wait: a save's landing moves no
    /// time.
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
            v.set_times(&path, times.0, times.1).map_err(errno)?;
        }
        self.attr(v, ino, fh).map(PathStep::Done)
    }
    /// A setattr, answered by `reply`: retried once the pending saves its
    /// path truncate waits for have landed, with what it did
    /// already left out of the retry; `refused` is the retry's first
    /// refusal, None for the first try.
    fn setattr_then(
        &self,
        ino: INodeNo,
        changes: AttrChanges,
        fh: Option<FileHandle>,
        reply: Answered<ReplyAttr>,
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
    /// A member moves only onto a member's name, and only a member moves
    /// there: across forms, `EXDEV`.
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
                (_, Half::Member) => Err(Errno::EXDEV),
            };
        }
        let kind = self.untracked.lookup(from)?.ok_or(Errno::ENOENT)?.kind;
        let member = !from_up && v.is_member(from);
        Ok(match self.half(v, to, to_up, area_kind(kind))? {
            Half::Member if member && kind == FileType::RegularFile => Move::Member,
            _ if member => return Err(Errno::EXDEV),
            Half::Member => return Err(Errno::EXDEV),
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
            Move::Member => Ok(Moved::Member { from, to }),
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
        reply: Answered<ReplyEmpty>,
        refused: Option<SavePending>,
    ) {
        match self.run_move(parent, &names.0, newparent, &names.1, mode, refused) {
            Ok(Moved::Done) => reply.ok(),
            Ok(Moved::Member { from, to }) => {
                self.member_rename(from, to, mode == RenameMode::NoReplace, answer_unit(reply));
            }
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
        reply: Answered<ReplyEmpty>,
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
            self.handles()?.take(fh.0);
            return Ok(());
        }
        // The handles' lock, then the actor's, never both. The close is
        // begun here, under the lock, so this view's later requests find it
        // begun; its save is decided and landed on the view's save worker.
        let entry = self.handles()?.take(fh.0).ok_or(Errno::EBADF)?;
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
    /// A LINK decided, and made when it is the untracked half's: its
    /// entry; `None` for an anonymous tracked file's first name, the
    /// caller's gated call. A member is one name of its group: never linked,
    /// and no link is made at a member's name (`EXDEV`); a named tracked file
    /// `EPERM`; across the halves `EXDEV`.
    fn link_here(&self, ino: INodeNo, parent: INodeNo, name: &OsStr) -> Result<Option<FileAttr>> {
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
            if v.is_member(&from) {
                return Err(Errno::EXDEV);
            }
            return match self.half(&v, &path, up, area_kind(kind))? {
                Half::Untracked => {
                    let meta_of = &mut |dir: &str| v.node(dir).ok().map(|n| n.meta);
                    self.untracked.link(&from, &path, meta_of).map(Some)
                }
                Half::Tracked | Half::Member => Err(Errno::EXDEV),
            };
        }
        let object = ino.0.checked_sub(2).ok_or(Errno::EPERM)?;
        // A tracked file linked onto a member's name crosses forms, as a
        // rename there does, whether or not the file has a name of its own.
        if v.is_member(&path) {
            return Err(Errno::EXDEV);
        }
        // Existing named-object hard links retain fuser's default EPERM.
        if !v.is_anonymous(object).map_err(errno)? {
            return Err(Errno::EPERM);
        }
        match self.half(&v, &path, up, NewKind::File)? {
            Half::Tracked => Ok(None),
            Half::Untracked | Half::Member => Err(Errno::EXDEV),
        }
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
        let (_request, reply) = answered::timed(measured::Op::Lookup, reply);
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
        let (_request, reply) = answered::timed(measured::Op::Getattr, reply);
        if is_untracked(ino) {
            let result = fh.map(|fh| self.area_fd(fh)).transpose().and_then(|fd| {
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
        let (_request, reply) = answered::timed(measured::Op::Open, reply);
        if is_untracked(ino) {
            let changes =
                flags.0 & libc::O_ACCMODE != libc::O_RDONLY || flags.0 & libc::O_TRUNC != 0;
            let opened = |result: Result<u64>| match result {
                Ok(fh) => reply.opened(FileHandle(fh), FopenFlags::FOPEN_DIRECT_IO),
                Err(e) => reply.error(e),
            };
            // A member's write-open is its group's call; its read open is
            // the area's, here.
            let member = (|| {
                let path = self.untracked.path(ino)?;
                let v = self.actor()?;
                if changes && !v.writable() {
                    return Err(Errno::EROFS);
                }
                Ok((changes && v.is_member(&path), path))
            })();
            return match member {
                Err(e) => opened(Err(e)),
                Ok((true, path)) => self.member_open(path, flags.0, opened),
                Ok((false, path)) => opened(
                    self.untracked
                        .open(&path, flags.0)
                        .and_then(|fd| self.keep_untracked(fd, flags.0)),
                ),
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
        let (_request, reply) = answered::timed(measured::Op::Create, reply);
        let owner = (req.uid(), req.gid());
        let untracked = self.untracked_new(parent, name, NewKind::File, |v, path| {
            let meta_of = &mut |dir: &str| v.node(dir).ok().map(|n| n.meta);
            let (fd, attr) = self.untracked.create(path, flags, mode, owner, meta_of)?;
            Ok((self.keep_untracked(fd, flags)?, attr))
        });
        match untracked {
            New::Made(result) => return answer_created(reply)(result),
            New::Member(path) => {
                let owner = FileOwner {
                    uid: owner.0,
                    gid: owner.1,
                };
                return self.member_create(path, flags, mode, owner, answer_created(reply));
            }
            New::Tracked => {}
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
        let (_request, reply) = answered::timed(measured::Op::Create, reply);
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
                    let fh = view.handles()?.add(Open::Write {
                        handle,
                        append: flags & libc::O_APPEND != 0,
                        readable: flags & libc::O_ACCMODE == libc::O_RDWR,
                        sync: sync_flags(flags),
                    });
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
        let (_request, reply) = answered::timed(measured::Op::Read, reply);
        let result = (|| {
            if let Some(open) = self.area_fd(fh)? {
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
                    Open::Write { .. } | Open::Untracked(_) | Open::Member { .. } => {
                        return Err(Errno::EBADF);
                    }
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
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        write_flags: WriteFlags,
        _flags: OpenFlags,
        _owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let (_request, reply) = answered::timed(measured::Op::Write, reply);
        self.write_then(
            ino,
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
        let (_request, reply) = answered::timed(measured::Op::Setattr, reply);
        let changes = AttrChanges {
            mode,
            uid,
            gid,
            size,
            atime,
            mtime,
        };
        if is_untracked(ino) {
            // A member's cut is its group's call, the rest of the setattr
            // with it; without a size it stays here.
            let member = (|| {
                let v = self.actor()?;
                if !v.writable() {
                    return Err(Errno::EROFS);
                }
                if changes.size.is_none() {
                    return Ok(false);
                }
                Ok(match fh {
                    Some(fh) => self.member_fd(fh.0)?.is_some(),
                    None => v.is_member(&self.untracked.path(ino)?),
                })
            })();
            match member {
                Ok(true) => {
                    return self.member_setattr(ino, fh.map(|fh| fh.0), changes, move |attr| {
                        match attr {
                            Ok(attr) => reply.attr(&TTL, &attr),
                            Err(e) => reply.error(e),
                        }
                    });
                }
                Ok(false) => {}
                Err(e) => return reply.error(e),
            }
            let result = (|| {
                let open = fh.map(|fh| self.area_fd(fh)).transpose()?.flatten();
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
        let (_request, reply) = answered::timed(measured::Op::Flush, reply);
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
        ino: INodeNo,
        fh: FileHandle,
        datasync: bool,
        reply: ReplyEmpty,
    ) {
        let (_request, reply) = answered::timed(measured::Op::Fsync, reply);
        match self.member_fd(fh.0) {
            Ok(Some(_)) => return self.member_fsync(ino, fh.0, datasync, answer_unit(reply)),
            Ok(None) => {}
            Err(e) => return reply.error(e),
        }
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
        let (_request, reply) = answered::timed(measured::Op::Fsync, reply);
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
        ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        let (_request, reply) = answered::timed(measured::Op::Release, reply);
        match self.member_fd(fh.0) {
            Ok(Some(_)) => {
                let tree = self.session.tree();
                return self.member_release(ino, fh.0, move |closed| match closed {
                    Ok(()) => reply.ok(),
                    Err(e) => {
                        eprintln!("tree PointFailed: tree={tree} errno={e:?}: a member's close");
                        reply.error(e);
                    }
                });
            }
            Ok(None) => {}
            Err(e) => return reply.error(e),
        }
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
        let (_request, reply) = answered::timed(measured::Op::Other, reply);
        let untracked = self.link_here(ino, parent, name);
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
        let (_request, reply) = answered::timed(measured::Op::Unlink, reply);
        let untracked = (|| {
            let v = self.actor()?;
            let (dir, up) = self.dir_of(&v, parent)?;
            let path = child_path(&dir, name)?;
            if !up && v.node(&path).is_ok() {
                return Ok(New::Tracked);
            }
            if !v.writable() {
                return Err(Errno::EROFS);
            }
            if !up && v.is_member(&path) {
                return Ok(New::Member(path));
            }
            Ok(New::Made(self.untracked.unlink(&path)))
        })();
        match untracked {
            Ok(New::Tracked) => {}
            Ok(New::Made(result)) => return answer_unit(reply)(result),
            Ok(New::Member(path)) => return self.member_unlink(path, answer_unit(reply)),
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
        let (_request, reply) = answered::timed(measured::Op::Other, reply);
        let untracked = self.untracked_new(parent, link_name, NewKind::Symlink, |v, path| {
            let meta_of = &mut |dir: &str| v.node(dir).ok().map(|n| n.meta);
            self.untracked
                .symlink(path, target, (req.uid(), req.gid()), meta_of)
        });
        match untracked {
            New::Made(Ok(attr)) => return reply.entry(&TTL, &attr, Generation(0)),
            New::Made(Err(e)) => return reply.error(e),
            New::Member(_) => return reply.error(Errno::EINVAL),
            New::Tracked => {}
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
        let (_request, reply) = answered::timed(measured::Op::Other, reply);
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
        let (_request, reply) = answered::timed(measured::Op::Other, reply);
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
                New::Made(Ok(attr)) => reply.entry(&TTL, &attr, Generation(0)),
                New::Made(Err(e)) => reply.error(e),
                // A tracked entry holds the name.
                New::Tracked => reply.error(Errno::EEXIST),
                New::Member(_) => reply.error(Errno::EINVAL),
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
        match untracked {
            New::Made(result) => return answer_entry(reply)(result),
            New::Member(path) => {
                let owner = FileOwner {
                    uid: req.uid(),
                    gid: req.gid(),
                };
                return self.member_mknod(path, mode, owner, answer_entry(reply));
            }
            New::Tracked => {}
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
        let (_request, reply) = answered::timed(measured::Op::Other, reply);
        let untracked = self.untracked_new(parent, name, NewKind::Dir, |v, path| {
            if v.node(path).is_ok() {
                return Err(Errno::EEXIST);
            }
            let meta_of = &mut |dir: &str| v.node(dir).ok().map(|n| n.meta);
            self.untracked
                .mkdir(path, mode, (req.uid(), req.gid()), meta_of)
        });
        match untracked {
            New::Made(Ok(attr)) => return reply.entry(&TTL, &attr, Generation(0)),
            New::Made(Err(e)) => return reply.error(e),
            New::Member(_) => return reply.error(Errno::EINVAL),
            New::Tracked => {}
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
        let (_request, reply) = answered::timed(measured::Op::Unlink, reply);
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
        let (_request, reply) = answered::timed(measured::Op::Rename, reply);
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
            Ok((self.plan_move(&v, &from, from_up, &to, to_up)?, from, to))
        })();
        match planned {
            Err(e) => reply.error(e),
            // Not gated: the group's call waits for its group's lag alone.
            Ok((Move::Member, from, to)) => {
                self.member_rename(from, to, mode == RenameMode::NoReplace, answer_unit(reply))
            }
            Ok((Move::Untracked, ..)) => {
                self.rename_then(parent, names, newparent, mode, reply, None);
            }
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
        reply: ReplyDirectory,
    ) {
        let (_request, mut reply) = answered::timed(measured::Op::Readdir, reply);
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
    use agentfs_engine::session::MemberAt;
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
            members: Arc::default(),
            session,
            handles: Arc::new(Mutex::new(Handles::new(Arc::default()))),
            untracked: Arc::new(Untracked::new(area, false)),
            notifier: Arc::default(),
            in_durable: Arc::default(),
        }
    }

    /// Two views of one host count their files together: 2 open, then 0
    /// once both are released, and that fall to zero is one quiet moment; a
    /// view that ends with a file open releases it.
    ///
    /// Mutation: each view counted on its own (`Handles::new` ignoring the
    /// host's count) → red.
    #[test]
    fn open_files_are_counted_across_the_views_of_a_host() {
        let tmp = tempfile::tempdir().unwrap();
        let mut sessions = Sessions::new(new_actor(tmp.path()));
        let files = Arc::new(OpenFiles::default());
        let counted = |label: &str, sessions: &mut Sessions| {
            let mut view = view(writing(sessions, label));
            view.handles = Arc::new(Mutex::new(Handles::new(Arc::clone(&files))));
            view
        };
        let (a, b) = (counted("a", &mut sessions), counted("b", &mut sessions));
        let open = |view: &View, name: &str| {
            let mut v = view.actor().unwrap();
            let (fh, _) = view
                .open_file(&mut v, name, libc::O_WRONLY | libc::O_CREAT, Some(ATTRS))
                .unwrap();
            fh
        };
        let (fa, fb) = (open(&a, "a.txt"), open(&b, "b.txt"));
        assert_eq!((files.now(), files.quiet()), (2, 0));
        a.finish(FileHandle(fa)).unwrap();
        assert_eq!((files.now(), files.quiet()), (1, 0));
        b.finish(FileHandle(fb)).unwrap();
        assert_eq!((files.now(), files.quiet()), (0, 1), "one quiet moment");
        let again = open(&a, "a.txt");
        assert_eq!(files.now(), 1);
        assert!(b.finish(FileHandle(again)).is_err(), "not b's handle");
        assert_eq!(files.now(), 1);
        a.saves.drain();
        b.saves.drain();
        drop((a, b));
        assert_eq!(
            (files.now(), files.quiet()),
            (0, 2),
            "a view's end releases"
        );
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

    /// A time set of a file with a pending save is done at once, and the
    /// save's landing keeps it: a landing moves no time.
    #[test]
    fn a_time_set_of_a_pending_file_is_kept_by_its_landing() {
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
            let PathStep::Done(attr) = view
                .set_attrs(&mut volume, ino, &mut changes, None)
                .unwrap()
            else {
                panic!("the time set waited");
            };
            assert_eq!(attr.mtime, at);
        }
        save.finish().unwrap();
        let volume = view.actor().unwrap();
        assert_eq!(volume.node("a").unwrap().meta.mode.bits(), 0o600);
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
                INodeNo(0),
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
        assert_eq!(half("notes.md", NewKind::File), Half::Tracked);
        // A nested repository is recorded: its `.git` and its files.
        assert_eq!(half(".git", NewKind::Dir), Half::Tracked);
        assert_eq!(half("repo", NewKind::Dir), Half::Tracked);
        assert_eq!(half("repo/.git", NewKind::Dir), Half::Tracked);
        assert_eq!(half("repo/.git/HEAD", NewKind::File), Half::Tracked);
        assert_eq!(half("repo/x", NewKind::File), Half::Tracked);
        // An entry the area already holds keeps its name there.
        std::fs::create_dir_all(area.path().join("old/.git")).unwrap();
        assert_eq!(half("old/.git", NewKind::Dir), Half::Untracked);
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

    /// The rules of the member tests: SQLite groups, and `*.log`
    /// untracked.
    const GROUPS: &str = "*.db* agentfs.commit=fsync agentfs.group=sqlite\n";
    /// A bound on a hang: the tests wait on channels.
    const HANG: Duration = Duration::from_secs(10);

    /// A volume at `dir` with [`GROUPS`] in its rules, opened.
    fn groups_volume(dir: &Path) -> Arc<Recording> {
        drop(new_actor(dir));
        let info = dir.join("history.git/info");
        std::fs::create_dir_all(&info).unwrap();
        std::fs::write(info.join("exclude"), "*.log\n").unwrap();
        std::fs::write(info.join("attributes"), GROUPS).unwrap();
        Recording::open(dir, &PodContext::default()).unwrap()
    }

    /// An answer a view gives from whichever thread its call ends on: the
    /// answer and that thread's name, on a channel.
    #[allow(clippy::type_complexity, reason = "a test's channel")]
    fn answered<T: Send + 'static>() -> (
        impl FnOnce(Result<T>) + Send + 'static,
        std::sync::mpsc::Receiver<(Result<T>, Option<String>)>,
    ) {
        let (tell, heard) = std::sync::mpsc::channel();
        let then = move |result| {
            let thread = std::thread::current().name().map(str::to_owned);
            let _ = tell.send((result, thread));
        };
        (then, heard)
    }

    /// Member `path` made through the view's CREATE: its handle and inode.
    fn made(view: &View, path: &str) -> (u64, INodeNo) {
        let (then, answer) = answered();
        view.member_create(
            path.to_owned(),
            libc::O_RDWR | libc::O_CREAT,
            0o644,
            OWNER,
            then,
        );
        let (fh, attr) = answer.recv_timeout(HANG).unwrap().0.unwrap();
        (fh, attr.ino)
    }

    /// `bytes` written at `at` through member open `fh`.
    fn member_wrote(view: &View, ino: INodeNo, fh: u64, at: u64, bytes: &[u8]) -> Result<u32> {
        let (then, answer) = answered();
        view.write_then(
            ino,
            FileHandle(fh),
            at,
            bytes,
            WriteFlags::empty(),
            Box::new(then),
        );
        answer.recv_timeout(HANG).unwrap().0
    }

    fn member_synced(view: &View, ino: INodeNo, fh: u64) -> Result<()> {
        let (then, answer) = answered();
        view.member_fsync(ino, fh, false, then);
        answer.recv_timeout(HANG).unwrap().0
    }

    fn member_released(view: &View, ino: INodeNo, fh: u64) -> Result<()> {
        let (then, answer) = answered();
        view.member_release(ino, fh, then);
        answer.recv_timeout(HANG).unwrap().0
    }

    /// The root's points once every record is built, newest first.
    fn points(recording: &Recording, dir: &Path) -> Vec<String> {
        recording.settle().unwrap();
        let out = std::process::Command::new("git")
            .env("GIT_DIR", dir.join("history.git"))
            .args(["log", "--format=%H %s", "root"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .filter(|line| line[41..].starts_with("Point by "))
            .map(|line| line[..40].to_owned())
            .collect()
    }

    /// Every piece blob `commit` holds, in path order.
    fn pieces(dir: &Path, commit: &str) -> Vec<Vec<u8>> {
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .env("GIT_DIR", dir.join("history.git"))
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
            out.stdout
        };
        String::from_utf8(git(&["ls-tree", "-r", commit, "pieces/"]))
            .unwrap()
            .lines()
            .map(|line| {
                let oid = line.split_whitespace().nth(2).unwrap().to_owned();
                git(&["cat-file", "blob", &oid])
            })
            .collect()
    }

    /// (9) A member call is queued on its group's worker: while the group
    /// is held, the view's CREATE returns unanswered and the view's other
    /// calls go on; once it is free the call is answered from `tree-group`.
    #[test]
    fn a_member_call_waits_on_its_group_not_on_the_views_thread() {
        let tmp = tempfile::tempdir().unwrap();
        let mut sessions = Sessions::new(groups_volume(tmp.path()));
        let view = view(writing(&mut sessions, "client"));
        let held = view.session.member(MemberAt::Name("s.db")).unwrap();
        let (then, answer) = answered();
        let (returned, came_back) = std::sync::mpsc::channel();
        let caller = view.clone();
        std::thread::spawn(move || {
            caller.member_create(
                "s.db".to_owned(),
                libc::O_RDWR | libc::O_CREAT,
                0o644,
                OWNER,
                then,
            );
            returned.send(()).unwrap();
        });
        came_back
            .recv_timeout(HANG)
            .expect("the view's CREATE returned while its group was held");
        assert!(answer.try_recv().is_err(), "not answered while held");
        // The view's other calls go on meanwhile.
        let mut v = view.actor().unwrap();
        let (fh, _) = view
            .open_file(
                &mut v,
                "notes.md",
                libc::O_WRONLY | libc::O_CREAT,
                Some(ATTRS),
            )
            .unwrap();
        drop(v);
        view.finish(FileHandle(fh)).unwrap();
        drop(held);
        let (made, thread) = answer.recv_timeout(HANG).unwrap();
        assert!(made.is_ok(), "{made:?}");
        assert_eq!(thread.as_deref(), Some("tree-group"));
    }

    /// (10) A member is the untracked area's file, served through its
    /// descriptor and listed from the area, no tracked entry; its fsync is
    /// a point that holds its bytes.
    #[test]
    fn a_member_is_served_from_the_area_and_recorded_at_its_points() {
        let tmp = tempfile::tempdir().unwrap();
        let recording = groups_volume(tmp.path());
        let mut sessions = Sessions::new(Arc::clone(&recording));
        let view = view(writing(&mut sessions, "client"));
        {
            let v = view.actor().unwrap();
            assert_eq!(
                view.half(&v, "s.db", false, NewKind::File),
                Ok(Half::Member)
            );
            assert_eq!(
                view.half(&v, "s.db-wal", false, NewKind::File),
                Ok(Half::Member)
            );
            assert_eq!(
                view.half(&v, "s.db-shm", false, NewKind::File),
                Ok(Half::Untracked)
            );
        }
        let (fh, ino) = made(&view, "s.db");
        assert!(is_untracked(ino), "an area inode");
        assert_eq!(member_wrote(&view, ino, fh, 0, b"hello"), Ok(5));
        assert_eq!(member_synced(&view, ino, fh), Ok(()));
        let synced = points(&recording, tmp.path());
        assert_eq!(synced.len(), 1, "the fsync is a point");
        assert_eq!(pieces(tmp.path(), &synced[0]), [b"hello".to_vec()]);
        let area = view.area_fd(FileHandle(fh)).unwrap().expect("the area's");
        assert_eq!(untracked::read(&area.fd, 0, 64).unwrap(), b"hello");
        let area_dir = view.session.untracked_area().unwrap();
        assert_eq!(
            std::fs::read(area_dir.path().join("s.db")).unwrap(),
            b"hello"
        );
        assert!(
            view.actor().unwrap().node("s.db").is_err(),
            "no tracked entry"
        );
        let listed: Vec<(String, INodeNo)> = view
            .listing(INodeNo(1), 0)
            .unwrap()
            .into_iter()
            .map(|(ino, _, _, name)| (name, ino))
            .filter(|(name, _)| name != "." && name != "..")
            .collect();
        assert_eq!(listed, [("s.db".to_owned(), ino)]);
        assert_eq!(member_released(&view, ino, fh), Ok(()));
        let made = points(&recording, tmp.path());
        assert_eq!(pieces(tmp.path(), &made[0]), [b"hello".to_vec()]);
    }

    /// (11) A member moves only onto a member's name, and only a member
    /// moves there; no member is linked, and no link lands on a member's
    /// name: `EXDEV`, nothing changed. A name of a group that is not
    /// adoptable is untracked, so it is across forms too.
    #[test]
    fn renames_and_links_across_forms_fail_with_exdev() {
        let tmp = tempfile::tempdir().unwrap();
        let mut sessions = Sessions::new(groups_volume(tmp.path()));
        let view = view(writing(&mut sessions, "client"));
        let area = view.session.untracked_area().unwrap().path().to_owned();
        let mut v = view.actor().unwrap();
        let (fh, _) = view
            .open_file(&mut v, "a.txt", libc::O_WRONLY | libc::O_CREAT, Some(ATTRS))
            .unwrap();
        drop(v);
        view.finish(FileHandle(fh)).unwrap();
        std::fs::write(area.join("x.log"), b"log").unwrap();
        // As `*.db -agentfs` once left it: its group is not adoptable.
        std::fs::write(area.join("u.db"), b"untracked").unwrap();
        let (fh, db) = made(&view, "s.db");
        assert_eq!(member_released(&view, db, fh), Ok(()));
        let rename = |from: &str, to: &str| {
            view.run_move(
                INodeNo(1),
                OsStr::new(from),
                INodeNo(1),
                OsStr::new(to),
                RenameMode::Replace,
                None,
            )
        };
        for (from, to) in [
            ("a.txt", "t.db"),
            ("s.db", "b.txt"),
            ("x.log", "t.db"),
            ("s.db", "y.log"),
            ("s.db", "u.db-journal"),
            ("u.db", "t.db"),
        ] {
            assert_eq!(rename(from, to), Err(Errno::EXDEV), "{from} -> {to}");
        }
        let log = view.untracked.lookup("x.log").unwrap().unwrap().ino;
        assert_eq!(
            view.link_here(db, INodeNo(1), OsStr::new("l")),
            Err(Errno::EXDEV)
        );
        assert_eq!(
            view.link_here(log, INodeNo(1), OsStr::new("w.db")),
            Err(Errno::EXDEV)
        );
        // A named tracked file onto a member's name: EXDEV, not the EPERM of
        // a named file's link.
        let a = view.actor().unwrap().node("a.txt").unwrap().number.unwrap() + 2;
        assert_eq!(
            view.link_here(INodeNo(a), INodeNo(1), OsStr::new("s.db-wal")),
            Err(Errno::EXDEV)
        );
        let mut names: Vec<String> = std::fs::read_dir(&area)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["s.db", "u.db", "x.log"], "nothing changed");
        assert!(view.actor().unwrap().node("a.txt").is_ok());
        // A member onto a member's name is the group's own rename.
        assert_eq!(
            rename("s.db", "t.db"),
            Ok(Moved::Member {
                from: "s.db".into(),
                to: "t.db".into()
            })
        );
        let (then, answer) = answered();
        view.member_rename("s.db".into(), "t.db".into(), false, then);
        assert_eq!(answer.recv_timeout(HANG).unwrap().0, Ok(()));
        assert!(area.join("t.db").exists() && !area.join("s.db").exists());
    }

    /// A backing file's number that an unlink freed before the view
    /// forgot its name, given by the area's filesystem to a new file at
    /// another name, is a new inode: one inode is never two files. The
    /// unlinked file's inode keeps its name until the view forgets it, and
    /// that forget leaves the new file's inode. A hard link's second name
    /// is the same inode.
    #[test]
    fn a_reused_file_number_is_a_new_inode() {
        let tmp = tempfile::tempdir().unwrap();
        let mut sessions = Sessions::new(groups_volume(tmp.path()));
        let view = view(writing(&mut sessions, "client"));
        let area = view.session.untracked_area().unwrap().path().to_owned();
        std::fs::create_dir(area.join("a")).unwrap();
        std::fs::create_dir(area.join("b")).unwrap();
        std::fs::write(area.join("a/x.log"), b"x").unwrap();
        let old = view.untracked.lookup("a/x.log").unwrap().unwrap().ino;
        std::fs::hard_link(area.join("a/x.log"), area.join("b/l.log")).unwrap();
        let linked = view.untracked.lookup("b/l.log").unwrap().unwrap().ino;
        assert_eq!(linked, old, "a hard link's second name is its inode");
        std::fs::remove_file(area.join("b/l.log")).unwrap();
        view.untracked.forget("b/l.log");
        let st = rustix::fs::stat(area.join("a/x.log")).unwrap();
        // The engine's unlink, its forget not yet run; the area's next
        // file has the number it freed.
        std::fs::remove_file(area.join("a/x.log")).unwrap();
        std::fs::write(area.join("b/y.log"), b"y").unwrap();
        let new = view.untracked.attr("b/y.log", &st).ino;
        assert_ne!(new, old, "a reused number is a new inode");
        assert_eq!(view.untracked.path(old), Ok("a/x.log".to_owned()));
        view.untracked.forget("a/x.log");
        assert_eq!(view.untracked.path(old), Err(Errno::ENOENT));
        assert_eq!(view.untracked.path(new), Ok("b/y.log".to_owned()));
        assert_eq!(view.untracked.attr("b/y.log", &st).ino, new);
    }

    /// Set in [`member_kill_worker`]'s process: the volume's state area.
    const MEMBER_WORKER: &str = "AGENTFS_TREE_VIEW_MEMBER_WORKER";

    /// In a worker: makes member `s.db` through a view, writes it with no
    /// point, says `ACK`, and waits to be killed. Outside one: nothing.
    #[test]
    fn member_kill_worker() {
        let Ok(state) = std::env::var(MEMBER_WORKER) else {
            return;
        };
        let recording = Recording::open(Path::new(&state), &PodContext::default()).unwrap();
        let mut sessions = Sessions::new(recording);
        let view = view(writing(&mut sessions, "worker"));
        let (fh, ino) = made(&view, "s.db");
        assert_eq!(member_wrote(&view, ino, fh, 0, b"before the kill"), Ok(15));
        println!("ACK");
        std::io::Write::flush(&mut std::io::stdout()).unwrap();
        loop {
            std::thread::park();
        }
    }

    /// (12) A member made through a view and killed before any point is a
    /// member at the next open: routed as one, and in its recovery point.
    #[test]
    fn a_member_made_then_killed_is_reported_after_reopen() {
        use std::io::BufRead as _;
        let tmp = tempfile::tempdir().unwrap();
        drop(groups_volume(tmp.path()));
        let mut worker = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tree_view::tests::member_kill_worker",
                "--nocapture",
            ])
            .env(MEMBER_WORKER, tmp.path())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let out = std::io::BufReader::new(worker.stdout.take().unwrap());
        let acked = out
            .lines()
            .map_while(io::Result::ok)
            .any(|line| line.trim() == "ACK");
        kill_worker(&mut worker, tmp.path());
        assert!(acked, "the worker never made its member");
        let recording = Recording::open(tmp.path(), &PodContext::default()).unwrap();
        let mut sessions = Sessions::new(Arc::clone(&recording));
        let view = view(writing(&mut sessions, "client"));
        {
            let v = view.actor().unwrap();
            assert_eq!(
                view.half(&v, "s.db", false, NewKind::File),
                Ok(Half::Member)
            );
            assert_eq!(
                view.half(&v, "s.db-journal", false, NewKind::File),
                Ok(Half::Member)
            );
        }
        let made = points(&recording, tmp.path());
        assert_eq!(made.len(), 1, "the recovery point");
        assert_eq!(pieces(tmp.path(), &made[0]), [b"before the kill".to_vec()]);
        assert!(recording.actor().unwrap().unadopted().unwrap().is_empty());
    }

    /// Kills `worker`, a process serving the volume at `state`, reaps it,
    /// and returns once the state area's lease is free. Its tree Git
    /// children share the lease and die of their parent-death signal after
    /// it (`agentfs_os::inherited_lock`), so the lease can outlive the
    /// reaped worker: taking it, blocking, is the event that every holder
    /// is gone (`TreeStateArea::wait_for_lease`). Every test here that
    /// kills a worker ends it through this.
    fn kill_worker(worker: &mut std::process::Child, state: &Path) {
        worker.kill().unwrap();
        worker.wait().unwrap();
        agentfs_engine::state_area::TreeStateArea::at(state)
            .wait_for_lease()
            .unwrap();
    }

    /// (13) A view's end waits for every member call it queued: with the
    /// group held, the drain blocks on the call, and returns once the call
    /// has answered.
    #[test]
    fn a_views_end_waits_for_its_member_calls() {
        let tmp = tempfile::tempdir().unwrap();
        let mut sessions = Sessions::new(groups_volume(tmp.path()));
        let view = view(writing(&mut sessions, "client"));
        let (blocks, blocked) = std::sync::mpsc::channel();
        *view.members.blocking.lock().unwrap() = Some(blocks);
        let held = view.session.member(MemberAt::Name("s.db")).unwrap();
        let log = Arc::new(Mutex::new(Vec::new()));
        {
            let log = Arc::clone(&log);
            view.member_create(
                "s.db".to_owned(),
                libc::O_RDWR | libc::O_CREAT,
                0o644,
                OWNER,
                move |made: Result<(u64, FileAttr)>| {
                    log.lock()
                        .unwrap()
                        .push(format!("answered {}", made.is_ok()));
                },
            );
        }
        let drained = {
            let (log, view) = (Arc::clone(&log), view.clone());
            std::thread::spawn(move || {
                drain_view(&view.saves, &view.members);
                log.lock().unwrap().push("drained".to_owned());
            })
        };
        assert_eq!(
            blocked.recv_timeout(HANG),
            Ok(1),
            "the drain waits for the queued call"
        );
        assert!(log.lock().unwrap().is_empty());
        drop(held);
        drained.join().unwrap();
        assert_eq!(*log.lock().unwrap(), ["answered true", "drained"]);
    }

    /// Set in a worker process: `<state>\n<mount point>`.
    const STALE_WORKER: &str = "AGENTFS_STALE_VIEW_WORKER";
    /// What a worker prints once its view is up.
    const STALE_READY: &str = "agentfs-stale-view-ready";

    /// Fails loudly unless this process may mount and stack.
    fn needs_root_and_fuse() {
        // SAFETY: a plain call.
        assert_eq!(unsafe { libc::geteuid() }, 0, "this test needs root");
        assert!(Path::new("/dev/fuse").exists(), "this test needs /dev/fuse");
    }

    /// In a worker: serves the volume at `state` with a writable root view
    /// at the mount point, says so, and waits to be killed. Outside one:
    /// nothing.
    ///
    /// A serving process never holds a file on its own mount: a tree Git
    /// child it forks inherits the open file, and after the kill that
    /// child's close sends a FLUSH that waits forever, on a connection the
    /// child's own inherited `/dev/fuse` keeps alive while it holds the
    /// lease. So the test writes through the view, not the worker.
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
        println!("{STALE_READY}");
        loop {
            std::thread::park();
        }
    }

    /// Leaves a stale view of the volume at `state` on `at`: a worker
    /// process serves it, this process writes `kept` through it, and the
    /// worker is killed. The write is this process's, never the worker's
    /// ([`stale_worker`]). Returns once the volume's lease is free
    /// ([`kill_worker`]).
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
        let wrote = ready.then(|| std::fs::write(at.join("kept"), b"kept\n"));
        kill_worker(&mut worker, state);
        assert!(ready, "the worker never served its view");
        assert!(
            matches!(wrote, Some(Ok(()))),
            "kept was written through the view: {wrote:?}"
        );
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
                let HostEvent::ViewEnded(id) = event;
                let _ = ended.lock().unwrap().send(id);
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
