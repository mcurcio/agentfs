//! The model: the root and each fork as a git branch, each save a commit naming
//! one writer, and the owner's rules on top (MODEL.md).
//!
//! | Rule (MODEL.md) | Here |
//! |---|---|
//! | 1. Like a Linux filesystem | a close ([`World::close`]) is never refused; its save is a commit on the writer's tree at once, its first parent the tree's head at that moment |
//! | 2. One landing queue per tree | [`World::queue_len`]: a FIFO of [`Entry`](crate::queue::Entry)s per tree (`queue`); a [`TreeStep::Next`] takes its head, or records that it waits (rule 9) |
//! | 3. The upstream's queue decides | `land` (a fork's commit into its upstream) is the only place a collision with the upstream is decided, through `judge` and the referee's land (`referee`, called by `resolve`): per line, a line written over the upstream's replaces it, a stale one is dropped, and of two concurrent lines the upstream's wins; then each change (a save, a transaction's commit) is judged whole: one lost line and none of it applies (rule 3e). `sync` decides nothing: it takes the upstream's version and keeps only the fork's lines the upstream's queue has not taken yet (the referee's sync, called by `adopt`) |
//! | 4. Nothing waits behind a collision | there is no held state: a collision is recorded as a [`Collision`] and in git (a trailer of the take's result commit, [`COLLISION`]), the fork's losing commit kept under `refs/collisions/<n>`, which a mirror later pushes with the root ([`crate::service::Step::Push`], due once a [`TreeMoved`] moved the root or named a collision ref), and the queue moves on |
//! | 5. Transactions | [`World::begin`]: a branch `txn/<n>` frozen at the fork's head, which never moves, and an index ([`Txn::index`]) where its saves stage, with no commit; [`World::commit_txn`] records it as one commit T on begin (the index as one save over begin's, [`content::one_save`]) and lands T in the fork like a child's commit, a fast-forward if the fork is still at begin, else whole or not at all (the fork is its upstream, so the fork's lines win), and answers whether it lost, with every line of T that did not apply; [`World::rollback`] drops it, and so does a crash ([`World::crash`]). While one is open, other I/O on its files in the fork is accepted and applies in order after it ends ([`World::deferred`], kept by `queue`, R5.3) |
//! | 6. Attribution | every commit names one writer in an `Agentfs-Writer` trailer; a sync is a merge with the upstream's commit as second parent |
//! | 7. Full lineage | a landing is a merge with the fork's commit as second parent (or a fast-forward), so a tree's history reaches every change it took, the losers included; each fork commit lands on its own |
//! | 8. A save records the write calls | [`World::write`] keeps each byte call ([`Write`](crate::recording::Write): an `O_APPEND` write, `pwrite`, `ftruncate`; [`World::open_trunc`] for `O_TRUNC`) on the open file; [`World::close`] applies them to the tree's head then: an append's bytes go after the file's last byte, finishing a partial last line (a version of it) and then making new lines; other calls leave bytes the save aligns with the head's lines (rule 10). [`World::edit`] makes a test's line edit as a program's byte calls (`program`) |
//! | 9. A take locks the files it overwrites | [`World::open_write`]; a [`TreeStep::Next`] whose sync or landing would overwrite a file open for writing in that tree waits ([`World::waits`]) until the close; else it takes its entry, locks its files and writes them in that one step ([`World::last_take`]), so no call runs while a take holds a file (the owner, 2026-11-08, finding 49: "B"); a client's death ([`World::end_client`], [`World::end_root_client`]) closes its files; a file open inside a fork's transaction counts as open in the fork for every take into it (R9.18) |
//! | 10. Line identity | a save derives identities from the bytes at close: it aligns them with the head's lines once, by git's histogram diff (`align`), and records the result: each new line an identity, each changed line a new version written over the version it replaced; the referee and a sync then compare versions of one identity, never bytes or positions (the referee: `referee/placing.rs` places them); a line a take (a landing, or a transaction's commit into its fork: the referee is given no direction) would put after the upstream's unfinished last line collides with it (R10.4, R10.5), and so does an unfinished line a take would put in front of a line the upstream keeps (R10.8, R10.11); until the upstream decides, a sync hides the upstream's unfinished last line in front of an undecided line (R10.6) and the upstream's lines after an undecided unfinished line (R10.9) |
//! | 9, progress (git-model.md §6) | P1: a [`TreeStep::Next`] takes the first entry no earlier waiting entry shares a file or a source with (`queue`'s scan), so several may wait ([`World::waits`]); no call ever waits on a waiting entry (P3 is gone, the owner's decision of 2026-11-04): a new open of a file a waiting entry waits for is granted; P2, the prefix sync: a sync delivers the upstream's commits in order up to the first whose delivery would overwrite a file open for writing in the fork, and waits for the rest (`queue`'s prefix, its `Cut`) |
//! | 11. Deletes and renames | a file's name line: [`World::rename`] writes a new version, [`World::unlink`] a deleted one; the referee's land applies the per-line rule to it and couples a file's existence with its content. [`World::create`] makes a file (an unborn identity); an open holds an object ([`Handle::object`](crate::recording::Handle::object)), so a close saves to the file its object is named by ([`World::named`]) or, for an orphan, nothing ([`Orphan`](crate::recording::Orphan), kept by `recording`); a rename-over from a new file is an atomic save, a rewrite of the replaced file |
//! | 12. The journal (git-model.md §3) | an open's calls are its journal; [`World::crash`] saves each open from it once (the `Agentfs-Open` trailer, [`World::saved`]); a take is one step, so none is in progress at a crash |
//! | 13. Metadata | [`World::set_meta`] writes a record ([`entries`]); `resolve` asks `entries::land` before the referee, and a loss there loses the change whole; `adopt` keeps the fork's undecided records (`entries::sync`) |
//! | 14. Directories | [`World::mkdir`], [`World::rmdir`], and [`World::rename`] of a directory (one commit moving every entry under it); judged and synced as rule 13 |
//! | 15. Links | [`World::symlink`]: a file whose bytes are its target, made by one commit |
//! | 16. Database groups | `points` (this module's own): a member's calls ([`World::open_member`], [`World::member_write`], [`World::member_fsync`], ...) and the points they make, each a commit on the tree's head before the call returns; `resolve` asks [`groups::land`] and `adopt` [`groups::sync`], a group one version; [`World::write_open`] and the take's keys hold a group's one lock key; [`World::create_fork`] makes the upstream's point first, unless its `-journal` is in use; [`World::recover`] the restart's, every group whole, named by the volume; [`World::rename`] onto a member's name fails with `EXDEV` |
//!
//! No clock: commits carry a fixed date (`git.rs`) and order comes only
//! from the queues and from git history.

use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::calls::{
    CallError, Caller, Client, EntryCollision, GroupShown, HandleId, History, Recorded,
    RecordedCall, Shown, ShownCollision, Took, TreeCalls, TreeId, TxnId, gather_collisions,
    gather_entry_collisions, out_of_scope, shown_entries,
};
use crate::content::{self, Content, Edit, Layout, Line, PATHS, UNBORN};
use crate::entries::{self, Entries, Meta, Raw, Writes};
use crate::git::{git, git_in, try_git};
use crate::groups::{self, Groups};
use crate::nested::{self, Crossing};
use crate::patches::{self, Verdict};
use crate::program;
pub use crate::program::LineEdit;
use crate::queue::{
    self, Choice, Cut, Entry, Keys, Plans, Queues, Take, TakeRecord, Waiting, name_key,
};
use crate::recording::{self, Files, Handle, Kind, Recording, Save, Saved, Target, Write};
use crate::referee::{self, Incoming, Lost};

mod points;
pub use points::Exdev;

/// The design choice under rules 2 and 3: how a sync builds the fork's
/// new version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergeRule {
    /// Per line, from git alone. A sync takes the upstream's current version
    /// and keeps each fork line whose writing commit (`git blame`) the
    /// upstream's lineage does not reach yet: a line still waiting for the
    /// upstream's queue to decide it. The model's choice.
    PerLine,
    /// git's own three-way merge of the upstream's current version into the
    /// fork (`git merge-tree -X ours`, git's merge base): a conflicting
    /// hunk keeps the fork's side, since a fork never decides a collision.
    /// Crossing syncs and landings give two merge bases, so the fork keeps
    /// a line the upstream already decided against (coherence finding 1); a
    /// hunk spans neighbouring lines (coherence finding 6).
    GitMergeBase,
}

#[derive(Clone, Copy, Debug)]
pub struct Policies {
    pub merge: MergeRule,
    pub layout: Layout,
}

impl Default for Policies {
    /// The model's choices: per-line syncs, slots on separate hunks.
    fn default() -> Self {
        Self {
            merge: MergeRule::PerLine,
            layout: Layout::Separated,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Life {
    Open,
    /// Its client left; it drops once its commits have landed and it has
    /// no live child.
    Ended,
    Dropped,
}

/// Rule 5: an open transaction: a branch `txn/<n>` frozen at the fork's
/// head at begin, which never moves, and its index, where its saves stage.
/// No commit is made before its commit (MODEL.md rule 5).
#[derive(Clone, Debug)]
pub struct Txn {
    pub id: TxnId,
    /// The fork's head at begin: the commit `txn/<n>` holds until the
    /// transaction ends.
    pub start: String,
    /// The index: a git tree id (in no commit, on no ref), begin's tree
    /// with every staged save applied, its records raw, as a save on it
    /// writes them. What the program reads and the next save applies to.
    pub index: String,
    /// Every version it staged, in order, superseded ones included.
    pub staged: Vec<Edit>,
    /// The opens it staged a save of, in order: its commit names each
    /// (`Agentfs-Open`).
    pub opens: Vec<HandleId>,
}

/// One save staged in a transaction's index (rule 5): the index before and
/// after it, and the open and byte calls it saved, as the program made
/// them. `check` holds every staged save to the rules every save meets
/// (rule 10's alignment, rule 8's `O_APPEND`), read from the two trees.
#[derive(Clone, Debug)]
pub struct Staged {
    pub txn: TxnId,
    pub before: String,
    pub after: String,
    pub open: Option<HandleId>,
    pub calls: Option<Vec<Write>>,
}

pub struct Fork {
    pub id: TreeId,
    pub upstream: TreeId,
    /// Its one client's writer name.
    pub writer: String,
    pub life: Life,
    pub head: String,
    pub txn: Option<Txn>,
}

/// Where a collision was decided: always an upstream's queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    /// A fork's commit into its upstream.
    Landing,
    /// A transaction's branch into its fork, at commit: the fork is the
    /// transaction's upstream.
    Transaction,
}

/// Why a version lost (rule 3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum By {
    /// A same-line collision: the version and the upstream's were each
    /// written without seeing the other. Or a line placed after the
    /// upstream's unfinished last line, unseen by its writer (R10.4).
    Line,
    /// A file rule (rule 11): an unlink the upstream's unseen line defeated,
    /// an edit of a file the upstream unlinked, half of a rename-over, a
    /// path clash. Its lost and won versions may be of different lines.
    File,
    /// A line that did not collide itself, of a change that lost whole
    /// (rule 3e: a save, or a transaction, lands whole or loses whole): its
    /// `won` is the upstream's version that decided the change's loss, named
    /// by a `Line` or `File` collision of the same change, or of rules 13 and 14
    /// (the three below): then, the upstream's version of the same line, or for a
    /// line the upstream lacks, its version of the file's name line.
    Whole,
    /// Rule 13: the upstream holds metadata the change's writer never saw. Its
    /// `path` is the entry ([`entries::Key::label`]), its one line `meta`, and its
    /// lost and won the change's value and the upstream's ([`entries::value_text`]).
    Metadata,
    /// Rule 14: the change removes or moves a directory, or puts an entry onto a
    /// path, where the upstream has an entry its writer never saw. Its one line is
    /// `dir`, its lost what the change put there, its won that entry's path.
    DirectoryNotEmpty,
    /// Rule 14: the change puts an entry into a directory the upstream no longer
    /// has and did not make it. Its one line is `dir`, its lost the entry's path.
    DirectoryGone,
    /// R16.2: the change's point of a group lands over a version of it the
    /// upstream no longer holds, so the upstream's version wins whole. Its `path`
    /// is the group, its one line `group`, its lost and won the two versions
    /// ([`groups::Loss`]).
    Group,
}

impl By {
    /// The cause as a collision record names it: `Line`, `File` and `Whole`, and
    /// rules 13 and 14's `metadata`, `directory-not-empty` and `directory-gone`,
    /// the words the library's records use.
    pub fn word(self) -> &'static str {
        match self {
            By::Line => "Line",
            By::File => "File",
            By::Whole => "Whole",
            By::Metadata | By::DirectoryNotEmpty | By::DirectoryGone => {
                self.cause().map_or("", entries::Cause::word)
            }
            By::Group => "group",
        }
    }

    /// A loss by rules 13 and 14, about an entry rather than a line.
    pub fn of_entry(self) -> bool {
        self.cause().is_some()
    }

    /// Rules 13 and 14's cause of a loss by them.
    pub fn cause(self) -> Option<entries::Cause> {
        match self {
            By::Metadata => Some(entries::Cause::Metadata),
            By::DirectoryNotEmpty => Some(entries::Cause::DirectoryNotEmpty),
            By::DirectoryGone => Some(entries::Cause::DirectoryGone),
            By::Line | By::File | By::Whole | By::Group => None,
        }
    }

    fn of(c: entries::Cause) -> Self {
        match c {
            entries::Cause::Metadata => By::Metadata,
            entries::Cause::DirectoryNotEmpty => By::DirectoryNotEmpty,
            entries::Cause::DirectoryGone => By::DirectoryGone,
        }
    }
}

/// Rule 3's event: a change into an upstream lost, whole (rule 3e). One
/// record per file and cause ([`By`]); every record of one change names
/// the same `loser` and `result`.
#[derive(Clone, Debug)]
pub struct Collision {
    /// The tree that decided it: the upstream the incoming change landed in.
    pub tree: TreeId,
    pub direction: Direction,
    /// The file (its identity) the lost versions are of.
    pub path: String,
    /// The line identities the incoming change lost (a file's name line
    /// is the file's identity).
    pub lines: Vec<String>,
    /// The incoming versions of those lines, which lost.
    pub lost: Vec<String>,
    /// The tree's versions that won (it kept them), one for each lost: of
    /// the same line, or, per [`By`] or R10.4, the line that decided the loss.
    pub won: Vec<String>,
    pub by: By,
    /// The tree's head before the take: the upstream's version, which won.
    pub winner: String,
    /// The change that lost, whole: a save, a transaction's commit or (a
    /// nested fork's) landing commit, or the transaction's branch at
    /// its commit. Kept reachable by `reference`.
    pub loser: String,
    /// The tree's commit after the take (or the transaction's commit).
    pub result: String,
    pub reference: String,
}

/// How a transaction ended (rule 5), with what it staged: `check` judges
/// its one commit, read from git (every version of it in the fork at
/// commit, or all named in the answer of a commit that lost), and holds a
/// rollback's every staged version discarded.
#[derive(Clone, Debug)]
pub struct Ended {
    pub fork: TreeId,
    pub txn: TxnId,
    /// Begin's commit and the index at the end (git objects).
    pub start: String,
    pub index: String,
    pub staged: Vec<Edit>,
    pub how: TxnEnd,
    /// The fork's commit that carries it, when committed.
    pub result: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TxnEnd {
    Commit(TxnOutcome),
    /// Rollback, abandon, or the client's death.
    Rollback,
}

/// What a transaction's commit tells the program (rule 5). Nothing refuses
/// a commit. It lands in the fork as a child's change
/// does in its upstream, whole or not at all (rule 3e): the fork's own
/// concurrent line wins a collision, and then none of the transaction's
/// lines apply; the answer names every staged line that did not, so the
/// program is told.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TxnOutcome {
    /// Every staged line applied.
    Committed,
    /// A staged line collided and the fork's line won, so the whole
    /// transaction lost: none of its lines applied. Each staged line that
    /// did not, with the fork's version that won it, or for a line that
    /// did not collide itself the one that decided the loss.
    Lost { lines: Vec<Overwritten> },
    /// It staged nothing, or what it staged changes nothing over begin
    /// (every line written back, every file it created ended): no commit.
    Empty,
}

/// A staged line a transaction's commit did not apply: the fork's
/// concurrent version `kept` won it, or decided the transaction's loss
/// ([`By::Whole`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Overwritten {
    pub path: String,
    /// The staged version's line identity.
    pub line: String,
    pub staged: String,
    pub kept: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ModelError {
    /// The fork has one open already.
    InTransaction,
    NoTransaction,
    Ended,
}

/// A step of the trees the scheduler can take: each completes at once (a
/// [`TreeStep::Next`] may record that its head waits). The mirror's push is the
/// history service's ([`crate::service::Step`]).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum TreeStep {
    /// A take, one atomic step (the owner, 2026-11-08, finding 49: "B"):
    /// choose the first entry of a tree's queue P1 lets go, lock the files it
    /// overwrites and write them, with no call in between; or, if a client of
    /// that tree has one of them open for writing, record that it waits for
    /// those to close (rule 9).
    Next(TreeId),
    Drop(TreeId),
    /// Rules 18 and 19, the patch run's next step: the next patch in number
    /// order is taken as a keyed fork made at its parent ([`World::apply_patch`]),
    /// its landing queued in the root. At a start, once the root's queue is
    /// drained, any patch; while the root serves, only a live one, and none
    /// past an earlier at-start patch: the live run stops there.
    Apply,
    /// Rule 18, a start's row step (patches.md, "One change per patch, after
    /// any crash"): the at-start patch whose take reached the root's history
    /// with no verdict gets its verdict, read from history ([`World::record_patch`]),
    /// before the run judges anything else. A live patch's verdict is in its
    /// take's own step instead (R19.4).
    Record,
    /// The start's patch run is done: the root serves again ([`World::boot`]).
    Serve,
}

/// Tree history's notice that a tree's head moved (system.md's `TreeMoved`,
/// less `paths`): what a mirror reads to know it is due ([`World::moves`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeMoved {
    pub tree: TreeId,
    /// The head before; none for a tree's first head.
    pub from: Option<String>,
    pub to: String,
    /// The refs (`refs/collisions/<n>`) the take that moved it recorded, in order.
    pub collisions: Vec<String>,
}

/// One take of a change into a tree (a landing, or a transaction's commit
/// into its fork), as `check` reads it: the change with the base its own
/// edit is read against, and whether it won.
#[derive(Clone, Debug)]
pub struct Landed {
    pub tree: TreeId,
    pub direction: Direction,
    /// The tree's head before the take, and its commit after.
    pub before: String,
    pub result: String,
    /// A commit, or a transaction's branch head.
    pub change: String,
    /// The change's first parent, or the commit the transaction began on.
    pub base: String,
    pub won: bool,
}

/// One take's result: the tree after the change, if it won, and its
/// collisions, if it lost (rule 3e).
#[derive(Clone, Debug)]
pub struct Merged {
    tree: String,
    /// The files the result changes.
    files: BTreeSet<String>,
    collisions: Vec<Lost>,
}

