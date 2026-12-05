//! An integrator's change in the tree engine (docs/target-architecture/future/
//! m6-patches-restore-revert.md until M6 lands; then docs/trees.md and
//! docs/library/engine.md): its plan, read from history (a restore's, a
//! revert's) or from the inbox (a patch's, `crate::inbox`); its Apply step,
//! one journal record and one commit writing every entry of the plan, its
//! bytes taken from git objects and journaled as a take's are; and its
//! fork's outcome, read from history through the fork's number. The service
//! decides where a plan is written: a restore at the root's head, a revert
//! or a patch on a keyed fork made at its base (`ForkStore::create_at`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Stdio;

use agentfs_contracts::TreeId;
use agentfs_contracts::apply::{ApplyEntry, ObjectId, RestoreScope, Source};
use agentfs_contracts::meta::{Kind, Meta};
use agentfs_contracts::paths::TreeName;
use agentfs_contracts::pod::WriterAt;
use agentfs_contracts::replication::CommitId;
use agentfs_forms::ports::Folder;
use agentfs_referee::EventNumber;
use git2::Oid;

use super::history::built::BuiltSnapshot;
use super::history::take::{self as plan, TakeBytes};
use super::history::{format, message, refs};
use super::journal::durable::RecordNo;
use super::journal::{
    ApplyRecord, Change, DecidedFile, TAKE_CHUNK, TakeHead, TakeRecord, chunk_maps,
};
use super::takes::take_diff;
use super::{Error, Recording, TreeActor};
use crate::tree_git::TreeGit;

type Result<T, E = Error> = std::result::Result<T, E>;

/// An integrator's change as planned: its entries, in the order the Apply
/// step writes them ([`ApplyEntry`]'s order). Only the engine's planners
/// make one ([`Recording::plan_restore`], [`Recording::plan_revert`] and
/// `InboxRepo::plan`), so every blob a plan names is in the store it was
/// planned from: its volume's `history.git`, or for a patch's plan the
/// volume's inbox, which borrows `history.git`'s objects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyPlan {
    entries: Vec<ApplyEntry>,
    /// The volume's `history.git`, which the plan was read against.
    store: PathBuf,
    /// The inbox every blob it names is read from (it borrows `store`'s
    /// objects): a patch's plan. `None`: the blobs are `store`'s.
    inbox: Option<PathBuf>,
}

impl ApplyPlan {
    /// Every entry, in the order the step writes them.
    pub fn entries(&self) -> &[ApplyEntry] {
        &self.entries
    }

    /// Whether the plan writes nothing: a step given it records nothing.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Why a plan is refused, nothing recorded: what the operator or the
/// producer reads.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PlanRefusal {
    /// No commit of history by that revision.
    #[error("unknown commit {0:?}")]
    UnknownCommit(String),
    /// A commit of history that is not on the root's line (a fork's own).
    #[error("commit {0} is not on the root's line")]
    NotOnLine(CommitId),
    /// A revert of the Root commit, which has no parent.
    #[error("the Root commit has no parent to revert to")]
    RootCommit,
    /// A restore of a path neither the commit nor the head holds.
    #[error("nothing at {0} in the commit or at the head")]
    NothingAt(TreeName),
    /// A path the operator's rules keep in the untracked area.
    #[error("{0} is kept untracked by the operator's rules")]
    Untracked(TreeName),
    /// A database group's member, until slice S5 restores groups whole.
    #[error("{0} is a database group's member, restored only with its group")]
    GroupMember(TreeName),
    /// A revert that changes a nested repository's `objects/` or lock
    /// files: restore that repository's directory instead.
    #[error(
        "the commit changes a nested repository's objects or locks at {0}: restore its directory instead"
    )]
    NestedObjects(TreeName),
    /// A revert of a commit that changed no entry (an event commit, a merge
    /// that took nothing).
    #[error("the commit changes nothing to revert")]
    RevertsNothing,
}

/// A plan not made: refused, or the engine failed.
#[derive(Debug, thiserror::Error)]
pub enum PlanError {
    #[error(transparent)]
    Refused(#[from] PlanRefusal),
    #[error(transparent)]
    Engine(#[from] Error),
}

/// What an Apply step did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Applied {
    /// Recorded as one step, `step`: one commit once built.
    Recorded { step: RecordNo },
    /// Every entry already as the plan writes it: nothing recorded.
    Unchanged,
}

/// Where a fork made for an integrator's change stands, read from history
/// alone, so it answers after the fork has dropped: the take of its entry
/// is the one authority on whether the change is in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForkOutcome {
    /// The fork holds no Apply step since its base.
    Unwritten,
    /// Its entry is still in the root's queue; `failing` when the root's
    /// take is failing.
    Waiting { failing: bool },
    /// In the root: `at` is the commit of the root's line that brought it,
    /// its fast-forward or its landing merge.
    Landed { at: CommitId },
    /// Lost whole: kept under `refs/collisions/root/<kept>`; `paths` are the
    /// paths its collisions name.
    Lost {
        kept: CommitId,
        paths: Vec<TreeName>,
    },
}

