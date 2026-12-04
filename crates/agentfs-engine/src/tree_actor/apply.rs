//! An integrator's change in the tree engine (docs/target-architecture/future/
//! m6-patches-restore-revert.md until M6 lands; then docs/trees.md and
//! docs/library/engine.md): its plan, read from history (a restore's, a
//! revert's) or from the inbox (a patch's, `crate::inbox`); its Apply step,
//! one journal record and one commit writing every entry of the plan, its
//! bytes taken from git objects and journaled as a take's are; and its
//! fork's outcome, read from history through the fork's number. The service
//! decides where a plan is written: a restore at the root's head, a revert
//! or a patch on a keyed fork made at its base (`ForkStore::create_at`).

use agentfs_contracts::TreeId;
use agentfs_contracts::apply::{ApplyEntry, RestoreScope};
use agentfs_contracts::paths::TreeName;
use agentfs_contracts::replication::CommitId;

use super::journal::durable::RecordNo;
use super::{Error, Recording};

/// An integrator's change as planned: its entries, in the order the Apply
/// step writes them ([`ApplyEntry`]'s order). Only the engine's planners
/// make one ([`Recording::plan_restore`], [`Recording::plan_revert`] and,
/// from slice S3b, `InboxRepo::plan`), so every blob a plan names is in the
/// store it was planned from: slice S1a adds the private field naming that
/// store, slice S3b its inbox case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyPlan {
    entries: Vec<ApplyEntry>,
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
    #[expect(
        unused_variables,
        reason = "the interface of M6 slice S1a; its body lands with the slice"
    )]
    pub fn resolve(&self, rev: &str) -> Result<CommitId, PlanError> {
        unimplemented!("M6 slice S1a: Recording::resolve")
    }

    /// `tree`'s head commit, once every record appended so far is built.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] for no such tree; the engine's.
    #[expect(
        unused_variables,
        reason = "the interface of M6 slice S1a; its body lands with the slice"
    )]
    pub fn head_commit(&self, tree: TreeId) -> Result<CommitId, Error> {
        unimplemented!("M6 slice S1a: Recording::head_commit")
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
    #[expect(
        unused_variables,
        reason = "the interface of M6 slice S1a; its body lands with the slice"
    )]
    pub fn plan_restore(
        &self,
        tree: TreeId,
        scope: &RestoreScope,
        from: CommitId,
    ) -> Result<ApplyPlan, PlanError> {
        unimplemented!("M6 slice S1a: Recording::plan_restore")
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
    #[expect(
        unused_variables,
        reason = "the interface of M6 slice S1a; its body lands with the slice"
    )]
    pub fn plan_revert(&self, commit: CommitId) -> Result<ApplyPlan, PlanError> {
        unimplemented!("M6 slice S1a: Recording::plan_revert")
    }

    /// Where `fork`, made at `base` for an integrator's change, stands: read
    /// from history through the fork's number (its commits'
    /// `Agentfs-Tree`), the root's line since `base`, the root's queue and
    /// the collision refs, so it answers after the fork has dropped.
    ///
    /// # Errors
    ///
    /// The engine's.
    #[expect(
        unused_variables,
        reason = "the interface of M6 slice S1a; its body lands with the slice"
    )]
    pub fn outcome(&self, fork: TreeId, base: CommitId) -> Result<ForkOutcome, Error> {
        unimplemented!("M6 slice S1a: Recording::outcome")
    }
}
