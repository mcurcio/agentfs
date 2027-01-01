//! The tree actor (git-model §3, §6, §7, §12 and §18; `docs/trees.md`).
//!
//! One exclusively locked actor owns a journal and the saved state the views
//! serve. Every call is appended to the journal before it returns, with no
//! fsync; an fsync, an FSYNCDIR or an `O_SYNC` write makes the records durable
//! by group commit, outside the actor's lock, and a close waits for none
//! ([`Recording`], [`Durability`]). A step's
//! record is the change itself and its commit point: the actor decides,
//! appends and applies it, and runs no git. The builder makes each durable
//! step's commits behind it, and [`History`], the one owner of the Git store,
//! hands out only what is built (docs/trees.md, "History trails the files").

mod apply;
#[cfg(any(test, feature = "test-util"))]
pub mod baseline;
mod call_path;
mod due;
mod groups;
mod history;
mod journal;
mod lay_out;
mod live;
mod meta;
#[cfg(feature = "oracle")]
pub mod oracle;
mod outside;
mod pointers;
mod points;
mod recording;
mod rows;
pub mod stages;
mod store_size;
mod takes;
mod tree;
mod untrack;
mod untracked;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use agentfs_contracts::clients::FileOwner;
use agentfs_contracts::name::WriterLabel;
use agentfs_contracts::pod::{PodContext, WriterAt};
use agentfs_contracts::ports::Found;
use agentfs_contracts::volume::VolumeIdentity;
use git2::Oid;
use serde::Serialize;

use agentfs_contracts::meta::{Kind, Meta, Perm};
use agentfs_contracts::{NotATree, TreeId};
use agentfs_os::file_lock::{FileLock, Mode};
use agentfs_os::fsutil::sync_dir;
use agentfs_os::inherited_lock::InheritedLock;
use agentfs_referee::EventNumber;
pub use apply::{Applied, ApplyPlan, ForkOutcome, PlainFile, PlainSide, PlanError, PlanRefusal};
pub(crate) use call_path::ActorGuard;
pub use call_path::{
    Closing, PathStep, Progress, Recording, SavePending, SaveToDecide, StopFailed, StopReport, Then,
};
pub(crate) use groups::GroupHeld;
use history::builder::{BuildState, Builder, JournalReader, copy_all};
pub use history::built::{
    BuildError, BuiltSnapshot, Checkpointed, Health, History, Lag, TreeLag, WaitError,
};
pub(crate) use history::built::{CarriedPointers, WeakHistory};
use history::built_log::{self, BuiltLog};
pub(crate) use history::clean_packs;
use history::compactor::{COMPACT_FROM, Compactor};
use history::message::Message;
use history::repack::Repacker;
use history::retired::Retired;
use history::upstreams::Upstreams;
use history::verify;
pub use history::verify::{
    Checked, EVIDENCE_REF, Flag, Outcome, UnverifiedCounts, VERIFY_REF, Verdict, Verification,
    VerifyReport, release, verify_flagged,
};
use history::{check_objects, read_trees, refs, sync_marker};
#[cfg_attr(feature = "test-util", visibility::make(pub))]
pub(crate) use journal::compaction::CompactGate;
#[cfg(any(test, feature = "test-util"))]
pub use journal::compaction::{COMPACT_GATE_VAR, ChannelGate, Gap};
pub use live::{LiveOutcome, LivePatch, LiveRows, LiveWrites};
pub use outside::{OutsideChange, OutsideRows, OutsideTaken};

/// The variable a `failpoints` build of the `agentfs` binary reads a
/// volume's group byte trigger from ([`Upkeep::point_after`]), in bytes: the
/// model's replay on mounts sets the model's. Release builds ignore it.
#[cfg(any(test, feature = "test-util"))]
pub const POINT_AFTER_VAR: &str = "AGENTFS_POINT_AFTER";

/// The variable the same builds read a roll-up's fewest packs from
/// ([`Upkeep::repack_from`]): a test that kills or cuts a mount sets a few,
/// so that the repack runs in it. Release builds ignore it.
#[cfg(any(test, feature = "test-util"))]
pub const REPACK_FROM_VAR: &str = "AGENTFS_REPACK_FROM";
use journal::compaction::{Checkpoint, JournalCompaction, Published};
pub use journal::durable::{Durability, DurableError, RecordNo, Recorded};
use journal::segment::SEGMENT_BYTES;
use journal::{
    Change, Entry, Journal, PointerChange, Replay, RowRecord, SaveOutcome, Target, fold,
};
pub use meta::{SetTime, Times};
pub use store_size::StoreSize;
pub use takes::{
    CollisionCounts, Collisions, LiveVerdictCounts, LiveVerdicts, TakeFailureCounts, TakeFailures,
};

/// The histogram diffs this process has run for the line alignments of the
/// volume whose state area is `root`: the tests' count that the stores run
/// the alignments the builder ran before them (docs/library/forms.md).
#[cfg(any(test, feature = "test-util"))]
pub fn alignments(root: &std::path::Path) -> u64 {
    history::ports::alignments(root)
}
use pointers::Pointers;
pub use recording::file_map::FileMapReader;
pub use recording::layout::Fingerprint;
pub use recording::{DirEntry, FileMap, Node, RenameMode};
use recording::{Handle, pages};
pub(crate) use recording::{OpenContent, WriteOpenStart};
use rows::SavedRows;
pub use rows::{Chain, RowDomain, RowEvent, RowWrite};
use stages::Stages;
use tree::SavedTree;
pub use untracked::{AreaWrite, UntrackedArea};

const FORMAT: &str = "agentfs-trees-15\n";

/// The root's head as the bare repository `store` (a volume's `history.git`)
/// built it, read with no lock: `None` before its first build. It trails the
/// journal while history lags.
///
/// # Errors
///
/// [`Error::Git`] for a store libgit2 cannot read.
pub(crate) fn root_built(store: &Path) -> Result<Option<Oid>> {
    history::refs::built_tip(store, &history::refs::head())
}

/// How one open volume keeps its journal, and its groups' byte trigger
/// (docs/library/engine.md, "Git-backed tree views"). Fixed for the life of
/// the open; nothing of it is stored in the state area.
#[derive(Clone)]
pub struct Upkeep {
    /// The next frame starts a new segment once the current one has a record
    /// and the frame would take it past this. Default 64 MiB.
    pub segment_bytes: u64,
    /// The floor of compaction's due length: the journal compacts at a
    /// built event once it is twice its baseline (what its last compaction
    /// left linked at or below its built point, less the frames of opens
    /// saved since; nothing appended after that point), and at least this
    /// long. Default 64 MiB. Unread when `gate` is set.
    pub compact_from: u64,
    /// Parks the compactor at each gap; with one, the compactor compacts at
    /// every built event. Default none.
    pub(crate) gate: Option<Arc<dyn CompactGate>>,
    /// The bytes written to a group's members since its last point past
    /// which the next write's point is due (`agentfs_forms`'s
    /// `POINT_AFTER`, 64 MiB, by default). Another value is a test's
    /// parameter: the model's replay sets its own, scaled down.
    pub point_after: u64,
    /// The fewest packs a roll-up of the history's small packs takes: fewer
    /// wait for more, unless they are 64 MiB together, because each roll-up
    /// writes the index over every object twice, however few it rolls up. Default 50, as git's
    /// `gc.autoPackLimit`. Another value is a test's parameter.
    pub repack_from: usize,
}

impl Default for Upkeep {
    fn default() -> Self {
        Self {
            segment_bytes: SEGMENT_BYTES,
            compact_from: COMPACT_FROM,
            gate: None,
            point_after: agentfs_forms::when::at_points::POINT_AFTER,
            repack_from: history::repack::REPACK_FROM,
        }
    }
}

impl std::fmt::Debug for Upkeep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Upkeep")
            .field("segment_bytes", &self.segment_bytes)
            .field("compact_from", &self.compact_from)
            .field("gate", &self.gate.as_ref().map(|_| ".."))
            .field("point_after", &self.point_after)
            .field("repack_from", &self.repack_from)
            .finish()
    }
}

impl Upkeep {
    /// One frame per segment (`segment_bytes: 1`), `compact_from` as the
    /// default, and `gate`: a compaction at every built event that covers
    /// every segment but the newest. What `AGENTFS_COMPACT_GATE` sets.
    #[cfg(any(test, feature = "test-util"))]
    pub fn gated(gate: Arc<dyn CompactGate>) -> Self {
        Self {
            segment_bytes: 1,
            gate: Some(gate),
            ..Self::default()
        }
    }
}
/// The volume identity file: [`VolumeIdentity`] as JSON, written once by
/// [`TreeActor::create`], read before any write at every open.
const IDENTITY: &str = "volume";
/// The journal's directory of segments (`journal`).
const JOURNAL: &str = "journal";
/// The builder's built log (`history::built_log`).
const BUILT_LOG: &str = "built.log";
const INITIALIZING: &str = "initializing";
/// The state area's lease file, under the state area: an exclusive `flock`
/// held by the serving process and shared with its tree Git children, which
/// outlive a killed holder until their parent-death signal lands.
pub(crate) const LOCK: &str = "actor.lock";

type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Git(#[from] git2::Error),
    #[error(transparent)]
    TreeGit(#[from] crate::tree_git::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Lines(#[from] agentfs_lines::Error),
    /// A call refused while something it must wait for is in flight
    /// (`EBUSY`): never the lease's.
    #[error("tree volume is busy")]
    Busy,
    /// Another process holds the state area's lease (`EBUSY`): only
    /// `lock_area` answers it, so a start's exit 75 always means the lease.
    #[error("the volume is busy: another process holds its state area")]
    LeaseHeld,
    #[error("not a tree state area (or unsupported format)")]
    Format,
    #[error("tree supports git-safe UTF-8 names only")]
    Name,
    #[error("no tree volume here: create it with `agentfs init --volume NAME`")]
    NotCreated,
    #[error("no such tree, file or handle")]
    NotFound,
    #[error("file already exists")]
    Exists,
    #[error("directory not empty")]
    NotEmpty,
    #[error("not a directory")]
    NotADirectory,
    #[error("is a directory")]
    IsADirectory,
    #[error("invalid argument")]
    Invalid,
    #[error("file name too long")]
    NameTooLong,
    /// A write through a session with no writer: a read-only client's, or one
    /// whose client has ended.
    #[error("this view is read-only")]
    ReadOnly,
    #[error("file offset or journal record is too large")]
    TooLarge,
    #[error("journal corruption at byte {0}; operator recovery required")]
    CorruptJournal(usize),
    #[error("actor stopped after a recording/save failure; reopen to recover")]
    Stopped,
    #[error("{name} names lost object {oid}; operator recovery required")]
    MissingObject { name: String, oid: Oid },
    #[error("pointer {name} is not at the value a step expected")]
    PointerMoved { name: String },
    /// A sync met a case the landing rules do not decide: an upstream entry
    /// the fork never had, at `path`, under a directory the fork's undecided
    /// change removed or moved. The sync stays queued until the upstream
    /// decides that change (docs/library/engine.md, "Landing directories,
    /// metadata and links").
    #[error("sync of {path} waits: the fork's undecided change removed its directory")]
    Unruled { path: String },
    /// A take's transition does not apply to its tree's shape (two files on
    /// one object, an entry without its directory): nothing was recorded,
    /// and the entry stays queued (docs/trees.md, "Takes").
    #[error("take of {entry} does not apply to its tree: {source}")]
    TakeDoesNotApply {
        entry: String,
        #[source]
        source: Box<Error>,
    },
    /// A take brings a database to a name whose group the tree keeps
    /// untracked, at `path`: nothing was recorded or placed, and the entry
    /// stays queued until that file is moved away (docs/trees.md, "Members
    /// and points").
    #[error(
        "{path} is an untracked file here, and the change would replace its database: move it out of the tree, and the change lands"
    )]
    GroupTaken { path: String },
    /// A record a landing compares (a file's metadata, a directory's
    /// record) could not be read in `commit`: the error names which, so a
    /// take that fails on it says where (docs/trees.md, "Takes").
    #[error("reading {record} in commit {commit}: {source}")]
    RecordUnread {
        record: String,
        commit: Oid,
        #[source]
        source: Box<Error>,
    },
    #[error(transparent)]
    Durable(#[from] DurableError),
    /// History could not be built through what a reader waited for.
    #[error(transparent)]
    History(#[from] WaitError),
    /// The rules place this name in the untracked area: no tree records it.
    #[error("{path} is not recorded: {reason}")]
    Untracked {
        path: String,
        reason: agentfs_rules::Untracked,
    },
    /// The operator's rule files hold a rule tree volumes do not build: the
    /// volume refuses to open, before anything is written.
    #[error("operator rules: {0}")]
    Rules(#[from] agentfs_rules::RulesError),
    /// A home's tips a cache cannot be laid out from (docs/remotes.md,
    /// "Homes"): nothing is served.
    #[error("the home's tips cannot be laid out: {0}")]
    HomeUnfit(String),
    /// Test builds with the `oracle` feature armed: a streamed decision
    /// disagreed with the judge's whole reading (docs/library/engine.md,
    /// "Test builds").
    #[cfg(feature = "oracle")]
    #[error("the oracle disagrees: {0}")]
    OracleDisagrees(String),
}

/// Why a record was not appended: the journal's append, apart from every
/// other failure a call can meet, so an append's caller handles exactly
/// these. ENOSPC is an [`RecordError::Io`] as any write's errno.
#[derive(Debug, thiserror::Error)]
pub(in crate::tree_actor) enum RecordError {
    #[error("actor stopped after a recording failure")]
    Stopped,
    #[error("journal record too large")]
    TooLarge,
    #[error(transparent)]
    Io(#[from] io::Error),
}

impl From<RecordError> for Error {
    fn from(e: RecordError) -> Self {
        match e {
            RecordError::Stopped => Self::Stopped,
            RecordError::TooLarge => Self::TooLarge,
            RecordError::Io(e) => Self::Io(e),
        }
    }
}

impl From<NotATree> for Error {
    /// Stored text that names no tree (a journal record, a ref, a trailer) is damaged state.
    fn from(_: NotATree) -> Self {
        Self::Format
    }
}

impl From<agentfs_referee::Error> for Error {
    /// The landing rules' failures: malformed history or a broken ancestry is damaged state, a
    /// line map's error stays the line map's.
    fn from(e: agentfs_referee::Error) -> Self {
        match e {
            agentfs_referee::Error::Format | agentfs_referee::Error::Ancestry(_) => Self::Format,
            agentfs_referee::Error::Lines(e) => Self::Lines(e),
        }
    }
}

impl Error {
    /// The errno a file call answers with for this error.
    pub fn errno(&self) -> i32 {
        match self {
            Self::NotFound => libc::ENOENT,
            Self::Exists => libc::EEXIST,
            Self::NotEmpty => libc::ENOTEMPTY,
            Self::NotADirectory => libc::ENOTDIR,
            Self::IsADirectory => libc::EISDIR,
            Self::Invalid => libc::EINVAL,
            Self::NameTooLong => libc::ENAMETOOLONG,
            Self::ReadOnly => libc::EROFS,
            Self::Name => libc::EINVAL,
            Self::TooLarge => libc::EFBIG,
            Self::Busy | Self::LeaseHeld | Self::GroupTaken { .. } => libc::EBUSY,
            Self::Untracked { .. } => libc::EXDEV,
            Self::Rules(_) => libc::EINVAL,
            Self::Durable(e) => e.errno(),
            Self::RecordUnread { source, .. } => source.errno(),
            Self::TreeGit(crate::tree_git::Error::NoSpace(_)) => libc::ENOSPC,
            Self::Io(e)
            | Self::TreeGit(crate::tree_git::Error::Io(e))
            | Self::Lines(agentfs_lines::Error::Io(e)) => e.raw_os_error().unwrap_or(libc::EIO),
            _ => libc::EIO,
        }
    }
}

fn now_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

/// What [`TreeActor::take_next`] did: took one entry, found every entry waiting, or
/// found none queued. Apart from the model's (`agentfs_model::calls::Took`):
/// neither crate depends on the other.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Took {
    Taken,
    Waiting,
    Empty,
}

/// Result of a release or crash-recovered release.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Saved {
    Unchanged,
    /// The save is on record as this step; the builder makes its commit.
    Commit(RecordNo),
    /// An old handle after unlink/rename-over must never reach a replacement.
    OrphanDropped,
}

/// The builder's progress, as metrics report it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct HistoryMetrics {
    /// The built point: the last record whose commits are built.
    pub built_through: u64,
    /// The last record appended.
    pub appended: u64,
    /// The age of the oldest step not yet built, in nanoseconds.
    pub oldest_unbuilt_ns: u64,
    /// The worst tree's lag (the lag gate's estimate), in milliseconds.
    pub lag_ms_max: u64,
    /// `current`, `lagging`, `stalled` or `failed`.
    pub health: String,
    /// Pointers whose value is still a step: set by a step not yet built,
    /// or built and not yet switched to its commit by a switch record. With
    /// `built_through` at `appended` and this at zero, the volume is at
    /// rest: no built event is left to append anything.
    pub pointers_at_steps: u64,
    /// The built point of the last built event history's compactor is done
    /// with: at or past a record, the compaction its build made due, if
    /// any, has ended.
    pub compactor_through: u64,
}