impl Recording {
    /// The commit `rev` names in history (any revision git reads: an id, a
    /// short id, `root~2`), once every record appended so far is built.
    ///
    /// # Errors
    ///
    /// [`PlanRefusal::UnknownCommit`]; the engine's.
    pub fn resolve(&self, rev: &str) -> Result<CommitId, PlanError> {
        self.settle()?;
        let snapshot = self.history().snapshot();
        let repo = snapshot.repo();
        let unknown = || PlanRefusal::UnknownCommit(rev.to_owned());
        let oid = match Oid::from_str(rev) {
            Ok(oid) if rev.len() == 40 => oid,
            _ => rev_parse(repo, rev)?.ok_or_else(unknown)?,
        };
        let commit = repo.read_commit(oid).map_err(|_| unknown())?;
        // A tree commit: an envelope, or the Root commit (no parent).
        if !message::is_envelope(&commit.message) && !commit.parents.is_empty() {
            return Err(unknown().into());
        }
        Ok(commit_id(oid))
    }

    /// `tree`'s head commit, once every record appended so far is built.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] for no such tree; the engine's.
    pub fn head_commit(&self, tree: TreeId) -> Result<CommitId, Error> {
        self.settle()?;
        let head = self
            .history()
            .snapshot()
            .head(tree)
            .ok_or(Error::NotFound)?;
        Ok(commit_id(head))
    }

    /// Whether `commit` is on the root's line (the first-parent chain of
    /// `refs/heads/root`), once every record appended so far is built.
    ///
    /// # Errors
    ///
    /// The engine's.
    pub(crate) fn on_line(&self, commit: CommitId) -> Result<bool, Error> {
        self.settle()?;
        self.history().snapshot().on_root_line(oid(commit))
    }

