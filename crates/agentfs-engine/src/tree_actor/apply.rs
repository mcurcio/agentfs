//! An integrator's change in the tree engine (docs/trees.md, "The Apply
//! step"; docs/library/engine.md): its plan, read from history (a restore's, a
//! revert's) or from the inbox (a patch's, `crate::inbox`); its Apply step,
//! one journal record and one commit writing every entry of the plan, its
//! bytes taken from git objects and journaled as a take's are, a database
//! group's members written whole as a point of history holds them; and its
//! fork's outcome, read from history through the fork's number. The service
//! decides where a plan is written: a restore at the root's head, a revert
//! or a patch on a keyed fork made at its base (`ForkStore::create_at`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Stdio;

use agentfs_contracts::TreeId;
use agentfs_contracts::apply::{ApplyEntry, ObjectId, RestoreScope, Source};
use agentfs_contracts::meta::{Kind, Meta};
use agentfs_contracts::paths::{RepoPath, TreeName};
use agentfs_contracts::pod::WriterAt;
use agentfs_contracts::replication::CommitId;
use agentfs_forms::ports::Folder;
use agentfs_forms::when::GroupKey;
use agentfs_referee::{EventNumber, MergeFileIdentity};
use git2::Oid;

use super::history::built::BuiltSnapshot;
use super::history::take::{self as plan, TakeBytes};
use super::history::{fast_forward, format, message, refs, walk};
use super::journal::durable::RecordNo;
use super::journal::{
    ApplyRecord, Change, DecidedFile, PointGroup, PointMember, TAKE_CHUNK, TakeHead, TakeRecord,
    chunk_maps,
};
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

/// The longest path a planned change writes, in bytes: the state area keeps
/// each file under its own path, so the kernel's 4,096 must hold both.
const MAX_PATH: usize = 3072;

/// The most names in a path a planned change writes: a take walks folders
/// by recursion.
const MAX_DEPTH: usize = 256;

/// Whether the volume writes `path` itself: what any program could make,
/// within [`MAX_PATH`] and [`MAX_DEPTH`].
fn writable(path: &str) -> bool {
    path.len() <= MAX_PATH && depth(path) <= MAX_DEPTH && super::recording::name(path).is_ok()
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
    /// A file history keeps whole (no `files/` blob) that no plan writes:
    /// a database group's member in a patch, which writes no group, or a
    /// file kept whole outside any group. A restore or a revert writes a
    /// member's group whole instead ([`ApplyEntry::Group`]).
    #[error(
        "{0} is a file history keeps in pieces: a patch never writes one, and one outside any \
         database group is never restored"
    )]
    GroupMember(TreeName),
    /// A revert that changes a nested repository's `objects/` or lock
    /// files: restore that repository's directory instead.
    #[error(
        "the commit changes a nested repository's objects or locks at {0}: restore its directory instead"
    )]
    NestedObjects(TreeName),
    /// A patch writing a file under a path where it keeps or writes a
    /// file, or removes a directory: no directory can be made there.
    #[error("{0} is not a directory the patch can write a file under")]
    NotADirectory(TreeName),
    /// A patch or a change made outside writing a path longer or deeper than
    /// the volume writes itself: a name over 255 bytes, a path over
    /// [`MAX_PATH`] or [`MAX_DEPTH`].
    #[error("{0} is too long, or in too many folders")]
    TooLong(TreeName),
    /// A patch writing a file larger than the volume records
    /// ([`Recording::set_largest_file`]).
    #[error("{path} is {bytes} bytes, over the {largest} bytes the volume records at most")]
    TooLarge {
        path: TreeName,
        bytes: u64,
        largest: u64,
    },
    /// A revert of a commit that changed no entry (an event commit, a merge
    /// that took nothing).
    #[error("the commit changes nothing to revert")]
    RevertsNothing,
}