/// Process-local counters for observing save and queue costs. Durations are
/// measurements only and never participate in ordering or conflict decisions.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Metrics {
    pub saves: u64,
    pub save_nanos: u64,
    pub max_save_nanos: u64,
    pub takes: u64,
    pub take_nanos: u64,
    pub max_take_nanos: u64,
    pub landings: u64,
    pub landing_nanos: u64,
    pub syncs: u64,
    pub sync_nanos: u64,
    pub waits: u64,
    pub wait_nanos: u64,
    pub max_wait_nanos: u64,
    pub queued: u64,
    /// Time and Git children by stage, process-wide (see [`stages`]).
    pub stages: Stages,
    /// The journal's bytes now: its segments, its carry files, and unlinked
    /// files a reader still holds; what a held open file keeps from
    /// compaction.
    pub journal_bytes: u64,
    /// Segments compaction has dropped since open.
    pub journal_dropped: u64,
    /// Bytes compaction has copied into carry files since open: live frames
    /// that pinned more dead bytes than their own.
    pub journal_carried_bytes: u64,
    /// History as built behind the call path.
    pub history: HistoryMetrics,
    /// Saves begun and not landed: being decided, queued, or failed and
    /// awaiting a retry (docs/trees.md, "Pending saves").
    pub pending_saves: u64,
    /// The age of the oldest of them, in nanoseconds; 0 with none.
    pub oldest_pending_save_ns: u64,
    /// Saves whose decision or land failed, or that were dropped
    /// unfinished, since open.
    pub failed_saves: u64,
    /// Takes whose decision or land failed since open, each also written as
    /// `tree TakeFailed` (docs/trees.md, "Takes").
    pub failed_takes: u64,
    /// Trees with a queue entry whose last take failed, still queued.
    pub failing_takes: u64,
}

/// A single synchronous actor. Sharing requires a mutex; a second process
/// cannot open this volume. No method exposes its state area to workloads.
pub struct TreeActor {
    /// The volume identity file's content: every commit's `Agentfs-Volume` and
    /// `Agentfs-Volume-Id`.
    identity: VolumeIdentity,
    /// The history service's pod context, carried by its own commits (Root, Sync).
    service: PodContext,
    journal: Journal,
    /// The one owner of the Git store; the builder runs behind it.
    history: History,
    builder: Option<JoinHandle<()>>,
    /// History's compactor, beside the builder; joined before it.
    compactor: Option<Compactor>,
    /// The relocations' generation the actor last moved its positions at
    /// ([`TreeActor::relocate_if_moved`]).
    relocated: u64,
    /// The history's repack task, beside the builder; stopped after it.
    repacker: Option<Repacker>,
    /// The pointers as the journal's records name them. They change only by
    /// an appended record's changes ([`TreeActor::apply_pointers`]): a
    /// step's, or a switch's.
    pointers: Pointers<Target>,
    /// The pointers whose value is a step, each with that step: what
    /// [`TreeActor::switch_built`] passes over, so its pass is bounded by
    /// the pointers not yet switched and never by the volume's pointers.
    at_steps: BTreeMap<String, RecordNo>,
    /// The built point of the last full pass of
    /// [`TreeActor::switch_built`]. None at open, so the first act after a
    /// reopen makes a full pass.
    switched_at: Option<RecordNo>,
    /// Each fork's upstream. The root has none.
    upstreams: Upstreams,
    trees: BTreeMap<TreeId, SavedTree>,
    /// The built point the saved trees rest on ([`SavedTree::rebuilt`]).
    rebuilt: RecordNo,
    /// Each row chain's row, as the journal's records leave them.
    rows: SavedRows,
    /// The tree each queue entry came from: the step's tree that queued it.
    sources: BTreeMap<String, TreeId>,
    handles: BTreeMap<u64, Handle>,
    /// The triggers and each write-open's state: every call asks them
    /// (`due`).
    asking: due::Asking,
    /// Closes that could not save, in arrival order; a step saves them in
    /// close order (`recording::close_rank`). Their handles count as open
    /// until a later step in their tree saves them, or a restart does.
    pending_closes: Vec<u64>,
    next: u64,
    /// The last record's time: what a step just recorded applies its times at.
    last_at_ns: u64,
    stopped: bool,
    metrics: Metrics,
    waiting_since: BTreeMap<String, Instant>,
    /// Failed takes, kept by queue entry, shared with the gauge.
    take_failures: takes::TakeFailures,
    /// The store adapter's half of a live patch's take (ledger R19).
    live: Arc<dyn LiveRows>,
    /// The store adapter's half of a change made outside (ledger R20).
    outside: Arc<dyn OutsideRows>,
    /// Landings that dropped a fork's save, by tree, shared with the gauge.
    collisions: takes::Collisions,
    /// The live patches' verdicts recorded since the volume opened.
    live_verdicts: takes::LiveVerdicts,
    /// The root's live patches' entries a take found on their parent and
    /// left waiting for a write-open (R19.1; `TakeInputs::parent_waits`).
    live_parent_waits: BTreeSet<String>,
    pages: BTreeMap<(TreeId, u64), pages::ObjectPages>,
    /// Objects takes changed since the view last asked (`drain_changed`).
    changed: Vec<(TreeId, u64)>,
    /// Each tree's last head-moving step since open: a fast-forward or a
    /// sync is refused if a head it read moved ([`takes`]).
    heads: BTreeMap<TreeId, RecordNo>,
    /// Each key's last touching step, kept while its tree's queue holds an
    /// entry ([`takes`]).
    touched: takes::Touched,
    /// Each tree's shape and objects as its last take classified them: what
    /// the next take's classification moves forward from ([`takes`]).
    take_objects: takes::TakeObjects,
    /// The operator's rules, read once at open: where each new name lives.
    rules: Arc<agentfs_rules::RuleSet>,
    /// The largest file a tree records, in bytes; none: any size
    /// ([`Recording::set_largest_file`]).
    largest_file: Option<u64>,
    /// Each tree's untracked area and its hold.
    areas: untracked::Areas,
    /// The flagged commits by state, which the alarm's gauge reads.
    verification: Verification,
    /// The state area's lease, which every process the engine starts for
    /// this volume holds ([`InheritedLock::spawn_with`]).
    lease: Arc<InheritedLock>,
    /// `<state>/clean-stop`: written at a stop whose groups' points were
    /// all recorded, removed when the volume opens; its absence at open
    /// makes each group's recovery point.
    clean_stop: PathBuf,
}

/// The file a clean stop of a volume with groups leaves in its state area.
const CLEAN_STOP: &str = "clean-stop";

/// A take's bytes in chunks of at most `journal::TAKE_CHUNK`, recorded before it.
type Chunks<'a> = &'a mut dyn Iterator<Item = io::Result<Vec<u8>>>;

/// A started volume's history and its saved trees (`TreeActor::start_history`).
struct Started {
    history: History,
    builder: JoinHandle<()>,
    /// The built point it started at.
    built: RecordNo,
    /// The saved trees as of the journal's last record.
    trees: BTreeMap<TreeId, SavedTree>,
    /// The rows and queue entries' sources as of the journal's last record.
    rows: SavedRows,
    sources: BTreeMap<String, TreeId>,
    /// The flagged commits by state, as history holds them.
    verification: Verification,
}

/// What a state area holds: reads `format` and `volume` only, takes no lock,
/// writes nothing. An absent or empty directory (its lock file at most), or one
/// a cut-short create left under its `initializing` marker, holds `Nothing`.
///
/// # Errors
///
/// A directory or file that could not be read.
pub(crate) fn inspect(root: &Path) -> io::Result<Found> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Found::Nothing),
        Err(e) => return Err(e),
    };
    let mut names = Vec::new();
    for entry in entries {
        names.push(entry?.file_name());
    }
    if names.iter().all(|name| name == LOCK) || names.iter().any(|name| name == INITIALIZING) {
        return Ok(Found::Nothing);
    }
    match fs::read(root.join("format")) {
        Ok(format) if format == FORMAT.as_bytes() => {}
        Ok(_) => return Ok(Found::Other),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Found::Other),
        Err(e) => return Err(e),
    }
    match fs::read(root.join(IDENTITY)) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes).map_or(Found::Other, Found::Volume)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Found::Other),
        Err(e) => Err(e),
    }
}