    /// A restore's plan: every entry `from` holds in `scope`, and a remove of
    /// each entry `tree` holds there that `from` lacks, against `tree` as
    /// saved now; empty when they already match. `from` must be on the root's
    /// line.
    ///
    /// # Errors
    ///
    /// [`PlanRefusal`]: `NotOnLine`, `NothingAt` (neither side holds the
    /// scope's path), `Untracked` (the scope's path is the rules'
    /// untracked area's), `GroupMember` (until slice S5); the engine's.
    pub fn plan_restore(
        &self,
        tree: TreeId,
        scope: &RestoreScope,
        from: CommitId,
    ) -> Result<ApplyPlan, PlanError> {
        if !self.on_line(from)? {
            return Err(PlanRefusal::NotOnLine(from).into());
        }
        let snapshot = self.history().snapshot();
        let repo = snapshot.repo();
        let head = snapshot.head(tree).ok_or(Error::NotFound)?;
        let within = |path: &str| match scope {
            RestoreScope::Whole => true,
            RestoreScope::Under(top) => {
                path == top.as_str()
                    || path
                        .strip_prefix(top.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
            }
        };
        let mut wanted = layout(repo, oid(from))?;
        let mut held = layout(repo, head)?;
        // The directories above the scope that `from` holds and the head
        // lacks: a file restored under them needs them.
        let mut above = BTreeMap::new();
        if let RestoreScope::Under(top) = scope {
            let mut dir = agentfs_contracts::paths::parent_of(top.as_str());
            while !dir.is_empty() {
                if let (Some(entry @ Held::Dir(_)), None) = (wanted.get(dir), held.get(dir)) {
                    above.insert(dir.to_owned(), entry.clone());
                }
                dir = agentfs_contracts::paths::parent_of(dir);
            }
        }
        wanted.retain(|path, _| within(path));
        held.retain(|path, _| within(path));
        wanted.extend(above);
        if let RestoreScope::Under(top) = scope
            && wanted.is_empty()
            && held.is_empty()
        {
            let untracked = matches!(
                self.rules().place(
                    top.as_str(),
                    agentfs_rules::NewKind::File,
                    agentfs_rules::PathFacts::default()
                ),
                agentfs_rules::Placement::Untracked(_)
            );
            return Err(if untracked {
                PlanRefusal::Untracked(top.clone())
            } else {
                PlanRefusal::NothingAt(top.clone())
            }
            .into());
        }
        let entries = self.plan(&held, &wanted)?;
        Ok(ApplyPlan {
            entries,
            store: repo.path().to_owned(),
            inbox: None,
        })
    }

    /// A revert's plan: `commit`'s first parent's version of every entry
    /// `commit` changed (a remove where the parent lacked it), to be written
    /// on a fork made at `commit`.
    ///
    /// # Errors
    ///
    /// [`PlanRefusal`]: `NotOnLine`, `RootCommit`, `RevertsNothing`,
    /// `NestedObjects` (it changed a path under a git directory's `objects/`
    /// or a lock file), `GroupMember` (until slice S5); the engine's.
    pub fn plan_revert(&self, commit: CommitId) -> Result<ApplyPlan, PlanError> {
        if !self.on_line(commit)? {
            return Err(PlanRefusal::NotOnLine(commit).into());
        }
        let snapshot = self.history().snapshot();
        let repo = snapshot.repo();
        let read = repo.read_commit(oid(commit)).map_err(Error::from)?;
        let parent = *read.parents.first().ok_or(PlanRefusal::RootCommit)?;
        let after = layout(repo, oid(commit))?;
        let before = layout(repo, parent)?;
        let changed: BTreeSet<&String> = after
            .iter()
            .filter(|(path, entry)| before.get(*path) != Some(entry))
            .map(|(path, _)| path)
            .chain(before.keys().filter(|path| !after.contains_key(*path)))
            .collect();
        if changed.is_empty() {
            return Err(PlanRefusal::RevertsNothing.into());
        }
        for path in &changed {
            let crosses = [&before, &after].iter().all(|side| {
                !matches!(
                    crossing(side, path),
                    agentfs_referee::crossing::Crossing::Never
                        | agentfs_referee::crossing::Crossing::KeepsDeletes
                )
            });
            if !crosses {
                return Err(PlanRefusal::NestedObjects(tree_name(path)?).into());
            }
        }
        let held: BTreeMap<String, Held> = after
            .iter()
            .filter(|(path, _)| changed.contains(path))
            .map(|(path, entry)| (path.clone(), entry.clone()))
            .collect();
        let wanted: BTreeMap<String, Held> = before
            .iter()
            .filter(|(path, _)| changed.contains(path))
            .map(|(path, entry)| (path.clone(), entry.clone()))
            .collect();
        let entries = self.plan(&held, &wanted)?;
        Ok(ApplyPlan {
            entries,
            store: repo.path().to_owned(),
            inbox: None,
        })
    }

    /// A patch's plan (`crate::inbox::InboxRepo::plan`): `changes`, every
    /// `files/` and `dirs/` entry the patch's tip changed from its parent
    /// `base`, as the entries that make `base`'s version of those paths the
    /// tip's, to be written on a fork made at `base`; their blobs read from
    /// the volume's inbox `inbox`. A file keeps `base`'s owner and
    /// permissions, the owner's execute bit as the tip's git mode says; a new
    /// file takes the owner of the directory above it, mode `0644` or
    /// `0755` by its git mode.
    ///
    /// # Errors
    ///
    /// [`PlanRefusal`]: `NotOnLine` (`base` is not on the root's line),
    /// `Untracked` (a new name the rules keep untracked), `GroupMember`
    /// (until slice S5); the engine's.
    pub(crate) fn plan_inbox(
        &self,
        inbox: &std::path::Path,
        base: CommitId,
        changes: &[crate::inbox::PatchChange],
    ) -> Result<ApplyPlan, PlanError> {
        use crate::inbox::PatchChange;
        if !self.on_line(base)? {
            return Err(PlanRefusal::NotOnLine(base).into());
        }
        let snapshot = self.history().snapshot();
        let repo = snapshot.repo();
        let before = layout(repo, oid(base))?;
        let root = format::read_commit_snapshot(repo, oid(base))?
            .dirs
            .get("")
            .copied();
        let mut held = BTreeMap::new();
        let mut wanted = BTreeMap::new();
        for change in changes {
            let path = change.path().as_str();
            if let Some(entry) = before.get(path) {
                held.insert(path.to_owned(), entry.clone());
            }
            if let PatchChange::Dir { to: Some(meta), .. } = change {
                wanted.insert(path.to_owned(), Held::Dir(*meta));
            }
        }
        for change in changes {
            let PatchChange::File {
                path,
                to: Some((blob, mode)),
            } = change
            else {
                continue;
            };
            let kind = if *mode == 0o120000 {
                Kind::Symlink
            } else {
                Kind::File
            };
            let executable = *mode == 0o100755;
            let meta = match before.get(path.as_str()) {
                Some(Held::File { meta, .. }) if meta.kind == kind => {
                    with_execute(*meta, executable)
                }
                _ => {
                    let mut dir = agentfs_contracts::paths::parent_of(path.as_str());
                    let owner = loop {
                        match wanted.get(dir).or_else(|| before.get(dir)) {
                            Some(Held::Dir(meta)) => break Some(*meta),
                            _ if dir.is_empty() => break root,
                            _ => dir = agentfs_contracts::paths::parent_of(dir),
                        }
                    };
                    let owner = owner.map_or(
                        agentfs_contracts::clients::FileOwner { uid: 0, gid: 0 },
                        |meta| meta.attrs().owner,
                    );
                    let perm = if executable { 0o755 } else { 0o644 };
                    Meta::new(
                        kind,
                        agentfs_contracts::meta::Attrs {
                            perm: agentfs_contracts::meta::Perm::from_mode(perm),
                            owner,
                        },
                    )
                }
            };
            wanted.insert(
                path.as_str().to_owned(),
                Held::File {
                    blob: Some(*blob),
                    meta,
                },
            );
        }
        let entries = self.plan(&held, &wanted)?;
        Ok(ApplyPlan {
            entries,
            store: repo.path().to_owned(),
            inbox: Some(inbox.to_owned()),
        })
    }

    /// The entries that make `held` into `wanted` (each a layout of the
    /// paths one change covers): every remove deepest first, then every
    /// directory parent first, then every file by path. An entry of
    /// another kind at a path is removed and made again.
    fn plan(
        &self,
        held: &BTreeMap<String, Held>,
        wanted: &BTreeMap<String, Held>,
    ) -> Result<Vec<ApplyEntry>, PlanError> {
        for (path, entry) in held.iter().chain(wanted) {
            if matches!(entry, Held::File { blob: None, .. }) {
                return Err(PlanRefusal::GroupMember(tree_name(path)?).into());
            }
        }
        let mut removes = Vec::new();
        let mut dirs = Vec::new();
        let mut files = Vec::new();
        for (path, entry) in held {
            if wanted.get(path).is_none_or(|w| w.kind() != entry.kind()) {
                removes.push(path.as_str());
            }
        }
        for (path, entry) in wanted {
            let kept = held.get(path).filter(|h| h.kind() == entry.kind());
            if kept == Some(entry) {
                continue;
            }
            if kept.is_none() {
                let kind = match entry.kind() {
                    Kind::Dir => agentfs_rules::NewKind::Dir,
                    Kind::Symlink => agentfs_rules::NewKind::Symlink,
                    Kind::File => agentfs_rules::NewKind::File,
                };
                let placed = self
                    .rules()
                    .place(path, kind, agentfs_rules::PathFacts::default());
                if let agentfs_rules::Placement::Untracked(_) = placed {
                    return Err(PlanRefusal::Untracked(tree_name(path)?).into());
                }
            }
            match entry {
                Held::Dir(meta) => dirs.push(ApplyEntry::Dir {
                    path: tree_name(path)?,
                    meta: *meta,
                }),
                Held::File {
                    blob: Some(blob),
                    meta,
                } => files.push(ApplyEntry::File {
                    path: tree_name(path)?,
                    blob: object_id(*blob),
                    meta: *meta,
                }),
                Held::File { blob: None, .. } => {
                    return Err(PlanRefusal::GroupMember(tree_name(path)?).into());
                }
            }
        }
        removes.sort_by(|a, b| depth(b).cmp(&depth(a)).then(a.cmp(b)));
        dirs.sort_by(|a, b| {
            let (a, b) = (a.path().as_str(), b.path().as_str());
            depth(a).cmp(&depth(b)).then(a.cmp(b))
        });
        let mut entries = Vec::with_capacity(removes.len() + dirs.len() + files.len());
        for path in removes {
            entries.push(ApplyEntry::Remove {
                path: tree_name(path)?,
            });
        }
        entries.extend(dirs);
        entries.extend(files);
        Ok(entries)
    }

    /// Where `fork`, made at `base` for an integrator's change, stands: read
    /// from history through the fork's number (its commits'
    /// `Agentfs-Tree`), the root's line since `base`, the root's queue and
    /// the collision refs, so it answers after the fork has dropped.
    ///
    /// # Errors
    ///
    /// The engine's.
    pub fn outcome(&self, fork: TreeId, base: CommitId) -> Result<ForkOutcome, Error> {
        self.settle()?;
        let snapshot = self.history().snapshot();
        let repo = snapshot.repo();
        let of_fork = |commit: Oid| -> Result<bool> {
            Ok(message::tree_of(&repo.read_commit(commit)?.message)? == Some(fork))
        };
        for (entry, commit) in snapshot.queue(TreeId::Root) {
            if of_fork(commit)? {
                let failing = self
                    .actor()?
                    .take_failures()
                    .failing()
                    .iter()
                    .any(|(failed, _, _)| *failed == entry);
                return Ok(ForkOutcome::Waiting { failing });
            }
        }
        for (name, _) in snapshot.refs() {
            if let Some((TreeId::Root, incoming)) = refs::collision_of(&name)
                && of_fork(incoming)?
            {
                return Ok(ForkOutcome::Lost {
                    kept: commit_id(incoming),
                    paths: lost_paths(&snapshot, incoming)?,
                });
            }
        }
        let base = oid(base);
        let mut at = snapshot.head(TreeId::Root);
        while let Some(commit) = at {
            if commit == base {
                break;
            }
            let read = repo.read_commit(commit)?;
            let merged = match read.parents.get(1) {
                Some(incoming) => of_fork(*incoming)?,
                None => false,
            };
            if merged || message::tree_of(&read.message)? == Some(fork) {
                return Ok(ForkOutcome::Landed {
                    at: commit_id(commit),
                });
            }
            at = read.parents.first().copied();
        }
        Ok(ForkOutcome::Unwritten)
    }
}

/// One entry of a commit's layout as a plan reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Held {
    Dir(Meta),
    /// A file or a link: its `files/` blob, none for a group's member
    /// (history keeps its pieces), and its metadata.
    File {
        blob: Option<Oid>,
        meta: Meta,
    },
}