static WORLDS: AtomicU32 = AtomicU32::new(0);

/// The trailer of a take's result commit naming one of its collision records
/// (R5.1, R9.9): the decision lives on that commit, in its tree's history. A
/// losing commit cannot be edited after it is made, so it holds none.
pub const COLLISION: &str = "Agentfs-Collision";

/// One collision record as its result commit's trailer holds it: the deciding
/// tree's branch name, the file, the cause, the losing change and its ref, the
/// lines, and the lost and winning versions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decision {
    pub tree: String,
    pub path: String,
    pub by: String,
    pub loser: String,
    pub reference: String,
    pub lines: Vec<String>,
    pub lost: Vec<String>,
    pub won: Vec<String>,
}

impl Decision {
    pub fn of(c: &Collision, names: &TreeNames) -> Self {
        Self {
            tree: names.name(c.tree),
            path: c.path.clone(),
            by: c.by.word().to_string(),
            loser: c.loser.clone(),
            reference: c.reference.clone(),
            lines: c.lines.clone(),
            lost: c.lost.clone(),
            won: c.won.clone(),
        }
    }

    fn render(&self) -> String {
        format!(
            "{}: {} {} {} {} {} {} {} {}\n",
            COLLISION,
            self.tree,
            self.path,
            self.by,
            self.loser,
            self.reference,
            self.lines.join(","),
            self.lost.join(","),
            self.won.join(",")
        )
    }

    fn parse(s: &str) -> Option<Self> {
        let f: Vec<&str> = s.split(' ').collect();
        let list = |x: &str| x.split(',').map(str::to_string).collect();
        let [tree, path, by, loser, reference, lines, lost, won] = f[..] else {
            return None;
        };
        Some(Self {
            tree: tree.into(),
            path: path.into(),
            by: by.into(),
            loser: loser.into(),
            reference: reference.into(),
            lines: list(lines),
            lost: list(lost),
            won: list(won),
        })
    }
}

/// Every collision record in the commits `rev` lists (`git log`'s arguments)
/// in `repo`, with the commit that holds it: read from git alone.
pub fn decisions_in(repo: &Path, rev: &[&str]) -> Vec<(String, Decision)> {
    let format =
        format!("--format=%H%x1f%(trailers:key={COLLISION},valueonly,unfold,separator=%x1f)");
    let mut args = vec!["log", format.as_str()];
    args.extend(rev);
    let mut out = Vec::new();
    for line in git(repo, &args).lines() {
        let mut fields = line.split('\x1f');
        let on = fields.next().expect("a commit");
        for rec in fields.map(str::trim).filter(|r| !r.is_empty()) {
            out.push((
                on.to_string(),
                Decision::parse(rec).expect("a collision record in a commit's trailers"),
            ));
        }
    }
    out
}

/// The root's name in git, the model's one text for it: `root`, the
/// identity the engine also names it by (`TreeId`'s text in `agentfs-core`).
/// No name is configured: the name the root is published under is the
/// publisher's, outside the model. The digest labels the root `T0`.
pub const MODEL_ROOT: &str = "root";

/// How the model names its trees in git: the root `root` ([`MODEL_ROOT`]),
/// fork `n` as `fork/<n>`, transaction `n` as `txn/<n>`, each under
/// `refs/heads/`. The one place that names a tree.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TreeNames;

impl TreeNames {
    /// The model's names; nothing is configured.
    pub fn new() -> Self {
        Self
    }

    /// Tree `t`'s name, as its commits' `Agentfs-Tree` gives it.
    pub fn name(&self, t: TreeId) -> String {
        if t == TreeId::ROOT {
            MODEL_ROOT.to_string()
        } else {
            format!("fork/{}", t.number())
        }
    }

    /// The ref holding `t`'s head.
    pub fn branch(&self, t: TreeId) -> String {
        format!("refs/heads/{}", self.name(t))
    }

    /// Transaction `id`'s branch name (no commit names it: its one commit
    /// names its fork).
    pub fn txn_name(id: TxnId) -> String {
        format!("txn/{id}")
    }

    /// The ref holding transaction `id`'s head.
    pub fn txn_branch(id: TxnId) -> String {
        format!("refs/heads/{}", TreeNames::txn_name(id))
    }
}

pub struct World {
    pub policies: Policies,
    /// How this world names its trees in git.
    names: TreeNames,
    root: PathBuf,
    repo: PathBuf,
    root_head: String,
    pub forks: BTreeMap<TreeId, Fork>,
    next_fork: u32,
    next_txn: TxnId,
    /// Each tree's queue, its waiting entries and its deferred calls (rules 2 and 9, R5.3).
    queues: Queues,
    /// Opens, their objects and calls, and what their saves recorded (rules 8, 10, 11).
    recording: Recording,
    /// The last queue step's take, if it took: for the checks.
    last_take: Option<(TreeId, TakeRecord<Merged>)>,
    /// The files each landing commit's own changes touch, cached.
    touches: RefCell<BTreeMap<String, BTreeSet<String>>>,
    pub collisions: Vec<Collision>,
    /// Every token that entered a tree: written in it, carried into it by a
    /// landing or a transaction (whether it won or lost there), or taken
    /// from the upstream by a sync.
    pub entered: Vec<(TreeId, Edit)>,
    /// Every sync that moved a fork: (the fork, the upstream's head it
    /// carried, the fork's head after, `entered.len()` when it began).
    pub syncs: Vec<(TreeId, String, String, usize)>,
    /// Every take of changes into a tree, a transaction's commit included.
    pub landings: Vec<Landed>,
    /// Landings that were fast-forwards.
    pub fast_forwards: usize,
    /// Tokens of rolled-back transactions.
    pub discarded: BTreeSet<String>,
    /// Every save staged in a transaction's index, in order.
    pub staged: Vec<Staged>,
    pub ended: Vec<Ended>,
    pub log: Vec<String>,
    /// The repository's files, through the one object cache.
    objects: GitFiles,
    /// Each version's writing commit, and each commit's parents.
    origins: RefCell<BTreeMap<String, String>>,
    parents: RefCell<BTreeMap<String, Vec<String>>>,
    ancestry: RefCell<BTreeMap<(String, String), bool>>,
    over: RefCell<BTreeMap<String, Vec<String>>>,
    /// Every move of a head, oldest first: what tree history publishes.
    moves: Vec<TreeMoved>,
    /// Syncs that delivered only a prefix of the upstream's commits (P2),
    /// counted so a run can show it met them.
    pub prefix_syncs: usize,
    /// The calls made, as [`crate::calls`] records them, when recording.
    trace: Option<Vec<Recorded>>,
    /// Inside a call that records itself as one: nothing it does records.
    trace_mute: bool,
    /// What tells this world's trace file from another's (a seed).
    trace_label: Option<String>,
    /// Whether a call has made a directory or set metadata (rules 13 to 15).
    /// Until one has, no tree holds a record ([`entries`]), so none is read:
    /// the random runs make none, and read git no more than before.
    entries_used: bool,
    /// Each commit's or tree's records, read once (objects never change).
    records: RefCell<BTreeMap<String, Raw>>,
    /// This world's name for its trace and digest files, taken at the first
    /// ask ([`World::run_name`]).
    run_name: OnceCell<String>,
    /// Rule 16: every tree's members, their opens, and the group calls made.
    groups: Groups,
    /// Rules 18 and 19: the next patch number a producer gives.
    next_patch: u32,
    /// The next number of a line a patch writes (`p<n>.<k>`), across numbers
    /// and replacements, so no two patch lines share an identity.
    next_patch_line: u32,
    /// Whether each patch tip asks for live landing, read from its trailer once
    /// (a commit never changes).
    live_tips: RefCell<BTreeMap<String, bool>>,
    /// A start's patch run is going on: at-start patches may land, and no
    /// client calls (rules 18 and 19). False while the root serves.
    booting: bool,
}

/// The trailer naming the open a save came from (git-model.md §3).
pub const OPEN: &str = "Agentfs-Open";

/// Recording's port over the repository: each file at a commit or tree, read
/// once with `git cat-file` and cached (objects never change). The world's one
/// object cache.
struct GitFiles {
    repo: PathBuf,
    objects: RefCell<BTreeMap<String, Content>>,
}

impl Files for GitFiles {
    fn file(&self, at: &str, p: &str) -> Content {
        let spec = format!("{at}:{p}");
        if let Some(c) = self.objects.borrow().get(&spec) {
            return c.clone();
        }
        let c = Content::parse(&git(&self.repo, &["cat-file", "-p", &spec]))
            .expect("a model file in git");
        self.objects.borrow_mut().insert(spec, c.clone());
        c
    }
}

fn message(subject: &str, writer: &str, cause: &str, tree: &str) -> String {
    format!("{subject}\n\nAgentfs-Writer: {writer}\nAgentfs-Cause: {cause}\nAgentfs-Tree: {tree}\n")
}