/// Whether `root` carries this format's marker, whatever its identity file
/// says: a tree volume, or one whose identity is missing or corrupt. Reads
/// `format` only. `false` where there is no such file or `root` is no
/// directory.
///
/// # Errors
///
/// The marker could not be read for another reason.
pub fn holds_tree_format(root: &Path) -> io::Result<bool> {
    match fs::read(root.join("format")) {
        Ok(format) => Ok(format == FORMAT.as_bytes()),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

/// The identity of the volume at `root`: [`Error::NotCreated`] where there is
/// none, [`Error::Format`] for another format.
fn found_volume(root: &Path) -> Result<VolumeIdentity> {
    match inspect(root)? {
        Found::Nothing => Err(Error::NotCreated),
        Found::Other => Err(Error::Format),
        Found::Volume(identity) => Ok(identity),
    }
}

/// Where the operator's rule files of the tree volume whose state area is
/// `state` live: `<state>/history.git/info`, holding `exclude` and
/// `attributes`, read when the volume opens.
pub fn rules_dir(state: &Path) -> PathBuf {
    state.join("history.git").join("info")
}

/// The operator's rules: `history.git/info/exclude` and
/// `history.git/info/attributes`, a missing file empty, built into the rule
/// set every new name is judged by (docs/trees.md, "Rules and the untracked
/// area").
///
/// # Errors
///
/// [`Error::Io`] for a file that cannot be read, [`Error::Rules`] for a rule
/// tree volumes do not build.
fn read_rules(root: &Path) -> Result<agentfs_rules::RuleSet> {
    let info = rules_dir(root);
    let read = |name: &str| match fs::read(info.join(name)) {
        Ok(bytes) => Ok(bytes),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    };
    let texts = agentfs_rules::RuleTexts {
        exclude: read("exclude")?,
        attributes: read("attributes")?,
    };
    Ok(agentfs_rules::RuleSet::build(&texts)?)
}

/// The state area's exclusive lock: [`Error::LeaseHeld`] while another holds it.
fn lock_area(root: &Path) -> Result<Arc<InheritedLock>> {
    Ok(Arc::new(InheritedLock::new(
        FileLock::try_take(&root.join(LOCK), Mode::Exclusive)?.ok_or(Error::LeaseHeld)?,
    )))
}

/// Writes `bytes` to `name` whole: a temporary file, fsynced, renamed into place.
fn write_durably(root: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    let temporary = root.join(format!("{name}.tmp"));
    fs::write(&temporary, bytes)?;
    File::open(&temporary)?.sync_all()?;
    fs::rename(&temporary, root.join(name))?;
    sync_dir(root)
}

// Only a create deletes, and only under its own marker: a cut one holds
// nothing a call returned for.
fn clear_cut_create(root: &Path) -> io::Result<()> {
    for dir in ["history.git", "trees", JOURNAL] {
        if root.join(dir).exists() {
            fs::remove_dir_all(root.join(dir))?;
        }
    }
    for file in [BUILT_LOG, "format", "format.tmp", IDENTITY, "volume.tmp"] {
        match fs::remove_file(root.join(file)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

/// Each pointer the records name, as built: an oid, or a step's value the
/// built log resolved. [`Error::Format`] for a step value it lacks.
fn resolve_pointers(
    pointers: &Pointers<Target>,
    values: &BTreeMap<(RecordNo, String), Oid>,
) -> Result<Pointers> {
    Ok(Pointers::new(
        pointers
            .iter()
            .map(|(name, target)| {
                let oid = match target {
                    Target::Oid(hex) => Oid::from_str(hex).map_err(|_| Error::Format)?,
                    Target::Step(step) => {
                        *values.get(&(*step, name.clone())).ok_or(Error::Format)?
                    }
                };
                Ok((name.clone(), oid))
            })
            .collect::<Result<_>>()?,
    ))
}

/// Each tree's directory numbers and times and files' times, which history
/// never holds, restored on the trees read from it. [`Error::Format`] for a
/// tree `locals` lacks.
fn restore_locals(
    trees: &mut BTreeMap<TreeId, tree::Tree>,
    locals: &BTreeMap<TreeId, journal::TreeLocals>,
) -> Result<()> {
    for (id, tree) in trees.iter_mut() {
        tree.shape
            .restore_locals(locals.get(id).ok_or(Error::Format)?)?;
    }
    Ok(())
}

/// Queue entries a step adds, each with its source, and removes (`None`).
type SourceChanges = Vec<(String, Option<TreeId>)>;

/// What a step's pointer changes do to the queue entries' sources: each entry
/// it queues came from `tree`, the step's (`Some`), each it removes goes
/// (`None`). [`Error::Format`] for an entry queued by a step of no tree.
fn queue_sources(tree: Option<TreeId>, changes: &[PointerChange]) -> Result<SourceChanges> {
    changes
        .iter()
        .filter(|change| change.name.starts_with(refs::QUEUES))
        .map(|change| match change.new {
            Some(_) => Ok((change.name.clone(), Some(tree.ok_or(Error::Format)?))),
            None => Ok((change.name.clone(), None)),
        })
        .collect()
}

fn apply_sources(sources: &mut BTreeMap<String, TreeId>, changes: SourceChanges) {
    for (name, tree) in changes {
        match tree {
            Some(tree) => sources.insert(name, tree),
            None => sources.remove(&name),
        };
    }
}

impl TreeActor {
    /// Creates a volume in an absent or empty directory (or one a cut-short
    /// create left under its marker): the marker, `volume`, the repository and
    /// its Root commit (writer `agentfs`, `service`'s pod context), the journal,
    /// then `format`; each fsynced, the directory too. The Root commit records
    /// the root directory with `root_owner`, or the process's effective uid and
    /// gid when `None`, mode 0755. Then serves it, as [`TreeActor::open`] does.
    ///
    /// # Errors
    ///
    /// [`Error::Exists`] for any other directory, [`Error::LeaseHeld`] while another
    /// holds the state area, and any failed write.
    #[cfg(any(test, feature = "test-util"))]
    pub fn create(
        root: &Path,
        identity: &VolumeIdentity,
        root_owner: Option<FileOwner>,
        service: &PodContext,
    ) -> Result<Self> {
        Self::create_with(root, identity, root_owner, service, Upkeep::default())
    }

    /// [`TreeActor::create`], served with `upkeep`.
    ///
    /// # Errors
    ///
    /// As [`TreeActor::create`].
    #[cfg_attr(feature = "test-util", visibility::make(pub))]
    pub(crate) fn create_with(
        root: &Path,
        identity: &VolumeIdentity,
        root_owner: Option<FileOwner>,
        service: &PodContext,
        upkeep: Upkeep,
    ) -> Result<Self> {
        agentfs_git::init();
        if !root.exists() {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(root)?;
        }
        let root = root.canonicalize()?;
        let lock = lock_area(&root)?;
        if inspect(&root)? != Found::Nothing {
            return Err(Error::Exists);
        }
        // Never grant another user access to a new state area.
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        let marker = root.join(INITIALIZING);
        if marker.exists() {
            clear_cut_create(&root)?;
        }
        fs::write(&marker, b"")?;
        File::open(&marker)?.sync_all()?;
        sync_dir(&root)?;
        let mut text = serde_json::to_string(identity)?;
        text.push('\n');
        write_durably(&root, IDENTITY, text.as_bytes())?;
        let repo = history::init_store(&root.join("history.git"), Arc::clone(&lock))?;
        repo.write_config(&refs::head(), &BTreeMap::new())?;
        // The root directory, owned as the launcher asked, else by the
        // process that creates the volume.
        let owner = root_owner.unwrap_or_else(|| FileOwner {
            // SAFETY: neither call has preconditions or fails.
            uid: unsafe { libc::geteuid() },
            gid: unsafe { libc::getegid() },
        });
        let root_dir = Meta {
            kind: Kind::Dir,
            mode: Perm::from_mode(0o755),
            uid: owner.uid,
            gid: owner.gid,
        };
        // Every commit with no file names the empty tree.
        repo.write_tree(&[])?;
        let tree = history::format::root_tree(&repo, &root_dir)?;
        let head = repo.write_commit(tree, &[], &Message::Root { service }.render(identity)?)?;
        // Every sync queue entry names this blob.
        repo.write_blob(b"sync")?;
        repo.sync_objects()?;
        Journal::create(
            &root.join(JOURNAL),
            &Checkpoint {
                salt: 0,
                built: RecordNo::ZERO,
                pointers: [(refs::branch(TreeId::Root), head.to_string())]
                    .into_iter()
                    .collect(),
                upstreams: BTreeMap::new(),
                opens: Vec::new(),
                page_saved: Vec::new(),
                page_writes: Vec::new(),
                chunks: Vec::new(),
                point_bytes: Vec::new(),
                groups: Vec::new(),
                objects: BTreeMap::new(),
                locals: [(
                    TreeId::Root.to_string(),
                    journal::TreeLocals {
                        dirs: [(String::new(), (0, Times::at(now_ns())))]
                            .into_iter()
                            .collect(),
                        files: BTreeMap::new(),
                        forms: BTreeMap::new(),
                    },
                )]
                .into_iter()
                .collect(),
                step_heads: BTreeMap::new(),
                carried: Vec::new(),
            },
        )?;
        drop(repo);
        agentfs_failpoints::hit("tree.init_before_format")?;
        write_durably(&root, "format", FORMAT.as_bytes())?;
        fs::remove_file(&marker)?;
        sync_dir(&root)?;
        Self::serve(root, lock, identity.clone(), service.clone(), upkeep)
    }

    /// Recovers a volume and serves it. Reads `format` and `volume` before any
    /// write. Recovery serves the trees as built with every later record
    /// replayed on them, never waiting for history (the builder catches up
    /// behind); then closes every abandoned write-open exactly once, as its
    /// own writer with its journaled pod context, in close order (those
    /// whose close began in the order of their close records, then the rest
    /// in open order), and makes every record
    /// durable. `service` is carried by the Sync commits this run writes. It
    /// takes no queue entries: the view's worker or a caller runs
    /// [`TreeActor::progress`].
    ///
    /// # Errors
    ///
    /// [`Error::NotCreated`] where no volume was created; [`Error::Format`] for
    /// a state area that is not this format (an older format included), or
    /// whose journal names a tree that is no [`TreeId`], has no root, gives the
    /// root an upstream or a fork an upstream that is no tree;
    /// [`Error::CorruptJournal`] and [`Error::MissingObject`] when the journal
    /// or a pointer's objects are damaged (docs/runbooks/recording-failures.md),
    /// [`Error::History`] when history cannot be built, and any failure of a
    /// recovery close.
    #[cfg(any(test, feature = "test-util"))]
    pub fn open(root: &Path, service: &PodContext) -> Result<Self> {
        Self::open_with(root, service, Upkeep::default())
    }

    /// [`TreeActor::open`], served with `upkeep`.
    ///
    /// # Errors
    ///
    /// As [`TreeActor::open`].
    #[cfg_attr(feature = "test-util", visibility::make(pub))]
    pub(crate) fn open_with(root: &Path, service: &PodContext, upkeep: Upkeep) -> Result<Self> {
        found_volume(root)?;
        agentfs_git::init();
        let root = root.canonicalize()?;
        let lock = lock_area(&root)?;
        // Again under the lock: a create may have been cut short since.
        let identity = found_volume(&root)?;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        Self::serve(root, lock, identity, service.clone(), upkeep)
    }

    /// The volume identity file's content.
    pub fn identity(&self) -> &VolumeIdentity {
        &self.identity
    }

    /// `agentfs`, with the history service's pod context: the writer of a fork
    /// step, a sync and the Root commit.
    fn agentfs(&self) -> WriterAt {
        WriterAt {
            writer: WriterLabel::agentfs(),
            at: self.service.clone(),
        }
    }

    /// Starts History and the builder at the built point the built log and the
    /// journal's checkpoint name, with every copy (refs, `config`, checkouts)
    /// rebuilt from it. Returns the saved trees as of the journal's last
    /// record: the built trees with every later record replayed.
    #[allow(
        clippy::too_many_arguments,
        reason = "what a start reads, passed through"
    )]
    fn start_history(
        root: &Path,
        lock: &Arc<InheritedLock>,
        frames: &[journal::Frame],
        opened: &Published,
        (built_log, entries): (BuiltLog, Vec<built_log::BuiltEntry>),
        durability: &Arc<Durability>,
        salt: u32,
        identity: &VolumeIdentity,
        service: &PodContext,
    ) -> Result<Started> {
        let git_dir = root.join("history.git");
        agentfs_git::stale_locks::remove_stale_locks(&git_dir)?;
        clean_packs(&git_dir)?;
        history::settle_commit_graph(&git_dir);
        let repo = history::open_store(&git_dir, Arc::clone(lock))?;
        // Before any git command: an empty config silently loses core.fsync,
        // and an empty HEAD is "not a git repository".
        repo.write_config(&refs::head(), &BTreeMap::new())?;
        let folded_built = opened.built();
        let built = folded_built.max(built_log::built_through(&entries));
        let values = built_log::values(&entries)?;
        let upto = frames
            .iter()
            .position(|(record, _)| record.seq > built)
            .unwrap_or(frames.len());
        let at_built = fold(&frames[..upto])?;
        let pointers = resolve_pointers(&at_built.pointers, &values)?;
        check_objects(&repo, &pointers)?;
        // Object numbers, directory numbers and times as of the built point:
        // the checkpoint's, moved by what each batch built after it moved, as
        // its built-log entry says. No tree is read for them.
        let (objects, locals) = if built > folded_built {
            let checkpoint = fold(&frames[..1])?;
            let (mut objects, mut locals) = (checkpoint.objects, checkpoint.locals);
            for entry in entries.iter().filter(|entry| entry.through > folded_built) {
                for moved in &entry.moved {
                    moved.apply(&mut objects, &mut locals)?;
                }
            }
            (objects, locals)
        } else {
            (at_built.objects.clone(), at_built.locals.clone())
        };
        let objects: history::built::BuiltObjects = objects.into_iter().collect();
        let checked_out = copy_all(&repo, root, &pointers, &at_built.upstreams)?;
        let bases = root.join(history::BASES);
        recording::file_map::clear_bases(&bases)?;
        // Each file reads from its checkout as built: a map of no frame.
        let mut trees = read_trees(&repo, &pointers, &objects, |tree, _, path| {
            let at = history::checkout_path(root, tree, path);
            let len = fs::metadata(&at)?.len();
            if len == 0 {
                let mut map = FileMap::empty();
                map.saved_at(built);
                return Ok(map.into());
            }
            let base = recording::file_map::BaseFile::open(&bases, &at, built, None)?;
            Ok(FileMap::of_base(base, len).into())
        })?;
        restore_locals(&mut trees, &locals)?;
        at_built
            .upstreams
            .check_recovered(|fork| trees.contains_key(&fork))?;
        let (owners, flagged) = history::owners(&repo, &pointers)?;
        let verification = Self::check_flags_at_start(&repo, &flagged, service);
        // The saved state: the built trees with every record after the built
        // point replayed on them, as the actor applied it at the call. Open
        // never waits for the builder, which starts from the same trees.
        let saved = trees
            .iter()
            .map(|(tree, t)| (*tree, SavedTree::of(t)))
            .collect();
        let mut replay = Replay::new(
            saved,
            &at_built.opens,
            at_built.page_writes.clone(),
            at_built.bytes.clone(),
        )?;
        for (record, tail) in &frames[upto..] {
            replay.apply(record, tail)?;
        }
        let (rows, sources) =
            Self::rows_and_sources(&repo, &pointers, &at_built.upstreams, &frames[upto..])?;
        let heads = values
            .iter()
            .filter(|((_, name), _)| {
                name.starts_with("refs/heads/") || name.starts_with(refs::QUEUES)
            })
            .map(|((step, _), oid)| (*step, *oid))
            .collect();
        let state = BuildState::at(
            trees,
            &pointers,
            at_built.upstreams.clone(),
            &at_built.opens,
            at_built.page_writes.clone(),
            (at_built.bytes.clone(), &at_built.points),
            &owners,
            heads,
        )?;
        let history = History::new(repo, built, pointers.clone(), owners, objects, opened)?;
        // The steps replayed past the built point are the builder's to build,
        // and the lag gate's to count, as at their call.
        for (record, _) in &frames[upto..] {
            if let Entry::Step { change, .. } = &record.entry {
                history.appended_step(
                    record.seq,
                    change.build_cost()?,
                    change.saved_open(),
                    change.group().map(str::to_owned),
                );
            }
        }
        // A switch record past the last step is no step: the builder is
        // asked through it, as the actor asked when it appended it.
        if let Some((record, _)) = frames[upto..].last()
            && matches!(record.entry, Entry::Switch { .. })
        {
            history.want_through(record.seq);
        }
        let builder = Builder {
            state,
            reader: JournalReader::open(Arc::clone(durability), salt, built)?,
            history: history.clone(),
            durability: Arc::clone(durability),
            built_log,
            root: root.to_owned(),
            identity: identity.clone(),
            service: service.clone(),
            copied: pointers,
            checked_out,
            stale: false,
            verification: verification.clone(),
        };
        let owner = agentfs_failpoints::owner();
        let handle = std::thread::Builder::new()
            .name("tree-builder".into())
            .spawn(move || {
                agentfs_failpoints::adopt(owner);
                let history = builder.history.clone();
                builder.run();
                history.builder_gone();
            })?;
        Ok(Started {
            history,
            builder: handle,
            built,
            trees: replay.trees,
            rows,
            sources,
            verification,
        })
    }

    /// The flagged commits' counts, from history: before the builder
    /// starts, under the volume's lock, each standing flag this release has
    /// not judged is checked again ([`verify::check_flags`]), its verdict
    /// committed with the service's identity now. A failure of the check is
    /// logged and never stops the start.
    fn check_flags_at_start(
        repo: &crate::tree_git::TreeGit,
        flagged: &[verify::Unverified],
        service: &PodContext,
    ) -> Verification {
        let verification = Verification::default();
        if flagged.is_empty() {
            return verification;
        }
        if let Some(release) = verify::release() {
            let checked = verify::verdict_committer(service).and_then(|committer| {
                verify::check_flags(repo, flagged, Some(release), &committer)
            });
            if let Err(e) = checked {
                eprintln!(
                    "tree HistoryVerifyFailed: the check of flagged saves at start: {e}; their \
                     flags stand (docs/runbooks/recording-failures.md)"
                );
            }
        }
        let commits: Vec<Oid> = flagged.iter().map(|flag| flag.commit).collect();
        verification.set(verify::Notes::read(repo).counts(&commits));
        verification
    }

    /// The rows and the queue entries' sources as of the journal's last
    /// record: each built chain's `row.json` and each built entry's tree (a
    /// landing's `Agentfs-Tree`; a sync's, its queue's upstream), then the
    /// steps after the built point replayed on them.
    fn rows_and_sources(
        repo: &crate::tree_git::TreeGit,
        built: &Pointers,
        upstreams: &Upstreams,
        after: &[journal::Frame],
    ) -> Result<(SavedRows, BTreeMap<String, TreeId>)> {
        let mut rows = SavedRows::default();
        for (name, tip) in built.under(refs::ROWS) {
            let chain = refs::chain_of_row(&name).ok_or(Error::Format)?;
            rows.insert(chain, history::format::read_row(repo, tip)?);
            if let Some((kind, at)) = history::message::row_event(&repo.read_commit(tip)?.message)?
            {
                rows.insert_event(chain, rows::LastEvent { kind, at });
            }
        }
        let sync = sync_marker();
        let mut sources = BTreeMap::new();
        for (name, oid) in built.under(refs::QUEUES) {
            let source = if oid == sync {
                let tree = refs::tree_of_queue_entry(&name).ok_or(Error::Format)?;
                upstreams.upstream_of(tree).ok_or(Error::Format)?
            } else {
                history::message::tree_of(&repo.read_commit(oid)?.message)?.ok_or(Error::Format)?
            };
            sources.insert(name, source);
        }
        for (record, _) in after {
            if let Entry::Step {
                change,
                pointers,
                rows: written,
                ..
            } = &record.entry
            {
                rows.apply(written)?;
                let source = change.source(record.seq.get())?;
                apply_sources(&mut sources, queue_sources(source, pointers)?);
            }
        }
        Ok((rows, sources))
    }

    /// Recovers the locked state area of a volume of this format.
    fn serve(
        root: PathBuf,
        lock: Arc<InheritedLock>,
        identity: VolumeIdentity,
        service: PodContext,
        upkeep: Upkeep,
    ) -> Result<Self> {
        // Before anything is written: a rule that is not built refuses the
        // volume (`Error::Rules`, carried by Volume as `RulesRefused`).
        let rules = Arc::new(read_rules(&root)?);
        let (built_log, entries) = BuiltLog::open(&root.join(BUILT_LOG))?;
        let (journal, frames, opened) = Journal::open_with(
            &root.join(JOURNAL),
            built_log::built_through(&entries),
            upkeep.segment_bytes,
        )?;
        let folded = fold(&frames)?;
        let Started {
            history,
            builder,
            built,
            trees,
            rows,
            sources,
            verification,
        } = Self::start_history(
            &root,
            &lock,
            &frames,
            &opened,
            (built_log, entries),
            journal.durability(),
            journal.salt(),
            &identity,
            &service,
        )?;
        drop(frames);
        let mut volume = Self {
            identity,
            service,
            journal,
            history,
            builder: Some(builder),
            compactor: None,
            relocated: 0,
            repacker: None,
            at_steps: folded
                .pointers
                .iter()
                .filter_map(|(name, target)| match target {
                    Target::Step(step) => Some((name.clone(), *step)),
                    Target::Oid(_) => None,
                })
                .collect(),
            switched_at: None,
            // As the records name them: a step not yet built by its number.
            pointers: folded.pointers,
            upstreams: folded.upstreams,
            trees,
            rebuilt: built,
            rows,
            sources,
            handles: BTreeMap::new(),
            asking: due::Asking::with_point_after(upkeep.point_after),
            pending_closes: Vec::new(),
            // Never a built record's: a journal that ends before the built
            // log is corrupt (`Journal::open`).
            next: folded.next_seq.max(built.get().saturating_add(1)),
            last_at_ns: 0,
            stopped: false,
            metrics: Metrics::default(),
            waiting_since: BTreeMap::new(),
            take_failures: takes::TakeFailures::default(),
            live: crate::store::live_rows(),
            outside: crate::store::outside_rows(),
            collisions: takes::Collisions::default(),
            live_verdicts: takes::LiveVerdicts::default(),
            live_parent_waits: BTreeSet::new(),
            pages: BTreeMap::new(),
            changed: Vec::new(),
            heads: BTreeMap::new(),
            touched: BTreeMap::new(),
            take_objects: BTreeMap::new(),
            rules,
            largest_file: None,
            areas: untracked::Areas::new(&root),
            verification,
            lease: Arc::clone(&lock),
            clean_stop: root.join(CLEAN_STOP),
        };
        // After the builder, and once the volume stops it on any error below.
        volume.compactor = Some(Compactor::start(
            volume.history.clone(),
            JournalCompaction::new(
                root.join(JOURNAL),
                Arc::clone(volume.journal.durability()),
                upkeep.gate,
            ),
            upkeep.compact_from,
        )?);
        volume.repacker = Some(Repacker::start(
            volume.history.clone(),
            root.join("history.git"),
            lock,
            upkeep.repack_from,
        )?);
        volume.areas.sweep(&volume.trees())?;
        let recovering = !folded.opens.is_empty();
        // Points a kill cut short: no step reads their batches.
        volume
            .asking
            .lost_at_open(folded.points.iter().map(|(point, _, _)| *point));
        // Groups adopted whole and not yet pointed: known before any call.
        // One of a tree the journal no longer has cannot come from a good
        // journal: a fork's drop takes its groups with it.
        if folded
            .groups
            .keys()
            .any(|(tree, _)| !volume.trees.contains_key(tree))
        {
            return Err(Error::Format);
        }
        volume.asking.adopted_at_open(folded.groups);
        for (handle, open) in folded.opens {
            let (tree, object) = (open.open.tree, open.open.object);
            volume.handles.insert(handle, Handle::recovered(open));
            volume.pages_opened(tree, object);
        }
        let mut page_writes = folded.page_writes;
        let saved = folded.saved_through;
        let page_files: BTreeSet<(TreeId, u64)> =
            page_writes.keys().chain(saved.keys()).cloned().collect();
        for key in page_files {
            let writes = page_writes.remove(&key).unwrap_or_default();
            let saved_through = saved.get(&key).copied().unwrap_or(0);
            volume.pages_restore(key.0, key.1, writes, saved_through);
        }
        // In close order: the closes a client began, in their close
        // records' order, then the rest in open order, each given its close
        // record by its recovery close, as a client's end gives them.
        let mut abandoned: Vec<_> = volume
            .handles
            .iter()
            .map(|(handle, h)| recording::close_rank(*handle, h, &volume.pending_closes))
            .collect();
        abandoned.sort_unstable();
        // A take's members a stop left unplaced: laid out from history
        // first, so no close or recovery point records them as they were.
        volume.relay_placings()?;
        // Write-opens the journal left: the stop before was not clean.
        if recovering {
            volume.on_recovering()?;
        }
        for (_, _, _, handle) in abandoned {
            volume.close(handle)?;
        }
        // Each group a stop did not end cleanly is recorded whole.
        volume.recover_groups()?;
        // Tracked paths the rules now never record leave history.
        volume.untrack_never_recorded()?;
        // Untracked paths the rules would now record stay untracked, said.
        for (tree, path) in volume.unadopted()? {
            match volume.member_of(tree, &path) {
                Ok((group, ..)) => eprintln!(
                    "tree Unadopted: tree={tree} path={path}: a name of group {} that is not adopted: its new names stay untracked; move every file of the group out of the tree and back in to adopt it whole",
                    group.0
                ),
                Err(_) => eprintln!(
                    "tree Unadopted: tree={tree} path={path}: the rules would record a new name here; this existing file stays untracked"
                ),
            }
        }
        volume.metrics.queued = volume.pointers.under(refs::QUEUES).len() as u64;
        // Open never compacts: History has no trees at its built point until
        // the builder's first built event, and the compactor compacts there,
        // once due. Every recovered record durable before anything is
        // served: a kill keeps the kernel's frames, a power cut after it
        // would not.
        volume.durability().make_all_durable()?;
        Ok(volume)
    }

    /// The operator's rules, read when the volume opened.
    pub fn rules(&self) -> &Arc<agentfs_rules::RuleSet> {
        &self.rules
    }

    /// The state area's lease, which every git child of the volume holds.
    fn lease(&self) -> &Arc<InheritedLock> {
        &self.lease
    }

    /// `tree`'s untracked area, made if it has none.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] for no such tree; [`Error::Io`].
    pub fn untracked_area(&self, tree: TreeId) -> Result<UntrackedArea> {
        self.tree(tree)?;
        Ok(self.areas.open(tree)?)
    }

    /// Every tree: the root first, then the forks by number.
    pub fn trees(&self) -> Vec<TreeId> {
        self.trees.keys().copied().collect()
    }

    fn upstream_of(&self, tree: TreeId) -> Option<TreeId> {
        self.upstreams.upstream_of(tree)
    }

    /// Snapshot measurements without exposing them through a workload view.
    pub fn metrics(&self) -> Metrics {
        let mut metrics = self.metrics.clone();
        metrics.stages = Stages::current();
        let durability = self.journal.durability();
        metrics.journal_bytes = durability.len();
        metrics.journal_dropped = durability.removed();
        metrics.journal_carried_bytes = durability.carried();
        for since in self.waiting_since.values() {
            let nanos = u64::try_from(since.elapsed().as_nanos()).unwrap_or(u64::MAX);
            metrics.wait_nanos = metrics.wait_nanos.saturating_add(nanos);
            metrics.max_wait_nanos = metrics.max_wait_nanos.max(nanos);
        }
        let lag = self.history.lag();
        metrics.history = HistoryMetrics {
            built_through: self.history.built_through().get(),
            appended: self.durability().appended().get(),
            oldest_unbuilt_ns: lag
                .oldest_unbuilt
                .map_or(0, |age| u64::try_from(age.as_nanos()).unwrap_or(u64::MAX)),
            lag_ms_max: lag
                .trees
                .first()
                .map_or(0, |worst| (worst.seconds * 1000.0) as u64),
            health: match lag.health {
                Health::Failed(_) => "failed",
                Health::Current => "current",
                Health::Lagging => "lagging",
                Health::Stalled => "stalled",
            }
            .to_owned(),
            pointers_at_steps: self.at_steps.len() as u64,
            compactor_through: self.history.compactor_through().get(),
        };
        let takes = self.take_failures.counts();
        metrics.failed_takes = takes.failed;
        metrics.failing_takes = takes.failing;
        let pending: Vec<_> = self
            .handles
            .iter()
            .filter(|(handle, h)| h.closing || self.pending_closes.contains(handle))
            .map(|(_, h)| h.pending_since)
            .collect();
        metrics.pending_saves = pending.len() as u64;
        metrics.oldest_pending_save_ns = pending
            .iter()
            .flatten()
            .map(|since| {
                u64::try_from(since.elapsed().as_nanos())
                    .unwrap_or(u64::MAX)
                    .max(1)
            })
            .max()
            .unwrap_or(0);
        metrics
    }

    /// A failed actor must not keep answering reads from stale state: it
    /// stopped, its journal file is unknown, or a journal fsync failed.
    pub fn is_stopped(&self) -> bool {
        self.stopped || self.journal.unknown() || self.journal.durability().has_failed()
    }

    /// [`Recording::kill`]: stopped, so the shutdown asks no trigger and
    /// marks no clean stop.
    #[cfg(any(test, feature = "test-util"))]
    pub(in crate::tree_actor) fn kill(&mut self) {
        self.stopped = true;
    }

    /// The journal's group commit: what [`Recording`] waits on, outside the
    /// actor's lock. Waiting on it with the actor locked holds every call.
    pub fn durability(&self) -> &Arc<Durability> {
        self.journal.durability()
    }

    /// History, the one owner of the Git store.
    pub fn history(&self) -> &History {
        &self.history
    }

    /// Waits until every record appended so far is built: what a test, the
    /// CLI or a replay calls before it reads history.
    ///
    /// # Errors
    ///
    /// [`Error::History`] when the builder failed or stopped first.
    pub fn settle(&self) -> Result<RecordNo> {
        Ok(self.history.wait_built(self.durability().appended())?)
    }

    /// The tree's head as built, once every record appended so far is built.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] for no such tree, and as [`TreeActor::settle`].
    pub fn head(&self, tree: TreeId) -> Result<Oid> {
        self.tree(tree)?;
        self.settle()?;
        self.history.snapshot().head(tree).ok_or(Error::NotFound)
    }

    /// One step: a fork of `upstream` at its saved head, and the rows `rows`
    /// builds for it, given the fork and the step's number (which is the
    /// fork's). Fork ids are never reused. Its writer is `agentfs` with the
    /// service's pod context. The store adapter's alone (clippy.toml).
    ///
    /// Before the step, the fork's untracked area is published as a copy of
    /// its upstream's, taken while the upstream's untracked changes are held
    /// (docs/trees.md, "Rules and the untracked area"): a fork on record has
    /// its whole copy, and a copy no fork owns is removed at the next open.
    /// Before both, each group of the upstream with a change since its last
    /// point, and no `-journal` in use, makes its point (R16.4), copied here:
    /// the caller holds every group's gate of the upstream
    /// ([`Recording::actor_holding_groups`]), so no member call runs.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] for an upstream that is no tree, and for a fork:
    /// forks are made of the root only (recovery refuses a fork of a fork);
    /// `rows`' own error; a failed copy or record, which changes nothing.
    #[cfg_attr(feature = "test-util", visibility::make(pub))]
    pub(crate) fn fork_with<F>(&mut self, upstream: TreeId, rows: F) -> Result<TreeId>
    where
        F: FnOnce(TreeId, RecordNo) -> Result<Vec<RowWrite>>,
    {
        self.fork_from(upstream, None, rows)
    }

    /// Tests: the longest journal record head (its JSON, no tail) appended
    /// since the last call; the next call starts over. What the landing's
    /// allocator test compares a landing's memory with.
    #[cfg_attr(feature = "test-util", visibility::make(pub))]
    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn take_largest_head(&mut self) -> u64 {
        self.journal.take_largest_head()
    }

    /// One step: a fork of the root whose branch starts at `base`, a commit
    /// the caller found on the root's line, its tree read as a take of
    /// `base` reads it (the same object numbers and line versions), and the
    /// rows `rows` builds, as [`TreeActor::fork_with`]. Its writer is
    /// `agentfs`. The store adapter's alone (clippy.toml).
    ///
    /// # Errors
    ///
    /// As [`TreeActor::fork_with`]; [`Error::NotFound`] for a `base` that
    /// is no commit of history.
    #[cfg_attr(feature = "test-util", visibility::make(pub))]
    pub(crate) fn fork_at_with<F>(&mut self, base: Oid, rows: F) -> Result<TreeId>
    where
        F: FnOnce(TreeId, RecordNo) -> Result<Vec<RowWrite>>,
    {
        self.fork_from(TreeId::Root, Some(base), rows)
    }

    /// [`TreeActor::fork_with`] at `at`, or at the upstream's saved head.
    /// Either way no file at a path that never crosses (a git lock, a
    /// temporary object) is in the fork's tree: with one at its start, the
    /// fork's branch is one agentfs commit removing it (the owner's lock
    /// rule; docs/trees.md, "Forks").
    fn fork_from<F>(&mut self, upstream: TreeId, at: Option<Oid>, rows: F) -> Result<TreeId>
    where
        F: FnOnce(TreeId, RecordNo) -> Result<Vec<RowWrite>>,
    {
        let _kind = stages::section(stages::Hold::ForkCopy);
        self.tree(upstream)?;
        if !upstream.is_root() {
            return Err(Error::NotFound);
        }
        self.run_pending_closes(upstream, None)?;
        for answered in self.on_forking(upstream)? {
            if let due::Answered::Point(start) = answered {
                self.point_here(start)?;
            }
        }
        let decided = self.fork_start(upstream, at)?;
        let chunks = decided.as_ref().map_or(0, |d| d.take.chunks);
        // The start's chunk records come first: the step's number, which
        // is the fork's, is after them.
        let seq = self.next + chunks;
        let fork = TreeId::Fork(seq);
        let event = EventNumber::new(seq);
        let (start, bytes) = match decided {
            Some(decided) => {
                // Moved forward from the upstream's last take, O(its moves).
                let held = self.held_objects(upstream)?;
                let take = decided
                    .take
                    .numbered(event, &held, &mut || self.mint_member())?;
                let start = journal::ForkStart {
                    at: decided.at.map(|at| at.to_string()),
                    take,
                    locks: decided.locks,
                };
                (Some(Box::new(start)), Some(decided.bytes))
            }
            None => (None, None),
        };
        let rows = rows(fork, RecordNo::new(seq))?;
        let upstream_head = self
            .pointers
            .get(&refs::branch(upstream))
            .ok_or(Error::Format)?;
        let head = match &start {
            Some(start) if !start.locks.is_empty() => Target::Step(RecordNo::new(seq)),
            Some(start) => start.at.clone().map_or(upstream_head, Target::Oid),
            None => upstream_head,
        };
        let pointers = vec![PointerChange {
            name: refs::branch(fork),
            new: Some(head),
            old: None,
        }];
        let mut tree = self.tree(upstream)?.clone();
        for object in tree.shape.anonymous.clone() {
            tree.drop_object(object);
        }
        // The start's transition, tried before the record.
        if let Some(start) = &start {
            tree.shape.clone().apply_take(&start.take, event, 0)?;
        }
        let by = self.agentfs();
        self.areas.copy_area(upstream, fork)?;
        let mut none = std::iter::empty();
        let mut chunked = bytes.as_ref().map(|b| b.chunks());
        let chunks: Chunks<'_> = match chunked.as_mut() {
            Some(chunks) => chunks,
            None => &mut none,
        };
        let change = Change::Fork {
            upstream: upstream.to_string(),
            start,
        };
        let recorded = self.record(by, &change, pointers, (chunks, &[]), rows);
        let (recorded, tails) = match recorded {
            Ok((recorded, tails, _)) => (recorded, tails),
            Err(e) => {
                if let Err(removed) = self.areas.remove(fork) {
                    eprintln!("tree AreaRemoveFailed: {fork}: {removed}");
                }
                return Err(e);
            }
        };
        if recorded != seq {
            return Err(Error::Format);
        }
        self.upstreams.add(seq, upstream);
        if let Change::Fork {
            start: Some(start), ..
        } = &change
        {
            let at_ns = self.last_at_ns;
            if let Err(e) = tree.shape.apply_take(&start.take, event, at_ns) {
                eprintln!("tree SaveFailed: a recorded step does not apply: {e}");
                self.stopped = true;
            }
            for (object, map) in start.take.maps(&tails, RecordNo::new(seq))? {
                tree.bytes.insert(object, map);
            }
        }
        self.trees.insert(fork, tree);
        self.after_step();
        Ok(fork)
    }

    /// One step of rows alone: no branch moves. `rows` is given the step's
    /// number. Its writer is `agentfs` with the service's pod context; it never
    /// waits at the lag gate. The store adapter's alone (clippy.toml).
    ///
    /// # Errors
    ///
    /// `rows`' own error; a failed record, which changes nothing.
    pub(crate) fn record_rows<F>(&mut self, rows: F) -> Result<RecordNo>
    where
        F: FnOnce(RecordNo) -> Result<Vec<RowWrite>>,
    {
        if self.is_stopped() {
            return Err(Error::Stopped);
        }
        let seq = self.next;
        let rows = rows(RecordNo::new(seq))?;
        let by = self.agentfs();
        let (recorded, _, _) = self.record(
            by,
            &Change::Rows,
            Vec::new(),
            (&mut std::iter::empty(), &[]),
            rows,
        )?;
        if recorded != seq {
            return Err(Error::Format);
        }
        self.after_step();
        Ok(RecordNo::new(seq))
    }

    /// One step: `fork`'s branch and every entry of its queue deleted, with
    /// the rows `rows` builds (given the step's number). The fork leaves the
    /// saved trees, upstreams, pages, heads, touched keys and untracked area
    /// at once; the builder deletes its refs and, at its copy, its checkout. Its row chains
    /// and collision refs stay. Its writer is `agentfs` with the service's pod
    /// context. The store adapter's alone (clippy.toml).
    ///
    /// # Errors
    ///
    /// [`Error::Busy`] while its upstream's queue holds an entry it queued
    /// ([`TreeActor::pending_from`]), a write-open or pending close lives in
    /// it, or a fork names it as upstream ([`TreeActor::has_child`]);
    /// [`Error::NotFound`] for the root or no such tree; `rows`' own error; a
    /// failed record, which changes nothing.
    #[cfg_attr(feature = "test-util", visibility::make(pub))]
    pub(crate) fn drop_fork<F>(&mut self, fork: TreeId, rows: F) -> Result<()>
    where
        F: FnOnce(RecordNo) -> Result<Vec<RowWrite>>,
    {
        self.tree(fork)?;
        if fork.is_root() {
            return Err(Error::NotFound);
        }
        if self.pending_from(fork)
            || self.handles.values().any(|h| h.tree == fork)
            || self.asking.has_member_open(fork)
            || self.has_child(fork)
        {
            return Err(Error::Busy);
        }
        let seq = self.next;
        let rows = rows(RecordNo::new(seq))?;
        let queue = self.pointers.under(&refs::queue(fork));
        let mut pointers = vec![self.change(refs::branch(fork), None)];
        pointers.extend(
            queue
                .iter()
                .map(|(name, _)| self.change(name.clone(), None)),
        );
        let by = self.agentfs();
        let (recorded, _, _) = self.record(
            by,
            &Change::Drop {
                fork: fork.to_string(),
            },
            pointers,
            (&mut std::iter::empty(), &[]),
            rows,
        )?;
        if recorded != seq {
            return Err(Error::Format);
        }
        self.upstreams.remove(fork);
        self.trees.remove(&fork);
        self.asking.dropped(fork);
        self.pages.retain(|(tree, _), _| *tree != fork);
        self.changed.retain(|(tree, _)| *tree != fork);
        self.heads.remove(&fork);
        self.touched.remove(&fork);
        for (name, _) in &queue {
            self.waiting_since.remove(name);
            self.live_parent_waits.remove(name);
        }
        self.metrics.queued = self.metrics.queued.saturating_sub(queue.len() as u64);
        // Its untracked area goes with it, built or not (docs/trees.md,
        // "Forks"); one a crash or a failure here leaves is removed at the
        // next open.
        if let Err(e) = self.areas.remove(fork) {
            eprintln!("tree AreaRemoveFailed: {fork}: {e}");
        }
        self.after_step();
        Ok(())
    }

    /// The history service's pod context: the `at` of an `agentfs` event no
    /// caller gives one for.
    pub fn service_at(&self) -> &PodContext {
        &self.service
    }

    /// A chain's row, from the actor's saved rows (never Git's copy): it
    /// answers while the builder lags or fails. `None`: no row yet.
    pub fn row(&self, chain: Chain) -> Option<String> {
        self.rows.get(chain)
    }

    /// A chain's last event, from the actor's saved rows: its kind
    /// (`VolumeStaged`, ...) and the pod context it carried. `None` before
    /// any.
    pub fn last_event(&self, chain: Chain) -> Option<(String, PodContext)> {
        self.rows
            .event(chain)
            .map(|event| (event.kind.clone(), event.at.clone()))
    }

    /// Every chain of `domain` with its row, in chain order.
    pub fn rows(&self, domain: RowDomain) -> Vec<(Chain, String)> {
        self.rows.of(domain)
    }

    /// Every tree whose queue holds an entry, from the journal's pointers:
    /// never waits for history.
    pub fn queued(&self) -> Vec<TreeId> {
        self.trees
            .keys()
            .copied()
            .filter(|tree| self.queue_holds(*tree))
            .collect()
    }

    /// Whether `fork`'s upstream's queue holds an entry `fork` queued, from
    /// the journal's pointers and each entry's source: never waits for
    /// history. False for the root and for no such tree.
    pub fn pending_from(&self, fork: TreeId) -> bool {
        let Some(upstream) = self.upstream_of(fork) else {
            return false;
        };
        self.pointers
            .under(&refs::queue(upstream))
            .iter()
            .any(|(name, _)| self.sources.get(name) == Some(&fork))
    }

    /// Whether a fork names `fork` as its upstream.
    pub fn has_child(&self, fork: TreeId) -> bool {
        self.upstreams.forks_of(fork).next().is_some()
    }

    fn tree(&self, tree: TreeId) -> Result<&SavedTree> {
        if self.is_stopped() {
            return Err(Error::Stopped);
        }
        self.trees.get(&tree).ok_or(Error::NotFound)
    }

    /// Take at most one eligible queue entry: the root first, then the forks
    /// by number. Callers can release the actor mutex between calls, so opens
    /// do not wait behind a waiting entry. A sync that waits for its upstream
    /// to decide ([`Error::Unruled`]) passes to the next tree; any other
    /// failed take, counted in [`TreeActor::take_failures`] and written as
    /// `tree TakeFailed`, is returned, its entry still queued.
    ///
    /// # Errors
    ///
    /// [`Error::Stopped`]; a failed take.
    pub fn progress(&mut self) -> Result<bool> {
        if self.is_stopped() {
            return Err(Error::Stopped);
        }
        for tree in self.trees() {
            match self.take_next(tree) {
                Ok(Took::Taken) => return Ok(true),
                Ok(Took::Waiting | Took::Empty) | Err(Error::Unruled { .. }) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(false)
    }

    /// How far history trails the journal: what the `agentfs.history.*`
    /// lag figures read, without the actor's lock. It keeps nothing of the
    /// volume alive, and answers none once history is gone.
    pub fn history_lag(&self) -> impl Fn() -> Option<Lag> + Send + Sync + 'static {
        self.history.watch_lag()
    }

    /// What the volume's history and journal take on disk: what the
    /// `agentfs.store.*` figures read, without the actor's lock. It keeps
    /// nothing of the volume alive, and answers none once its state area is
    /// gone.
    pub fn store_size(&self) -> impl Fn() -> Option<StoreSize> + Send + Sync + 'static {
        let store = self.history.store_path();
        let journal = store.with_file_name(JOURNAL);
        move || StoreSize::read(&store, &journal)
    }

    /// The volume's failed takes: what `agentfs.takes.failing` and
    /// `agentfs.takes.failed` read, without the actor's lock.
    pub fn take_failures(&self) -> TakeFailures {
        self.take_failures.clone()
    }

    /// The live patches' verdicts recorded since the volume opened: what
    /// `agentfs.patch.live_verdicts` reads, without the actor's lock.
    pub fn live_verdicts(&self) -> LiveVerdicts {
        self.live_verdicts.clone()
    }

    /// The volume's landings that dropped a fork's save, by the tree each
    /// landed in: what `agentfs.takes.collided` reads, without the actor's
    /// lock.
    pub fn collisions(&self) -> Collisions {
        self.collisions.clone()
    }

    /// One queue step in `tree`: its first entry P1 lets go is taken whole,
    /// decided on history built through every record appended before it
    /// ([`takes`]). A failed take is counted and returned.
    pub fn take_next(&mut self, tree: TreeId) -> Result<Took> {
        if self.is_stopped() {
            return Err(Error::Stopped);
        }
        let history = self.history.clone();
        let mut actor = self;
        takes::take_one(&mut actor, &history, tree)
    }

    /// A change of pointer `name` to `new`, from its value now.
    fn change(&self, name: String, new: Option<Target>) -> PointerChange {
        PointerChange {
            old: self.pointers.get(&name),
            name,
            new,
        }
    }

    /// A sync entry, numbered by `event`, in each fork of `tree`.
    fn enqueue_syncs(
        &self,
        tree: TreeId,
        event: EventNumber,
        pointers: &mut Vec<PointerChange>,
    ) -> u64 {
        let mut count = 0;
        for fork in self.upstreams.forks_of(tree) {
            pointers.push(PointerChange {
                name: refs::queue_entry(fork, event),
                new: Some(Target::Oid(sync_marker().to_string())),
                old: None,
            });
            count += 1;
        }
        count
    }

    /// The pointer changes a step that saves `tree` publishes: its branch at
    /// this step's commit, and one entry per destination,
    /// numbered by the step (order across restart, independent of commit
    /// dates). A tree's head moves to its upstream as a landing and to each
    /// tree it is the upstream of as a sync.
    fn publish(&mut self, tree: TreeId, seq: u64) -> Vec<PointerChange> {
        let step = Target::Step(RecordNo::new(seq));
        let event = EventNumber::new(seq);
        let mut pointers = vec![self.change(refs::branch(tree), Some(step.clone()))];
        let mut enqueued = 0;
        if let Some(upstream) = self.upstream_of(tree) {
            pointers.push(PointerChange {
                name: refs::queue_entry(upstream, event),
                new: Some(step),
                old: None,
            });
            enqueued += 1;
        }
        enqueued += self.enqueue_syncs(tree, event, &mut pointers);
        self.metrics.queued = self.metrics.queued.saturating_add(enqueued);
        pointers
    }

    /// Appends one step, with `tail` (a take's files): its record is the
    /// change's commit point. A failure changes nothing and returns its errno.
    /// Then the builder is told; the caller applies the change, which cannot
    /// fail, and calls `after_step`.
    fn record_step(
        &mut self,
        by: WriterAt,
        change: &Change,
        pointers: Vec<PointerChange>,
        chunks: Chunks<'_>,
    ) -> Result<(u64, Vec<journal::Tail>)> {
        let (seq, tails, _) = self.record(by, change, pointers, (chunks, &[]), Vec::new())?;
        Ok((seq, tails))
    }

    /// [`TreeActor::record_step`] with the rows the step writes, in order:
    /// each chain's pointer moves to this step (`Target::Step`), named here,
    /// after any compaction, and the rows are the actor's at once. The step
    /// record's own tail is `tail` (a link's target): returns where it is.
    fn record(
        &mut self,
        by: WriterAt,
        change: &Change,
        pointers: Vec<PointerChange>,
        (chunks, tail): (Chunks<'_>, &[u8]),
        rows: Vec<RowWrite>,
    ) -> Result<(u64, Vec<journal::Tail>, journal::segment::FramePos)> {
        self.record_with(by, change, pointers, (chunks, tail), rows, true)
    }

    /// [`TreeActor::record`]; without `before`, nothing runs before the
    /// step's record: a replace's chunk records are already appended, and no
    /// compaction may come between them and their step.
    fn record_with(
        &mut self,
        by: WriterAt,
        change: &Change,
        pointers: Vec<PointerChange>,
        (chunks, tail): (Chunks<'_>, &[u8]),
        rows: Vec<RowWrite>,
        before: bool,
    ) -> Result<(u64, Vec<journal::Tail>, journal::segment::FramePos)> {
        if self.is_stopped() {
            return Err(Error::Stopped);
        }
        let cost = change.build_cost()?;
        let ends = change.saved_open();
        let group = change.group().map(str::to_owned);
        let rows: Vec<RowRecord> = rows.into_iter().map(RowWrite::record).collect();
        // A take's step, and a save's, comes after its chunk records.
        let ahead = match change {
            Change::Take { take, .. } => take.chunks,
            Change::Apply { chunks, .. } | Change::Outside { chunks, .. } => *chunks,
            Change::Fork { start, .. } => journal::ForkStart::chunks(start.as_deref()),
            Change::Save {
                outcome: SaveOutcome::Saved { chunks, .. },
                ..
            } => *chunks,
            _ => 0,
        };
        let mut pointers = pointers;
        type Appended = (
            u64,
            Vec<journal::Tail>,
            journal::segment::FramePos,
            SourceChanges,
        );
        let recorded = (|| -> Result<Appended> {
            agentfs_failpoints::hit("tree.before_step")?;
            if before {
                self.before_record();
            }
            // Each chain's pointer, as the records name it: its old value may
            // be a step a checkpoint keeps the head of (JC4).
            let step = Target::Step(RecordNo::new(self.next + ahead));
            let mut chains = BTreeSet::new();
            for row in &rows {
                refs::chain_of_row(&row.chain).ok_or(Error::Format)?;
                chains.insert(row.chain.clone());
            }
            for chain in chains {
                pointers.push(self.change(chain, Some(step.clone())));
            }
            self.pointers.check_targets(&pointers)?;
            let sources = queue_sources(change.source(self.next + ahead)?, &pointers)?;
            // A take's bytes, then the take: no compaction comes between.
            let mut tails = Vec::new();
            for chunk in chunks {
                let chunk = chunk?;
                let (_, pos) = self.append_record(Entry::Bytes, &chunk)?;
                tails.push(journal::Tail {
                    pos,
                    len: chunk.len() as u64,
                });
            }
            let (step, pos) = self.append_entry(
                journal::EntryRef::Step {
                    by: &by,
                    change,
                    pointers: &pointers,
                    rows: &rows,
                },
                tail,
            )?;
            Ok((step.record().get(), tails, pos, sources))
        })();
        let (seq, tails, pos, sources) = match recorded {
            Ok(recorded) => recorded,
            Err(e) => {
                eprintln!("tree SaveFailed: {e}");
                return Err(e);
            }
        };
        self.apply_pointers(&pointers);
        for moved in &pointers {
            if let Some(moved) = refs::tree_of_branch(&moved.name) {
                self.heads.insert(moved, RecordNo::new(seq));
            }
        }
        // Each chain was checked before the record: this cannot fail.
        self.rows.apply(&rows)?;
        apply_sources(&mut self.sources, sources);
        #[cfg(test)]
        self.history.step_recorded(RecordNo::new(seq));
        // The actor acts on the built point here: the switch record comes
        // right behind the step's, never between a step's records.
        let switched = self.switch_built();
        self.history
            .appended_step(RecordNo::new(seq), cost, ends, group);
        // A batch already running may end one record short of the switch
        // record: the want makes the next one follow.
        if let Some(switched) = switched {
            self.history.want_through(switched);
        }
        Ok((seq, tails, pos))
    }

    /// Applies an appended record's pointer changes: the one place the
    /// actor's pointers move.
    pub(in crate::tree_actor) fn apply_pointers(&mut self, changes: &[PointerChange]) {
        self.pointers.apply_targets(changes);
        for change in changes {
            // An entry that left its queue is no longer failing.
            if change.new.is_none() {
                self.take_failures.cleared(&change.name);
            }
            match &change.new {
                Some(Target::Step(step)) => self.at_steps.insert(change.name.clone(), *step),
                _ => self.at_steps.remove(&change.name),
            };
        }
    }

    /// Takes each map the builder built that is the same save as the actor's
    /// (the same step): a map rebased onto its checkout lets go of the
    /// journal segments it read. An open with no call of its own since that
    /// save takes it too.
    fn rebase_built(&mut self) {
        let mut retired = Retired::default();
        for (tree, object, map) in self.history.take_maps() {
            let Some(t) = self.trees.get_mut(&tree) else {
                continue;
            };
            let Some(saved) = t.bytes.get(&object) else {
                continue;
            };
            if map.step().is_none() || saved.step() != map.step() || saved.len() != map.len() {
                continue;
            }
            // A map the built layer gives is the builder's already.
            if let Some(saved) = t.bytes.changed_mut(&object) {
                retired.push(std::mem::replace(saved, map.clone()));
            }
            for handle in self.handles.values_mut() {
                if handle.tree == tree
                    && handle.object == object
                    && handle.bytes.step() == map.step()
                {
                    retired.push(std::mem::replace(&mut handle.bytes, map.clone()));
                }
            }
        }
        if !retired.is_empty() {
            self.history.defer_drops(retired);
        }
    }

    /// A built or failed event reached the view's worker (`Recording::progress`):
    /// what the actor does at once, without waiting for its next step. Bounded:
    /// O(1) plus the batch's maps and what changed since the last built point.
    /// Lock order: the actor, then History. Public in test builds: the
    /// allocator test ends a build's phase caught up.
    #[cfg_attr(feature = "test-util", visibility::make(pub))]
    pub(in crate::tree_actor) fn on_built(&mut self) {
        self.caught_up();
        self.rebase_built();
        // No step follows this switch record, and the builder builds only
        // what it is asked to: a volume at rest is built through its last
        // record.
        if let Some(switched) = self.switch_built() {
            self.history.want_through(switched);
        }
    }

    /// What the actor does under its lock at a built point it has not seen:
    /// its saved trees onto the builder's ([`TreeActor::rebuild`]), and its
    /// positions moved to what the compactor carried
    /// ([`TreeActor::relocate_if_moved`]). It appends nothing: a step's
    /// record and `on_built` are where the switch record goes
    /// ([`TreeActor::switch_built`]).
    fn caught_up(&mut self) {
        self.rebuild();
        self.relocate_if_moved();
    }

    /// Moves every saved tree onto the builder's at the built point, when it
    /// moved: what is built is held once, the builder's, and only what the
    /// actor's steps changed since is the actor's own. Every step so far is
    /// applied, so each change of no known step is at or before the last
    /// record. That record may be no step (a call, an open), which the
    /// builder is not asked to build: when entries are left past the built
    /// point, the builder is asked to build through it, so the overlay is
    /// let go at that build even if no step follows (docs/trees.md, "History
    /// trails the files").
    fn rebuild(&mut self) {
        let Some((through, built, objects)) = self.history.built_trees(self.rebuilt) else {
            return;
        };
        let _kind = stages::section(stages::Hold::CatchUp);
        let last = EventNumber::new(self.next.saturating_sub(1));
        let through_step = EventNumber::new(through.get());
        let mut left = false;
        let mut retired = Retired::default();
        for (tree, saved) in &mut self.trees {
            saved.seal(last);
            if let Some(built) = built.get(tree) {
                retired.append(saved.rebuilt(built, through_step));
            }
            left |= saved.overlay_bytes() > 0;
        }
        self.history.defer_drops(retired);
        takes::rebase_take_objects(&mut self.take_objects, &self.trees, &built, &objects);
        self.rebuilt = through;
        if left && last.get() > through.get() {
            self.history.want_through(RecordNo::new(last.get()));
        }
    }

    /// After a step is applied: the actor catches up with a new built point.
    fn after_step(&mut self) {
        self.caught_up();
    }
}

impl TreeActor {
    /// Builds every record appended, then stops the builder: a clean shutdown
    /// leaves history built through the last record. Once only; what a drop
    /// runs.
    ///
    /// # Errors
    ///
    /// Recording had stopped already, or something of the stop failed: each
    /// is said where it does, and the stop goes on.
    pub(in crate::tree_actor) fn shut_down(&mut self) -> std::result::Result<(), StopFailed> {
        let failed = |why: String| Err(StopFailed(why));
        let mut outcome = Ok(());
        if self.is_stopped() {
            outcome = failed("recording had stopped".into());
        }
        // The triggers' last word, before the stop's last step (what is
        // appended is recovered).
        if !self.is_stopped()
            && let Err(e) = self.on_stopping()
        {
            eprintln!("tree StopFailed: {e}");
            outcome = failed(e.to_string());
        }
        if !self.is_stopped()
            && let Err(e) = self.stop_groups()
        {
            outcome = Err(e);
        }
        // Stopped first: from here the actor answers `Stopped`, so nothing
        // is applied to it after its builder has gone.
        self.stopped = true;
        let appended = self.journal.durability().appended();
        self.history.stop(appended);
        // History is stopping: the compactor ends after any compaction in flight.
        if let Some(compactor) = self.compactor.take() {
            compactor.join();
        }
        if let Some(builder) = self.builder.take() {
            let _ = builder.join();
        }
        // History has stopped: the task ends, killing a repack in progress.
        if let Some(repacker) = self.repacker.take() {
            repacker.join();
        }
        // A deferred base file's drop removes its link: done before the lease goes.
        self.history.finish_drops();
        // Whoever fsynced the journal: a call, a point, the builder or a
        // compaction.
        if self.journal.durability().has_failed() {
            outcome = failed("an fsync of the journal failed".into());
        }
        outcome
    }
}

impl TreeActor {
    /// The keys of the groups `tree` holds ([`TreeActor::held_groups`]), in
    /// [`agentfs_forms::when::GroupKey`] order.
    pub(in crate::tree_actor) fn groups_of(
        &self,
        tree: TreeId,
    ) -> std::collections::BTreeSet<agentfs_forms::when::GroupKey> {
        self.held_groups()
            .into_iter()
            .filter(|(of, ..)| *of == tree)
            .map(|(_, key, _)| key)
            .collect()
    }

    /// The groups the trees hold, each by its tree, key and group: those
    /// the shapes' members name and those adopted and not yet pointed.
    fn held_groups(
        &self,
    ) -> Vec<(
        TreeId,
        agentfs_forms::when::GroupKey,
        agentfs_contracts::forms::Group,
    )> {
        let mut groups = BTreeMap::new();
        for ((tree, key), form) in self.asking.adopted() {
            if let Some(group) = form.group() {
                groups.insert((*tree, key.clone()), group);
            }
        }
        for (tree, t) in &self.trees {
            for (path, form) in t.members() {
                let Some(group) = form.group() else {
                    continue;
                };
                if let Some((main, _)) = group.kind.member(&path) {
                    groups.insert(
                        (*tree, agentfs_forms::when::GroupKey(main.to_owned())),
                        group,
                    );
                }
            }
        }
        groups
            .into_iter()
            .map(|((tree, key), group)| (tree, key, group))
            .collect()
    }

    /// At open: removes the clean stop's mark, durably, before any call;
    /// without one, every group the trees hold, adopted ones with no point
    /// yet among them, makes its recovery point, a copy of every member,
    /// unless history's built point holds the group as the area does
    /// ([`points::PointStart::unchanged`]: a save of nothing commits
    /// nothing). A
    /// group's failed point is said and left to its next point, which
    /// copies all; the open goes on.
    ///
    /// # Errors
    ///
    /// The mark's removal.
    fn recover_groups(&mut self) -> Result<()> {
        let clean = match fs::remove_file(&self.clean_stop) {
            Ok(()) => {
                sync_dir(self.clean_stop.parent().unwrap_or(Path::new("/")))?;
                true
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => return Err(e.into()),
        };
        if clean {
            return Ok(());
        }
        let groups = self.held_groups();
        if groups.is_empty() {
            return Ok(());
        }
        for (tree, key, group) in groups {
            let group_name = key.0.clone();
            let answered = self.on_group_recovering(tree, key, group);
            let done = answered.and_then(|answered| match answered {
                due::Answered::Point(start) => self.point_here(start).map(drop),
                _ => Ok(()),
            });
            if let Err(e) = done {
                eprintln!("tree PointFailed: tree={tree} group={group_name}: recovery: {e}");
            }
        }
        Ok(())
    }

    /// At the stop, before its last step: each group's point, copied here
    /// (no call runs), then the clean stop's mark when every one was
    /// recorded and durable. A failure is said; the next open recovers.
    fn stop_groups(&mut self) -> std::result::Result<(), StopFailed> {
        let mut clean = Ok(());
        match self.on_groups_stopping() {
            Ok(answers) => {
                for answered in answers {
                    if let due::Answered::Point(start) = answered
                        && let Err(e) = self.point_here(start)
                    {
                        eprintln!("tree StopFailed: a group's point: {e}");
                        clean = Err(StopFailed(format!("a group's point: {e}")));
                    }
                }
            }
            Err(e) => {
                eprintln!("tree StopFailed: {e}");
                clean = Err(StopFailed(e.to_string()));
            }
        }
        if clean.is_err() || self.held_groups().is_empty() {
            return clean;
        }
        let marked = self
            .durability()
            .make_all_durable()
            .map_err(Error::from)
            .and_then(|_| {
                let root = self.clean_stop.parent().unwrap_or(Path::new("/"));
                Ok(write_durably(root, CLEAN_STOP, b"")?)
            });
        if let Err(e) = marked {
            eprintln!("tree StopFailed: the clean stop's mark: {e}");
            return Err(StopFailed(format!("the clean stop's mark: {e}")));
        }
        Ok(())
    }
}

impl Drop for TreeActor {
    fn drop(&mut self) {
        // Said where it failed.
        let _ = self.shut_down();
    }
}

/// The unit tests' volumes: one line each, as `tests/support/trees.rs` gives the
/// integration tests.
#[cfg(test)]
pub(crate) mod test_support {
    use std::path::Path;

    use agentfs_contracts::name::{VolumeName, WriterLabel};
    use agentfs_contracts::pod::{PodContext, WriterAt};
    use agentfs_contracts::volume::{VolumeId, VolumeIdentity};

    use std::sync::Arc;

    use super::journal::Target;
    use super::pointers::Pointers;
    use super::{ChannelGate, Checkpointed, RecordNo, TreeActor, Upkeep};
    use super::{JournalCompaction, history::compactor::compact_once};
    use agentfs_contracts::TreeId;
    use agentfs_contracts::meta::{Attrs, Perm};

    /// A volume's upkeep that never compacts on its own: one frame per
    /// segment, never due, no gate. What [`compact_now`] runs on.
    pub(crate) fn never_due() -> Upkeep {
        Upkeep {
            segment_bytes: 1,
            compact_from: u64::MAX,
            gate: None,
            ..Upkeep::default()
        }
    }

    /// A compaction at every built event, never parked: `Upkeep::gated` over
    /// a gate whose two ends are dropped.
    pub(crate) fn compacting() -> Upkeep {
        let (gate, _, _) = ChannelGate::pair();
        Upkeep::gated(gate)
    }

    /// The checkpoint History counts once one at or past `through` is
    /// published: waits past each generation while its `built` is below.
    pub(crate) fn compacted_through(v: &TreeActor, through: RecordNo) -> Checkpointed {
        let history = v.history();
        let mut last = history.checkpointed();
        while last.built < through {
            last = history
                .wait_checkpointed(last.generation)
                .expect("a checkpoint is published");
        }
        history
            .wait_compacted(last.generation)
            .expect("its compaction ends");
        last
    }

    /// One compaction at the built point once every record is built, on a
    /// [`never_due`] volume: the thread's own sequence, run here.
    pub(crate) fn compact_now(v: &TreeActor) {
        v.settle().expect("settles");
        let journal =
            JournalCompaction::new(v.journal.dir().to_owned(), Arc::clone(v.durability()), None);
        let _ = compact_once(v.history(), &journal).expect("compacts");
    }

    /// The pointers a fold of the journal gives are exactly the actor's:
    /// every change of the actor's pointers is a record's, a step's or a
    /// switch's.
    pub(in crate::tree_actor) fn same_pointers(folded: &Pointers<Target>, v: &TreeActor) {
        let all = |p: &Pointers<Target>| -> Vec<(String, Target)> {
            p.iter().map(|(n, t)| (n.clone(), t.clone())).collect()
        };
        assert_eq!(all(folded), all(&v.pointers));
        let at_steps: Vec<(String, Target)> = v
            .at_steps
            .iter()
            .map(|(name, step)| (name.clone(), Target::Step(*step)))
            .collect();
        let steps: Vec<(String, Target)> = all(&v.pointers)
            .into_iter()
            .filter(|(_, target)| matches!(target, Target::Step(_)))
            .collect();
        assert_eq!(at_steps, steps, "the pointers at a step");
    }

    /// A new volume `test` served with `upkeep`.
    pub(crate) fn new_actor_with(dir: &Path, upkeep: Upkeep) -> TreeActor {
        TreeActor::create_with(dir, &identity(), None, &PodContext::default(), upkeep)
            .expect("creates")
    }

    /// The volume in `dir` reopened with `upkeep`.
    pub(crate) fn reopen_with(dir: &Path, upkeep: Upkeep) -> TreeActor {
        TreeActor::open_with(dir, &PodContext::default(), upkeep).expect("reopens")
    }

    fn identity() -> VolumeIdentity {
        VolumeIdentity {
            name: VolumeName::parse("test").expect("a safe name"),
            id: VolumeId(uuid::Uuid::from_u128(1)),
        }
    }

    /// What a test's create gives a file: mode 0644, owned by 1000:1000.
    pub(crate) const ATTRS: Attrs = Attrs {
        perm: Perm::from_mode(0o644),
        owner: agentfs_contracts::clients::FileOwner {
            uid: 1000,
            gid: 1000,
        },
    };

    /// A fork of the root with no row: the engine's own tests, below the store.
    #[allow(
        clippy::disallowed_methods,
        reason = "a tree actor test forks below the store"
    )]
    pub(crate) fn rowless_fork(v: &mut TreeActor) -> TreeId {
        v.fork_with(TreeId::Root, |_, _| Ok(Vec::new()))
            .expect("forks")
    }

    /// A new volume `test` with a fixed id, served with an empty pod context.
    pub(crate) fn new_actor(dir: &Path) -> TreeActor {
        TreeActor::create(dir, &identity(), None, &PodContext::default()).expect("creates")
    }

    pub(crate) fn reopen(dir: &Path) -> TreeActor {
        TreeActor::open(dir, &PodContext::default()).expect("reopens")
    }

    /// `label` with an empty pod context.
    pub(crate) fn writer(label: &str) -> WriterAt {
        WriterAt {
            writer: WriterLabel::parse(label).expect("a writer"),
            at: PodContext::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::journal::Frame;
    use super::journal::compaction::{checkpoint_in, rewrite_checkpoint};
    use super::test_support::{
        ATTRS, compact_now, never_due, new_actor, new_actor_with, reopen, rowless_fork,
        same_pointers, writer,
    };
    use super::*;

    const ROOT: TreeId = TreeId::Root;

    /// The landing rules' errors cross into the engine's as before the crate split: malformed
    /// history and a broken ancestry are damaged state, a line map's error stays its own (an
    /// I/O error in one keeps its errno).
    #[test]
    fn referee_errors_map_to_the_engines() {
        use agentfs_referee::{Broken, Error as Rules};
        assert!(matches!(Error::from(Rules::Format), Error::Format));
        assert!(matches!(
            Error::from(Rules::Ancestry(Broken::Cycle)),
            Error::Format
        ));
        assert!(matches!(
            Error::from(Rules::Ancestry(Broken::Missing)),
            Error::Format
        ));
        let lines = Error::from(Rules::Lines(agentfs_lines::Error::Io(
            io::Error::from_raw_os_error(libc::ENOSPC),
        )));
        assert!(matches!(lines, Error::Lines(agentfs_lines::Error::Io(_))));
        assert_eq!(lines.errno(), libc::ENOSPC);
    }

    fn frames_of(root: &Path) -> Vec<Frame> {
        Journal::open(&root.join(JOURNAL), RecordNo::ZERO)
            .unwrap()
            .1
    }

    /// Two folds that add up to the same, but for how their records name
    /// pointer values (a step's, or the oid it was built as): the same names.
    fn same_fold(a: &journal::Folded, b: &journal::Folded) {
        // Carried frames sit elsewhere: compare what they hold.
        type Opens = Vec<(u64, journal::LiveOpen, Vec<(u64, recording::Call, Vec<u8>)>)>;
        let opens = |f: &journal::Folded| -> Opens {
            f.opens
                .iter()
                .map(|(handle, o)| {
                    let calls = o
                        .calls
                        .iter()
                        .map(|(seq, call, pos)| {
                            (*seq, call.clone(), pos.bytes(0, call.carried()).unwrap())
                        })
                        .collect();
                    (*handle, o.open.clone(), calls)
                })
                .collect()
        };
        type Writes = Vec<((TreeId, u64), Vec<(u64, u64, Vec<u8>)>)>;
        let writes = |f: &journal::Folded| -> Writes {
            f.page_writes
                .iter()
                .map(|(key, runs)| {
                    let runs = runs
                        .iter()
                        .map(|(seq, run)| (*seq, run.offset, run.at.bytes(0, run.len).unwrap()))
                        .collect();
                    (*key, runs)
                })
                .collect()
        };
        assert_eq!(opens(a), opens(b));
        assert_eq!(a.upstreams, b.upstreams);
        assert_eq!(a.next_seq, b.next_seq);
        assert_eq!(writes(a), writes(b));
        assert_eq!(a.saved_through, b.saved_through);
        let names = |f: &journal::Folded| -> Vec<String> {
            f.pointers.iter().map(|(n, _)| n.clone()).collect()
        };
        assert_eq!(names(a), names(b));
    }

    #[test]
    fn compaction_keeps_the_fold() {
        let tmp = tempfile::tempdir().unwrap();
        let mut v = new_actor_with(tmp.path(), never_due());
        let w = writer("w");
        // Both kinds of live open with calls and page writes, closed opens with
        // both, a fork and a queue entry.
        let fork = rowless_fork(&mut v);
        let held = v.write_open(ROOT, "held", &w, Some(ATTRS)).unwrap();
        v.write(held, 0, b"held-1", false).unwrap();
        let shared = v.write_open(ROOT, "shared", &w, Some(ATTRS)).unwrap();
        v.write(shared, 0, b"shared", false).unwrap();
        let object = v.open_object(shared).unwrap();
        let other = v.write_open(ROOT, "shared", &w, None).unwrap();
        v.page_writeback(other, 1, b"WXYZ").unwrap();
        v.close(other).unwrap();
        let anonymous = v.anonymous_open(ROOT, &w, ATTRS).unwrap();
        v.write(anonymous, 0, b"unnamed", false).unwrap();
        let closed = v.write_open(ROOT, "closed", &w, Some(ATTRS)).unwrap();
        v.write(closed, 0, b"closed", false).unwrap();
        let closed_object = v.open_object(closed).unwrap();
        v.record_page_write(
            ROOT,
            closed_object,
            &[pages::Changed {
                offset: 0,
                bytes: b"gone".to_vec(),
            }],
        )
        .unwrap();
        v.close(closed).unwrap();
        v.write_open(fork, "sandbox", &w, Some(ATTRS)).unwrap();

        let mut whole = frames_of(tmp.path());
        let folded = fold(&whole).unwrap();
        assert_eq!(folded.opens.len(), 4);
        assert_eq!(folded.opens[&held].calls.len(), 1);
        assert!(folded.opens[&anonymous].open.anonymous);
        assert_eq!(folded.upstreams.upstream_of(fork), Some(ROOT));
        let run = &folded.page_writes[&(ROOT, object)][0].1;
        assert_eq!(run.at.bytes(0, run.len).unwrap(), b"WXYZ");
        assert!(folded.saved_through.contains_key(&(ROOT, object)));
        assert!(!folded.page_writes.contains_key(&(ROOT, closed_object)));
        assert_eq!(folded.next_seq, v.next);
        same_pointers(&folded.pointers, &v);

        compact_now(&v);
        let compacted = frames_of(tmp.path());
        assert!(compacted.len() < whole.len());
        same_fold(&fold(&compacted).unwrap(), &folded);

        // What follows lands on the checkpoint and folds there: a record
        // that names a step the checkpoint covers finds its head (JC4).
        v.write(held, 0, b"held-2", false).unwrap();
        v.write(shared, 0, b"!", true).unwrap();
        let again = v.write_open(ROOT, "again", &w, Some(ATTRS)).unwrap();
        v.close(shared).unwrap();
        v.first_link(ROOT, anonymous, "named", &w).unwrap();
        v.close(again).unwrap();
        while v.progress().unwrap() {}
        let now = frames_of(tmp.path());
        whole.extend_from_slice(&now[compacted.len()..]);
        let folded = fold(&now).unwrap();
        assert!(!folded.opens[&anonymous].open.anonymous);
        assert_eq!(folded.opens[&held].calls.len(), 2);
        same_pointers(&folded.pointers, &v);
        assert_eq!(folded.next_seq, v.next);
    }

    /// R1.4, R12: a compaction keeps only the page writes memory still holds. A
    /// closed generation's write stays out of the fold, so a recovery close does
    /// not lay it over the saves that came after it.
    #[test]
    fn a_compaction_keeps_a_closed_opens_page_write_out_of_recovery() {
        let tmp = tempfile::tempdir().unwrap();
        let mut v = new_actor_with(tmp.path(), never_due());
        let w = writer("w");
        let first = v.write_open(ROOT, "f", &w, Some(ATTRS)).unwrap();
        v.page_writeback(first, 0, b"XXXX").unwrap();
        v.close(first).unwrap();
        let second = v.write_open(ROOT, "f", &w, None).unwrap();
        v.write(second, 0, b"YYYY", false).unwrap();
        v.close(second).unwrap();
        // Held open across the compaction, as a long-lived log is.
        let _held = v.write_open(ROOT, "f", &w, None).unwrap();
        compact_now(&v);
        drop(v);
        let v = reopen(tmp.path());
        assert_eq!(v.read(ROOT, "f").unwrap(), b"YYYY");
    }

    /// An edit of a checkpoint's pointers and upstreams.
    type CheckpointEdit = fn(&mut BTreeMap<String, String>, &mut BTreeMap<String, String>);

    /// A volume with fork 1 compacted to its checkpoint alone; reopened with
    /// `edit` applied to that checkpoint's pointers and upstreams.
    fn reopen_with(edit: CheckpointEdit) -> Result<TreeActor> {
        let tmp = tempfile::tempdir().unwrap();
        let mut v = new_actor_with(tmp.path(), never_due());
        rowless_fork(&mut v);
        compact_now(&v);
        drop(v);
        assert_eq!(
            frames_of(tmp.path()).len(),
            1,
            "a compacted volume with no open is its checkpoint"
        );
        let dir = tmp.path().join(JOURNAL);
        let mut checkpoint = checkpoint_in(&dir);
        edit(&mut checkpoint.pointers, &mut checkpoint.upstreams);
        rewrite_checkpoint(&dir, &checkpoint);
        TreeActor::open(tmp.path(), &PodContext::default())
    }

    #[test]
    fn recovery_refuses_a_journal_that_names_no_tree_as_one() {
        reopen_with(|_, _| {}).unwrap();
        let cases: [(&str, CheckpointEdit); 7] = [
            ("a branch that is no tree", |pointers, _| {
                let root = pointers["refs/heads/root"].clone();
                pointers.insert("refs/heads/main".into(), root);
            }),
            ("no root", |pointers, _| {
                pointers.remove("refs/heads/root");
            }),
            ("an upstream of the root", |_, upstreams| {
                upstreams.insert("root".into(), "fork/1".into());
            }),
            ("a fork's upstream that is no tree", |_, upstreams| {
                upstreams.insert("fork/1".into(), "fork/999".into());
            }),
            ("an upstream map naming no tree", |_, upstreams| {
                upstreams.insert("main".into(), "root".into());
            }),
            ("an upstream map's fork with no branch", |_, upstreams| {
                upstreams.insert("fork/5".into(), "root".into());
            }),
            ("a fork whose upstream is not the root", |_, upstreams| {
                upstreams.insert("fork/1".into(), "fork/1".into());
            }),
        ];
        for (case, edit) in cases {
            assert!(
                matches!(reopen_with(edit), Err(Error::Format)),
                "{case}: not refused as Format"
            );
        }
    }

    #[test]
    fn an_older_format_is_refused() {
        for older in [
            "agentfs-trees-2\n",
            "agentfs-trees-3\n",
            "agentfs-trees-4\n",
            "agentfs-trees-5\n",
            "agentfs-trees-6\n",
            "agentfs-trees-7\n",
            "agentfs-trees-8\n",
            "agentfs-trees-9\n",
            "agentfs-trees-10\n",
            "agentfs-trees-11\n",
            "agentfs-trees-12\n",
            "agentfs-trees-13\n",
            "agentfs-trees-14\n",
        ] {
            let tmp = tempfile::tempdir().unwrap();
            drop(new_actor(tmp.path()));
            fs::write(tmp.path().join("format"), older).unwrap();
            assert!(matches!(
                TreeActor::open(tmp.path(), &PodContext::default()),
                Err(Error::Format)
            ));
        }
    }

    /// A fork's landing in the root's queue is what `pending_from` sees, for
    /// that fork alone, until the root takes it.
    #[test]
    fn pending_from_holds_while_a_forks_landing_is_queued() {
        let tmp = tempfile::tempdir().unwrap();
        let mut v = new_actor(tmp.path());
        let w = writer("w");
        let fork = rowless_fork(&mut v);
        let other = rowless_fork(&mut v);
        assert!(!v.pending_from(fork));
        assert!(!v.pending_from(ROOT), "the root lands nowhere");
        let h = v.write_open(fork, "f", &w, Some(ATTRS)).unwrap();
        v.write(h, 0, b"x\n", false).unwrap();
        v.close(h).unwrap();
        assert!(v.pending_from(fork));
        assert!(
            !v.pending_from(other),
            "another fork's landing is not this fork's"
        );
        while v.take_next(ROOT).unwrap() == Took::Taken {}
        assert!(!v.pending_from(fork));
    }

    /// The store's one-record fork: the rows land with the branch, and a
    /// fork of a fork is refused before anything is recorded.
    #[test]
    #[allow(clippy::disallowed_methods, reason = "the actor's own fork step")]
    fn a_fork_with_rows_is_one_step_and_only_of_the_root() {
        let tmp = tempfile::tempdir().unwrap();
        let mut v = new_actor(tmp.path());
        let row = |chain, text: &str| RowWrite {
            chain,
            row: text.to_owned(),
            event: RowEvent {
                kind: "ForkCreated",
                detail: String::new(),
                by: "agentfs".to_owned(),
                at: PodContext::default(),
            },
        };
        let before = v.durability().appended();
        let fork = v
            .fork_with(ROOT, |fork, step| {
                assert_eq!(fork, TreeId::Fork(step.get()));
                let chain = Chain::Trees(fork.fork().unwrap());
                Ok(vec![row(chain, "one"), row(chain, "two")])
            })
            .unwrap();
        assert_eq!(
            v.durability().appended().get(),
            before.get() + 1,
            "one record"
        );
        let chain = Chain::Trees(fork.fork().unwrap());
        assert_eq!(v.row(chain).as_deref(), Some("two"));
        assert!(matches!(
            v.fork_with(fork, |_, _| Ok(Vec::new())),
            Err(Error::NotFound)
        ));
        assert_eq!(v.trees(), [ROOT, fork]);
        let step = v
            .record_rows(|_| Ok(vec![row(Chain::Volume, "v")]))
            .unwrap();
        assert_eq!(step.get(), before.get() + 2);
        assert_eq!(v.rows(RowDomain::Volume), [(Chain::Volume, "v".to_owned())]);
        v.settle().unwrap();
        // Two commits on the fork's chain, from one step; one on the volume's.
        let count = |name: &str| {
            let out = std::process::Command::new("git")
                .env("GIT_DIR", tmp.path().join("history.git"))
                .args(["rev-list", "--count", name])
                .output()
                .unwrap();
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        assert_eq!(count(&refs::row_chain(chain)), "2");
        assert_eq!(count(&refs::row_chain(Chain::Volume)), "1");
        drop(v);
        let v = reopen(tmp.path());
        assert_eq!(v.row(chain).as_deref(), Some("two"));
        assert_eq!(v.row(Chain::Volume).as_deref(), Some("v"));
    }

    /// Files the restart test's volume holds at its checkpoint, and after it.
    const RESTART_FILES: (usize, usize) = (500, 100);
    const RESTART_WORKER: &str = "AGENTFS_TREE_RESTART_WORKER";

    /// The restart test's served volume: files, a compaction, more files
    /// made durable but not built, then a kill.
    #[test]
    fn restart_worker() {
        let Some(root) = std::env::var_os(RESTART_WORKER) else {
            return;
        };
        // Never due on its own: one compaction, run here.
        let upkeep = Upkeep {
            compact_from: u64::MAX,
            ..Upkeep::default()
        };
        let mut v = new_actor_with(Path::new(&root), upkeep);
        let put = |v: &mut TreeActor, n: usize| {
            let h = v
                .write_open(TreeId::Root, &format!("f{n}"), &writer("w"), Some(ATTRS))
                .unwrap();
            v.write(h, 0, format!("{n}\n").as_bytes(), false).unwrap();
            v.close(h).unwrap();
        };
        for n in 0..RESTART_FILES.0 {
            put(&mut v, n);
        }
        compact_now(&v);
        for n in RESTART_FILES.0..RESTART_FILES.0 + RESTART_FILES.1 {
            put(&mut v, n);
        }
        v.durability().make_all_durable().unwrap();
        println!("LAST {}", v.durability().appended().get());
        std::io::Write::flush(&mut std::io::stdout()).unwrap();
        // SAFETY: signals this process; nothing after it runs.
        unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
        unreachable!("killed");
    }

    /// Every entry of every tree as a view presents it (number, metadata,
    /// times, length, links), by tree and path.
    fn every_node(v: &TreeActor) -> BTreeMap<(TreeId, String), Node> {
        let mut nodes = BTreeMap::new();
        for tree in v.trees() {
            let mut dirs = vec![String::new()];
            while let Some(dir) = dirs.pop() {
                nodes.insert((tree, dir.clone()), v.node(tree, &dir).unwrap());
                for entry in v.children(tree, &dir, 0, usize::MAX).unwrap() {
                    let path = if dir.is_empty() {
                        entry.name
                    } else {
                        format!("{dir}/{}", entry.name)
                    };
                    if entry.kind == Kind::Dir {
                        dirs.push(path);
                    } else {
                        nodes.insert((tree, path.clone()), v.node(tree, &path).unwrap());
                    }
                }
            }
        }
        nodes
    }

    /// A saved file at `path` of `tree`, its path its content.
    fn put(v: &mut TreeActor, tree: TreeId, path: &str) {
        let h = v.write_open(tree, path, &writer("w"), Some(ATTRS)).unwrap();
        v.write(h, 0, path.as_bytes(), false).unwrap();
        v.close(h).unwrap();
    }

    /// One of each step a restart must carry over: files, a mkdir, a
    /// directory rename, a set of times, and a fork with a file whose landing
    /// the root takes. Returns the fork.
    fn one_of_each(v: &mut TreeActor, round: &str) -> TreeId {
        let w = writer("w");
        put(v, ROOT, &format!("{round}-a"));
        put(v, ROOT, &format!("{round}-b"));
        v.mkdir(ROOT, &format!("{round}-d"), ATTRS, &w).unwrap();
        put(v, ROOT, &format!("{round}-d/f"));
        v.rename(
            ROOT,
            &format!("{round}-d"),
            &format!("{round}-moved"),
            RenameMode::NoReplace,
            &w,
        )
        .unwrap();
        v.set_times(
            ROOT,
            &format!("{round}-a"),
            Some(SetTime::At(7_000)),
            Some(SetTime::At(9_000)),
            &w,
        )
        .unwrap();
        v.set_times(
            ROOT,
            &format!("{round}-moved"),
            None,
            Some(SetTime::At(11_000)),
            &w,
        )
        .unwrap();
        let fork = rowless_fork(v);
        put(v, fork, &format!("{round}-forked"));
        while v.take_next(ROOT).unwrap() == Took::Taken {}
        fork
    }

    /// A start after a kill, its built point past its checkpoint, reads each
    /// tree once: the checkpoint's object numbers and locals are carried to
    /// the built point by the built log's moves, never by reading the trees
    /// at the checkpoint. Every entry comes back with its number, times and
    /// mode, a fork dropped after the checkpoint included.
    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "the engine's drop, below the store"
    )]
    fn a_restart_after_a_kill_reads_each_tree_once() {
        let tmp = tempfile::tempdir().unwrap();
        let mut v = new_actor_with(tmp.path(), never_due());
        let first = one_of_each(&mut v, "one");
        compact_now(&v);
        let second = one_of_each(&mut v, "two");
        put(&mut v, second, "kept-in-fork");
        v.set_times(ROOT, "one-b", Some(SetTime::At(13_000)), None, &writer("w"))
            .unwrap();
        v.unlink(ROOT, "two-b", &writer("w")).unwrap();
        v.settle().unwrap();
        v.drop_fork(first, |_| Ok(Vec::new())).unwrap();
        v.settle().unwrap();
        let before = every_node(&v);
        assert!(before.keys().any(|(tree, _)| *tree == second));
        assert!(!before.keys().any(|(tree, _)| *tree == first));
        // No compaction at the stop: the built point is past the checkpoint.
        drop(v);
        let built = checkpoint_in(&tmp.path().join(JOURNAL)).built;
        let (_, entries) = BuiltLog::open(&tmp.path().join("built.log")).unwrap();
        assert!(built_log::built_through(&entries) > built);
        history::TREE_READS.with(|n| n.set(0));
        let v = reopen(tmp.path());
        assert_eq!(
            history::TREE_READS.with(std::cell::Cell::get),
            1,
            "a start reads each tree once"
        );
        assert_eq!(every_node(&v), before);
    }

    #[test]
    fn restart_replays_from_the_checkpoint() {
        use std::os::unix::process::ExitStatusExt;
        let tmp = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tree_actor::tests::restart_worker",
                "--nocapture",
            ])
            .env(RESTART_WORKER, tmp.path())
            .output()
            .unwrap();
        assert_eq!(output.status.signal(), Some(libc::SIGKILL), "{output:?}");
        let last: u64 = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix("LAST "))
            .unwrap()
            .parse()
            .unwrap();
        // The killed process's git children share its lease until they die.
        crate::state_area::TreeStateArea::at(tmp.path())
            .wait_for_lease()
            .unwrap();
        let frames = frames_of(tmp.path());
        assert!(
            matches!(frames[0].0.entry, Entry::Checkpoint { .. }),
            "the journal starts at the checkpoint"
        );
        let started = Instant::now();
        let v = super::test_support::reopen(tmp.path());
        let reopened = started.elapsed();
        println!(
            "restart_replays_from_the_checkpoint: reopen of {} files ({} after the checkpoint) in {reopened:?}",
            RESTART_FILES.0 + RESTART_FILES.1,
            RESTART_FILES.1
        );
        assert_eq!(v.durability().appended().get(), last);
        assert_eq!(
            v.files(TreeId::Root).unwrap().len(),
            RESTART_FILES.0 + RESTART_FILES.1
        );
        assert_eq!(v.settle().unwrap().get(), last);
        assert_eq!(v.read(TreeId::Root, "f599").unwrap(), b"599\n");
    }

    /// A file under constant writes never holds compaction back: once every
    /// step is built, the calls appended after the builder last read do not
    /// count, and the other files' saves go.
    #[test]
    fn compaction_progresses_under_constant_writes_to_one_file() {
        use std::sync::mpsc::{self, sync_channel};
        let tmp = tempfile::tempdir().unwrap();
        let mut v = new_actor(tmp.path());
        let w = writer("w");
        let generation = v.history().checkpointed().generation;
        let log = v.write_open(ROOT, "log", &w, Some(ATTRS)).unwrap();
        let big = v.write_open(ROOT, "big", &w, Some(ATTRS)).unwrap();
        v.settle().unwrap();
        // Hold the builder in the fsync it makes before its batch.
        let (entered, inside) = sync_channel::<()>(0);
        let (release, released) = mpsc::channel::<()>();
        let released = std::sync::Mutex::new(released);
        v.durability().hold_fsync_with(move || {
            let _ = entered.send(());
            let _ = released.lock().map(|r| r.recv());
        });
        let chunk = vec![b'x'; 33 << 20];
        for _ in 0..2 {
            v.write(big, 0, &chunk, true).unwrap();
        }
        v.close(big).unwrap();
        let step = v.durability().appended();
        inside.recv().unwrap();
        // Its batch reads through the close; the log's writes come after it.
        for _ in 0..2 {
            v.write(log, 0, b"line\n", true).unwrap();
        }
        release.send(()).unwrap();
        drop((release, inside));
        v.history().wait_built(step).unwrap();
        // The built event of the close's batch compacts, on history's
        // thread: the log's writes after it hold nothing back.
        let published = v.history().wait_checkpointed(generation).unwrap();
        v.history().wait_compacted(published.generation).unwrap();
        assert!(v.metrics().journal_dropped >= 1);
        // The linked files: an unlinked segment a holder still reads counts
        // in `Durability::len` until it lets go (JC6), which the deferred
        // drops do on their own thread.
        let linked: u64 = fs::read_dir(tmp.path().join(JOURNAL))
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                name.ends_with(".seg") || name.starts_with("carry-")
            })
            .map(|entry| entry.metadata().unwrap().len())
            .sum();
        assert!(linked < (66 << 20) - (32 << 20), "{linked} bytes");

        v.close(log).unwrap();
        drop(v);
        let v = reopen(tmp.path());
        assert_eq!(v.read(ROOT, "log").unwrap(), b"line\nline\n");
        assert_eq!(v.read(ROOT, "big").unwrap().len(), 66 << 20);
    }

    /// The built event wakes the actor: once a close's save is built, one
    /// `progress` (what a view's worker runs at each built event) takes the
    /// builder's map read from the checkout, with no further step, and the
    /// saved map lets go of its journal frames.
    #[test]
    fn a_built_event_lets_the_saved_map_go_of_its_frames_without_a_step() {
        let tmp = tempfile::tempdir().unwrap();
        let identity = VolumeIdentity {
            name: agentfs_contracts::name::VolumeName::parse("test").unwrap(),
            id: agentfs_contracts::volume::VolumeId(uuid::Uuid::from_u128(1)),
        };
        let rec = Recording::create(tmp.path(), &identity, None, &PodContext::default()).unwrap();
        let h = rec
            .actor()
            .unwrap()
            .write_open(ROOT, "a", &writer("w"), Some(ATTRS))
            .unwrap();
        rec.actor().unwrap().write(h, 0, b"bytes", false).unwrap();
        rec.actor().unwrap().close(h).unwrap();
        rec.settle().unwrap();
        let on_frames = || {
            let actor = rec.actor().unwrap();
            let object = actor.object_at(ROOT, "a").unwrap();
            actor.trees[&ROOT].bytes[&object].on_frames()
        };
        assert!(on_frames(), "no step has taken the built map yet");
        rec.progress().unwrap();
        assert!(!on_frames(), "the built event took the built map");
        assert_eq!(rec.actor().unwrap().read(ROOT, "a").unwrap(), b"bytes");
    }
}