impl Held {
    fn kind(&self) -> Kind {
        match self {
            Self::Dir(_) => Kind::Dir,
            Self::File { meta, .. } => meta.kind,
        }
    }
}

/// Every entry `commit` holds but the root directory, by path.
fn layout(repo: &TreeGit, commit: Oid) -> Result<BTreeMap<String, Held>> {
    let snapshot = format::read_commit_snapshot(repo, commit)?;
    let tree = repo.read_commit(commit)?.tree;
    let mut out = BTreeMap::new();
    for (path, meta) in &snapshot.dirs {
        if !path.is_empty() {
            out.insert(path.clone(), Held::Dir(*meta));
        }
    }
    for (id, file) in &snapshot.files {
        let Some(path) = snapshot
            .names
            .get(id)
            .map(|h| h.path())
            .transpose()?
            .flatten()
        else {
            continue;
        };
        let blob = format::lookup(repo, tree, &format::entry_path(Folder::Files.name(), path))?;
        out.insert(
            path.to_owned(),
            Held::File {
                blob,
                meta: file.meta,
            },
        );
    }
    Ok(out)
}

/// How the file at `path` crosses in a layout (its bare repositories read
/// from it).
fn crossing(layout: &BTreeMap<String, Held>, path: &str) -> agentfs_referee::crossing::Crossing {
    let joined = |dir: &str, name: &str| {
        if dir.is_empty() {
            name.to_owned()
        } else {
            format!("{dir}/{name}")
        }
    };
    agentfs_referee::crossing::crossing(path, |dir| {
        matches!(layout.get(&joined(dir, "HEAD")), Some(Held::File { .. }))
            && matches!(layout.get(&joined(dir, "objects")), Some(Held::Dir(_)))
            && matches!(layout.get(&joined(dir, "refs")), Some(Held::Dir(_)))
    })
}