impl World {
    pub fn new(policies: Policies, names: TreeNames) -> Self {
        let root = std::env::temp_dir().join(format!(
            "agentfs-model-{}-{}",
            std::process::id(),
            WORLDS.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).expect("create the repository");
        let root_name = names.name(TreeId::ROOT);
        git(&repo, &["init", "-q", "-b", &root_name]);
        let objects = GitFiles {
            repo: repo.clone(),
            objects: RefCell::new(BTreeMap::new()),
        };
        let mut w = Self {
            policies,
            names,
            root,
            repo,
            root_head: String::new(),
            forks: BTreeMap::new(),
            next_fork: 1,
            next_txn: 1,
            queues: Queues::default(),
            recording: Recording::new(),
            last_take: None,
            touches: RefCell::new(BTreeMap::new()),
            collisions: Vec::new(),
            entered: Vec::new(),
            syncs: Vec::new(),
            landings: Vec::new(),
            fast_forwards: 0,
            discarded: BTreeSet::new(),
            staged: Vec::new(),
            ended: Vec::new(),
            log: Vec::new(),
            objects,
            origins: RefCell::new(BTreeMap::new()),
            parents: RefCell::new(BTreeMap::new()),
            ancestry: RefCell::new(BTreeMap::new()),
            over: RefCell::new(BTreeMap::new()),
            moves: Vec::new(),
            prefix_syncs: 0,
            trace: std::env::var_os(TRACE_DIR).map(|_| Vec::new()),
            trace_mute: false,
            trace_label: None,
            entries_used: false,
            records: RefCell::new(BTreeMap::new()),
            run_name: OnceCell::new(),
            groups: Groups::default(),
            next_patch: 1,
            next_patch_line: 1,
            live_tips: RefCell::new(BTreeMap::new()),
            booting: false,
        };
        let files = PATHS
            .iter()
            .map(|p| (p.to_string(), Content::root(p)))
            .collect();
        let tree = w.tree_with(None, &files);
        let c = w.commit(&[], &tree, "agentfs", "Root", &root_name);
        w.set_head(TreeId::ROOT, &c, Vec::new());
        if !matches!(policies.merge, MergeRule::PerLine) || policies.layout != Layout::Separated {
            w.trace_call(out_of_scope("policy"));
        }
        w
    }

    pub fn repo(&self) -> &Path {
        &self.repo
    }

    /// Every move of a head, oldest first, the root's first included:
    /// append-only, so a reader keeps how far it has read.
    pub fn moves(&self) -> &[TreeMoved] {
        &self.moves
    }

    fn note(&mut self, s: String) {
        self.log.push(s);
    }

    /// Logs a scheduler's choice (a tree step or the history service's), so a
    /// failing seed's log replays it.
    pub fn note_step(&mut self, s: &dyn std::fmt::Debug) {
        self.note(format!("step {s:?}"));
    }

    // ── reads ────────────────────────────────────────────────────────────

    /// Tree `t`'s head. Panics on a tree never made.
    pub fn head(&self, t: TreeId) -> String {
        if t == TreeId::ROOT {
            self.root_head.clone()
        } else {
            self.forks[&t].head.clone()
        }
    }

    /// The tree `t` syncs from and lands into; none for the root. Panics on a
    /// tree never made.
    pub fn upstream_of(&self, t: TreeId) -> Option<TreeId> {
        (t != TreeId::ROOT).then(|| self.forks[&t].upstream)
    }

    /// How this world names its trees in git.
    pub fn names(&self) -> &TreeNames {
        &self.names
    }

    /// How many transactions began in this run (each has its own id, from 1).
    pub fn txns_begun(&self) -> TxnId {
        self.next_txn - 1
    }

    /// What tree `t` shows at path `p`: the file named `p` there.
    pub fn read(&self, t: TreeId, p: &str) -> Content {
        self.read_at(&self.head(t), p)
    }

    fn read_at(&self, at: &str, p: &str) -> Content {
        let f = self
            .lookup(at, p)
            .unwrap_or_else(|| panic!("no file named {p} at {at:.7}"));
        self.file(at, &f)
    }

    /// The identity of the file named `p` at commit `at`, if one is.
    pub fn lookup(&self, at: &str, p: &str) -> Option<String> {
        recording::lookup(&self.objects, at, p)
    }

    /// The path file `f` has in tree `t`; none if unlinked there.
    pub fn path_of(&self, t: TreeId, f: &str) -> Option<String> {
        self.file(&self.head(t), f).path().map(str::to_string)
    }

    /// The file at path `p` where client `c` reads, if any.
    fn client_lookup(&self, c: &Client, p: &str) -> Option<String> {
        self.lookup(&self.target_head(self.target_of(c)), p)
    }

    /// Whether path `p` is a directory where client `c` reads (rule 14).
    fn client_dir(&self, c: &Client, p: &str) -> bool {
        self.entries(&self.target_head(self.target_of(c)))
            .dirs
            .contains_key(p)
    }

    /// The path file `f` has where client `c` reads (its open
    /// transaction's branch, else its tree); none if unlinked there.
    pub fn client_path(&self, c: &Client, f: &str) -> Option<String> {
        let at = self.target_head(self.target_of(c));
        self.file(&at, f).path().map(str::to_string)
    }

    /// What a client's program reads at path `p`: its open transaction's
    /// branch (its own staged edits on the frozen snapshot), else its tree.
    pub fn client_reads(&self, c: &Client, p: &str) -> Content {
        self.read_at(&self.target_head(self.target_of(c)), p)
    }

    /// File `p` (its identity) at a commit or tree id, cached: objects
    /// never change.
    pub fn file(&self, at: &str, p: &str) -> Content {
        self.objects.file(at, p)
    }

    pub fn queue_len(&self, t: TreeId) -> usize {
        self.queues.len(t)
    }

    pub fn queue(&self, t: TreeId) -> Vec<Entry> {
        self.queues.entries(t)
    }

    /// The queue with each entry's number.
    pub fn queue_numbered(&self, t: TreeId) -> Vec<(u64, Entry)> {
        self.queues.numbered(t)
    }

    /// Every open file, and every deferred path call (R5.3).
    pub fn handles(&self) -> impl Iterator<Item = &Handle> {
        self.recording.handles()
    }

    pub fn handle(&self, h: HandleId) -> &Handle {
        self.recording.handle(h)
    }

    /// Every `OrphanDropped` event.
    pub fn orphans(&self) -> &[recording::Orphan] {
        self.recording.orphans()
    }

    /// Each save's write calls, as the program made them, by the save's
    /// commit: `check` reads rule 8's `O_APPEND` from them and the blobs,
    /// not from the replay.
    pub fn save_calls(&self) -> &BTreeMap<String, Vec<Write>> {
        self.recording.save_calls()
    }

    /// The root's clients that ended (rule 9: their end event released their
    /// locks).
    pub fn ended_root(&self) -> &BTreeSet<String> {
        self.recording.ended_root()
    }

    /// The take the last queue step made, with its tree, if it took one: what
    /// it locked and wrote (rule 9). None after a step that only waited.
    pub fn last_take(&self) -> Option<&(TreeId, TakeRecord<Merged>)> {
        self.last_take.as_ref()
    }

    /// Each tree whose queue head waits, with the files it waits for.
    pub fn waits(&self) -> &BTreeMap<TreeId, BTreeMap<u64, Waiting>> {
        self.queues.waits()
    }

    /// The files tree `t`'s waiting entries wait for: those of their files
    /// open for writing there.
    pub fn waiting_for(&self, t: TreeId) -> BTreeSet<String> {
        self.queues.waiting_for(t, &self.write_open(t))
    }

    /// R5.3: the calls deferred behind fork `f`'s transaction, in the order made.
    pub fn deferred(&self, f: TreeId) -> Vec<HandleId> {
        self.queues.deferred(f).collect()
    }

    /// What a client of `t` has open for writing, in `t` or in `t`'s open
    /// transaction (R9.18: a file open inside a transaction holds back every take
    /// into its fork until it closes), and what its deferred calls (R5.3) will
    /// save: each file and the name it has now (R9.1, [`queue::NAME_KEY`]), each
    /// read in its own target, at that target's head. An open whose object no path
    /// names (an orphan) has no file open.
    pub fn write_open(&self, t: TreeId) -> BTreeSet<String> {
        let mut targets = vec![Target::Tree(t)];
        if let Some(txn) = self.forks.get(&t).and_then(|f| f.txn.as_ref()) {
            targets.push(Target::Txn(t, txn.id));
        }
        targets
            .into_iter()
            .flat_map(|target| {
                let at = self.target_head(target);
                self.recording
                    .open_files(target, &at, &self.objects)
                    .into_iter()
                    .flat_map(move |f| [name_key(&self.file(&at, &f)), Some(f)])
            })
            .flatten()
            .chain(self.groups.open_keys(t))
            .collect()
    }

    /// The file open `h`'s object is in its target now: the live file
    /// whose object it is; none if no path names it (an orphan: its file
    /// was unlinked, or replaced by a rename-over or an atomic save, there).
    pub fn named(&self, h: &Handle) -> Option<String> {
        let at = self.target_head(h.target);
        self.recording.named(h, &at, &self.objects)
    }

    pub fn alive(&self, t: TreeId) -> bool {
        match self.upstream_of(t) {
            None => true,
            Some(_) => self.forks[&t].life != Life::Dropped,
        }
    }

    /// Every tree made in this run, dropped ones included: the root, then the
    /// forks in the order made.
    pub fn trees(&self) -> Vec<TreeId> {
        std::iter::once(TreeId::ROOT)
            .chain(self.forks.keys().copied())
            .collect()
    }

    pub fn live_trees(&self) -> Vec<TreeId> {
        let mut v = vec![TreeId::ROOT];
        v.extend(
            self.forks
                .values()
                .filter(|f| f.life != Life::Dropped)
                .map(|f| f.id),
        );
        v
    }

    /// `t` and every tree upstream of it, up to the root.
    pub fn upstream(&self, t: TreeId) -> Vec<TreeId> {
        let mut v = vec![t];
        while let Some(u) = v.last().and_then(|t| self.upstream_of(*t)) {
            v.push(u);
        }
        v
    }

    fn children(&self, t: TreeId) -> Vec<TreeId> {
        self.forks
            .values()
            .filter(|f| f.upstream == t && f.life != Life::Dropped)
            .map(|f| f.id)
            .collect()
    }

    // ── git plumbing ─────────────────────────────────────────────────────

    /// `base`'s tree (a commit or tree id; none: empty) with `files` replaced.
    fn tree_with(&self, base: Option<&str>, files: &BTreeMap<String, Content>) -> String {
        self.tree_writing(base, files, &Writes::new())
    }

    /// [`World::tree_with`], also writing records of directories and metadata
    /// (rules 13 and 14): each its new text, or removed.
    fn tree_writing(
        &self,
        base: Option<&str>,
        files: &BTreeMap<String, Content>,
        records: &Writes,
    ) -> String {
        let mut entries: BTreeMap<String, String> = BTreeMap::new();
        if let Some(base) = base {
            for line in git(&self.repo, &["ls-tree", base]).lines() {
                if let Some((_, name)) = line.split_once('\t') {
                    entries.insert(name.to_string(), line.to_string());
                }
            }
        }
        for (p, c) in files {
            let blob = git_in(
                &self.repo,
                &["hash-object", "-w", "--stdin"],
                &c.render(self.policies.layout),
            );
            entries.insert(p.clone(), format!("100644 blob {blob}\t{p}"));
        }
        for (name, text) in records {
            match text {
                Some(t) => {
                    let blob = git_in(&self.repo, &["hash-object", "-w", "--stdin"], t);
                    entries.insert(name.clone(), format!("100644 blob {blob}\t{name}"));
                }
                None => {
                    entries.remove(name);
                }
            }
        }
        let listing: String = entries.values().map(|l| format!("{l}\n")).collect();
        git_in(&self.repo, &["mktree"], &listing)
    }

    fn commit(&self, parents: &[&str], tree: &str, writer: &str, cause: &str, on: &str) -> String {
        self.commit_by(parents, tree, writer, cause, on, &[])
    }

    /// [`World::commit`]; a save from an open names it in one more trailer,
    /// `Agentfs-Open: <n>` (git-model.md §3), so a crash's replay of the
    /// journal never saves an open twice.
    fn commit_by(
        &self,
        parents: &[&str],
        tree: &str,
        writer: &str,
        cause: &str,
        on: &str,
        opens: &[HandleId],
    ) -> String {
        let mut msg = message(&format!("{cause} by {writer}"), writer, cause, on);
        for h in opens {
            msg.push_str(&format!("{OPEN}: {h}\n"));
        }
        self.commit_message(parents, tree, &msg)
    }

    /// A take's result commit, its decisions in its trailers (R5.1, R9.9).
    fn commit_deciding(
        &self,
        parents: &[&str],
        tree: &str,
        writer: &str,
        cause: &str,
        on: &str,
        decisions: &[Decision],
    ) -> String {
        let mut msg = message(&format!("{cause} by {writer}"), writer, cause, on);
        msg.extend(decisions.iter().map(Decision::render));
        self.commit_message(parents, tree, &msg)
    }

    fn commit_message(&self, parents: &[&str], tree: &str, msg: &str) -> String {
        let mut args = vec!["commit-tree", tree];
        for p in parents {
            args.extend(["-p", p]);
        }
        args.extend(["-F", "-"]);
        git_in(&self.repo, &args, msg)
    }

    /// `git update-ref`.
    fn update_ref(&mut self, args: &[&str]) {
        let mut v = vec!["update-ref"];
        v.extend(args);
        git(&self.repo, &v);
    }

    /// Moves tree `t`'s head to `c`, the one place a head moves, and publishes
    /// the move with the collision refs the take that moved it recorded
    /// ([`World::record`]'s, passed by value so none is dropped).
    fn set_head(&mut self, t: TreeId, c: &str, collisions: Vec<String>) {
        self.update_ref(&[&self.names.branch(t), c]);
        let head = match self.upstream_of(t) {
            None => &mut self.root_head,
            Some(_) => &mut self.forks.get_mut(&t).expect("fork").head,
        };
        let from = std::mem::replace(head, c.to_string());
        self.moves.push(TreeMoved {
            tree: t,
            from: (!from.is_empty()).then_some(from),
            to: c.to_string(),
            collisions,
        });
        if self.groups.used {
            self.follow_groups(t);
        }
    }

    fn tree_of(&self, c: &str) -> String {
        git(&self.repo, &["rev-parse", &format!("{c}^{{tree}}")])
    }

    /// The records of directories and metadata (rules 13 and 14) a commit or
    /// tree holds, by name, read once ([`entries::read_raw`]); none until a call
    /// has made one.
    pub fn records(&self, at: &str) -> Raw {
        if !self.entries_used {
            return Raw::new();
        }
        if let Some(r) = self.records.borrow().get(at) {
            return r.clone();
        }
        let r = entries::read_raw(&self.repo, at);
        self.records.borrow_mut().insert(at.to_string(), r.clone());
        r
    }

    /// What a commit or tree holds beside its files' lines: each live file's
    /// path and metadata, each directory (rules 13 to 15).
    pub fn entries(&self, at: &str) -> Entries {
        Entries::read(
            &self.records(at),
            PATHS.iter().map(|f| (*f, self.file(at, f))),
        )
    }

    /// Whether the upstream at `up` has decided the record `name` the fork at
    /// `ours` holds: it has taken the commit that wrote the fork's text (or its
    /// absence), found as [`origin_in`] finds a version's.
    fn record_decided(&self, ours: &str, up: &str, name: &str) -> bool {
        let mine = self.records(ours).get(name).cloned();
        self.decided_by(ours, up, |c| self.records(c).get(name).cloned() == mine)
    }

    /// Whether the upstream at `up` has taken the commit that wrote what the fork
    /// at `ours` holds (`same` says a commit holds it too): the first commit back
    /// through parents holding it, found as [`origin_in`] finds a version's.
    fn decided_by(&self, ours: &str, up: &str, same: impl Fn(&str) -> bool) -> bool {
        let parents = |c: &str| {
            if let Some(v) = self.parents.borrow().get(c) {
                return v.clone();
            }
            let v = commit_parents(&self.repo, c);
            self.parents.borrow_mut().insert(c.to_string(), v.clone());
            v
        };
        let origin = origin_in(ours, parents, same);
        self.is_ancestor(&origin, up)
    }

    fn first_parent(&self, c: &str) -> String {
        git(&self.repo, &["rev-parse", &format!("{c}^1")])
    }

    /// Whether commit `a` is `b` or an ancestor of it (cached: commits never
    /// change).
    pub fn is_ancestor(&self, a: &str, b: &str) -> bool {
        let key = (a.to_string(), b.to_string());
        if let Some(r) = self.ancestry.borrow().get(&key) {
            return *r;
        }
        let r =
            a == b || try_git(&self.repo, &["merge-base", "--is-ancestor", a, b], None).code == 0;
        self.ancestry.borrow_mut().insert(key, r);
        r
    }

    /// The commit that wrote version `id` of file `p`, from commit `at`,
    /// which holds it ([`origin_in`]). Cached: a version is written once.
    pub(crate) fn origin_of(&self, at: &str, p: &str, id: &str) -> String {
        if let Some(o) = self.origins.borrow().get(id) {
            return o.clone();
        }
        let parents = |c: &str| {
            if let Some(v) = self.parents.borrow().get(c) {
                return v.clone();
            }
            let v = commit_parents(&self.repo, c);
            self.parents.borrow_mut().insert(c.to_string(), v.clone());
            v
        };
        let o = origin_in(at, parents, |c| self.file(c, p).holds(id));
        self.origins.borrow_mut().insert(id.to_string(), o.clone());
        o
    }

    /// The versions version `v` of file `p` (written by commit `origin`)
    /// was written over, newest first: the one its writer saw (on
    /// `origin`'s first parent), the one that one was written over, and so
    /// on, read from git (the records, first parents and `git blame`). Never
    /// from which commits a version merged: a sync merge that kept the fork's
    /// version over the upstream's showed the fork's writer no upstream's version
    /// (R3c.2: it could not read it), so the fork's next edit is not written
    /// over that. Cached: versions never change.
    fn written_over(&self, origin: &str, p: &str, v: &Line) -> Vec<String> {
        if let Some(c) = self.over.borrow().get(&v.id) {
            return c.clone();
        }
        let chain = match &v.over {
            None => Vec::new(),
            Some(o) => {
                let up = self.first_parent(origin);
                let prev = self.file(&up, p);
                let rec = prev
                    .records()
                    .find(|l| l.id == *o)
                    .unwrap_or_else(|| {
                        panic!("{} was written over {o}, which {up:.7}:{p} lacks", v.id)
                    })
                    .clone();
                let mut chain = vec![o.clone()];
                chain.extend(self.written_over(&self.origin_of(&up, p, o), p, &rec));
                chain
            }
        };
        self.over.borrow_mut().insert(v.id.clone(), chain.clone());
        chain
    }

    /// R17.1: the files kept whole, by identity, each fixed at its create.
    pub fn kept_whole(&self) -> &BTreeSet<String> {
        self.recording.whole()
    }

    /// The writer a commit names.
    pub fn writer_of_commit(&self, c: &str) -> String {
        self.trailer(c, "Agentfs-Writer")
    }

    /// Commit `c`'s trailer `key`, its value only (one line).
    pub fn trailer_of(&self, c: &str, key: &str) -> String {
        self.trailer(c, key)
    }

    pub(crate) fn trailer(&self, c: &str, key: &str) -> String {
        git(
            &self.repo,
            &[
                "log",
                "-1",
                &format!("--format=%(trailers:key={key},valueonly)"),
                c,
            ],
        )
    }

    /// The line versions `b` holds that `a` does not. A file created and
    /// ended between them (unborn in `a`, ended in `b`, as a transaction's
    /// atomic save leaves its new file) changed nothing anyone can see:
    /// none of its versions.
    pub fn edits(&self, a: &str, b: &str) -> Vec<Edit> {
        let mut out = Vec::new();
        for p in self.changed(a, b) {
            let (x, y) = (self.file(a, &p), self.file(b, &p));
            if !y.name.live() && x.name.id == p && UNBORN.contains(&p.as_str()) {
                continue;
            }
            for r in y.records() {
                if x.member(&r.line).is_none_or(|l| l.id != r.id) {
                    out.push(Edit {
                        path: p.clone(),
                        line: r.line.clone(),
                        token: r.id.clone(),
                        gone: !r.live(),
                    });
                }
            }
        }
        out
    }

    /// Rules 3, 10 and 11 at the upstream's queue: the referee's plan
    /// ([`referee::land`]) for one change into the upstream's head `ours`, its
    /// tree built here.
    fn resolve(&self, ours: &str, incoming: &[Incoming], tip: &str) -> Merged {
        // R17.3 and R17.4: what never crosses is taken out before any rule runs.
        let crossing = self.crossing_landing(ours, tip, incoming);
        let incoming = crossing.as_slice();
        // Rules 13 and 14 over the change's own edit, against its first parent.
        let (entry_losses, records) = if self.entries_used {
            let base = self.first_parent(tip);
            let losses = entries::land(
                &self.entries(&base),
                &self.entries(tip),
                &self.entries(ours),
            );
            let records = entries::changes(&self.records(&base), &self.records(tip));
            (losses, records)
        } else {
            (Vec::new(), Writes::new())
        };
        // R16.2: each group the change made a point of, one version.
        let (group_losses, group_writes) = if self.groups.used {
            let base = self.first_parent(tip);
            groups::land(
                &self.group_raw(&base),
                &self.group_raw(tip),
                &self.group_raw(ours),
            )
        } else {
            (Vec::new(), Writes::new())
        };
        let lost_already = !entry_losses.is_empty() || !group_losses.is_empty();
        let referee::Plan {
            files,
            mut collisions,
        } = referee::land(self, ours, incoming, tip, lost_already);
        collisions.extend(entry_losses.into_iter().map(|l| Lost {
            path: l.path,
            lines: vec![if l.cause == entries::Cause::Metadata {
                "meta".to_string()
            } else {
                "dir".to_string()
            }],
            lost: vec![l.lost],
            won: vec![l.won],
            by: By::of(l.cause),
            loser: tip.to_string(),
        }));
        collisions.extend(group_losses.into_iter().map(|l| Lost {
            path: l.group,
            lines: vec!["group".to_string()],
            lost: vec![l.lost],
            won: vec![l.won],
            by: By::Group,
            loser: tip.to_string(),
        }));
        // Rule 3e: the change's records land with it, or not at all.
        let records = if collisions.is_empty() {
            records.into_iter().chain(group_writes).collect()
        } else {
            Writes::new()
        };
        let tree = if files.is_empty() && records.is_empty() {
            self.tree_of(ours)
        } else {
            self.tree_writing(Some(ours), &files, &records)
        };
        Merged {
            tree,
            files: files.into_keys().collect(),
            collisions,
        }
    }

    /// The versions a commit's own edit sets: its diff from `base`, each
    /// with its writing commit.
    fn edit_of(&self, base: &str, c: &str) -> Vec<Incoming> {
        self.edits(base, c)
            .into_iter()
            .map(|e| Incoming {
                origin: self.origin_of(c, &e.path, &e.token),
                version: self
                    .file(c, &e.path)
                    .member(&e.line)
                    .expect("the version it set")
                    .clone(),
                path: e.path,
            })
            .collect()
    }

    /// The bare repositories of the commits judged together
    /// ([`nested::bare_dirs`], each commit on its own).
    pub fn bare_in(&self, ats: &[&str]) -> BTreeSet<String> {
        let mut bare = BTreeSet::new();
        for at in ats {
            let files: Vec<String> = PATHS
                .iter()
                .filter_map(|f| self.file(at, f).path().map(str::to_string))
                .collect();
            let dirs: Vec<String> = if self.entries_used {
                self.entries(at).dirs.into_keys().collect()
            } else {
                Vec::new()
            };
            bare.extend(nested::bare_dirs(
                files.iter().map(String::as_str),
                dirs.iter().map(String::as_str),
            ));
        }
        bare
    }

    /// R17.3 and R17.4, a landing's change `incoming` (commit `tip` over its first
    /// parent) into the upstream at `ours`, with what never crosses taken out: a
    /// file at a path that never crosses in its first parent or in `tip` carries
    /// nothing, unless it moved from such a path onto one that crosses (git's lock
    /// renamed into place), when it is new there and carries every version the
    /// upstream lacks; a file under a git directory's `objects/` that `tip` no
    /// longer holds live, where no other file took its path, keeps the upstream's.
    fn crossing_landing(&self, ours: &str, tip: &str, incoming: &[Incoming]) -> Vec<Incoming> {
        let base = self.first_parent(tip);
        let bare = self.bare_in(&[&base, tip]);
        let cross = |c: &Content| c.path().map(|p| nested::crossing(p, &bare));
        let files: BTreeSet<&str> = incoming.iter().map(|i| i.path.as_str()).collect();
        let taken: BTreeSet<String> = PATHS
            .iter()
            .filter_map(|f| self.file(tip, f).path().map(str::to_string))
            .collect();
        let mut dropped = BTreeSet::new();
        let mut new_there = Vec::new();
        for p in files {
            let (b, t) = (self.file(&base, p), self.file(tip, p));
            let (from, to) = (cross(&b), cross(&t));
            let never = Some(Crossing::Never);
            if from == never && to.is_some() && to != never {
                let cur = self.file(ours, p);
                dropped.insert(p);
                new_there.extend(t.records().filter(|r| !cur.holds(&r.id)).map(|r| Incoming {
                    path: p.to_string(),
                    version: r.clone(),
                    origin: self.origin_of(tip, p, &r.id),
                }));
            } else if from == never || to == never {
                assert!(
                    from.is_none() || from == never,
                    "a rename of {p} onto a path that never crosses: not modelled"
                );
                dropped.insert(p);
            } else if from == Some(Crossing::KeepsDeletes)
                && to.is_none()
                && !b.path().is_some_and(|x| taken.contains(x))
            {
                // R17.3: its delete stays in the fork.
                dropped.insert(p);
            }
        }
        incoming
            .iter()
            .filter(|i| !dropped.contains(i.path.as_str()))
            .cloned()
            .chain(new_there)
            .collect()
    }

    /// R17.3 and R17.4, a sync's `tree` of the upstream's `up` into the fork at
    /// `ours`, with what never crosses kept as the fork holds it: each file at a
    /// path that never crosses in either; each file the fork holds live under a
    /// git directory's `objects/` that the upstream does not, where no file of the
    /// upstream took its path; each file there the fork deleted; and each file the
    /// fork made at a lock whose move has not landed, with its own bytes, even
    /// where the upstream made the same name meanwhile (finding 53: the
    /// upstream's file there is hidden while they clash, as rule 11's names hide
    /// a file the fork never had). A kept file keeps the fork's directories
    /// above it.
    fn crossing_sync(&self, ours: &str, up: &str, tree: String) -> String {
        let bare = self.bare_in(&[up, ours]);
        if bare.is_empty()
            && !PATHS.iter().any(|f| {
                [ours, up]
                    .iter()
                    .any(|at| self.file(at, f).path().is_some_and(nested::kept_whole))
            })
        {
            return tree;
        }
        let cross = |c: &Content| c.path().map(|p| nested::crossing(p, &bare));
        let never = Some(Crossing::Never);
        let shown: BTreeSet<String> = PATHS
            .iter()
            .map(|f| self.file(up, f))
            .filter(|c| cross(c) != never)
            .filter_map(|c| c.path().map(str::to_string))
            .collect();
        let mut files = BTreeMap::new();
        let mut records = Writes::new();
        let now = self.entries_used.then(|| self.entries(&tree));
        let mine = self.entries_used.then(|| self.records(ours));
        let mut never_had = Vec::new();
        for f in PATHS {
            let (theirs, own) = (self.file(up, f), self.file(ours, f));
            // A file the fork never had, because its start left out a lock
            // there ([`World::without_locks`]), shows the upstream's once that
            // file is where it crosses, unless a file the fork keeps holds
            // that path (below).
            if own.name.id == f
                && !own.name.live()
                && cross(&theirs).is_some_and(|c| c != Crossing::Never)
            {
                never_had.push((f, theirs, own));
                continue;
            }
            let keeps_deletes = Some(Crossing::KeepsDeletes);
            let kept = cross(&theirs) == never
                || cross(&own) == never
                || (cross(&own) == keeps_deletes
                    && theirs.path().is_none()
                    && !own.path().is_some_and(|p| shown.contains(p)))
                // The fork pruned it: its own delete stays (R17.3).
                || (cross(&theirs) == keeps_deletes && !own.name.live() && own.name.id != f)
                // The upstream never had it: the fork made it where it never
                // crosses, and its move to where it does, or its delete, has
                // not landed yet (R17.4).
                // Its own bytes, where the upstream made the same name too
                // (finding 53), while any version of it is undecided (R17.1).
                || (theirs.name.id == f
                    && !theirs.name.live()
                    && own.name.id != f
                    && own
                        .records()
                        .any(|r| !self.is_ancestor(&self.origin_of(ours, f, &r.id), up)));
            if !kept || self.file(&tree, f) == own {
                continue;
            }
            if let (Some(p), Some(now), Some(mine)) = (own.path(), &now, &mine) {
                let mut d = entries::parent(p);
                while !d.is_empty() && !now.is_dir(d) {
                    let name = entries::dir_name(d);
                    records.insert(name.clone(), mine.get(&name).cloned());
                    d = entries::parent(d);
                }
            }
            files.insert(f.to_string(), own);
        }
        // A file the fork never had stays hidden while a file the sync shows
        // holds its path (finding 53).
        let held = |files: &BTreeMap<String, Content>, f: &str, p: &str| {
            PATHS.iter().any(|g| {
                *g != f
                    && files
                        .get(*g)
                        .cloned()
                        .unwrap_or_else(|| self.file(&tree, g))
                        .path()
                        == Some(p)
            })
        };
        for (f, theirs, own) in never_had {
            // Hidden as rule 11's names hide it ([`referee::sync`]): the
            // upstream's file under the fork's name, none.
            let mut shown = theirs;
            if shown.path().is_some_and(|p| held(&files, f, p)) {
                shown.name = own.name;
            }
            if self.file(&tree, f) != shown {
                files.insert(f.to_string(), shown);
            }
        }
        if files.is_empty() {
            return tree;
        }
        self.tree_writing(Some(&tree), &files, &records)
    }

    /// [`MergeRule::PerLine`]'s sync: the referee's plan ([`referee::sync`]),
    /// its tree built here over `up`.
    fn adopt(&self, ours: &str, up: &str) -> String {
        let files = referee::sync(self, ours, up, self.changed(ours, up));
        // Rules 13 and 14: the fork's undecided records stay, and so does every
        // directory an entry of the result needs.
        let records = if self.entries_used {
            let paths: BTreeSet<String> = PATHS
                .iter()
                .filter_map(|f| {
                    let c = files.get(*f).cloned().unwrap_or_else(|| self.file(up, f));
                    c.path().map(str::to_string)
                })
                .collect();
            entries::sync(&self.records(ours), &self.records(up), &paths, |n| {
                self.record_decided(ours, up, n)
            })
        } else {
            Writes::new()
        };
        // R16.2: the fork's undecided group versions stay.
        let records = if self.groups.used {
            let mine = self.group_raw(ours);
            let decided = |g: &str| {
                let v = groups::version(&mine, g);
                self.decided_by(ours, up, |c| groups::version(&self.group_raw(c), g) == v)
            };
            let kept = groups::sync(&mine, &self.group_raw(up), decided);
            records.into_iter().chain(kept).collect()
        } else {
            records
        };
        let tree = if files.is_empty() && records.is_empty() {
            self.tree_of(up)
        } else {
            self.tree_writing(Some(up), &files, &records)
        };
        self.no_clash(&tree);
        tree
    }

    /// Two live files never share a path (the referee's names keep
    /// it so in a sync); the model stops loudly if one would.
    fn no_clash(&self, tree: &str) {
        let mut seen = BTreeSet::new();
        for f in PATHS {
            if let Some(p) = self.file(tree, f).path() {
                assert!(
                    seen.insert(p.to_string()),
                    "two files named {p} in {tree:.7}: two renames to one path (not modelled)"
                );
            }
        }
    }

    /// [`MergeRule::GitMergeBase`]: git's own three-way merge of `up` into
    /// `ours`, on git's merge base, a conflicting hunk keeping the fork's
    /// side.
    fn git_merge(&self, ours: &str, up: &str) -> String {
        assert!(
            !self.groups.used,
            "git's merge of a group's records is not modelled: rule 16 runs per line"
        );
        let o = try_git(
            &self.repo,
            &[
                "merge-tree",
                "--write-tree",
                "--no-messages",
                "-Xours",
                ours,
                up,
            ],
            None,
        );
        // Only content conflicts arise, which `-X` resolves: a model file
        // is never deleted or renamed in git (rule 11 keeps both in its
        // name line).
        assert_eq!(o.code, 0, "merge-tree -Xours resolves: {}", o.stderr);
        o.stdout.lines().next().expect("a tree").to_string()
    }

    /// A take's decisions in tree `t`, before its result commit, which holds
    /// them: one decision per change that lost (rule 3a), kept reachable under
    /// one `refs/collisions/<n>`, with one record under that ref for each file
    /// and cause it lost by.
    fn decide(&mut self, t: TreeId, m: &Merged) -> Vec<Decision> {
        let mut refs: BTreeMap<&str, String> = BTreeMap::new();
        let mut out = Vec::new();
        for l in &m.collisions {
            let reference = match refs.get(l.loser.as_str()) {
                Some(r) => r.clone(),
                None => {
                    let made: BTreeSet<&str> = self
                        .collisions
                        .iter()
                        .map(|c| c.reference.as_str())
                        .collect();
                    let r = format!("refs/collisions/{}", made.len() + 1);
                    self.update_ref(&[&r, &l.loser]);
                    refs.insert(&l.loser, r.clone());
                    r
                }
            };
            out.push(Decision {
                tree: self.names.name(t),
                path: l.path.clone(),
                by: l.by.word().to_string(),
                loser: l.loser.clone(),
                reference,
                lines: l.lines.clone(),
                lost: l.lost.clone(),
                won: l.won.clone(),
            });
        }
        out
    }

    /// Records a take's collisions in tree `t`, its decisions being in its
    /// result commit, and returns the collision refs it recorded, in order, for
    /// the move of `t`'s head ([`World::set_head`]).
    #[must_use]
    fn record(
        &mut self,
        t: TreeId,
        dir: Direction,
        m: &Merged,
        decisions: &[Decision],
        winner: &str,
        result: &str,
    ) -> Vec<String> {
        let mut refs: Vec<String> = Vec::new();
        for (l, d) in m.collisions.iter().zip(decisions) {
            let Lost {
                path,
                lines,
                lost,
                won,
                by,
                loser,
            } = l;
            self.note(format!(
                "collision in {t:?}:{path}{lines:?} ({dir:?}, {by:?}): {loser:.7}'s {lost:?} lost to {won:?}"
            ));
            self.collisions.push(Collision {
                tree: t,
                direction: dir,
                path: path.clone(),
                lines: lines.clone(),
                lost: lost.clone(),
                won: won.clone(),
                by: *by,
                winner: winner.to_string(),
                loser: loser.clone(),
                result: result.to_string(),
                reference: d.reference.clone(),
            });
            if !refs.contains(&d.reference) {
                refs.push(d.reference.clone());
            }
        }
        refs
    }

    /// `t`'s head moved: a fork's new commit queues for its upstream (`up`),
    /// and the new content queues for every child (rule 1: both ways).
    fn moved(&mut self, t: TreeId, up: bool) {
        let head = self.head(t);
        let children = self.children(t);
        self.queues
            .moved(t, &head, self.upstream_of(t), &children, up);
    }

    // ── clients ──────────────────────────────────────────────────────────

    /// A launcher creates a fork over `upstream`, a branch at its head.
    pub fn create_fork(&mut self, upstream: TreeId) -> TreeId {
        let id = TreeId::new(self.next_fork);
        self.next_fork += 1;
        // R16.4: the fork starts from a point of each group, taken at its step.
        let forking = self.forking(upstream, id);
        let head = self.head(upstream);
        let head = self.without_locks(&head, id).unwrap_or(head);
        self.forks.insert(
            id,
            Fork {
                id,
                upstream,
                writer: format!("c{id}"),
                life: Life::Open,
                // Its first head is set, and published, just below.
                head: String::new(),
                txn: None,
            },
        );
        self.set_head(id, &head, Vec::new());
        self.forked(forking);
        self.note(format!("create f{id} over {upstream:?}"));
        self.trace_call(match self.upstream_of(upstream) {
            None => RecordedCall::Fork { id },
            Some(_) => out_of_scope("nested-fork"),
        });
        id
    }

    /// R17.4, a new fork's start: a new fork never holds a file that never
    /// crosses (a lock, a temporary object). If the upstream's head `head`
    /// holds one, the fork's first head is one `Sync` commit on `head`, by
    /// the volume, without them: each such file as the fork never had it
    /// (unborn), as a sync keeps a file the upstream never had. None if
    /// `head` holds none. Only a create makes a file at such a path in the
    /// model: files `a` to `d` start outside every git directory, and a rename
    /// of one onto a lock is not modelled.
    fn without_locks(&self, head: &str, fork: TreeId) -> Option<String> {
        let bare = self.bare_in(&[head]);
        let locks: BTreeMap<String, Content> = PATHS
            .iter()
            .filter(|f| {
                self.file(head, f)
                    .path()
                    .is_some_and(|p| nested::crossing(p, &bare) == Crossing::Never)
            })
            .map(|f| {
                assert!(
                    UNBORN.contains(f),
                    "file {f} renamed onto a lock path before a fork: not modelled"
                );
                (f.to_string(), Content::root(f))
            })
            .collect();
        if locks.is_empty() {
            return None;
        }
        let tree = self.tree_with(Some(head), &locks);
        Some(self.commit(&[head], &tree, "agentfs", "Sync", &self.names.name(fork)))
    }

    /// Rule 1: open `p` for writing, write line `slot` (a program's byte
    /// calls, [`World::edit`]), close: the version written.
    pub fn save(&mut self, c: &Client, p: &str, slot: usize) -> String {
        let h = self.open_write(c, p);
        let token = self.edit(h, LineEdit::At(slot)).expect("a new version");
        self.close(h);
        token
    }

    /// The writer a client's lines name, and its open transaction.
    fn who(&self, c: &Client) -> (String, Option<TxnId>) {
        match c {
            Client::Root(w) => (w.clone(), None),
            Client::Fork(f) => {
                let fork = &self.forks[f];
                (fork.writer.clone(), fork.txn.as_ref().map(|t| t.id))
            }
            Client::Outside(f) => (self.forks[f].writer.clone(), None),
        }
    }

    /// Where a client's calls go: its open transaction, else its tree.
    fn target_of(&self, c: &Client) -> Target {
        match c {
            Client::Root(_) => Target::Tree(TreeId::ROOT),
            Client::Fork(f) => match &self.forks[f].txn {
                Some(t) => Target::Txn(*f, t.id),
                None => Target::Tree(*f),
            },
            Client::Outside(f) => Target::Tree(*f),
        }
    }

    /// The head a write-open's save applies to: its tree's, or its
    /// transaction's.
    pub fn target_head(&self, t: Target) -> String {
        match t {
            Target::Tree(t) => self.head(t),
            Target::Txn(f, _) => self.forks[&f].txn.as_ref().expect("open").index.clone(),
        }
    }

    /// An `O_TRUNC` open: [`World::open_write`] whose first call truncates the
    /// file to nothing (applied at close, with the rest: close-to-open).
    pub fn open_trunc(&mut self, c: &Client, p: &str) -> HandleId {
        let h = self.open_handle(c, p);
        self.recording.truncate_at_open(h);
        self.note(format!("h{h}: O_TRUNC"));
        self.record_open(h);
        h
    }

    /// Rule 9: open `p` for writing, in the client's open transaction if it
    /// has one, else in its tree, at once: a take is one step, so none holds
    /// the file between calls (the owner, 2026-11-08, finding 49: "B"), and
    /// no open waits on a waiting take (R9.2). The open names the file by its
    /// identity, so it follows the file through a rename.
    pub fn open_write(&mut self, c: &Client, p: &str) -> HandleId {
        let h = self.open_handle(c, p);
        self.record_open(h);
        h
    }

    fn open_handle(&mut self, c: &Client, p: &str) -> HandleId {
        let target = self.target_of(c);
        let file = self
            .lookup(&self.target_head(target), p)
            .unwrap_or_else(|| {
                panic!("open_write of {p}: no such file ([`World::create`] makes one)")
            });
        let id = self.recording.open(c, target, file, p, Kind::Write);
        self.note(format!("open h{id} {c:?} {target:?}:{p}"));
        id
    }

    /// Rule 8: one byte call on an open. The open keeps its calls; close
    /// applies them.
    pub fn write(&mut self, h: HandleId, call: Write) {
        self.note(format!("write h{h}: {call:?}"));
        let at = u64::from(h);
        let recorded = match &call {
            Write::Append(b) => RecordedCall::Append {
                h: at,
                bytes: b.clone().into_bytes(),
            },
            Write::Pwrite { offset, bytes } => RecordedCall::Pwrite {
                h: at,
                offset: *offset as u64,
                bytes: bytes.clone().into_bytes(),
            },
            Write::Truncate(n) => RecordedCall::Truncate {
                h: at,
                size: *n as u64,
            },
        };
        self.recording.write(h, call);
        self.trace_call(recorded);
    }

    /// What the program reads through open `h`: its file at the open's
    /// target head now, with its own calls applied (close-to-open: no
    /// other writer's unsaved calls).
    pub fn view(&self, h: HandleId) -> String {
        let at = self.target_head(self.recording.handle(h).target);
        self.recording.view(h, &at, &self.objects)
    }

    /// A program's line edit on open `h`, made as the byte calls a program
    /// makes ([`program::calls`] on [`World::view`]); a new line's text is
    /// a version id reserved now, returned, which the save gives the
    /// version holding it.
    pub fn edit(&mut self, h: HandleId, edit: LineEdit) -> Option<String> {
        let makes = matches!(
            edit,
            LineEdit::Append | LineEdit::At(_) | LineEdit::Insert(_)
        );
        let token = makes.then(|| {
            let (writer, txn) = self.handle_writer(self.recording.handle(h));
            self.recording.reserve(h, &writer, txn)
        });
        let text = token.clone().unwrap_or_default();
        for c in program::calls(&self.view(h), &edit, &text) {
            self.write(h, c);
        }
        token
    }

    /// [`World::edit`], the new line holding `text`: bytes that may repeat
    /// other lines', as blank lines and braces do.
    pub fn edit_text(&mut self, h: HandleId, edit: LineEdit, text: &str) {
        for c in program::calls(&self.view(h), &edit, text) {
            self.write(h, c);
        }
    }

    /// Rule 8, the save at close: the write calls applied, in order, to
    /// the head of the open's tree (or transaction) now (recording's replay):
    /// every line the program's bytes leave unchanged keeps its version, a line a sync brought
    /// or another writer's append included. One commit, first parent that
    /// head, at once; none if nothing changed, or if the file was unlinked
    /// meanwhile (as on Linux, its write calls reach no path). Then a take
    /// waiting for this close is woken. A close of an open transaction's
    /// file returns at once and saves after it ends (R5.3).
    pub fn close(&mut self, h: HandleId) {
        let handle = self.recording.handle(h);
        assert!(
            !handle.deferred && handle.kind == Kind::Write,
            "close an open"
        );
        if self.defer(h) {
            return;
        }
        let handle = self.recording.remove(h).expect("an open file");
        let target = handle.target;
        let tokens = self.save_handle(&handle);
        self.note(format!("close h{h}: saved {tokens:?}"));
        // A close in a fork's transaction wakes the fork's takes too (R9.18).
        let (Target::Tree(t) | Target::Txn(t, _)) = target;
        self.wake(t);
        self.trace_call(RecordedCall::Close { h: u64::from(h) });
    }

    /// The writer an open's lines name, and the transaction it writes in:
    /// fixed by its target at open, whatever the client began since.
    fn handle_writer(&self, h: &Handle) -> (String, Option<TxnId>) {
        let txn = match h.target {
            Target::Txn(_, t) => Some(t),
            Target::Tree(_) => None,
        };
        (self.who(&h.client).0, txn)
    }

    /// Recording's save of `handle` at close, committed (rule 1); its new
    /// versions.
    fn save_handle(&mut self, handle: &Handle) -> Vec<String> {
        let (writer, txn) = self.handle_writer(handle);
        let at = self.target_head(handle.target);
        match self
            .recording
            .save(handle, &writer, txn, &at, &self.objects)
        {
            Saved::Orphaned(bytes) => {
                if let Some(bytes) = bytes {
                    self.note(format!(
                        "close h{}: orphan, {bytes} bytes dropped",
                        handle.id
                    ));
                }
                Vec::new()
            }
            Saved::NoChange => Vec::new(),
            Saved::Save(save) => {
                let tokens = save.set.iter().map(|e| e.token.clone()).collect();
                let calls = handle.calls().to_vec();
                match self.commit_save(save) {
                    Some(c) => self.recording.record_calls(c, calls),
                    None => {
                        self.staged.last_mut().expect("staged").calls = Some(calls);
                    }
                }
                tokens
            }
        }
    }

    /// A save's commit: on the target tree, first parent its head `at`,
    /// moving its branch and queueing the move both ways (rule 1). In an
    /// open transaction no commit: the save stages in its index (rule 5),
    /// whose new tree it returns none for; the transaction's commit makes
    /// the one commit.
    fn commit_save(&mut self, save: Save) -> Option<String> {
        self.commit_save_writing(save, &Writes::new())
    }

    /// [`World::commit_save`], also writing records of directories and metadata
    /// (rules 13 and 14) in the same commit: one call, one change.
    fn commit_save_writing(&mut self, save: Save, records: &Writes) -> Option<String> {
        let Save {
            target,
            writer,
            at,
            files,
            set,
            open,
        } = save;
        let (writer, at) = (writer.as_str(), at.as_str());
        let t = self.tree_writing(Some(at), &files, records);
        match target {
            Target::Txn(f, id) => {
                let txn = self.forks.get_mut(&f).expect("fork").txn.as_mut();
                let txn = txn.expect("open");
                txn.index = t.clone();
                txn.staged.extend(set);
                txn.opens.extend(open);
                self.staged.push(Staged {
                    txn: id,
                    before: at.to_string(),
                    after: t,
                    open,
                    calls: None,
                });
                None
            }
            Target::Tree(tree) => {
                let c = self.commit_by(
                    &[at],
                    &t,
                    writer,
                    "Direct",
                    &self.names.name(tree),
                    open.as_slice(),
                );
                self.set_head(tree, &c, Vec::new());
                self.entered.extend(set.into_iter().map(|e| (tree, e)));
                self.moved(tree, true);
                Some(c)
            }
        }
    }

    /// Rule 11: unlink the file at `p`, in the client's open transaction if
    /// it has one, else in its tree: one save writing a deleted version of
    /// its name line. One call, done at once, or deferred behind a
    /// transaction that has the file (R5.3). R9.7's wait for a take holding
    /// the file is the order itself: a take is one step. The client's own
    /// opens of the file stay open: as on Linux, their write calls then reach
    /// no path and save nothing.
    pub fn unlink(&mut self, c: &Client, p: &str) {
        self.path_call(c, p, Kind::Unlink);
    }

    /// Rule 11: rename the file at `from` to `to`: one save writing a new
    /// version of its name line. If a file is named `to`, it is a
    /// rename-over: the same save unlinks that file (its name line deleted,
    /// naming the file that replaced it). Done at once, as [`World::unlink`].
    /// The file keeps its identity, so its opens and lines follow it.
    ///
    /// A rename onto a database group's name is across storage forms: it fails
    /// with `EXDEV` and changes nothing ([`World::rename_member`]).
    pub fn rename(&mut self, c: &Client, from: &str, to: &str) {
        if groups::form(to) != groups::Form::Lines {
            let _ = self.rename_member(c, from, to);
            return;
        }
        let at = self.target_head(self.target_of(c));
        if self.entries_used {
            let e = self.entries(&at);
            if e.dirs.contains_key(from) {
                self.rename_dir(c, from, to);
                return;
            }
            assert!(
                e.is_dir(entries::parent(to)) && !e.dirs.contains_key(to),
                "rename of {from} to {to}: its directory is missing, or a directory is there"
            );
        }
        let over = self.lookup(&at, to);
        let kind = Kind::Rename {
            to: to.to_string(),
            over,
        };
        self.path_call(c, from, kind);
    }

    /// A path call runs, or returns at once and runs after the transaction
    /// that has its file ends (R5.3).
    fn path_call(&mut self, c: &Client, p: &str, kind: Kind) {
        let target = self.target_of(c);
        let file = self
            .lookup(&self.target_head(target), p)
            .unwrap_or_else(|| panic!("{kind:?} of {p}: no such file"));
        let id = self.recording.open(c, target, file, p, kind);
        if !self.defer(id) {
            let h = self.recording.remove(id).expect("a path call");
            self.run_path_call(&h);
        }
    }

    fn run_path_call(&mut self, h: &Handle) {
        let (writer, txn) = self.handle_writer(h);
        let at = self.target_head(h.target);
        // Rule 13: an atomic save (a rename-over from a new file, rule 11) carries
        // the new file's metadata to the file it rewrites.
        let records = match &h.kind {
            Kind::Rename { to, .. } if self.entries_used => match self.lookup(&at, to) {
                Some(g) if recording::fresh(&self.file(&at, &h.file)) => {
                    let mine = self.records(&at).get(&entries::meta_name(&h.file)).cloned();
                    Writes::from([(entries::meta_name(&g), mine)])
                }
                _ => Writes::new(),
            },
            _ => Writes::new(),
        };
        let Some((save, from)) = self
            .recording
            .path_save(h, &writer, txn, &at, &self.objects)
        else {
            return;
        };
        let tokens: Vec<&String> = save.set.iter().map(|e| &e.token).collect();
        self.note(format!("{:?} {:?}: saved {tokens:?}", h.client, h.kind));
        self.commit_save_writing(save, &records);
        // An open of a file this call unlinked or replaced holds an object
        // no path names now, so no file of it is open: a take waiting for
        // that close is woken, in the tree or, for a transaction's call, its
        // fork (R9.18).
        let (Target::Tree(t) | Target::Txn(t, _)) = h.target;
        self.wake(t);
        let caller = self.caller_of(&h.client);
        self.trace_call(match &h.kind {
            Kind::Rename { to, .. } => RecordedCall::Rename {
                caller,
                from,
                to: to.clone(),
            },
            _ => RecordedCall::Unlink { caller, path: from },
        });
    }

    /// Rule 11: `open(p, O_CREAT | O_EXCL | O_WRONLY)` of a path no file
    /// has: a new file, its identity the next of [`UNBORN`] (each taken once
    /// in the volume), made at once by one save of its name line, written
    /// over the unborn version, with no lines; and a granted open on it. The
    /// only way the model makes a file. None once every unborn identity is
    /// taken.
    pub fn create(&mut self, c: &Client, p: &str) -> Option<HandleId> {
        let target = self.target_of(c);
        let at = self.target_head(target);
        if self.entries_used {
            let e = self.entries(&at);
            assert!(
                e.is_dir(entries::parent(p)) && !e.dirs.contains_key(p),
                "create of {p}: its directory is missing, or a directory is there"
            );
        }
        let writer = self.who(c).0;
        let txn = match target {
            Target::Txn(_, t) => Some(t),
            Target::Tree(_) => None,
        };
        let save = self
            .recording
            .create(p, &writer, txn, target, &at, &self.objects)?;
        let (f, id) = (save.set[0].path.clone(), save.set[0].token.clone());
        self.note(format!(
            "create {c:?} {target:?}:{p} as {f}: saved [{id:?}]"
        ));
        self.commit_save(save);
        let h = self.recording.open(c, target, f, p, Kind::Write);
        let caller = self.caller_of(c);
        self.trace_call(RecordedCall::Create {
            caller,
            path: p.to_string(),
            h: u64::from(h),
        });
        Some(h)
    }

    // ── directories, metadata and links (rules 13, 14 and 15) ────────────

    /// The tree a directory, metadata or link call of client `c` writes in: its
    /// tree, never a transaction (MODEL.md, "Left out").
    fn entry_tree(&mut self, c: &Client) -> TreeId {
        let t = match self.target_of(c) {
            Target::Tree(t) => t,
            Target::Txn(..) => {
                panic!("a directory, metadata or link call in a transaction: not modelled")
            }
        };
        assert!(
            t == TreeId::ROOT || self.forks[&t].txn.is_none(),
            "a directory, metadata or link call beside an open transaction: not modelled"
        );
        self.entries_used = true;
        t
    }

    /// One call that writes only records (rules 13 and 14): one commit on tree
    /// `t`, by client `c`'s writer, at once.
    fn commit_records(&mut self, c: &Client, t: TreeId, records: Writes) {
        let at = self.head(t);
        let save = Save {
            target: Target::Tree(t),
            writer: self.who(c).0,
            at,
            files: BTreeMap::new(),
            set: Vec::new(),
            open: None,
        };
        self.commit_save_writing(save, &records);
    }

    /// Rule 14: `mkdir(p)` with metadata `meta` (its kind a directory): a record
    /// of the directory, one commit. Its parent must be a directory and nothing
    /// may be at `p` (else the call fails, which the model does not make).
    pub fn mkdir(&mut self, c: &Client, p: &str, meta: Meta) {
        let t = self.entry_tree(c);
        let e = self.entries(&self.head(t));
        assert!(meta.kind == entries::Kind::Dir, "mkdir of {p} as {meta:?}");
        assert!(
            !p.is_empty() && e.is_dir(entries::parent(p)) && e.at(p).is_empty(),
            "mkdir of {p}: its directory is missing, or {p} exists"
        );
        self.note(format!("mkdir {c:?} {t:?}:{p} {}", meta.text()));
        self.commit_records(
            c,
            t,
            Writes::from([(entries::dir_name(p), Some(meta.text()))]),
        );
        let caller = self.caller_of(c);
        self.trace_call(RecordedCall::Mkdir {
            caller,
            path: p.to_string(),
            meta,
        });
    }

    /// Rule 14: `rmdir(p)` of an empty directory: its record removed, one commit.
    pub fn rmdir(&mut self, c: &Client, p: &str) {
        let t = self.entry_tree(c);
        let e = self.entries(&self.head(t));
        assert!(
            e.dirs.contains_key(p) && e.under(p).is_empty(),
            "rmdir of {p}: no such directory, or it is not empty"
        );
        self.note(format!("rmdir {c:?} {t:?}:{p}"));
        self.commit_records(c, t, Writes::from([(entries::dir_name(p), None)]));
        let caller = self.caller_of(c);
        self.trace_call(RecordedCall::Rmdir {
            caller,
            path: p.to_string(),
        });
    }

    /// Rule 13: `chmod` or `chown` of the entry at `p`: its new metadata `meta`,
    /// of the same kind, one commit. A file's record goes when it holds the
    /// default ([`Meta::FILE`]), so a record is there only when it says something.
    pub fn set_meta(&mut self, c: &Client, p: &str, meta: Meta) {
        let t = self.entry_tree(c);
        let at = self.head(t);
        let e = self.entries(&at);
        let (name, was) = if let Some(m) = e.dirs.get(p) {
            (entries::dir_name(p), *m)
        } else {
            let f = self
                .lookup(&at, p)
                .unwrap_or_else(|| panic!("set_meta of {p}: no such entry"));
            (entries::meta_name(&f), e.files[&f].1)
        };
        assert_eq!(
            was.kind, meta.kind,
            "set_meta of {p}: a kind changes only by a new file"
        );
        let text = (meta != Meta::FILE || name.starts_with(entries::DIR)).then(|| meta.text());
        self.note(format!("set_meta {c:?} {t:?}:{p} {}", meta.text()));
        self.commit_records(c, t, Writes::from([(name, text)]));
        let caller = self.caller_of(c);
        self.trace_call(RecordedCall::SetMeta {
            caller,
            path: p.to_string(),
            meta,
        });
    }

    /// Rule 15: `symlink(target, p)`: a new file at `p` whose bytes are `target`
    /// and whose kind is a link, made by one commit (its name line, its one line,
    /// its metadata). None once every unborn identity is taken.
    pub fn symlink(&mut self, c: &Client, p: &str, target: &str, meta: Meta) -> Option<String> {
        let t = self.entry_tree(c);
        let at = self.head(t);
        let e = self.entries(&at);
        assert!(
            meta.kind == entries::Kind::Symlink,
            "symlink {p} as {meta:?}"
        );
        assert!(
            e.is_dir(entries::parent(p)) && e.at(p).is_empty(),
            "symlink {p}: its directory is missing, or {p} exists"
        );
        let writer = self.who(c).0;
        let save = self.recording.create_holding(
            p,
            target,
            &writer,
            Target::Tree(t),
            &at,
            &self.objects,
        )?;
        let f = save.set[0].path.clone();
        self.note(format!("symlink {c:?} {t:?}:{p} -> {target} as {f}"));
        self.commit_save_writing(
            save,
            &Writes::from([(entries::meta_name(&f), Some(meta.text()))]),
        );
        let caller = self.caller_of(c);
        self.trace_call(RecordedCall::Symlink {
            caller,
            path: p.to_string(),
            target: target.to_string(),
            meta,
        });
        Some(f)
    }

    /// Rule 14: `rename(from, to)` of a directory: one commit moving every entry
    /// under it, each file a new version of its name line (rule 11), each
    /// directory's record to its new path. `to` must not exist, lie in `from`, or
    /// lack its own directory.
    fn rename_dir(&mut self, c: &Client, from: &str, to: &str) {
        let t = self.entry_tree(c);
        let at = self.head(t);
        let e = self.entries(&at);
        let inside = |p: &str| p == from || p.starts_with(&format!("{from}/"));
        assert!(
            e.at(to).is_empty() && !inside(to) && e.is_dir(entries::parent(to)),
            "rename of directory {from} to {to}: not a free path outside it"
        );
        let moved = |p: &str| format!("{to}{}", &p[from.len()..]);
        let files: Vec<(String, String)> = e
            .files
            .iter()
            .filter(|(_, (p, _))| inside(p))
            .map(|(f, (p, _))| (f.clone(), moved(p)))
            .collect();
        let raw = self.records(&at);
        let mut records = Writes::new();
        for d in e.dirs.keys().filter(|d| inside(d)) {
            let name = entries::dir_name(d);
            records.insert(entries::dir_name(&moved(d)), raw.get(&name).cloned());
            records.insert(name, None);
        }
        let writer = self.who(c).0;
        let save = self
            .recording
            .rename_all(&files, &writer, Target::Tree(t), &at, &self.objects);
        self.note(format!(
            "rename directory {c:?} {t:?}:{from} to {to}: {files:?}"
        ));
        self.commit_save_writing(save, &records);
        self.wake(t);
        let caller = self.caller_of(c);
        self.trace_call(RecordedCall::Rename {
            caller,
            from: from.to_string(),
            to: to.to_string(),
        });
    }

    /// A close or a client's death in `t`: each waiting entry there whose
    /// `until` files are all closed stops waiting; the next queue step on
    /// `t` takes it, or finds it must wait again (P1). Nothing waits behind
    /// it meanwhile (P3 is gone).
    fn wake(&mut self, t: TreeId) {
        let open = self.write_open(t);
        for n in self.queues.wake(t, &open) {
            self.note(format!("wake {t:?}'s entry {n}"));
        }
    }

    // ── transactions (rule 5) ────────────────────────────────────────────

    /// Begin: a branch frozen at the fork's head, and an index on its tree.
    /// The fork keeps receiving syncs; the program reads its own staged
    /// edits in the index. A
    /// file open before begin keeps writing to the fork (its target is
    /// fixed at open); only the client's opens after begin write in the
    /// transaction.
    pub fn begin(&mut self, f: TreeId) -> Result<TxnId, ModelError> {
        self.trace_call(out_of_scope("transaction"));
        let fork = &self.forks[&f];
        if fork.life != Life::Open {
            return Err(ModelError::Ended);
        }
        if fork.txn.is_some() {
            return Err(ModelError::InTransaction);
        }
        let id = self.next_txn;
        self.next_txn += 1;
        let start = fork.head.clone();
        self.update_ref(&[&TreeNames::txn_branch(id), &start]);
        let index = self.tree_of(&start);
        self.forks.get_mut(&f).expect("fork").txn = Some(Txn {
            id,
            start,
            index,
            staged: Vec::new(),
            opens: Vec::new(),
        });
        self.note(format!("begin t{id} on f{f}"));
        Ok(id)
    }

    /// The files open transaction `f` holds (R5.3): those it has staged
    /// (its index differs from begin's tree in them), those it has open for
    /// writing, and those of the calls already deferred, so a file's calls
    /// keep their order.
    fn txn_files(&self, f: TreeId) -> BTreeSet<String> {
        let fork = &self.forks[&f];
        let txn = fork.txn.as_ref().expect("open");
        let mut files = self.changed(&txn.start, &txn.index);
        files.extend(
            self.recording
                .handles()
                .filter(|h| h.target == Target::Txn(f, txn.id))
                .filter_map(|h| self.named(h)),
        );
        for h in self.queues.deferred(f) {
            files.extend(self.deferred_files(self.recording.handle(h)));
        }
        files
    }

    /// The files call `h` acts on: an open's, the file its object is named
    /// by; a path call's, its file and a rename's target.
    fn deferred_files(&self, h: &Handle) -> Vec<String> {
        match h.kind {
            Kind::Write => self.named(h).into_iter().collect(),
            _ => h.files(),
        }
    }

    /// R5.3 (the owner, 2026-11-05: "deferred, obviously"): call `h`, a close
    /// or a path call in a fork's tree, acts on a file of the fork's open
    /// transaction: it returns at once and goes on its fork's deferred list ([`World::deferred`]), true.
    /// Nothing waits on a program.
    fn defer(&mut self, h: HandleId) -> bool {
        let handle = self.recording.handle(h);
        let Target::Tree(f) = handle.target else {
            return false;
        };
        if self.upstream_of(f).is_none() || self.forks[&f].txn.is_none() {
            return false;
        }
        let mine = self.txn_files(f);
        if !self.deferred_files(handle).iter().any(|x| mine.contains(x)) {
            return false;
        }
        self.note(format!(
            "h{h} {:?} of {}: deferred behind the transaction",
            handle.kind, handle.file
        ));
        self.recording.set_deferred(h);
        self.queues.defer(f, h);
        true
    }

    /// R5.3: the next deferred call of fork `f` applies, its transaction
    /// having ended: a save as any later close saves, on the tree's head
    /// now, a path call as it would have run. None when none is left.
    pub fn apply_deferred(&mut self, f: TreeId) -> Option<HandleId> {
        assert!(
            self.forks[&f].txn.is_none(),
            "a deferred call during its transaction"
        );
        let id = self.queues.next_deferred(f)?;
        let h = self.recording.remove(id).expect("a deferred call");
        if h.kind == Kind::Write {
            let tokens = self.save_handle(&h);
            self.note(format!("deferred close h{id}: saved {tokens:?}"));
        } else {
            self.note(format!("deferred h{id}: it runs"));
            self.run_path_call(&h);
        }
        self.wake(f);
        Some(id)
    }

    /// Commit (MODEL.md rule 5), then the calls it deferred (R5.3).
    pub fn commit_txn(&mut self, f: TreeId) -> Result<TxnOutcome, ModelError> {
        let outcome = self.commit_txn_only(f)?;
        while self.apply_deferred(f).is_some() {}
        Ok(outcome)
    }

    /// The commit alone (MODEL.md rule 5). The transaction is recorded as
    /// one commit, T (the owner, 2026-11-13: "a transaction should be
    /// recorded as one commit"): its one parent begin's commit, its tree the
    /// index as one save over begin's ([`content::one_save`]), named for the
    /// fork's writer, `Agentfs-Cause: Transaction t<n>`, `Agentfs-Tree` the
    /// fork (it is the fork's change, staged in its index), and one
    /// `Agentfs-Open` per open it staged a save of. None
    /// if that changes nothing over begin ([`TxnOutcome::Empty`]). T then
    /// lands in the fork as a change lands in its upstream (R10.11): a
    /// fast-forward if the fork is still at begin (R6.2), else judged whole
    /// by the referee, given no direction, into one merge `[fork, T]` named
    /// for the client, which then lands like any fork commit. The fork is
    /// T's upstream, so a fork line concurrent with a staged line (one a sync
    /// brought in since begin) wins, and the transaction loses whole (rule
    /// 3e): none of its lines apply, the merge keeps the fork's tree (so
    /// history shows the decision, R5.1), T stays reachable under the
    /// collision's ref, and the answer names every line of T that lost.
    ///
    /// The commit is a program's call, not a queue entry: it takes no
    /// lock and waits for none (R5.2 is rejected), and no take runs inside it
    /// (a take is one step). It goes ahead while programs hold files open
    /// (the owner, 2026-11-05: R5.3): those files stay open, and the
    /// transaction's opens now write in the fork, each saving at its close
    /// as an ordinary later save. The retarget needs no record of its own:
    /// an open of a transaction whose ref `txn/<n>` is gone writes in the
    /// fork, and the commit's ref update deletes that ref in the step that
    /// moves the fork.
    pub fn commit_txn_only(&mut self, f: TreeId) -> Result<TxnOutcome, ModelError> {
        if self.forks[&f].txn.is_none() {
            return Err(ModelError::NoTransaction);
        }
        let fork = &self.forks[&f];
        let (ours, writer) = (fork.head.clone(), fork.writer.clone());
        let txn = fork.txn.as_ref().expect("open");
        let (id, start, index) = (txn.id, txn.start.clone(), txn.index.clone());
        let files: BTreeMap<String, Content> = self
            .changed(&start, &index)
            .into_iter()
            .filter_map(|p| {
                let b = self.file(&start, &p);
                let t = content::one_save(&b, &self.file(&index, &p));
                (t != b).then_some((p, t))
            })
            .collect();
        let stay_open: Vec<(HandleId, Option<String>)> = self
            .recording
            .handles()
            .filter(|h| h.target == Target::Txn(f, id))
            .map(|h| (h.id, self.named(h)))
            .collect();
        let txn = self.take_txn(f)?;
        let mut result = None;
        let outcome = if files.is_empty() {
            TxnOutcome::Empty
        } else {
            let tree = self.tree_with(Some(&start), &files);
            let t = self.commit_by(
                &[&start],
                &tree,
                &writer,
                &format!("Transaction t{id}"),
                &self.names.name(f),
                &txn.opens,
            );
            let edit = self.edit_of(&start, &t);
            let (c, lines) = if ours == start {
                // Made on the fork's current version: a fast-forward (R6.2).
                self.set_head(f, &t, Vec::new());
                (t.clone(), Vec::new())
            } else {
                let m = self.resolve(&ours, &edit, &t);
                let decisions = self.decide(f, &m);
                let c = self.commit_deciding(
                    &[&ours, &t],
                    &m.tree,
                    &writer,
                    &format!("Transaction t{id}"),
                    &self.names.name(f),
                    &decisions,
                );
                let refs = self.record(f, Direction::Transaction, &m, &decisions, &ours, &c);
                self.set_head(f, &c, refs);
                let lines: Vec<Overwritten> =
                    m.collisions
                        .iter()
                        .flat_map(|l| {
                            l.lines.iter().zip(l.lost.iter().zip(&l.won)).map(
                                |(line, (lost, won))| Overwritten {
                                    path: l.path.clone(),
                                    line: line.clone(),
                                    staged: lost.clone(),
                                    kept: won.clone(),
                                },
                            )
                        })
                        .collect();
                (c, lines)
            };
            self.landings.push(Landed {
                tree: f,
                direction: Direction::Transaction,
                before: ours.clone(),
                result: c.clone(),
                change: t.clone(),
                base: start.clone(),
                won: lines.is_empty(),
            });
            for e in edit {
                self.entered.push((f, e.edit()));
            }
            self.moved(f, true);
            result = Some(c);
            if lines.is_empty() {
                TxnOutcome::Committed
            } else {
                TxnOutcome::Lost { lines }
            }
        };
        for (h, file) in stay_open {
            self.recording.retarget(h, Target::Tree(f), file);
        }
        self.note(format!("commit t{id} on f{f}: {outcome:?}"));
        self.ended.push(Ended {
            fork: f,
            txn: id,
            start,
            index,
            staged: txn.staged,
            how: TxnEnd::Commit(outcome.clone()),
            result,
        });
        self.wake(f);
        Ok(outcome)
    }

    /// Rollback (abandon), then the calls it deferred (R5.3).
    pub fn rollback(&mut self, f: TreeId) -> Result<(), ModelError> {
        self.rollback_only(f)?;
        while self.apply_deferred(f).is_some() {}
        Ok(())
    }

    /// The rollback alone: drop the branch and the index, and its files
    /// still open, unsaved. No commit was made, so none is left.
    pub fn rollback_only(&mut self, f: TreeId) -> Result<(), ModelError> {
        let txn = self.take_txn(f)?;
        self.recording.drop_opens_of(Target::Txn(f, txn.id));
        self.discard(&txn);
        self.note(format!("rollback t{} on f{f}", txn.id));
        self.ended.push(Ended {
            fork: f,
            txn: txn.id,
            start: txn.start,
            index: txn.index,
            staged: txn.staged,
            how: TxnEnd::Rollback,
            result: None,
        });
        self.wake(f);
        Ok(())
    }

    fn discard(&mut self, txn: &Txn) {
        self.discarded
            .extend(txn.staged.iter().map(|e| e.token.clone()));
    }

    fn take_txn(&mut self, f: TreeId) -> Result<Txn, ModelError> {
        let txn = self
            .forks
            .get_mut(&f)
            .expect("fork")
            .txn
            .take()
            .ok_or(ModelError::NoTransaction)?;
        self.update_ref(&["-d", &TreeNames::txn_branch(txn.id)]);
        Ok(txn)
    }

    /// A fork's client leaves or dies (its end event): an open transaction
    /// is dropped with its open files, and every lock it held is released
    /// ([`World::release`]). The fork's commits still land; it drops once
    /// that is done.
    pub fn end_client(&mut self, f: TreeId) {
        let muted = std::mem::replace(&mut self.trace_mute, true);
        if self.forks[&f].txn.is_some() {
            let _ = self.rollback(f);
        }
        self.release(&[Client::Fork(f), Client::Outside(f)]);
        self.end_member_opens(&[Client::Fork(f), Client::Outside(f)]);
        self.forks.get_mut(&f).expect("fork").life = Life::Ended;
        self.wake(f);
        self.note(format!("end f{f}"));
        self.trace_mute = muted;
        self.trace_call(RecordedCall::EndClient {
            caller: Caller::Fork(f),
        });
    }

    /// One of the root's clients exits or dies (its end event): every lock it
    /// held is released ([`World::release`]), so the root's queue, waiting for
    /// its open file, is woken. It opens nothing after.
    pub fn end_root_client(&mut self, writer: &str) {
        let muted = std::mem::replace(&mut self.trace_mute, true);
        self.release(&[Client::Root(writer.to_string())]);
        self.end_member_opens(&[Client::Root(writer.to_string())]);
        self.recording.end_root_client(writer);
        self.wake(TreeId::ROOT);
        self.note(format!("end root client {writer}"));
        self.trace_mute = muted;
        self.trace_call(RecordedCall::EndClient {
            caller: Caller::Root(writer.to_string()),
        });
    }

    /// A client's end event releases its locks: its open files close as the
    /// kernel closes them on exit, each saving its write calls (a choice),
    /// which wakes a take waiting for them.
    fn release(&mut self, clients: &[Client]) {
        let mine: Vec<HandleId> = self
            .recording
            .handles()
            .filter(|h| clients.contains(&h.client))
            .map(|h| h.id)
            .collect();
        for h in mine {
            self.close(h);
        }
    }

    // ── crash and the journal (git-model.md §3) ──────────────────────────

    /// Every agentfs process dies at once (a view host, the history
    /// service, the node). A crash rolls back every open transaction (the
    /// owner, 2026-11-02: "It's a transaction, so a failure is an implicit
    /// rollback"; R5.3, picked 2026-11-05: "the crash rolls the transaction
    /// back and applies the call"): its index and its opens are dropped, as
    /// at a rollback, and then the calls it deferred apply, in order. Each
    /// write call was in its tree's journal before it returned (git-model.md
    /// §3; the model keeps an open's journaled calls on its handle), so at
    /// restart, before any tree is served again, each open is saved from the
    /// journal as its close would have saved it, unless a save already names
    /// it (`Agentfs-Open`), and the opens end: their descriptors died with
    /// the mount. An open no path names raises its `OrphanDropped` event
    /// again (no save records it in git: events are at least once). A take
    /// is one step (finding 49), so none is in progress; waits are dropped
    /// and found again at the next take.
    pub fn crash(&mut self) {
        let replay = self.crash_down();
        for t in self.live_trees() {
            self.recover(t);
        }
        let forks: Vec<TreeId> = self.forks.keys().copied().collect();
        for f in forks {
            while self.apply_deferred(f).is_some() {}
        }
        for h in replay {
            self.restart_open(h);
        }
    }

    /// [`World::crash`]'s first part: every process is down; waits are
    /// dropped; every open transaction is rolled back, its deferred calls
    /// left for [`World::apply_deferred`]. Returns the opens the restart
    /// replays from the journal, in order.
    pub fn crash_down(&mut self) -> Vec<HandleId> {
        self.note("crash: every agentfs process dies; restart replays the journal".into());
        self.queues.clear_waits();
        let open: Vec<TreeId> = self
            .forks
            .values()
            .filter(|f| f.txn.is_some())
            .map(|f| f.id)
            .collect();
        for f in open {
            self.rollback_only(f).expect("open");
        }
        let replay = self
            .recording
            .handles()
            .filter(|h| !h.deferred)
            .map(|h| h.id)
            .collect();
        self.trace_call(RecordedCall::Crash);
        // Rule 16: member opens die too; the restart's recovery points
        // ([`World::recover`]) come before any call.
        self.crash_groups();
        replay
    }

    /// [`World::crash`]'s restart, for one open: saved from the journal as
    /// its close would save it, unless a save already names it; it ends.
    pub fn restart_open(&mut self, id: HandleId) {
        self.restart_open_unshown(id);
        self.reshow();
    }

    fn restart_open_unshown(&mut self, id: HandleId) {
        if self.saved(id) {
            self.recording.remove(id);
            self.note(format!("crash: h{id} already saved: skipped"));
            return;
        }
        if self.defer(id) {
            return;
        }
        let h = self.recording.replayed(id);
        let tokens = self.save_handle(&h);
        self.note(format!(
            "crash: h{id} replayed from the journal: saved {tokens:?}"
        ));
    }

    /// A crash during open `h`'s close: its save is committed (its branch
    /// moved), but its journaled calls are not yet dropped; then
    /// [`World::crash`], whose replay finds the save naming `h` and skips it.
    pub fn close_then_crash(&mut self, h: HandleId) {
        self.close_keeping_journal(h);
        self.crash();
    }

    /// An open's close whose save is committed but whose journal records
    /// are not dropped yet: the open stays, for a crash to replay.
    pub fn close_keeping_journal(&mut self, h: HandleId) {
        let handle = self.recording.handle(h).clone();
        assert!(
            !handle.deferred && handle.kind == Kind::Write,
            "close an open"
        );
        if self.defer(h) {
            return;
        }
        let tokens = self.save_handle(&handle);
        self.note(format!(
            "close h{h}: saved {tokens:?}; crash before its journal drops it"
        ));
        self.trace_call(RecordedCall::Close { h: u64::from(h) });
    }

    /// Whether a save names open `h` (`Agentfs-Open`), read from git.
    pub fn saved(&self, h: HandleId) -> bool {
        let grep = format!("--grep=^{OPEN}: {h}$");
        !git(&self.repo, &["rev-list", "--all", &grep]).is_empty()
    }

    // ── patches (rules 18 and 19) ────────────────────────────────────────

    /// A producer pushes patch `n` to the volume's inbox: one commit on
    /// `parent`, a commit of the root's line, by the patch's own writer `p<n>`,
    /// writing line `slot` of file `f` over the version `parent` holds there; a
    /// live one asks for live landing (`Agentfs-Land: live`, rule 19). Nothing
    /// of it is in any tree. Returns its number and the version it writes; none
    /// if `f` has no live line `slot` at `parent`.
    pub fn submit_patch(
        &mut self,
        parent: &str,
        live: bool,
        f: &str,
        slot: usize,
    ) -> Option<(u32, String)> {
        let (n, mut v) = self.submit_patch_edits(parent, live, &[(f, slot)])?;
        Some((n, v.remove(0)))
    }

    /// [`World::submit_patch`] writing line `slot` of each file of `edits`, all in
    /// its one commit: the versions it writes, in the order of `edits`; none if
    /// one of them has no live line there, or two name one line.
    pub fn submit_patch_edits(
        &mut self,
        parent: &str,
        live: bool,
        edits: &[(&str, usize)],
    ) -> Option<(u32, Vec<String>)> {
        let n = self.next_patch;
        let (tip, tokens) = self.patch_commit(n, parent, live, edits)?;
        self.next_patch += 1;
        self.update_ref(&[&patches::inbox_ref(n), &tip]);
        self.note(format!(
            "producer queues patch {n} ({}) on {parent:.7}: {edits:?} = {tokens:?}",
            if live { "live" } else { "at start" }
        ));
        self.trace_call(out_of_scope("patch"));
        Some((n, tokens))
    }

    /// `patch submit --replace N` (patches.md, "Submitting"): the producer
    /// pushes a new commit over `inbox/<n>`, built as [`World::submit_patch_edits`]
    /// builds one. The server refuses it once a tip of `n` landed (none then),
    /// as far as the row it reads shows: an at-start patch taken but not yet
    /// recorded can still be replaced, and the next run ignores the replacement.
    /// The versions it writes; none if `n` was never queued.
    pub fn replace_patch(
        &mut self,
        n: u32,
        parent: &str,
        live: bool,
        edits: &[(&str, usize)],
    ) -> Option<Vec<String>> {
        let refs = patches::Refs::now(&self.repo);
        if !refs.inbox.contains_key(&n) || refs.landed(n) {
            return None;
        }
        let (tip, tokens) = self.patch_commit(n, parent, live, edits)?;
        self.update_ref(&[&patches::inbox_ref(n), &tip]);
        self.note(format!(
            "producer replaces patch {n} ({}) on {parent:.7}: {edits:?} = {tokens:?}",
            if live { "live" } else { "at start" }
        ));
        self.trace_call(out_of_scope("patch"));
        Some(tokens)
    }

    /// Patch `n`'s commit on `parent` writing line `slot` of each file of
    /// `edits`, as a program's write of each line would (its newline kept, or
    /// none on a partial last line); its tip and the versions it writes.
    fn patch_commit(
        &mut self,
        n: u32,
        parent: &str,
        live: bool,
        edits: &[(&str, usize)],
    ) -> Option<(String, Vec<String>)> {
        let writer = format!("p{n}");
        let mut files: BTreeMap<String, Content> = BTreeMap::new();
        let mut written: Vec<(String, usize)> = Vec::new();
        let mut tokens = Vec::new();
        let mut k = self.next_patch_line;
        for (f, slot) in edits {
            if written.contains(&(f.to_string(), *slot)) {
                return None;
            }
            let mut c = match files.get(*f) {
                Some(c) => c.clone(),
                None => self.file(parent, f),
            };
            c.name.live().then_some(())?;
            let old = c.live().nth(*slot)?.clone();
            let i = c.lines.iter().position(|l| l.id == old.id)?;
            let nl = if old.text().is_some_and(|t| t.ends_with('\n')) {
                "\n"
            } else {
                ""
            };
            let token = format!("{writer}.{k}");
            k += 1;
            c.lines[i] = Line {
                id: token.clone(),
                line: old.line.clone(),
                over: Some(old.id.clone()),
                state: content::State::Live(format!("{token}{nl}")),
            };
            files.insert(f.to_string(), c);
            written.push((f.to_string(), *slot));
            tokens.push(token);
        }
        if tokens.is_empty() {
            return None;
        }
        self.next_patch_line = k;
        let tree = self.tree_with(Some(parent), &files);
        let mut msg = message(
            &format!("Apply by {writer}"),
            &writer,
            "Apply",
            &format!("patch/{n}"),
        );
        msg.push_str(&format!("Agentfs-Source: patch {n}\n"));
        if live {
            msg.push_str(&format!("{}: live\n", patches::LAND));
        }
        Some((self.commit_message(&[parent], &tree, &msg), tokens))
    }

    /// Rules 18 and 19, the patch run's next patch: the lowest number not
    /// judged ([`patches::Refs::judged`]), if none is in flight (its keyed fork
    /// made, its landing queued). At a start, once the root's queue is drained
    /// (patches.md, "When it runs": what is queued lands first, so the root is
    /// the tree's state), any patch; a taken patch waiting for its verdict goes
    /// first ([`TreeStep::Record`], before any apply). While the root serves, a live one only:
    /// the live run stops at the first at-start patch, and no later patch
    /// overtakes it.
    pub fn next_patch_to_apply(&self) -> Option<u32> {
        let refs = patches::Refs::now(&self.repo);
        if !refs.forks.is_empty() || self.queues.patch_queued(TreeId::ROOT) {
            return None;
        }
        let n = refs.inbox.keys().copied().find(|n| !refs.judged(*n))?;
        if self.booting {
            return (self.queues.len(TreeId::ROOT) == 0).then_some(n);
        }
        self.fast_forward_only(&refs.inbox[&n]).then_some(n)
    }

    /// Rule 18: a patch tip that reached the root's history (its take landed it,
    /// or it lost) with no verdict for it, read from git: an at-start patch whose
    /// row step has not run, the take having ended its fork and left the queue.
    /// Only a number not judged is looked at, so a tip a landed number names
    /// after a replacement is never taken for one.
    pub fn unrecorded_patch(&self) -> Option<(u32, String)> {
        let refs = patches::Refs::now(&self.repo);
        let root = self.head(TreeId::ROOT);
        refs.inbox
            .keys()
            .filter(|n| !refs.judged(**n))
            .find_map(|n| {
                patches::taken_tips(&self.repo, *n, &root)
                    .into_iter()
                    .find(|t| !refs.verdicts.contains_key(&(*n, t.clone())))
                    .map(|t| (*n, t))
            })
    }

    /// Rule 18, a start's row step for the patch [`World::unrecorded_patch`]
    /// finds: its verdict, read from history, the same whether the take was
    /// this run's or a crash came between the take and this step (patches.md,
    /// "One change per patch, after any crash"): held `conflict` when a
    /// collision ref keeps its tip, else landed, naming the root's commit that
    /// brought it.
    pub fn record_patch(&mut self) {
        let (n, tip) = self
            .unrecorded_patch()
            .expect("a taken patch with no verdict");
        let lost = git(
            &self.repo,
            &["for-each-ref", "--format=%(objectname)", "refs/collisions"],
        )
        .lines()
        .any(|c| c == tip);
        let v = if lost {
            Verdict::Conflict
        } else {
            let by = git(
                &self.repo,
                &[
                    "rev-list",
                    "--first-parent",
                    "--parents",
                    &self.head(TreeId::ROOT),
                ],
            )
            .lines()
            .find_map(|l| {
                let ids: Vec<&str> = l.split(' ').collect();
                (ids[0] == tip || ids.get(2) == Some(&tip.as_str())).then(|| ids[0].to_string())
            })
            .expect("a taken patch is on the root's line");
            Verdict::Landed(by)
        };
        patches::write_verdict(&self.repo, n, &tip, &v);
        self.note(format!("patch {n} ({tip:.7}): its row step records {v:?}"));
        self.trace_call(out_of_scope("patch"));
    }

    /// Patch `n` taken as a keyed fork of the root made at its parent (R18): its
    /// branch holds the tip, whose first parent is that parent, and its landing
    /// is queued in the root. The fork has no view and no client.
    pub fn apply_patch(&mut self, n: u32) {
        let tip = git(&self.repo, &["rev-parse", &patches::inbox_ref(n)]);
        self.update_ref(&[&patches::fork_ref(n), &tip]);
        self.queues.queue_patch(TreeId::ROOT, n, &tip);
        self.note(format!(
            "patch {n}: fork made at its parent, its landing queued"
        ));
        self.trace_call(out_of_scope("patch"));
    }

    /// Rule 19, a live patch's take found the root's head is not its parent:
    /// held `moved`, in this one step its entry left the queue, its fork ends and
    /// its verdict names the head found. Nothing is written to the root.
    fn hold_moved(&mut self, n: u32, tip: &str) {
        let head = self.head(TreeId::ROOT);
        self.update_ref(&["-d", &patches::fork_ref(n)]);
        patches::write_verdict(&self.repo, n, tip, &Verdict::Moved(head.clone()));
        self.note(format!(
            "patch {n} ({tip:.7}) held moved: the root's head is {head:.7}, not its parent"
        ));
    }

    /// Rules 18 and 19, a patch's landing in the root: a live one is a
    /// fast-forward from its parent (its precondition held); an at-start one is
    /// judged whole as a fork made at its parent. In this one step its fork
    /// ends. A live patch's verdict is recorded in it too (R19.4): landed,
    /// naming the root's commit that brought it. An at-start patch's comes in a
    /// later row step, as built ([`TreeStep::Record`]; patches.md).
    fn land_patch(&mut self, n: u32, tip: &str, m: Merged) {
        let won = m.collisions.is_empty();
        self.land(TreeId::ROOT, &format!("patch {n}"), tip, m);
        self.update_ref(&["-d", &patches::fork_ref(n)]);
        if self.is_live(tip) {
            let v = if won {
                Verdict::Landed(self.head(TreeId::ROOT))
            } else {
                Verdict::Conflict
            };
            patches::write_verdict(&self.repo, n, tip, &v);
        }
    }

    /// Rule 19: whether patch tip `c` asks for live landing, its trailer read
    /// from git.
    pub fn is_live(&self, c: &str) -> bool {
        if let Some(l) = self.live_tips.borrow().get(c) {
            return *l;
        }
        let l = self.trailer(c, patches::LAND) == "live";
        self.live_tips.borrow_mut().insert(c.to_string(), l);
        l
    }

    /// A restart's patch run begins (patches.md, "When it runs"): what is queued
    /// in the root lands first, then the inbox is judged in number order, at-start
    /// and live patches alike, before the root serves again ([`TreeStep::Serve`]).
    /// No client calls meanwhile.
    pub fn boot(&mut self) {
        self.booting = true;
        self.note("start: the patch run begins".into());
    }

    /// Every agentfs process dies ([`World::crash`]) and the volume starts again
    /// with its patch run ([`World::boot`]).
    pub fn start(&mut self) {
        self.crash();
        self.boot();
    }

    /// Whether a start's patch run is going on.
    pub fn booting(&self) -> bool {
        self.booting
    }

    // ── steps ────────────────────────────────────────────────────────────

    /// Every tree step that can act now: a take in each live tree whose queue
    /// has an entry P1 lets go, and each fork ready to drop.
    pub fn tree_steps(&self) -> Vec<TreeStep> {
        let mut out: Vec<TreeStep> = self
            .queues
            .queued_trees()
            .into_iter()
            .filter(|t| self.alive(*t) && self.queues.scan(*t, self).is_some())
            .map(TreeStep::Next)
            .collect();
        out.extend(
            self.forks
                .keys()
                .filter(|f| self.droppable(**f))
                .map(|f| TreeStep::Drop(*f)),
        );
        if self.booting && self.unrecorded_patch().is_some() {
            out.push(TreeStep::Record);
        } else if self.next_patch_to_apply().is_some() {
            out.push(TreeStep::Apply);
        } else if self.booting && self.queues.len(TreeId::ROOT) == 0 {
            out.push(TreeStep::Serve);
        }
        out
    }

    /// Takes one step and returns how many queue entries it took: a
    /// [`TreeStep::Next`] takes the first its queue lets go and writes it, or
    /// none when it waits (a prefix sync writes and leaves its entry
    /// queued). Nothing is held by a collision.
    pub fn take_step(&mut self, s: &TreeStep) -> usize {
        match s {
            TreeStep::Next(t) => {
                self.last_take = None;
                let choice = self.queues.choose(*t, self);
                self.note_choice(*t, &choice);
                self.queues.apply(*t, &choice);
                let take = match choice {
                    Choice::Wait { .. } => None,
                    Choice::Prefix { take, .. } => {
                        self.prefix_syncs += 1;
                        Some(take)
                    }
                    Choice::Take { take, .. } | Choice::Hold { take, .. } => Some(take),
                };
                let mut taken = 0;
                if let Some(take) = take {
                    taken = usize::from(take.seq.is_some());
                    self.finish(*t, &take);
                    self.last_take = Some((*t, take));
                }
                self.record_take(*t);
                taken
            }
            TreeStep::Drop(f) => {
                self.trace_call(out_of_scope("drop"));
                self.drop_fork(*f);
                0
            }
            TreeStep::Apply => {
                let n = self.next_patch_to_apply().expect("a patch to apply");
                self.apply_patch(n);
                0
            }
            TreeStep::Record => {
                self.record_patch();
                0
            }
            TreeStep::Serve => {
                assert!(self.booting, "serve only after a start");
                self.booting = false;
                self.note("the start's patch run is done: the root serves".into());
                0
            }
        }
    }

    /// Takes tree steps until none is left. It never pushes: a mirror is the
    /// history service's ([`crate::service::HistoryService::settle`]).
    pub fn settle_trees(&mut self) {
        for _ in 0..100_000 {
            let Some(s) = self.tree_steps().into_iter().next() else {
                return;
            };
            self.note_step(&s);
            self.take_step(&s);
        }
        panic!("the queues never drained");
    }

    /// Logs a take's choice in tree `t`.
    fn note_choice(&mut self, t: TreeId, choice: &Choice<Merged>) {
        let s = match choice {
            Choice::Wait { seq, waiting } => {
                format!("{t:?}'s entry {seq} waits for {:?} to close", waiting.until)
            }
            Choice::Prefix { seq, waiting, take } => {
                let Take::Sync { cut, head, .. } = &take.take else {
                    unreachable!("only a sync delivers a prefix")
                };
                format!(
                    "{t:?}'s entry {seq} delivers {:.7} of {head:.7}, holds {:?}, and waits for {:?} to close for the rest",
                    cut.up(),
                    take.files,
                    waiting.until
                )
            }
            Choice::Take { take, .. } => format!(
                "{t:?} takes entry {}, locking {:?}",
                take.seq.unwrap_or_default(),
                take.files
            ),
            Choice::Hold { take, .. } => format!(
                "{t:?} holds entry {} moved, locking nothing",
                take.seq.unwrap_or_default()
            ),
        };
        self.note(s);
    }

    /// The files a fork commit's own changes touch (each change against its
    /// first parent) and their names on both sides (R9.1), cached: commits never change.
    fn touches_of(&self, c: &str) -> BTreeSet<String> {
        if let Some(x) = self.touches.borrow().get(c) {
            return x.clone();
        }
        let files = self.changed_keys(&self.first_parent(c), c);
        self.touches
            .borrow_mut()
            .insert(c.to_string(), files.clone());
        files
    }

    /// Rule 9, the same step's write: the planned change, on the head it was
    /// planned on (nothing ran in between), writing only files it locked (the
    /// model stops loudly if not); then an entry waiting in `t` whose files
    /// closed meanwhile is woken (a prefix sync's rest).
    fn finish(&mut self, t: TreeId, take: &TakeRecord<Merged>) {
        let entered = self.entered.len();
        match &take.take {
            Take::Sync { cut, landing, .. } => {
                let files = cut
                    .tree()
                    .map(|tr| self.changed(&self.head(t), tr))
                    .unwrap_or_default();
                queue::held(t, &files, &take.files);
                self.sync(t, cut, *landing, entered);
            }
            Take::Landing { from, commit, plan } => {
                queue::held(t, &plan.files, &take.files);
                self.land(t, &format!("f{from}"), commit, plan.clone());
            }
            Take::Patch {
                n,
                commit,
                plan: Some(plan),
            } => {
                queue::held(t, &plan.files, &take.files);
                self.land_patch(*n, commit, plan.clone());
            }
            Take::Patch {
                n,
                commit,
                plan: None,
            } => self.hold_moved(*n, commit),
        }
        self.wake(t);
    }

    /// The files tree `tree` changes from commit `ours`, by identity: records of
    /// directories and metadata are not files.
    fn changed(&self, ours: &str, tree: &str) -> BTreeSet<String> {
        git(&self.repo, &["diff-tree", "-r", "--name-only", ours, tree])
            .lines()
            .filter(|p| !entries::is_record(p) && !groups::is_record(p))
            .map(str::to_string)
            .collect()
    }

    /// What going from `ours` to `tree` locks (R9, R9.1): each file it changes, and
    /// that file's name on each side, because two files can compete for a name; and
    /// each group whose version it changes, one key for all its members (R16.3).
    fn changed_keys(&self, ours: &str, tree: &str) -> BTreeSet<String> {
        let mut keys = self.keys_of(self.changed(ours, tree), ours, tree);
        keys.extend(self.group_keys(ours, tree));
        keys
    }

    /// `files` as lock keys: each file, and its name in `ours` and in `tree`.
    fn keys_of(&self, files: BTreeSet<String>, ours: &str, tree: &str) -> BTreeSet<String> {
        let names: Vec<String> = files
            .iter()
            .flat_map(|f| [name_key(&self.file(ours, f)), name_key(&self.file(tree, f))])
            .flatten()
            .collect();
        files.into_iter().chain(names).collect()
    }

    /// Rule 3e, one take of commit `c` into the tree at `ours`: the change
    /// judged whole ([`World::resolve`]).
    fn judge(&self, ours: &str, c: &str) -> Merged {
        self.resolve(ours, &self.edit_of(&self.first_parent(c), c), c)
    }

    /// Rule 3, a fork's change into its upstream `x`, the one place a
    /// collision between them is decided. A fast-forward when the commit's
    /// base is the target's head, else the change is judged whole
    /// ([`World::judge`]): the upstream's line wins a collision, and the
    /// change that lost it applies nothing. `m`: the take planned on `x`'s
    /// current head.
    fn land(&mut self, x: TreeId, from: &str, tip: &str, m: Merged) {
        let ours = self.head(x);
        let base = self.first_parent(tip);
        // R17.3 and R17.4: only what crosses enters the upstream.
        let incoming = self.crossing_landing(&ours, tip, &self.edit_of(&base, tip));
        let carried: Vec<&str> = incoming.iter().map(|i| i.version.id.as_str()).collect();
        let won = m.collisions.is_empty();
        self.note(format!(
            "landing {from}'s {tip:.7} into {x:?} carries {carried:?}; won: {won}"
        ));
        for i in &incoming {
            self.entered.push((x, i.edit()));
        }
        // Made on the upstream's current version: every line replaces the
        // upstream's, so nothing collides; a fast-forward unless the crossing
        // rules took something out (R17.3, R17.4), when it is a landing.
        if base == ours && m.tree == self.tree_of(tip) {
            assert!(won, "a fast-forward is a plain replacement");
            self.set_head(x, tip, Vec::new());
            self.fast_forwards += 1;
            self.landed(x, &ours, tip, tip, won);
            self.note(format!("landed {from}'s {tip:.7} into {x:?}: fast-forward"));
            self.moved(x, true);
            return;
        }
        let writer = self.writer_of_commit(tip);
        let decisions = self.decide(x, &m);
        let new = self.commit_deciding(
            &[&ours, tip],
            &m.tree,
            &writer,
            "Landing",
            &self.names.name(x),
            &decisions,
        );
        let refs = self.record(x, Direction::Landing, &m, &decisions, &ours, &new);
        self.landed(x, &ours, &new, tip, won);
        self.note(format!("landed {from}'s {tip:.7} into {x:?}"));
        self.set_head(x, &new, refs);
        self.moved(x, true);
    }

    /// Records a take's change and whether it won, for `check`.
    fn landed(&mut self, x: TreeId, before: &str, result: &str, change: &str, won: bool) {
        self.landings.push(Landed {
            tree: x,
            direction: Direction::Landing,
            before: before.to_string(),
            result: result.to_string(),
            change: change.to_string(),
            base: self.first_parent(change),
            won,
        });
    }

    /// The files in which the upstream's commit `c` wrote a line version the
    /// fork at `ours` has never had, so its line map changes at this sync
    /// even if the fork's file goes on reading the same (finding 38).
    fn new_lines_of(&self, ours: &str, c: &str) -> BTreeSet<String> {
        let before = self.first_parent(c);
        self.changed(&before, c)
            .into_iter()
            .filter(|p| {
                let (was, now) = (self.file(&before, p), self.file(c, p));
                now.lines.iter().any(|l| {
                    !was.holds(&l.id) && !self.is_ancestor(&self.origin_of(c, p, &l.id), ours)
                })
            })
            .collect()
    }

    /// The lock keys delivering the upstream's commit `c` into a fork at
    /// `ours` writes, `tree` the sync's tree (none: the fork has `c`): the
    /// files that tree changes, and those whose line map `c` changes there
    /// (finding 38), each with its names (R9.1).
    fn delivery_keys(&self, ours: &str, c: &str, tree: Option<&str>) -> BTreeSet<String> {
        let mut now: BTreeSet<String> = tree
            .map(|tr| self.changed_keys(ours, tr))
            .unwrap_or_default();
        let after = tree.unwrap_or(ours);
        now.extend(self.keys_of(self.new_lines_of(ours, c), ours, after));
        now
    }

    /// The tree a sync of the upstream's `up` into fork `x` (at `ours`)
    /// makes, per [`MergeRule`]; none if the fork already has `up`.
    fn sync_tree(&self, ours: &str, up: &str) -> Option<String> {
        if self.is_ancestor(up, ours) {
            return None;
        }
        let tree = if self.is_ancestor(ours, up) {
            self.tree_of(up)
        } else {
            match self.policies.merge {
                MergeRule::PerLine => self.adopt(ours, up),
                MergeRule::GitMergeBase => self.git_merge(ours, up),
            }
        };
        Some(self.crossing_sync(ours, up, tree))
    }

    /// Rule 3, upstream into fork: the upstream's decided version `up`, read
    /// when the take began (never the one current when the sync was
    /// queued). It decides nothing: each fork line the upstream's queue has
    /// not taken yet stays until that queue decides it. Nothing if the
    /// fork has the upstream's version; the upstream's head itself (a
    /// fast-forward: the fork adopts the upstream's decisions) when no fork
    /// line or commit is still waiting for the upstream; else a merge commit
    /// labelled `Sync` with the upstream's head as second parent.
    /// `planned`: the tree planned on the fork's current head (none: it has
    /// `up`); `landing`: a fork commit was on its way to the upstream when the
    /// take began, so `up` may lack it.
    fn sync(&mut self, x: TreeId, cut: &Cut, landing: bool, entered: usize) {
        let (up, planned) = (cut.up(), cut.tree().map(str::to_string));
        let f = x;
        let Some(upstream) = self.upstream_of(f) else {
            unreachable!("the root has no upstream")
        };
        let ours = self.head(x);
        let Some(tree) = planned else {
            return;
        };
        for e in self.edits(&ours, &tree) {
            self.entered.push((x, e));
        }
        let waiting = landing || self.queues.landing_pending(upstream, f);
        let new = if tree == self.tree_of(up) && !waiting {
            self.note(format!("synced {up:.7} into f{f}: fast-forward"));
            up.to_string()
        } else {
            self.note(format!("synced {up:.7} into f{f}"));
            self.commit(&[&ours, up], &tree, "agentfs", "Sync", &self.names.name(x))
        };
        self.set_head(x, &new, Vec::new());
        self.syncs.push((x, up.to_string(), new, entered));
        self.moved(x, false);
    }

    fn droppable(&self, f: TreeId) -> bool {
        let fork = &self.forks[&f];
        fork.life == Life::Ended
            && self.children(f).is_empty()
            && !self.queues.waits().contains_key(&f)
            && !self.queues.landing_pending(fork.upstream, f)
    }

    fn drop_fork(&mut self, f: TreeId) {
        assert!(self.droppable(f), "drop f{f} when ready");
        self.update_ref(&["-d", &self.names.branch(f)]);
        self.queues.forget(f);
        self.forget_groups(f);
        self.forks.get_mut(&f).expect("fork").life = Life::Dropped;
        self.note(format!("drop f{f}"));
    }

    // ── recording (crate::calls) ─────────────────────────────────────────

    /// A world that records its calls whatever the environment says.
    pub fn recording(policies: Policies, names: TreeNames) -> Self {
        let mut w = Self::new(policies, names);
        w.trace.get_or_insert_with(Vec::new);
        w
    }

    /// The calls recorded so far: none unless recording.
    pub fn trace(&self) -> &[Recorded] {
        self.trace.as_deref().unwrap_or_default()
    }

    /// Names this world's trace file apart from others of its test. Panics
    /// once the run's name is taken ([`World::run_name`]): the label would
    /// otherwise be silently ignored.
    pub fn label_trace(&mut self, label: String) {
        assert!(
            self.run_name.get().is_none(),
            "label_trace({label:?}) after the run's name was taken"
        );
        self.trace_label = Some(label);
    }

    /// The run's name for its trace and digest files,
    /// `<thread name>[.<label>][.<n>]`: the n-th run of that name in this
    /// process counts from 1 past the first. Taken at the first ask and kept,
    /// so a run's two writers share one name; each asks only at drop, and
    /// [`World::label_trace`] refuses to run after it.
    pub(crate) fn run_name(&self) -> String {
        self.run_name
            .get_or_init(|| run_name(self.trace_label.as_deref()))
            .clone()
    }

    fn trace_call(&mut self, call: RecordedCall) {
        if self.trace.is_none() || self.trace_mute {
            return;
        }
        // Every call, a take included, is whole when it returns: the trace is
        // the order the calls ran in (finding 49).
        let shown = Some(self.shown());
        if let Some(trace) = &mut self.trace {
            trace.push(Recorded {
                call,
                failed: None,
                shown,
                head: None,
            });
        }
    }

    /// What the last call shows now, for a call the model makes in parts.
    fn reshow(&mut self) {
        if self.trace.is_none() || self.trace_mute {
            return;
        }
        let shown = Some(self.shown());
        if let Some(last) = self.trace.as_mut().and_then(|t| t.last_mut()) {
            last.shown = shown;
        }
    }

    /// A take, recorded after it wrote. A queue step that took nothing while
    /// another entry is free is not a call: it only marks a wait the real
    /// system finds again by itself, and a real `take_next` goes on to the
    /// free entry in one step.
    fn record_take(&mut self, t: TreeId) {
        let took = if self.last_take.is_some() {
            Took::Taken
        } else if self.queues.scan(t, self).is_some() {
            return;
        } else {
            Took::Waiting
        };
        let moved = (took == Took::Taken).then(|| self.head_shape(t));
        self.trace_call(RecordedCall::Take { tree: t, took });
        if let (Some(head), false, Some(last)) = (
            moved,
            self.trace_mute,
            self.trace.as_mut().and_then(|t| t.last_mut()),
        ) {
            last.head = Some(head);
        }
    }

    /// The `Agentfs-Cause` of tree `t`'s head and its number of parents.
    fn head_shape(&self, t: TreeId) -> (String, usize) {
        let head = self.head(t);
        let body = git(&self.repo, &["log", "-1", "--format=%B", &head]);
        let cause = body
            .lines()
            .find_map(|l| l.strip_prefix("Agentfs-Cause: "))
            .unwrap_or_default()
            .to_owned();
        let parents = git(&self.repo, &["rev-list", "--parents", "-n", "1", &head]);
        (cause, parents.split_whitespace().count().saturating_sub(1))
    }

    /// An open, recorded under the name its file has in its tree.
    fn record_open(&mut self, h: HandleId) {
        if self.trace.is_none() || self.trace_mute {
            return;
        }
        let x = self.recording.handle(h).clone();
        if x.kind != Kind::Write {
            return;
        }
        let at = u64::from(h);
        let Some(path) = self
            .named(&x)
            .and_then(|f| self.path_of(tree_of(x.target), &f))
        else {
            self.trace_call(RecordedCall::OpenGone { h: at });
            return;
        };
        let caller = self.caller_of(&x.client);
        self.trace_call(if x.calls().is_empty() {
            RecordedCall::OpenWrite {
                caller,
                path,
                h: at,
            }
        } else {
            RecordedCall::OpenTrunc {
                caller,
                path,
                h: at,
            }
        });
    }

    fn caller_of(&mut self, c: &Client) -> Caller {
        match c {
            Client::Root(n) => Caller::Root(n.clone()),
            Client::Fork(f) => Caller::Fork(*f),
            Client::Outside(f) => {
                self.trace_call(out_of_scope("outside"));
                Caller::Fork(*f)
            }
        }
    }

    /// What every live tree shows by path, and every collision so far.
    pub fn shown(&self) -> Shown {
        let trees = self
            .live_trees()
            .into_iter()
            .map(|t| {
                let head = self.head(t);
                let files = PATHS
                    .iter()
                    .filter_map(|f| {
                        let c = self.file(&head, f);
                        c.path().map(|p| (p.to_string(), c.bytes().into_bytes()))
                    })
                    .collect();
                (t, files)
            })
            .collect();
        // Rules 13 to 15: none until a call made a directory, a link or metadata.
        let entries = if self.entries_used {
            self.live_trees()
                .into_iter()
                .map(|t| (t, self.shown_entries(t)))
                .filter(|(_, e)| !e.is_empty())
                .collect()
        } else {
            BTreeMap::new()
        };
        let entry_collisions = gather_entry_collisions(self.collisions.iter().filter_map(|c| {
            let cause = c.by.cause()?;
            // A file's loss names its identity; the trees name it by its path.
            let path = if c.path.ends_with('/') {
                c.path.clone()
            } else {
                self.file(&c.result, &c.path)
                    .path()
                    .or(self.file(&c.loser, &c.path).path())
                    .unwrap_or_default()
                    .to_string()
            };
            Some(EntryCollision {
                tree: c.tree,
                cause,
                path,
            })
        }));
        let collisions = gather_collisions(
            self.collisions
                .iter()
                .filter(|c| !c.by.of_entry() && c.by != By::Group)
                .map(|c| {
                    let lost = self.file(&c.loser, &c.path);
                    let path = self
                        .file(&c.result, &c.path)
                        .path()
                        .or(lost.path())
                        .unwrap_or_default()
                        .to_string();
                    ShownCollision {
                        tree: c.tree,
                        path,
                        // R17.1: a file kept whole is one value, which a
                        // record shows no line of (as a member's).
                        lost_bytes: c
                            .lost
                            .iter()
                            .filter(|_| !self.kept_whole().contains(&c.path))
                            .filter_map(|t| lost.lines.iter().find(|l| l.id == *t))
                            .filter_map(|l| l.text())
                            .map(|t| t.as_bytes().to_vec())
                            .collect(),
                        whole: c.by == By::Whole,
                    }
                }),
        );
        // Rule 16: none until a group call was made.
        let groups = if self.groups.used {
            self.live_trees()
                .into_iter()
                .map(|t| (t, self.shown_groups(t)))
                .filter(|(_, g)| !g.is_empty())
                .collect()
        } else {
            BTreeMap::new()
        };
        Shown {
            trees,
            entries,
            collisions,
            entry_collisions,
            groups,
        }
    }

    /// Tree `t`'s groups as its head holds them: each with a point.
    fn shown_groups(&self, t: TreeId) -> BTreeMap<String, GroupShown> {
        let raw = self.group_raw(&self.head(t));
        groups::GROUPS
            .into_iter()
            .filter_map(|g| {
                let p = groups::Point::read(&raw, g)?;
                Some((
                    g.to_string(),
                    GroupShown {
                        writer: p.writer,
                        members: p.members,
                    },
                ))
            })
            .collect()
    }

    /// Tree `t`'s entries as [`Shown::entries`] keeps them.
    fn shown_entries(&self, t: TreeId) -> BTreeMap<String, Meta> {
        let e = self.entries(&self.head(t));
        let files = e.files.into_values();
        shown_entries(files.chain(e.dirs))
    }

    /// Every ref's commits, for history checks.
    pub fn all_commits(&self) -> Vec<String> {
        git(&self.repo, &["rev-list", "--all"])
            .lines()
            .map(str::to_string)
            .collect()
    }
}

/// The commit that wrote version `id`, reached from commit `at`, which
/// holds it: from `at`, step to a parent that holds it (`holds`) until none
/// does. Exact whatever the bytes repeat or the lines moved, since a
/// version is unique and written once; where the line maps hold one
/// unique version per git line, `git blame --porcelain` answers the same.
/// The model's blobs repeat separator lines, which let git's diff (and so
/// blame) show a record whose neighbours moved as rewritten, so it walks.
pub(crate) fn origin_in(
    at: &str,
    parents: impl Fn(&str) -> Vec<String>,
    holds: impl Fn(&str) -> bool,
) -> String {
    let mut c = at.to_string();
    while let Some(q) = parents(&c).into_iter().find(|q| holds(q)) {
        c = q;
    }
    c
}

/// A commit's parents in `repo`.
pub(crate) fn commit_parents(repo: &Path, c: &str) -> Vec<String> {
    git(repo, &["rev-list", "--parents", "-n1", c])
        .split(' ')
        .skip(1)
        .map(str::to_string)
        .collect()
}

fn tree_of(t: Target) -> TreeId {
    match t {
        Target::Tree(t) => t,
        Target::Txn(f, _) => f,
    }
}

fn client_of(c: &Caller) -> Client {
    match c {
        Caller::Root(n) => Client::Root(n.clone()),
        Caller::Fork(f) => Client::Fork(*f),
    }
}

fn no_such(what: &str, path: &str) -> CallError {
    CallError {
        errno: Some(libc_enoent()),
        message: format!("{what} of {path}: no such file"),
    }
}

/// `ENOENT`: this crate has no dependencies, so not from a libc binding.
const fn libc_enoent() -> i32 {
    2
}

/// `EEXIST` and `ENOTEMPTY` on Linux, as [`libc_enoent`].
const EEXIST: i32 = 17;
const ENOTEMPTY: i32 = 39;

fn text(bytes: &[u8]) -> Result<String, CallError> {
    String::from_utf8(bytes.to_vec()).map_err(|e| CallError::new(e.to_string()))
}

/// The model through the shared calls: the same replay that drives the real
/// system drives a fresh model (`phase1-replay`'s own check of the recording).
impl TreeCalls for World {
    type Open = HandleId;