impl PlanRefusal {
    /// The path it names, if it names one.
    pub fn path(&self) -> Option<&TreeName> {
        match self {
            Self::NothingAt(path)
            | Self::Untracked(path)
            | Self::GroupMember(path)
            | Self::NestedObjects(path)
            | Self::NotADirectory(path)
            | Self::TooLong(path)
            | Self::TooLarge { path, .. } => Some(path),
            Self::UnknownCommit(_)
            | Self::NotOnLine(_)
            | Self::RootCommit
            | Self::RevertsNothing => None,
        }
    }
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
    /// saved now; empty when they already match. A database group with a
    /// member in the scope on either side is one [`ApplyEntry::Group`] at
    /// `from`, whole, where `from` and `tree` hold it differently. `from`
    /// must be on the root's line.
    ///
    /// # Errors
    ///
    /// [`PlanRefusal`]: `NotOnLine`, `NothingAt` (neither side holds the
    /// scope's path), `Untracked` (the scope's path is the rules'
    /// untracked area's), `GroupMember` (a file kept whole outside any
    /// group); the engine's.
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
        let wanted_all = layout(repo, oid(from))?;
        let held_all = layout(repo, head)?;
        let mut wanted = wanted_all.clone();
        let mut held = held_all.clone();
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
        // A file at a path that never crosses (a nested repository's lock or
        // temporary object, from a git call in flight) is neither written
        // from `from` nor removed from the head (the owner's lock rule, as
        // at a fork's start).
        wanted.retain(|path, entry| within(path) && !never_crosses(&wanted_all, path, entry));
        held.retain(|path, entry| within(path) && !never_crosses(&held_all, path, entry));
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
        let groups = self.split_groups(
            tree,
            (&mut held, &mut wanted),
            (&held_all, &wanted_all),
            from,
        )?;
        let mut entries = self.plan(&held, &wanted)?;
        entries.extend(groups);
        Ok(ApplyPlan {
            entries,
            store: repo.path().to_owned(),
            inbox: None,
        })
    }

    /// A revert's plan: `commit`'s first parent's version of every entry
    /// `commit` changed (a remove where the parent lacked it), to be written
    /// on a fork made at `commit`. A database group `commit` changed a
    /// member of is one [`ApplyEntry::Group`] at the parent, whole: the
    /// fork's change lands or loses whole, as any change of a group.
    ///
    /// # Errors
    ///
    /// [`PlanRefusal`]: `NotOnLine`, `RootCommit`, `RevertsNothing`,
    /// `NestedObjects` (it changed a path under a git directory's `objects/`
    /// or a lock file), `GroupMember` (a file kept whole outside any
    /// group); the engine's.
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
        let mut held = held;
        let mut wanted: BTreeMap<String, Held> = before
            .iter()
            .filter(|(path, _)| changed.contains(path))
            .map(|(path, entry)| (path.clone(), entry.clone()))
            .collect();
        let groups = self.split_groups(
            TreeId::Root,
            (&mut held, &mut wanted),
            (&after, &before),
            commit_id(parent),
        )?;
        let mut entries = self.plan(&held, &wanted)?;
        entries.extend(groups);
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
    /// `Untracked` (a new name the rules keep untracked), `GroupMember` (a
    /// patch writes no database group), `TooLarge`; the engine's.
    pub(crate) fn plan_inbox(
        &self,
        inbox: &std::path::Path,
        base: CommitId,
        changes: &[crate::inbox::PatchChange],
    ) -> Result<ApplyPlan, PlanError> {
        if !self.on_line(base)? {
            return Err(PlanRefusal::NotOnLine(base).into());
        }
        let lease = std::sync::Arc::clone(&self.actor()?.lease);
        #[expect(
            clippy::disallowed_methods,
            reason = "the inbox, not history: a patch's blobs are read from it, and it never writes history.git"
        )]
        let store = TreeGit::open_with_lease(inbox, lease).map_err(Error::from)?;
        let entries =
            self.plan_changes(&store, base, changes, &mut |refusal| Err(refusal.into()))?;
        Ok(ApplyPlan {
            entries,
            store: self.history().snapshot().repo().path().to_owned(),
            inbox: Some(inbox.to_owned()),
        })
    }

    /// The entries that make `base`'s version of the paths `changes` names
    /// what they say, for a patch's plan ([`Recording::plan_inbox`]) and a
    /// change made outside the volume ([`Recording::plan_outside`]), whose
    /// blobs `from` holds. A change no plan writes is given to `refuse`, which fails the plan or
    /// has it go on without that change.
    ///
    /// # Errors
    ///
    /// `refuse`'s; the engine's.
    pub(super) fn plan_changes(
        &self,
        from: &TreeGit,
        base: CommitId,
        changes: &[crate::inbox::PatchChange],
        refuse: &mut dyn FnMut(PlanRefusal) -> Result<(), PlanError>,
    ) -> Result<Vec<ApplyEntry>, PlanError> {
        use crate::inbox::PatchChange;
        let snapshot = self.history().snapshot();
        let repo = snapshot.repo();
        // `base` read at the paths the patch names and the directories above
        // them, never whole.
        let before = CommitLayout::new(repo, oid(base))?;
        let root = before.root()?;
        let largest = self.actor()?.largest_file;
        let mut held = BTreeMap::new();
        let mut wanted = BTreeMap::new();
        let mut planned = Vec::with_capacity(changes.len());
        for change in changes {
            let path = change.path().as_str();
            if let Some(refusal) = self.unwritten(change, &before)? {
                refuse(refusal)?;
                continue;
            }
            if let Some(largest) = largest
                && let PatchChange::File {
                    path,
                    to: Some((blob, _)),
                } = change
            {
                let bytes = from.blob_size(*blob).map_err(Error::from)?;
                if bytes > largest {
                    refuse(PlanRefusal::TooLarge {
                        path: path.clone(),
                        bytes,
                        largest,
                    })?;
                    continue;
                }
            }
            planned.push(change);
            if let Some(entry) = before.get(path)? {
                held.insert(path.to_owned(), entry);
            }
            if let PatchChange::Dir { to: Some(meta), .. } = change {
                wanted.insert(path.to_owned(), Held::Dir(*meta));
            }
        }
        for change in planned {
            let PatchChange::File {
                path,
                to: Some((blob, mode)),
            } = change
            else {
                continue;
            };
            // A git tree holds no directory records of its own, so a patch
            // pushed with plain git (or built by `patch submit`) names none
            // for a new directory: each one its file needs is made here.
            match parents(path, &before, &held, &mut wanted, root) {
                Ok(()) => {}
                Err(PlanError::Refused(refusal)) => {
                    held.remove(path.as_str());
                    refuse(refusal)?;
                    continue;
                }
                Err(e) => return Err(e),
            }
            let kind = if *mode == 0o120000 {
                Kind::Symlink
            } else {
                Kind::File
            };
            let executable = *mode == 0o100755;
            let meta = match before.get(path.as_str())? {
                Some(Held::File { meta, .. } | Held::Opaque { meta, .. }) if meta.kind == kind => {
                    with_execute(meta, executable)
                }
                _ => {
                    let perm = if executable { 0o755 } else { 0o644 };
                    new_meta(
                        kind,
                        perm,
                        owner_above(path.as_str(), &before, &wanted, root)?,
                    )
                }
            };
            wanted.insert(path.as_str().to_owned(), Held::File { blob: *blob, meta });
        }
        #[cfg(feature = "oracle")]
        before.matches_layout(oid(base))?;
        self.plan(&held, &wanted)
    }

    /// Why no plan writes `change` over `before`, if none does: a file
    /// history keeps in pieces, or a new name the volume could not write or
    /// the rules keep untracked or make a database group's member, its new
    /// directories included.
    fn unwritten(
        &self,
        change: &crate::inbox::PatchChange,
        before: &CommitLayout<'_>,
    ) -> Result<Option<PlanRefusal>, PlanError> {
        use crate::inbox::PatchChange;
        let path = change.path();
        let there = before.get(path.as_str())?;
        if matches!(there, Some(Held::Opaque { .. })) {
            return Ok(Some(PlanRefusal::GroupMember(path.clone())));
        }
        let kind = match change {
            PatchChange::File { to: None, .. } | PatchChange::Dir { to: None, .. } => {
                return Ok(None);
            }
            PatchChange::Dir { .. } => Kind::Dir,
            PatchChange::File {
                to: Some((_, 0o120000)),
                ..
            } => Kind::Symlink,
            PatchChange::File { .. } => Kind::File,
        };
        if there.is_some_and(|there| there.kind() == kind) {
            return Ok(None);
        }
        if !writable(path.as_str()) {
            return Ok(Some(PlanRefusal::TooLong(path.clone())));
        }
        let mut new = vec![(path.as_str(), kind)];
        let mut dir = agentfs_contracts::paths::parent_of(path.as_str());
        while !dir.is_empty() && !matches!(before.get(dir)?, Some(Held::Dir(_))) {
            new.push((dir, Kind::Dir));
            dir = agentfs_contracts::paths::parent_of(dir);
        }
        for (path, kind) in new.into_iter().rev() {
            if let Some(refusal) = self.unplaced(path, kind)? {
                return Ok(Some(refusal));
            }
        }
        Ok(None)
    }

    /// Why no plan makes a new entry at `path`, if none does: the rules
    /// keep it untracked, or make it a database group's member.
    fn unplaced(&self, path: &str, kind: Kind) -> Result<Option<PlanRefusal>> {
        let kind = match kind {
            Kind::Dir => agentfs_rules::NewKind::Dir,
            Kind::Symlink => agentfs_rules::NewKind::Symlink,
            Kind::File => agentfs_rules::NewKind::File,
        };
        Ok(
            match self
                .rules()
                .place(path, kind, agentfs_rules::PathFacts::default())
            {
                agentfs_rules::Placement::Untracked(_) => {
                    Some(PlanRefusal::Untracked(tree_name(path)?))
                }
                // A new name the rules make a database group's member: no
                // plan writes a member as a file.
                agentfs_rules::Placement::Tracked(form) if form.group().is_some() => {
                    Some(PlanRefusal::GroupMember(tree_name(path)?))
                }
                agentfs_rules::Placement::Tracked(_) => None,
            },
        )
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
            if matches!(entry, Held::Opaque { .. }) {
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
            if kept.is_none()
                && let Some(refusal) = self.unplaced(path, entry.kind())?
            {
                return Err(refusal.into());
            }
            match entry {
                Held::Dir(meta) => dirs.push(ApplyEntry::Dir {
                    path: tree_name(path)?,
                    meta: *meta,
                }),
                Held::File { blob, meta } => files.push(ApplyEntry::File {
                    path: tree_name(path)?,
                    blob: object_id(*blob),
                    meta: *meta,
                }),
                Held::Opaque { .. } => {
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

    /// The database groups a restore or a revert writes, split out of its
    /// scoped layouts `held` and `wanted` (each member taken out): each
    /// group a member of either names, as one [`ApplyEntry::Group`] at
    /// `point`, where the whole layouts `all` (held, wanted) hold its
    /// members differently. A member is a file history keeps whole whose
    /// name is of a group by `tree`'s forms.
    ///
    /// # Errors
    ///
    /// [`PlanRefusal::GroupMember`] for a file kept whole outside any
    /// group; the engine's.
    fn split_groups(
        &self,
        tree: TreeId,
        (held, wanted): (&mut BTreeMap<String, Held>, &mut BTreeMap<String, Held>),
        all: (&BTreeMap<String, Held>, &BTreeMap<String, Held>),
        point: CommitId,
    ) -> Result<Vec<ApplyEntry>, PlanError> {
        let actor = self.actor()?;
        let group_of = |path: &str| match actor.member_of(tree, path) {
            Ok((key, ..)) => Ok(key.0),
            Err(Error::Invalid) => Err(PlanError::from(PlanRefusal::GroupMember(tree_name(path)?))),
            Err(e) => Err(e.into()),
        };
        let mut groups = BTreeSet::new();
        for (path, entry) in held.iter().chain(wanted.iter()) {
            if matches!(entry, Held::Opaque { .. }) {
                groups.insert(group_of(path)?);
            }
        }
        held.retain(|_, entry| !matches!(entry, Held::Opaque { .. }));
        wanted.retain(|_, entry| !matches!(entry, Held::Opaque { .. }));
        let members = |layout: &BTreeMap<String, Held>,
                       group: &str|
         -> Result<Vec<(String, Held)>, PlanError> {
            let mut out = Vec::new();
            for (path, entry) in layout {
                if matches!(entry, Held::Opaque { .. }) && group_of(path)? == group {
                    out.push((path.clone(), entry.clone()));
                }
            }
            Ok(out)
        };
        let mut entries = Vec::new();
        for group in groups {
            if members(all.0, &group)? != members(all.1, &group)? {
                entries.push(ApplyEntry::Group {
                    group: tree_name(&group)?,
                    point,
                });
            }
        }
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

    /// Whether `fork`, made at `base`, still stands at its start: its head
    /// is `base`, or the one commit of its own made at its creation on
    /// `base` (the start that leaves out a nested repository's lock files).
    /// A fork that took a sync from the root, or anything else, has moved:
    /// an integrator's Apply written over it would be judged against the
    /// root's later lines and land over them (rules ledger, R18).
    ///
    /// # Errors
    ///
    /// The engine's.
    pub fn at_start(&self, fork: TreeId, base: CommitId) -> Result<bool, Error> {
        self.settle()?;
        let snapshot = self.history().snapshot();
        let repo = snapshot.repo();
        let base = oid(base);
        let Some(head) = snapshot.head(fork) else {
            return Ok(false);
        };
        if head == base {
            return Ok(true);
        }
        let read = repo.read_commit(head)?;
        Ok(read.parents.as_slice() == [base] && message::tree_of(&read.message)? == Some(fork))
    }
}

/// Each directory above `path` that neither `wanted` nor `before` holds
/// (or that `before` holds as a file the patch removes) added to `wanted`
/// as a new directory, top first, owned as the directory above it and mode
/// `0755`: what a patch whose tree holds no directory records needs.
///
/// # Errors
///
/// [`PlanRefusal::NotADirectory`]: a file the patch keeps or writes, or a
/// directory it removes, stands where one of `path`'s directories goes.
fn parents(
    path: &TreeName,
    before: &CommitLayout<'_>,
    held: &BTreeMap<String, Held>,
    wanted: &mut BTreeMap<String, Held>,
    root: Option<Meta>,
) -> Result<(), PlanError> {
    let mut above = Vec::new();
    let mut dir = agentfs_contracts::paths::parent_of(path.as_str());
    while !dir.is_empty() {
        above.push(dir);
        dir = agentfs_contracts::paths::parent_of(dir);
    }
    for dir in above.into_iter().rev() {
        let removed = held.contains_key(dir) && !wanted.contains_key(dir);
        let free = match (wanted.get(dir), before.get(dir)?) {
            (Some(Held::Dir(_)), _) => continue,
            (Some(_), _) => false,
            (None, Some(Held::Dir(_))) if !removed => continue,
            (None, Some(Held::Dir(_))) => false,
            (None, Some(_)) => removed,
            (None, None) => true,
        };
        if !free {
            return Err(PlanRefusal::NotADirectory(tree_name(dir)?).into());
        }
        let meta = new_meta(Kind::Dir, 0o755, owner_above(dir, before, wanted, root)?);
        wanted.insert(dir.to_owned(), Held::Dir(meta));
    }
    Ok(())
}

/// The owner of the nearest directory above `path` that `wanted` or
/// `before` holds, else the root's (`root`), else root's own.
fn owner_above(
    path: &str,
    before: &CommitLayout<'_>,
    wanted: &BTreeMap<String, Held>,
    root: Option<Meta>,
) -> Result<agentfs_contracts::clients::FileOwner> {
    let mut dir = agentfs_contracts::paths::parent_of(path);
    let owner = loop {
        let entry = match wanted.get(dir) {
            Some(entry) => Some(entry.clone()),
            None => before.get(dir)?,
        };
        match entry {
            Some(Held::Dir(meta)) => break Some(meta),
            _ if dir.is_empty() => break root,
            _ => dir = agentfs_contracts::paths::parent_of(dir),
        }
    };
    Ok(owner.map_or(
        agentfs_contracts::clients::FileOwner { uid: 0, gid: 0 },
        |meta| meta.attrs().owner,
    ))
}

/// A new entry's metadata: `kind`, `perm`, `owner`.
fn new_meta(kind: Kind, perm: u32, owner: agentfs_contracts::clients::FileOwner) -> Meta {
    Meta::new(
        kind,
        agentfs_contracts::meta::Attrs {
            perm: agentfs_contracts::meta::Perm::from_mode(perm),
            owner,
        },
    )
}

/// One entry of a commit's layout as a plan reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Held {
    Dir(Meta),
    /// A file or a link: its `files/` blob and its metadata.
    File {
        blob: Oid,
        meta: Meta,
    },
    /// A file history keeps by pieces, with no `files/` blob (a database
    /// group's member):
    /// its bytes as history keeps them (its `pieces/` tree, none for no
    /// piece, and its length), so equal bytes compare equal whichever step
    /// wrote them, and its metadata.
    Opaque {
        pieces: Option<Oid>,
        length: Option<u64>,
        meta: Meta,
    },
}

impl Held {
    fn kind(&self) -> Kind {
        match self {
            Self::Dir(_) => Kind::Dir,
            Self::File { meta, .. } | Self::Opaque { meta, .. } => meta.kind,
        }
    }
}

/// Whether `entry`, at `path` of the layout `all`, is a file at a path that
/// never crosses: a nested repository's lock or temporary object.
fn never_crosses(all: &BTreeMap<String, Held>, path: &str, entry: &Held) -> bool {
    !matches!(entry, Held::Dir(_))
        && plan::never_crosses(
            path,
            |p| matches!(all.get(p), Some(Held::File { .. } | Held::Opaque { .. })),
            |d| matches!(all.get(d), Some(Held::Dir(_))),
        )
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
        let held = held_file(repo, tree, path, file.meta, || {
            Ok(format::file_of(repo, commit, *id)?.and_then(|(value, _)| value.length()))
        })?;
        out.insert(path.to_owned(), held);
    }
    Ok(out)
}

/// The file at `path` of commit tree `tree`, with metadata `meta`: its
/// `files/` blob, or, kept by pieces, its pieces and its length
/// (`length`). The one decoding of a file for [`layout`] and
/// [`CommitLayout`].
fn held_file(
    repo: &TreeGit,
    tree: Oid,
    path: &str,
    meta: Meta,
    length: impl FnOnce() -> Result<Option<u64>>,
) -> Result<Held> {
    let blob = format::lookup_leaf(repo, tree, &format::entry_path(Folder::Files.name(), path))?;
    Ok(match blob {
        Some(blob) => Held::File { blob, meta },
        None => Held::Opaque {
            pieces: format::lookup(repo, tree, &format::entry_path(Folder::Pieces.name(), path))?,
            length: length()?,
            meta,
        },
    })
}

/// A commit's layout read where a plan asks for it: each path looked up
/// once, by its directory record or its file's leaf, never the commit's
/// whole snapshot.
struct CommitLayout<'r> {
    repo: &'r TreeGit,
    tree: Oid,
    read: std::cell::RefCell<BTreeMap<String, Option<Held>>>,
}

impl<'r> CommitLayout<'r> {
    fn new(repo: &'r TreeGit, commit: Oid) -> Result<Self> {
        Ok(Self {
            repo,
            tree: repo.read_commit(commit)?.tree,
            read: std::cell::RefCell::default(),
        })
    }

    /// The entry at `path` (never the root directory), as [`layout`] holds
    /// it.
    fn get(&self, path: &str) -> Result<Option<Held>> {
        if path.is_empty() {
            return Ok(None);
        }
        if let Some(read) = self.read.borrow().get(path) {
            return Ok(read.clone());
        }
        let held = match format::lookup_leaf(self.repo, self.tree, &format::dir_path(path))? {
            Some(blob) => {
                let (at, meta) = format::read_dir_at(self.repo, &format::key_of(path), blob)?;
                if at != path {
                    return Err(Error::Format);
                }
                Some(Held::Dir(meta))
            }
            None => match format::leaf_at(self.repo, self.tree, path)? {
                Some((leaf, _)) => Some(held_file(self.repo, self.tree, path, leaf.meta, || {
                    Ok(leaf.value.length())
                })?),
                None => None,
            },
        };
        self.read.borrow_mut().insert(path.to_owned(), held.clone());
        Ok(held)
    }

    /// The root directory's metadata.
    fn root(&self) -> Result<Option<Meta>> {
        format::lookup_leaf(self.repo, self.tree, &format::dir_path(""))?
            .map(|blob| Ok(format::read_dir_at(self.repo, format::ROOT_DIR, blob)?.1))
            .transpose()
    }

    /// Test builds with the oracle armed: every path read so far, and the
    /// root, as the whole layout of `commit` (this layout's) holds them.
    ///
    /// # Errors
    ///
    /// [`Error::OracleDisagrees`] naming the first path that differs; a
    /// failed read.
    #[cfg(feature = "oracle")]
    fn matches_layout(&self, commit: Oid) -> Result<()> {
        use super::oracle;
        if !oracle::armed() {
            return Ok(());
        }
        let whole = layout(self.repo, commit)?;
        for (path, read) in self.read.borrow().iter() {
            if whole.get(path) != read.as_ref() {
                return Err(oracle::disagrees(format!(
                    "a plan read {path:?} as {read:?}, the whole layout holds {:?}",
                    whole.get(path)
                )));
            }
        }
        let root = format::read_commit_snapshot(self.repo, commit)?
            .dirs
            .get("")
            .copied();
        if self.root()? != root {
            return Err(oracle::disagrees("a plan read the root otherwise"));
        }
        oracle::counted(oracle::Check::Layout);
        Ok(())
    }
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
    lost_in(repo, incoming, &collisions)
}

/// The paths `collisions`, of a landing of `incoming`, name.
pub(super) fn lost_in(
    repo: &TreeGit,
    incoming: Oid,
    collisions: &[agentfs_referee::Collision],
) -> Result<Vec<TreeName>> {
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

pub(super) fn tree_name(path: &str) -> Result<TreeName> {
    TreeName::new(path).map_err(|_| Error::Format)
}

pub(super) fn oid(commit: CommitId) -> Oid {
    Oid::from_bytes(commit.as_bytes()).unwrap_or(Oid::ZERO_SHA1)
}

pub(super) fn commit_id(oid: Oid) -> CommitId {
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
        let head = snapshot.head(upstream).ok_or(Error::NotFound)?;
        if let Some(at) = at {
            repo.read_commit(at).map_err(|_| Error::NotFound)?;
        }
        // The upstream's files at paths that may never cross: the walk
        // reads them whether or not they changed. A named object always has
        // an identity (only a take's new object lacks one, until the same
        // step names it); one without is no tree a step left, as the
        // builder's start of the fork says too.
        let t = self.tree(upstream)?;
        let held: Vec<MergeFileIdentity> = t
            .names
            .iter()
            .filter(|(path, _)| agentfs_referee::crossing::may_never_cross(path))
            .map(|(_, object)| t.identity_of(*object).ok_or(Error::Format))
            .collect::<Result<_>>()?;
        let Some((streamed, locks)) = fast_forward::fork_start(repo, head, at, &held)? else {
            return Ok(None);
        };
        #[cfg(feature = "oracle")]
        super::oracle::fork_start(&snapshot, upstream, at, &streamed, &locks)?;
        let fast_forward::Streamed {
            files,
            names,
            dirs,
            bytes,
            ..
        } = streamed;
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
            agentfs_referee::crossing::may_never_cross(path)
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
    /// and nothing appended when every entry is. A group is written whole
    /// as its point holds it, its members' bytes read from their pieces:
    /// listed in the record as a point lists them, then laid out in the
    /// tree's untracked area, noted first so a stop before they are laid
    /// out has the next open lay them out from history; a group its point
    /// lacks has each member removed.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for a plan of another volume's store or a group
    /// of no member name; [`Error::Busy`] for a group with a member
    /// write-open; [`Error::Untracked`] for a new name the rules keep
    /// untracked; the shape's refusal of an entry; a failed read of a blob
    /// or a failed record, which change nothing.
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
        #[expect(
            clippy::disallowed_methods,
            reason = "the inbox, not history: a patch's blobs are read from it, and it never writes history.git"
        )]
        let inbox = plan
            .inbox
            .as_deref()
            .map(|inbox| TreeGit::open_with_lease(inbox, std::sync::Arc::clone(&self.lease)))
            .transpose()?;
        let store = inbox.as_ref().unwrap_or(repo);
        let t = self.tree(tree)?;
        let mut records = Vec::new();
        // Each file's bytes, named, never read here: the step streams them
        // into its chunk records one blob at a time ([`StreamedBytes`]).
        let mut sources: Vec<ByteSource> = Vec::new();
        let mut removed = BTreeSet::new();
        for entry in plan.entries() {
            let path = entry.path().as_str();
            match entry {
                ApplyEntry::Group { .. } => {}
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
                    let len = store.blob_size(blob)?;
                    let existing = t
                        .names
                        .get(path)
                        .copied()
                        .filter(|_| !removed.contains(path))
                        .filter(|object| t.meta_of(*object).is_some_and(|m| m.kind == meta.kind));
                    let form = match existing {
                        Some(object) => {
                            let same_bytes = match t.bytes.get(&object) {
                                Some(saved) if saved.len() == len => {
                                    same_image(saved, &*plan::blob_image(store, blob)?)?
                                }
                                _ => false,
                            };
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
                    sources.push(ByteSource::Blob { oid: blob, len });
                }
            }
        }
        let written = self.group_writes(tree, plan, &removed)?;
        if records.is_empty() && written.is_empty() {
            return Ok(Applied::Unchanged);
        }
        // A group its point lacks: each member removed, before any entry,
        // so a directory the plan removes is empty of them.
        let mut groups = Vec::new();
        let mut gone_members = Vec::new();
        for write in &written {
            match write {
                GroupWrite::Gone { members, .. } => {
                    gone_members.extend(
                        members
                            .iter()
                            .map(|path| ApplyRecord::Remove { path: path.clone() }),
                    );
                }
                GroupWrite::At { group, .. } => groups.push(group.clone()),
            }
        }
        records.splice(0..0, gone_members);
        for write in &written {
            if let GroupWrite::At { members, .. } = write {
                sources.extend(
                    members
                        .iter()
                        .map(|(_, _, b)| ByteSource::Held(std::sync::Arc::clone(b))),
                );
            }
        }
        let lens: Vec<u64> = sources.iter().map(ByteSource::len).collect();
        let chunk_count = TakeRecord::chunks_for(lens.iter().sum());
        let seq = self.next + chunk_count;
        for g in &mut groups {
            g.point = seq;
        }
        let change = Change::Apply {
            tree: tree.to_string(),
            entries: records,
            lens: lens.clone(),
            chunks: chunk_count,
            action: match source {
                Source::Restore { .. } => "Restore",
                Source::Revert { .. } | Source::Patch { .. } => "Apply",
            }
            .to_owned(),
            source: source_trailer(source),
            groups,
            live: matches!(source, Source::Patch { live: true, .. }),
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
        // The groups it lays out, noted durably before its record.
        if !written.is_empty() {
            self.areas
                .note_placing(tree, written.iter().map(|w| w.key().0.clone()).collect())?;
        }
        let pointers = self.publish(tree, seq);
        let mut iter = StreamedBytes::new(store, &sources);
        let (recorded, tails, _) =
            self.record(by.clone(), &change, pointers, (&mut iter, &[]), Vec::new())?;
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
        // A member's bytes are its file's, in the untracked area.
        for member in change.point_members() {
            t.bytes.insert(
                member.object,
                super::recording::FileMap::as_before(member.len),
            );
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
        // A stop here leaves the step recorded and its groups not laid
        // out: its note makes the next open lay them out from history.
        agentfs_failpoints::hit("tree.apply_before_lay")?;
        self.lay_groups(tree, &written);
        self.after_step();
        Ok(Applied::Recorded {
            step: RecordNo::new(seq),
        })
    }

    /// What `plan`'s groups write in `tree`, each read at its point: none
    /// for a group the tree's untracked area already holds as its point
    /// does. `removed`: the paths the plan's entries remove.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for a group of no member name; [`Error::Busy`]
    /// for a group with a member write-open; [`Error::Exists`] or
    /// [`Error::IsADirectory`] for a member's name another entry holds; a
    /// failed read of history or of the area.
    fn group_writes(
        &mut self,
        tree: TreeId,
        plan: &ApplyPlan,
        removed: &BTreeSet<&str>,
    ) -> Result<Vec<GroupWrite>> {
        let open = self.member_open_groups(tree);
        let mut writes = Vec::new();
        for entry in plan.entries() {
            let ApplyEntry::Group { group, point } = entry else {
                continue;
            };
            let (key, _, _, form) = self.member_of(tree, group.as_str())?;
            if key.0 != group.as_str() {
                return Err(Error::Invalid);
            }
            if open.contains(&key) {
                return Err(Error::Busy);
            }
            let at = self.members_at(tree, &key, oid(*point))?;
            let t = self.tree(tree)?;
            let current = t.group_members(&key.0);
            if current
                .iter()
                .map(|(path, _)| path)
                .eq(at.iter().map(|(path, ..)| path))
                && self.area_holds(tree, &key, &at)?
            {
                continue;
            }
            if at.is_empty() {
                writes.push(GroupWrite::Gone {
                    key,
                    form,
                    members: current.into_iter().map(|(path, _)| path).collect(),
                });
                continue;
            }
            let mut members = Vec::with_capacity(at.len());
            for (path, meta, bytes) in &at {
                let t = self.tree(tree)?;
                let object = match t.names.get(path.as_str()).copied() {
                    Some(object) if t.is_member(object) => object,
                    Some(_) if !removed.contains(path.as_str()) => return Err(Error::Exists),
                    None if t.dirs.contains_key(path.as_str())
                        && !removed.contains(path.as_str()) =>
                    {
                        return Err(Error::IsADirectory);
                    }
                    _ => self.mint_member()?,
                };
                let len = bytes.len() as u64;
                members.push(PointMember {
                    object,
                    path: path.clone(),
                    meta: *meta,
                    len,
                    ranges: if len == 0 { Vec::new() } else { vec![(0, len)] },
                });
            }
            writes.push(GroupWrite::At {
                group: PointGroup {
                    group: key.0.clone(),
                    form,
                    members,
                    // The step's number, set once its chunks are known.
                    point: 0,
                },
                key,
                form,
                members: at
                    .into_iter()
                    .map(|(path, meta, bytes)| (path, meta, std::sync::Arc::new(bytes)))
                    .collect(),
            });
        }
        Ok(writes)
    }

    /// After an Apply step recorded in `tree`: each group it wrote laid out
    /// in the tree's untracked area ([`TreeActor::lay_group`]), its trigger
    /// started over from the step (its next point copies every member),
    /// then the step's note goes. A failure is said, never the step's: it
    /// is recorded, and its note stays, so the next open lays the groups
    /// out from history ([`TreeActor::relay_placings`]).
    fn lay_groups(&mut self, tree: TreeId, written: &[GroupWrite]) {
        if written.is_empty() {
            return;
        }
        let mut failed = false;
        for write in written {
            let (key, form, members): (&GroupKey, &agentfs_contracts::forms::Form, Vec<_>) =
                match write {
                    GroupWrite::Gone { key, form, .. } => (key, form, Vec::new()),
                    GroupWrite::At {
                        key, form, members, ..
                    } => (
                        key,
                        form,
                        members
                            .iter()
                            .map(|(path, meta, bytes)| (path.clone(), *meta, bytes.as_slice()))
                            .collect(),
                    ),
                };
            if let Err(e) = self.lay_group(tree, key, form, &members) {
                failed = true;
                eprintln!("tree ApplyAreaFailed: tree={tree} group={}: {e}", key.0);
            }
            let laid = self
                .tree(tree)
                .map(|t| t.group_members(&key.0))
                .unwrap_or_default();
            self.group_taken(tree, key, laid);
        }
        if !failed && let Err(e) = self.areas.placed(tree) {
            eprintln!(
                "tree ApplyAreaFailed: tree={tree}: its note stays, so the next open lays its groups out from history: {e}"
            );
        }
    }

    /// Rules' form for a new name at `path` of `kind`.
    pub(super) fn placed(&self, path: &str, kind: Kind) -> Result<agentfs_contracts::forms::Form> {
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

/// What an Apply step writes of one database group.
enum GroupWrite {
    /// Its point lacks the group: each member `members` names removed.
    Gone {
        key: GroupKey,
        form: agentfs_contracts::forms::Form,
        members: Vec<String>,
    },
    /// The group as its point holds it: `group` as the record lists it,
    /// and each member's path, metadata and bytes.
    At {
        key: GroupKey,
        form: agentfs_contracts::forms::Form,
        group: PointGroup,
        members: Vec<(String, Meta, std::sync::Arc<Vec<u8>>)>,
    },
}

impl GroupWrite {
    fn key(&self) -> &GroupKey {
        match self {
            Self::Gone { key, .. } | Self::At { key, .. } => key,
        }
    }
}

impl Recording {
    /// The files of `version`, any commit of a tree in history, as an
    /// ordinary git tree would hold them: each one's blob and git mode. Left
    /// out: a directory with no file in it, a file history keeps by pieces
    /// (a database), and any path git refuses (a nested repository's
    /// `.git`).
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] for no commit of history; a failed read.
    pub fn plain_files(&self, version: CommitId) -> Result<Vec<PlainFile>, Error> {
        let changes = self.plain_changes(None, version)?;
        Ok(changes
            .into_iter()
            .filter_map(|(path, to)| {
                let (blob, mode) = to?;
                Some(PlainFile { path, blob, mode })
            })
            .collect())
    }

    /// What [`Self::plain_files`] answers differently for `to` than for
    /// `from` (none: for a commit with no file): each path, with its blob
    /// and git mode in `to`, none where `to` has no such file. Costs the
    /// folders of history the change rewrote, never the files that are the
    /// same in both.
    ///
    /// # Errors
    ///
    /// [`Self::plain_files`]'s, for either commit.
    pub fn plain_changes(
        &self,
        from: Option<CommitId>,
        to: CommitId,
    ) -> Result<Vec<(RepoPath, PlainSide)>, Error> {
        let snapshot = self.history().snapshot();
        let repo = snapshot.repo();
        for version in from.iter().chain([&to]) {
            repo.read_commit(oid(*version))
                .map_err(|_| Error::NotFound)?;
        }
        let mut changes = Vec::new();
        walk::walk_from(
            repo,
            from.map(oid),
            oid(to),
            &[format::Top::Files],
            &mut |differs| {
                if let Ok(path) = RepoPath::new(differs.name) {
                    let to = differs.tip.map(|(blob, mode)| (commit_id(blob), mode));
                    changes.push((path, to));
                }
                Ok(())
            },
        )?;
        #[cfg(feature = "oracle")]
        plain_matches_layout(repo, from, to, &changes)?;
        Ok(changes)
    }

    /// The file at `path` of `version`, as [`Self::plain_files`] answers it.
    ///
    /// # Errors
    ///
    /// [`Self::plain_files`]'s.
    pub fn plain_file(&self, version: CommitId, path: &TreeName) -> Result<PlainSide, Error> {
        let snapshot = self.history().snapshot();
        let repo = snapshot.repo();
        let commit = repo
            .read_commit(oid(version))
            .map_err(|_| Error::NotFound)?;
        if format::keyed(path.as_str()) {
            return Ok(None);
        }
        let at = format::entry_path(Folder::Files.name(), path.as_str());
        Ok(format::lookup_entry(repo, commit.tree, &at)?
            .filter(|(_, mode)| *mode != format::FOLDER)
            .map(|(blob, mode)| (commit_id(blob), mode)))
    }
}

/// Test builds with the oracle armed: `changes` between `from` and `to` are
/// those between their whole layouts.
///
/// # Errors
///
/// [`Error::OracleDisagrees`]; a failed read.
#[cfg(feature = "oracle")]
fn plain_matches_layout(
    repo: &TreeGit,
    from: Option<CommitId>,
    to: CommitId,
    changes: &[(RepoPath, PlainSide)],
) -> Result<()> {
    use super::oracle;
    if !oracle::armed() {
        return Ok(());
    }
    let whole = |version: CommitId| -> Result<BTreeMap<String, (CommitId, u32)>> {
        Ok(layout(repo, oid(version))?
            .into_iter()
            .filter_map(|(path, held)| match held {
                Held::File { blob, meta } if RepoPath::new(path.as_str()).is_ok() => {
                    Some((path, (commit_id(blob), crate::layout::file_mode(&meta))))
                }
                _ => None,
            })
            .collect())
    };
    let mut files = from.map_or(Ok(BTreeMap::new()), whole)?;
    for (path, side) in changes {
        match side {
            Some(file) => files.insert(path.as_str().to_owned(), *file),
            None => files.remove(path.as_str()),
        };
    }
    if files != whole(to)? {
        return Err(oracle::disagrees(format!(
            "the plain files of {to} read from {from:?} are not its layout's"
        )));
    }
    oracle::counted(oracle::Check::Plain);
    Ok(())
}

/// One file of a version as an ordinary git tree holds it
/// ([`Recording::plain_files`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlainFile {
    pub path: RepoPath,
    /// Its blob's id, in the volume's `history.git`.
    pub blob: CommitId,
    /// `100644`, `100755` or `120000`.
    pub mode: u32,
}

/// A path's blob and git mode in a version; none where it holds no such
/// file.
pub type PlainSide = Option<(CommitId, u32)>;

/// Each written file's blob and length, in its records' order.
pub(super) type WrittenBlobs = Vec<(Oid, u64)>;

/// `entries`, planned on the commit `tree` is of, as the records of a change
/// made outside, and each written file's blob and length, read from `store`:
/// a file that replaces a directory removes the empty ones under it too.
pub(super) fn outside_records(
    recording: &Recording,
    store: &TreeGit,
    tree: &super::tree::Tree,
    entries: Vec<ApplyEntry>,
) -> Result<(Vec<ApplyRecord>, WrittenBlobs)> {
    let written: BTreeSet<String> = entries
        .iter()
        .filter(|e| matches!(e, ApplyEntry::File { .. }))
        .map(|e| e.path().as_str().to_owned())
        .collect();
    let mut removes: BTreeSet<String> = tree
        .dirs
        .iter()
        .map(|(path, _)| path.to_string())
        .filter(|path| {
            let mut at = path.as_str();
            while !at.is_empty() && !written.contains(at) {
                at = agentfs_contracts::paths::parent_of(at);
            }
            !at.is_empty()
        })
        .collect();
    let (mut records, mut blobs) = (Vec::new(), Vec::new());
    for entry in entries {
        match entry {
            ApplyEntry::Remove { path } => {
                removes.insert(path.as_str().to_owned());
            }
            ApplyEntry::Dir { path, meta } => records.push(ApplyRecord::Dir {
                path: path.as_str().to_owned(),
                meta,
            }),
            ApplyEntry::File { path, blob, meta } => {
                let path = path.as_str();
                let there = tree
                    .names
                    .get(path)
                    .copied()
                    .filter(|_| !removes.contains(path));
                let form = match there {
                    Some(object) => tree.form(object),
                    None => recording.actor()?.placed(path, meta.kind)?,
                };
                records.push(ApplyRecord::File {
                    path: path.to_owned(),
                    meta,
                    form,
                });
                let blob = Oid::from_bytes(blob.as_bytes())?;
                blobs.push((blob, store.blob_size(blob)?));
            }
            // No plan of plain files writes one.
            ApplyEntry::Group { .. } => return Err(Error::Invalid),
        }
    }
    let mut removes: Vec<String> = removes.into_iter().collect();
    removes.sort_by(|a, b| depth(b).cmp(&depth(a)).then(a.cmp(b)));
    records.splice(
        0..0,
        removes.into_iter().map(|path| ApplyRecord::Remove { path }),
    );
    Ok((records, blobs))
}

/// Where one file of an Apply step takes its bytes from.
pub(super) enum ByteSource {
    /// A blob of the plan's store, `len` bytes.
    Blob { oid: Oid, len: u64 },
    /// Bytes already read: a database group member's, assembled from its
    /// pieces.
    Held(std::sync::Arc<Vec<u8>>),
}

impl ByteSource {
    pub(super) fn len(&self) -> u64 {
        match self {
            Self::Blob { len, .. } => *len,
            Self::Held(bytes) => bytes.len() as u64,
        }
    }
}

/// A step's files laid end to end, in chunks of at most
/// [`TAKE_CHUNK`] bytes, as its chunk records hold them: each blob opened
/// when the stream reaches it and let go when it is passed
/// ([`plan::blob_image`]: in memory up to its streaming threshold, else
/// streamed by `git cat-file` into an unlinked file). One chunk and one
/// blob in memory at a time, however large the step.
pub(super) struct StreamedBytes<'a> {
    store: &'a TreeGit,
    sources: &'a [ByteSource],
    /// The next source to open.
    next: usize,
    /// The source being read, and how much of it is read.
    current: Option<(Box<dyn agentfs_lines::Image + Send + Sync>, u64)>,
}

impl<'a> StreamedBytes<'a> {
    pub(super) fn new(store: &'a TreeGit, sources: &'a [ByteSource]) -> Self {
        Self {
            store,
            sources,
            next: 0,
            current: None,
        }
    }

    /// The next chunk, `None` once every source is read.
    fn fill(&mut self) -> std::io::Result<Option<Vec<u8>>> {
        let room = usize::try_from(TAKE_CHUNK).unwrap_or(usize::MAX);
        let mut buf = Vec::new();
        while buf.len() < room {
            let (image, done) = match &mut self.current {
                Some((image, done)) if *done < image.len() => (image, done),
                _ => {
                    let Some(source) = self.sources.get(self.next) else {
                        break;
                    };
                    self.next += 1;
                    let image: Box<dyn agentfs_lines::Image + Send + Sync> = match source {
                        ByteSource::Blob { oid, len } => {
                            let image = plan::blob_image(self.store, *oid)
                                .map_err(std::io::Error::other)?;
                            // The step's lengths were read before its record:
                            // a blob of another length is no blob of the plan.
                            if image.len() != *len {
                                return Err(std::io::ErrorKind::InvalidData.into());
                            }
                            image
                        }
                        ByteSource::Held(bytes) => {
                            Box::new(HeldImage(std::sync::Arc::clone(bytes)))
                        }
                    };
                    self.current = Some((image, 0));
                    continue;
                }
            };
            let start = buf.len();
            let want = usize::try_from(image.len() - *done)
                .unwrap_or(usize::MAX)
                .min(room - start);
            buf.resize(start + want, 0);
            let mut got = 0;
            while got < want {
                match image.read_at(&mut buf[start + got..], *done + got as u64)? {
                    0 => return Err(std::io::ErrorKind::UnexpectedEof.into()),
                    n => got += n,
                }
            }
            *done += want as u64;
        }
        if buf.is_empty() {
            self.current = None;
            return Ok(None);
        }
        Ok(Some(buf))
    }
}

impl Iterator for StreamedBytes<'_> {
    type Item = std::io::Result<Vec<u8>>;

    fn next(&mut self) -> Option<Self::Item> {
        self.fill().transpose()
    }
}