/// The paths the collisions of `incoming`'s landing name, read from the
/// landing merge on the root's line and `incoming`'s names.
fn lost_paths(snapshot: &BuiltSnapshot, incoming: Oid) -> Result<Vec<TreeName>> {
    let repo = snapshot.repo();
    let mut at = snapshot.head(TreeId::Root);
    let mut collisions = Vec::new();
    while let Some(commit) = at {
        let read = repo.read_commit(commit)?;
        if read.parents.get(1) == Some(&incoming) {
            collisions = message::collisions(&read.message)?;
            break;
        }
        at = read.parents.first().copied();
    }
    let names = format::read_commit_snapshot(repo, incoming)?.names;
    let mut paths = BTreeSet::new();
    // The collisions that decided the loss: a `Whole` collision is the
    // rest of the change losing with it.
    for collision in collisions {
        if collision.kind == agentfs_referee::CollisionKind::Whole {
            continue;
        }
        let path = match &collision.lost {
            agentfs_referee::Version::Entry { path } => Some(path.trim_end_matches('/').to_owned()),
            agentfs_referee::Version::Name { file, .. }
            | agentfs_referee::Version::Line { file, .. }
            | agentfs_referee::Version::Opaque { file, .. } => names
                .get(file)
                .map(|h| h.path())
                .transpose()?
                .flatten()
                .map(str::to_owned),
        };
        if let Some(path) = path {
            paths.insert(path);
        }
    }
    paths.into_iter().map(|p| tree_name(&p)).collect()
}