    fn fork(&mut self) -> Result<TreeId, CallError> {
        Ok(self.create_fork(TreeId::ROOT))
    }

    fn open_write(&mut self, c: &Caller, path: &str) -> Result<HandleId, CallError> {
        let client = client_of(c);
        if self.client_lookup(&client, path).is_none() {
            return Err(no_such("open", path));
        }
        Ok(World::open_write(self, &client, path))
    }

    fn open_trunc(&mut self, c: &Caller, path: &str) -> Result<HandleId, CallError> {
        let client = client_of(c);
        if self.client_lookup(&client, path).is_none() {
            return Err(no_such("open", path));
        }
        Ok(World::open_trunc(self, &client, path))
    }

    fn create(&mut self, c: &Caller, path: &str) -> Result<HandleId, CallError> {
        World::create(self, &client_of(c), path)
            .ok_or_else(|| CallError::new("every unborn identity is taken"))
    }

    fn pwrite(&mut self, h: HandleId, offset: u64, bytes: &[u8]) -> Result<(), CallError> {
        self.write(
            h,
            Write::Pwrite {
                offset: offset as usize,
                bytes: text(bytes)?,
            },
        );
        Ok(())
    }

    fn append(&mut self, h: HandleId, bytes: &[u8]) -> Result<(), CallError> {
        self.write(h, Write::Append(text(bytes)?));
        Ok(())
    }