/// A group member's bytes, shared with its write.
struct HeldImage(std::sync::Arc<Vec<u8>>);

impl agentfs_lines::Image for HeldImage {
    fn len(&self) -> u64 {
        self.0.len() as u64
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
        agentfs_lines::Image::read_at(&self.0.as_slice(), buf, offset)
    }
}

/// Whether two images of the same length hold the same bytes, read a
/// block at a time.
fn same_image(a: &dyn agentfs_lines::Image, b: &dyn agentfs_lines::Image) -> Result<bool> {
    const BLOCK: usize = 1 << 20;
    if a.len() != b.len() {
        return Ok(false);
    }
    let (mut left, mut right) = (vec![0; BLOCK], vec![0; BLOCK]);
    let mut at = 0;
    while at < a.len() {
        let n = usize::try_from(a.len() - at).unwrap_or(BLOCK).min(BLOCK);
        read_full(a, &mut left[..n], at)?;
        read_full(b, &mut right[..n], at)?;
        if left[..n] != right[..n] {
            return Ok(false);
        }
        at += n as u64;
    }
    Ok(true)
}

/// Fills `buf` from `image` at `at`.
fn read_full(image: &dyn agentfs_lines::Image, buf: &mut [u8], at: u64) -> std::io::Result<()> {
    let mut got = 0;
    while got < buf.len() {
        match image.read_at(&mut buf[got..], at + got as u64)? {
            0 => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            n => got += n,
        }
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree_actor::test_support::{ATTRS, new_actor, writer};

    /// The files a branch shows, asked for the next version: only the
    /// folders on a changed path are listed, not the volume, and nothing for
    /// the same version again.
    ///
    /// Mutation: read each version from nothing → every folder is listed.
    #[test]
    fn what_a_branch_shows_next_is_read_from_what_changed() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let mut v = new_actor(&state);
        let w = writer("w");
        let mut save = |path: &str, bytes: &[u8]| {
            let h = v.write_open(TreeId::Root, path, &w, Some(ATTRS)).unwrap();
            v.write(h, 0, bytes, false).unwrap();
            v.close(h).unwrap();
            commit_id(v.head(TreeId::Root).unwrap())
        };
        for n in 0..60 {
            save(&format!("f{n}"), b"one\n");
        }
        let first = save("f0", b"two\n");
        let second = save("f0", b"three\n");
        drop(v);
        let recording = Recording::open(&state, &Default::default()).unwrap();
        let plain = tmp.path().join("plain.git");
        let repo = git2::Repository::init_bare(&plain).unwrap();
        let objects = state.join("history.git/objects");
        std::fs::write(
            repo.path().join("objects/info/alternates"),
            format!("{}\n", objects.display()),
        )
        .unwrap();
        let repo = crate::plain::PlainRepo::open(&plain).unwrap();
        let branch = agentfs_contracts::branch::FilesBranch {
            branch: agentfs_contracts::name::PublishedName::parse("main").unwrap(),
            folder: TreeName::new("config").unwrap(),
            check: std::time::Duration::from_secs(30),
            patterns: Vec::new(),
            github_environment: None,
        };
        let mut shown = crate::plain::Shown::new(&branch).unwrap();
        let mut listings = |version| {
            walk::LISTINGS.with(|n| n.set(0));
            shown.tree(&recording, &repo, version).unwrap();
            walk::LISTINGS.with(std::cell::Cell::get)
        };
        let (whole, next, same) = (listings(first), listings(second), listings(second));
        assert!(whole > 20, "{whole}");
        // Root, `files/` and its two fan-out folders, on each side.
        assert!(next <= 8, "{next} of {whole}");
        assert_eq!(same, 0);
    }

    /// A commit read at its paths gives what its whole layout gives at each
    /// of them: directories, files, a link, a keyed path, the root's
    /// metadata, and nothing where it holds nothing.
    #[test]
    fn a_commit_read_at_its_paths_is_its_layout() {
        let tmp = tempfile::tempdir().unwrap();
        let mut v = new_actor(tmp.path());
        let w = writer("w");
        for dir in ["d", "d/e", "k", "k/.git"] {
            v.mkdir(TreeId::Root, dir, ATTRS, &w).unwrap();
        }
        for (path, bytes) in [
            ("a", b"a\n".as_slice()),
            ("d/b", b"b\n"),
            ("d/e/c", b"c\n"),
            ("k/.git/HEAD", b"ref: refs/heads/main\n"),
        ] {
            let h = v.write_open(TreeId::Root, path, &w, Some(ATTRS)).unwrap();
            v.write(h, 0, bytes, false).unwrap();
            v.close(h).unwrap();
        }
        v.symlink(TreeId::Root, "l", "d/b", ATTRS.owner, &w)
            .unwrap();
        let head = v.head(TreeId::Root).unwrap();
        let snapshot = v.history.snapshot();
        let repo = snapshot.repo();
        let whole = layout(repo, head).unwrap();
        assert_eq!(whole.len(), 9, "{whole:?}");
        let point = CommitLayout::new(repo, head).unwrap();
        for (path, held) in &whole {
            assert_eq!(point.get(path).unwrap().as_ref(), Some(held), "{path}");
        }
        for nothing in ["", "missing", "d/missing", "d/b/under"] {
            assert_eq!(point.get(nothing).unwrap(), None, "{nothing}");
        }
        let root = format::read_commit_snapshot(repo, head)
            .unwrap()
            .dirs
            .get("")
            .copied();
        assert!(root.is_some());
        assert_eq!(point.root().unwrap(), root);
    }

    /// A restore that removes a file lets its line map go: the builder's own
    /// check, at each batch of the unit tests (`check_unnamed_lines`), fails
    /// the batch otherwise.
    #[test]
    fn a_file_a_restore_removes_lets_its_lines_go() {
        let tmp = tempfile::tempdir().unwrap();
        let mut v = new_actor(tmp.path());
        let w = writer("w");
        let save = |v: &mut TreeActor, path: &str| {
            let h = v.write_open(TreeId::Root, path, &w, Some(ATTRS)).unwrap();
            v.write(h, 0, b"one\n", false).unwrap();
            v.close(h).unwrap();
        };
        save(&mut v, "kept");
        let from = commit_id(v.head(TreeId::Root).unwrap());
        save(&mut v, "removed");
        v.settle().unwrap();
        let plan = ApplyPlan {
            entries: vec![ApplyEntry::Remove {
                path: TreeName::new("removed").unwrap(),
            }],
            store: v.history.snapshot().repo().path().to_path_buf(),
            inbox: None,
        };
        let source = Source::Restore {
            from,
            scope: RestoreScope::Whole,
        };
        v.apply_plan(TreeId::Root, &plan, &source, &w).unwrap();
        v.settle().unwrap();
        assert!(v.read(TreeId::Root, "removed").is_err());
        assert_eq!(v.read(TreeId::Root, "kept").unwrap(), b"one\n");
    }
}