/// `meta` with the owner's execute bit as a git mode says (`100755` or
/// not): set, it is added where the mode may read; cleared, every execute
/// bit goes. A link's is kept.
fn with_execute(meta: Meta, executable: bool) -> Meta {
    let bits = meta.mode.bits();
    let mode = match (meta.kind, executable, bits & 0o100 != 0) {
        (Kind::File, true, false) => bits | ((bits & 0o444) >> 2) | 0o100,
        (Kind::File, false, true) => bits & !0o111,
        _ => bits,
    };
    Meta {
        mode: agentfs_contracts::meta::Perm::from_mode(mode),
        ..meta
    }
}

/// A path's depth: its components.
fn depth(path: &str) -> usize {
    path.split('/').count()
}

fn tree_name(path: &str) -> Result<TreeName> {
    TreeName::new(path).map_err(|_| Error::Format)
}

fn oid(commit: CommitId) -> Oid {
    Oid::from_bytes(commit.as_bytes()).unwrap_or(Oid::ZERO_SHA1)
}

fn commit_id(oid: Oid) -> CommitId {
    let mut bytes = [0; 20];
    bytes.copy_from_slice(oid.as_bytes());
    CommitId::from_bytes(bytes)
}

fn object_id(oid: Oid) -> ObjectId {
    let mut bytes = [0; 20];
    bytes.copy_from_slice(oid.as_bytes());
    ObjectId::from_bytes(bytes)
}