    fn truncate(&mut self, h: HandleId, size: u64) -> Result<(), CallError> {
        self.write(h, Write::Truncate(size as usize));
        Ok(())
    }

    fn close(&mut self, h: HandleId) -> Result<(), CallError> {
        World::close(self, h);
        Ok(())
    }

    fn unlink(&mut self, c: &Caller, path: &str) -> Result<(), CallError> {
        let client = client_of(c);
        if self.client_lookup(&client, path).is_none() {
            return Err(no_such("unlink", path));
        }
        World::unlink(self, &client, path);
        Ok(())
    }

    fn rename(&mut self, c: &Caller, from: &str, to: &str) -> Result<(), CallError> {
        let client = client_of(c);
        if self.client_lookup(&client, from).is_none() && !self.client_dir(&client, from) {
            return Err(no_such("rename", from));
        }
        if groups::form(to) != groups::Form::Lines {
            return Err(CallError {
                errno: Some(points::EXDEV),
                message: format!("rename of {from} to {to}: across storage forms"),
            });
        }
        World::rename(self, &client, from, to);
        Ok(())
    }

    fn end_client(&mut self, c: &Caller) -> Result<(), CallError> {
        match c {
            Caller::Root(n) => self.end_root_client(n),
            Caller::Fork(f) => World::end_client(self, *f),
        }
        Ok(())
    }

    fn take_next(&mut self, t: TreeId) -> Result<Took, CallError> {
        if self.queue_len(t) == 0 {
            self.trace_call(RecordedCall::Take {
                tree: t,
                took: Took::Empty,
            });
            return Ok(Took::Empty);
        }
        let mut stepped = false;
        while self.queues.scan(t, self).is_some() {
            stepped = true;
            self.take_step(&TreeStep::Next(t));
            if self.last_take.is_some() {
                return Ok(Took::Taken);
            }
        }
        // The last step recorded its wait; none ran if a wait was already marked.
        if !stepped {
            self.trace_call(RecordedCall::Take {
                tree: t,
                took: Took::Waiting,
            });
        }
        Ok(Took::Waiting)
    }

    fn crash(&mut self) -> Result<(), CallError> {
        World::crash(self);
        Ok(())
    }

    fn mkdir(&mut self, c: &Caller, path: &str, meta: &Meta) -> Result<(), CallError> {
        let client = client_of(c);
        let e = self.entries(&self.target_head(self.target_of(&client)));
        if !e.is_dir(entries::parent(path)) {
            return Err(no_such("mkdir", path));
        }
        if !e.at(path).is_empty() {
            return Err(CallError {
                errno: Some(EEXIST),
                message: format!("mkdir of {path}: it exists"),
            });
        }
        World::mkdir(self, &client, path, *meta);
        Ok(())
    }