/// `git rev-parse` of `rev` as a commit in `repo`; none for a revision git
/// does not read as one.
fn rev_parse(repo: &TreeGit, rev: &str) -> Result<Option<Oid>> {
    let mut cmd = agentfs_align::isolated("git");
    cmd.arg("-c")
        .arg("core.hooksPath=/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_DIR", repo.path())
        .current_dir(repo.path())
        .args(["rev-parse", "--verify", "--quiet", "--end-of-options"])
        .arg(format!("{rev}^{{commit}}"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let output = repo.start(&mut cmd)?.wait_with_output()?;
    if !output.status.success() {
        return Ok(None);
    }
    let text = String::from_utf8_lossy(&output.stdout);
    Ok(Oid::from_str(text.trim()).ok())
}

/// A fork's start as decided ([`TreeActor::fork_start`]): the commit it
/// starts at, its take on no object yet, its files' bytes, and the files
/// left out that never cross.
pub(in crate::tree_actor) struct DecidedStart {
    pub at: Option<Oid>,
    pub take: TakeRecord<DecidedFile>,
    pub bytes: TakeBytes,
    pub locks: Vec<String>,
}

impl TreeActor {
    /// A new fork's start, read as a take reads, on history built through
    /// every record appended: from the upstream as saved to `at`'s snapshot
    /// (to the upstream's own, without `at`), every file at a path that
    /// never crosses left out. `None` when the fork is a plain copy (no
    /// `at`, and no such file in the upstream).
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] for an `at` that is no commit; a failed read.
    pub(in crate::tree_actor) fn fork_start(
        &mut self,
        upstream: TreeId,
        at: Option<Oid>,
    ) -> Result<Option<DecidedStart>> {
        if at.is_none() && !self.holds_never(upstream)? {
            return Ok(None);
        }
        let built = self.settle()?;
        let snapshot = self.history.snapshot();
        let repo = snapshot.repo();
        let mine = format::read_tree(repo, snapshot.tree_at(upstream)?)?;
        let target = match at {
            Some(at) => {
                repo.read_commit(at).map_err(|_| Error::NotFound)?;
                format::read_commit_snapshot(repo, at)?
            }
            None => mine.clone(),
        };
        let (decided, locks) = plan::without_never(&target)?;
        if at.is_none() && locks.is_empty() {
            return Ok(None);
        }
        let (files, names, dirs) = take_diff(&mine, &decided);
        let sources: Vec<Oid> = at.into_iter().collect();
        let bytes = plan::take_bytes(&snapshot, upstream, &files, &sources)?;
        let lens = bytes.lens();
        let take = TakeRecord {
            entry: String::new(),
            whole: false,
            decided_at: built,
            head: TakeHead::Stay,
            files,
            names,
            collisions: Vec::new(),
            dirs,
            chunks: TakeRecord::chunks_for(lens.iter().sum()),
            lens,
            forms: Vec::new(),
            kept: bytes.kept(),
        };
        Ok(Some(DecidedStart {
            at,
            take,
            bytes,
            locks,
        }))
    }

    /// Whether `tree` as saved holds a file at a path that never crosses.
    fn holds_never(&self, tree: TreeId) -> Result<bool> {
        let t = self.tree(tree)?;
        Ok(t.names.iter().any(|(path, _)| {
            let path: &str = path;
            (path.contains(".lock") || path.contains("tmp_") || path.contains(".tmp-"))
                && plan::never_crosses(
                    path,
                    |p| t.names.get(p).is_some(),
                    |d| t.dirs.contains_key(d),
                )
        }))
    }

    /// `plan` as one Apply step of `tree` by `by` (docs/trees.md, "The
    /// Apply step"): each entry not already as planned, one journal record
    /// after its files' chunk records, one commit; [`Applied::Unchanged`]
    /// and nothing appended when every entry is.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for a plan of another volume's store or with a
    /// `Group` entry (until slice S5); [`Error::Untracked`] for a new name
    /// the rules keep untracked; the shape's refusal of an entry; a failed
    /// read of a blob or a failed record, which change nothing.
    pub(crate) fn apply_plan(
        &mut self,
        tree: TreeId,
        plan: &ApplyPlan,
        source: &Source,
        by: &WriterAt,
    ) -> Result<Applied> {
        self.tree(tree)?;
        let snapshot = self.history.snapshot();
        let repo = snapshot.repo();
        if plan.store != repo.path() {
            return Err(Error::Invalid);
        }
        self.run_pending_closes(tree, None)?;
        if self.is_stopped() {
            return Err(Error::Stopped);
        }
        // A patch's blobs are its inbox's, which borrows this store's objects.
        let inbox = plan
            .inbox
            .as_deref()
            .map(|inbox| {
                agentfs_git::init();
                git2::Repository::open_bare(inbox)
            })
            .transpose()?;
        let t = self.tree(tree)?;
        let mut records = Vec::new();
        let mut bytes: Vec<Vec<u8>> = Vec::new();
        let mut removed = BTreeSet::new();
        for entry in plan.entries() {
            let path = entry.path().as_str();
            match entry {
                ApplyEntry::Group { .. } => return Err(Error::Invalid),
                ApplyEntry::Remove { .. } => {
                    if t.kind_at(path).is_some() {
                        records.push(ApplyRecord::Remove {
                            path: path.to_owned(),
                        });
                        removed.insert(path);
                    }
                }
                ApplyEntry::Dir { meta, .. } => {
                    let there = t.dirs.get(path).map(|dir| dir.meta);
                    if there == Some(*meta) && !removed.contains(path) {
                        continue;
                    }
                    if there.is_none() || removed.contains(path) {
                        self.placed(path, Kind::Dir)?;
                    }
                    records.push(ApplyRecord::Dir {
                        path: path.to_owned(),
                        meta: *meta,
                    });
                }
                ApplyEntry::File { blob, meta, .. } => {
                    let blob = Oid::from_bytes(blob.as_bytes())?;
                    let content = match &inbox {
                        Some(inbox) => inbox.find_blob(blob)?.content().to_vec(),
                        None => repo.read_blob(blob)?,
                    };
                    let existing = t
                        .names
                        .get(path)
                        .copied()
                        .filter(|_| !removed.contains(path))
                        .filter(|object| t.meta_of(*object).is_some_and(|m| m.kind == meta.kind));
                    let form = match existing {
                        Some(object) => {
                            let same_bytes = t
                                .bytes
                                .get(&object)
                                .map(|saved| saved.to_vec())
                                .transpose()?
                                .is_some_and(|saved| saved == content);
                            if same_bytes && t.meta_of(object) == Some(meta) {
                                continue;
                            }
                            t.form_of(object)
                                .unwrap_or(agentfs_contracts::forms::Form::LINES)
                        }
                        None => self.placed(path, meta.kind)?,
                    };
                    records.push(ApplyRecord::File {
                        path: path.to_owned(),
                        meta: *meta,
                        form,
                    });
                    bytes.push(content);
                }
            }
        }
        if records.is_empty() {
            return Ok(Applied::Unchanged);
        }
        let lens: Vec<u64> = bytes.iter().map(|b| b.len() as u64).collect();
        let chunks = chunked(&bytes);
        let seq = self.next + chunks.len() as u64;
        let change = Change::Apply {
            tree: tree.to_string(),
            entries: records,
            lens: lens.clone(),
            chunks: chunks.len() as u64,
            action: match source {
                Source::Restore { .. } => "Restore",
                Source::Revert { .. } | Source::Patch { .. } => "Apply",
            }
            .to_owned(),
            source: source_trailer(source),
        };
        // The whole step, tried before its record.
        self.tree(tree)?
            .shape
            .clone()
            .apply(&change, EventNumber::new(seq), 0)?;
        let gone: Vec<u64> = match &change {
            Change::Apply { entries, .. } => entries
                .iter()
                .filter_map(|e| match e {
                    ApplyRecord::Remove { path } => {
                        self.tree(tree).ok()?.names.get(path.as_str()).copied()
                    }
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        let existed: BTreeSet<u64> = self.tree(tree)?.names.iter().map(|(_, o)| *o).collect();
        let pointers = self.publish(tree, seq);
        let mut iter = chunks.into_iter().map(Ok);
        let (recorded, tails, _) = self.record(
            by.clone(),
            change.clone(),
            pointers,
            (&mut iter, &[]),
            Vec::new(),
        )?;
        if recorded != seq {
            return Err(Error::Format);
        }
        let at_ns = self.last_at_ns;
        let maps = chunk_maps(&tails, &lens, RecordNo::new(seq))?;
        let t = self.trees.get_mut(&tree).ok_or(Error::NotFound)?;
        let keys = Self::apply_shape(&mut self.stopped, t, &change, seq, at_ns);
        let files: Vec<&str> = match &change {
            Change::Apply { entries, .. } => entries
                .iter()
                .filter_map(|e| match e {
                    ApplyRecord::File { path, .. } => Some(path.as_str()),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        let mut saved = Vec::new();
        for (path, map) in files.into_iter().zip(maps) {
            let object = *t.names.get(path).ok_or(Error::Format)?;
            t.bytes.insert(object, map);
            saved.push(object);
        }
        self.touch(tree, seq, keys);
        for object in saved {
            if existed.contains(&object) {
                // The view drops the file's pages, as after a take.
                self.changed.push((tree, object));
            }
            self.pages_saved(tree, object, seq);
        }
        for object in gone {
            self.on_unlinked(object, by)?;
        }
        self.after_step();
        Ok(Applied::Recorded {
            step: RecordNo::new(seq),
        })
    }

    /// Rules' form for a new name at `path` of `kind`.
    fn placed(&self, path: &str, kind: Kind) -> Result<agentfs_contracts::forms::Form> {
        let kind = match kind {
            Kind::File => agentfs_rules::NewKind::File,
            Kind::Dir => agentfs_rules::NewKind::Dir,
            Kind::Symlink => agentfs_rules::NewKind::Symlink,
        };
        match self
            .rules
            .place(path, kind, agentfs_rules::PathFacts::default())
        {
            agentfs_rules::Placement::Tracked(form) => Ok(form),
            agentfs_rules::Placement::Untracked(reason) => Err(Error::Untracked {
                path: path.to_owned(),
                reason,
            }),
        }
    }
}

/// Files laid end to end, in records of at most [`TAKE_CHUNK`] bytes.
fn chunked(files: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let mut chunks = Vec::new();
    let mut current = Vec::new();
    for file in files {
        let mut rest = file.as_slice();
        while !rest.is_empty() {
            let room = usize::try_from(TAKE_CHUNK).unwrap_or(usize::MAX) - current.len();
            let (head, tail) = rest.split_at(room.min(rest.len()));
            current.extend_from_slice(head);
            rest = tail;
            if current.len() as u64 == TAKE_CHUNK {
                chunks.push(std::mem::take(&mut current));
            }
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// The `Agentfs-Source` trailer's value: `restore <commit> <path|.>`,
/// `revert <commit>` or `patch <n> <tip>`.
fn source_trailer(source: &Source) -> String {
    match source {
        Source::Restore { from, scope } => {
            let path = match scope {
                RestoreScope::Whole => ".",
                RestoreScope::Under(path) => path.as_str(),
            };
            format!("restore {from} {path}")
        }
        Source::Revert { commit } => format!("revert {commit}"),
        Source::Patch { number, tip, .. } => format!("patch {number} {tip}"),
    }
}