    fn rmdir(&mut self, c: &Caller, path: &str) -> Result<(), CallError> {
        let client = client_of(c);
        let e = self.entries(&self.target_head(self.target_of(&client)));
        if !e.dirs.contains_key(path) {
            return Err(no_such("rmdir", path));
        }
        if !e.under(path).is_empty() {
            return Err(CallError {
                errno: Some(ENOTEMPTY),
                message: format!("rmdir of {path}: not empty"),
            });
        }
        World::rmdir(self, &client, path);
        Ok(())
    }

    fn set_meta(&mut self, c: &Caller, path: &str, meta: &Meta) -> Result<(), CallError> {
        let client = client_of(c);
        if self.client_lookup(&client, path).is_none() && !self.client_dir(&client, path) {
            return Err(no_such("set_meta", path));
        }
        World::set_meta(self, &client, path, *meta);
        Ok(())
    }

    fn symlink(
        &mut self,
        c: &Caller,
        path: &str,
        target: &str,
        meta: &Meta,
    ) -> Result<(), CallError> {
        let client = client_of(c);
        let e = self.entries(&self.target_head(self.target_of(&client)));
        if !e.is_dir(entries::parent(path)) {
            return Err(no_such("symlink", path));
        }
        if !e.at(path).is_empty() {
            return Err(CallError {
                errno: Some(EEXIST),
                message: format!("symlink {path}: it exists"),
            });
        }
        World::symlink(self, &client, path, target, *meta)
            .map(drop)
            .ok_or_else(|| CallError::new("every unborn identity is taken"))
    }

    fn read(&self, t: TreeId, path: &str) -> Result<Option<Vec<u8>>, CallError> {
        let head = self.head(t);
        Ok(self
            .lookup(&head, path)
            .map(|f| self.file(&head, &f).bytes().into_bytes()))
    }

    fn paths(&self, t: TreeId) -> Result<Vec<String>, CallError> {
        let head = self.head(t);
        let mut paths: Vec<String> = PATHS
            .iter()
            .filter_map(|f| self.file(&head, f).path().map(str::to_string))
            .collect();
        paths.sort();
        Ok(paths)
    }

    fn entries(&self, t: TreeId) -> Result<Vec<(String, Meta)>, CallError> {
        let e = World::entries(self, &self.head(t));
        Ok(e.files.into_values().chain(e.dirs).collect())
    }

    fn open_member(&mut self, c: &Caller, path: &str) -> Result<HandleId, CallError> {
        if groups::of(path).is_none() {
            return Err(CallError::new(format!("{path} is no group's name")));
        }
        Ok(World::open_member(self, &client_of(c), path))
    }

    fn member_write(&mut self, h: HandleId, at: u64, bytes: &[u8]) -> Result<(), CallError> {
        World::member_write(self, h, at as usize, bytes);
        Ok(())
    }

    fn member_truncate(&mut self, h: HandleId, len: u64) -> Result<(), CallError> {
        World::member_truncate(self, h, len as usize);
        Ok(())
    }

    fn member_fsync(&mut self, h: HandleId) -> Result<(), CallError> {
        World::member_fsync(self, h);
        Ok(())
    }

    fn close_member(&mut self, h: HandleId) -> Result<(), CallError> {
        World::close_member(self, h);
        Ok(())
    }

    fn unlink_member(&mut self, c: &Caller, path: &str) -> Result<(), CallError> {
        let client = client_of(c);
        let errno = self.unlink_member_errno(&client, path);
        World::unlink_member(self, &client, path);
        errno.map_or(Ok(()), |n| Err(errno_error("unlink", path, n)))
    }

    fn rename_member(&mut self, c: &Caller, from: &str, to: &str) -> Result<(), CallError> {
        let client = client_of(c);
        let errno = self.rename_member_errno(&client, from, to);
        let _ = World::rename_member(self, &client, from, to);
        errno.map_or(Ok(()), |n| Err(errno_error("rename", from, n)))
    }

    fn link_member(&mut self, c: &Caller, from: &str, to: &str) -> Result<(), CallError> {
        let client = client_of(c);
        let errno = self.link_member_errno(&client, from, to);
        let _ = World::link(self, &client, from, to);
        Err(errno_error("link", from, errno))
    }
}

/// A group call's failure, as a program reads it.
fn errno_error(what: &str, path: &str, errno: i32) -> CallError {
    CallError {
        errno: Some(errno),
        message: format!("{what} of {path}: errno {errno}"),
    }
}

/// The model's own history, for [`crate::calls::replay`] driving a world: its
/// collisions as [`World::shown`] gives them, and a tree's head read from its git.
pub struct ModelHistory;

impl History<World> for ModelHistory {
    fn collisions(&mut self, w: &World) -> Result<Vec<ShownCollision>, CallError> {
        Ok(w.shown().collisions)
    }

    fn entry_collisions(&mut self, w: &World) -> Result<Vec<EntryCollision>, CallError> {
        Ok(w.shown().entry_collisions)
    }

    fn head(&mut self, w: &World, t: TreeId) -> Result<(String, usize), CallError> {
        Ok(w.head_shape(t))
    }

    fn group(&mut self, w: &World, t: TreeId, g: &str) -> Result<Option<GroupShown>, CallError> {
        Ok(w.shown_groups(t).remove(g))
    }
}

/// Where `World::drop` writes a recorded world's trace.
const TRACE_DIR: &str = "AGENTFS_MODEL_TRACE_DIR";

/// [`World::run_name`]'s name, counted.
fn run_name(label: Option<&str>) -> String {
    static NAMES: Mutex<BTreeMap<String, u32>> = Mutex::new(BTreeMap::new());
    let thread = std::thread::current();
    let mut name = thread.name().unwrap_or("unnamed").replace("::", "-");
    if let Some(l) = label {
        name = format!("{name}.{l}");
    }
    let n = {
        let mut names = NAMES.lock().unwrap_or_else(|e| e.into_inner());
        let n = names.entry(name.clone()).or_insert(0);
        *n += 1;
        *n
    };
    if n > 1 {
        name = format!("{name}.{n}");
    }
    name
}

/// Writes the trace (the digest is the history service's, which sees the
/// mirror), then removes the world's directory.
impl Drop for World {
    fn drop(&mut self) {
        let trace_dir = std::env::var_os(TRACE_DIR).filter(|_| self.trace.is_some());
        if !std::thread::panicking()
            && let (Some(dir), Some(trace)) = (trace_dir, &self.trace)
        {
            let file = Path::new(&dir).join(format!("{}.trace", self.run_name()));
            // A trace that cannot be written must fail the job, not a floor later.
            std::fs::create_dir_all(&dir)
                .and_then(|()| std::fs::write(&file, crate::calls::render(trace)))
                .unwrap_or_else(|e| panic!("write {}: {e}", file.display()));
        }
        if std::env::var_os("AGENTFS_MODEL_KEEP").is_none() {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
}

impl referee::Lineage for World {
    fn file(&self, at: &str, p: &str) -> Content {
        World::file(self, at, p)
    }

    fn is_ancestor(&self, a: &str, b: &str) -> bool {
        World::is_ancestor(self, a, b)
    }

    fn origin_of(&self, at: &str, p: &str, id: &str) -> String {
        World::origin_of(self, at, p, id)
    }

    fn written_over(&self, origin: &str, p: &str, v: &Line) -> Vec<String> {
        World::written_over(self, origin, p, v)
    }
}

/// Queue and locks reads the world through this port.
impl Keys for World {
    fn head(&self, t: TreeId) -> String {
        World::head(self, t)
    }

    fn upstream_of(&self, t: TreeId) -> Option<TreeId> {
        World::upstream_of(self, t)
    }

    fn write_open(&self, t: TreeId) -> BTreeSet<String> {
        World::write_open(self, t)
    }

    fn touches_of(&self, c: &str) -> BTreeSet<String> {
        World::touches_of(self, c)
    }

    fn changed_keys(&self, ours: &str, tree: &str) -> BTreeSet<String> {
        World::changed_keys(self, ours, tree)
    }

    fn is_ancestor(&self, a: &str, b: &str) -> bool {
        World::is_ancestor(self, a, b)
    }

    fn first_parent(&self, c: &str) -> String {
        World::first_parent(self, c)
    }

    fn fast_forward_only(&self, c: &str) -> bool {
        self.is_live(c)
    }

    fn delivery_keys(&self, ours: &str, c: &str, tree: Option<&str>) -> BTreeSet<String> {
        World::delivery_keys(self, ours, c, tree)
    }
}

impl Plans for World {
    type Plan = Merged;

    fn sync_tree(&self, ours: &str, up: &str) -> Option<String> {
        World::sync_tree(self, ours, up)
    }

    /// Rule 3e's plan of landing `c` on `ours` ([`World::judge`]) and the files it writes.
    fn plan(&self, ours: &str, c: &str) -> (Merged, BTreeSet<String>) {
        let m = self.judge(ours, c);
        let files = m.files.clone();
        (m, files)
    }
}
