//! `restore` and `revert` on a tree volume (docs/library/service.md,
//! "Restores and reverts"; docs/runbooks/recovery-and-undo.md), the
//! library's calls the CLI's commands are made on. A restore is a plain
//! write at the root's head by an integrator's client: one Apply step, no
//! fork, nothing judged. A revert is an integrator's change on the keyed fork
//! `revert/<C>` made at C ([`Domains::integrate`]). Either writes a database
//! group whole, every member as a point of the root's line holds it. Both
//! run with nothing serving the volume.

use agentfs_contracts::TreeId;
use agentfs_contracts::apply::{RestoreScope, Source};
use agentfs_contracts::caps::IntegratorCap;
use agentfs_contracts::clients::ClientError;
use agentfs_contracts::name::{ClientLabel, ForkKey};
use agentfs_contracts::ports::{ForkStore as _, StoreError};
use agentfs_contracts::replication::CommitId;
use agentfs_engine::store::TreeStore;
use agentfs_engine::tree_actor::{self, Applied, ApplyPlan, PlanError, PlanRefusal};

use crate::domains::Domains;
use crate::integrate::{IntegrateError, Integrated, TakeFailing};

/// The prefix of a revert's fork key.
const REVERT: &str = "revert/";

/// `revert/<C>`: the key of the fork a revert of `commit` is made on. The
/// one home of the format.
pub fn revert_key(commit: CommitId) -> ForkKey {
    ForkKey::parse(&format!("{REVERT}{commit}"))
        .expect("`revert/` and 40 hex digits are a fork key (ForkKey::parse's rule)")
}

/// The commit a revert's fork key names: none for any other key.
pub(crate) fn reverted(key: &ForkKey) -> Option<CommitId> {
    let commit: CommitId = key.as_str().strip_prefix(REVERT)?.parse().ok()?;
    (revert_key(commit) == *key).then_some(commit)
}

/// What a restore did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Restored {
    /// One Apply step at the root's head, `commit` once built: `plan`'s
    /// entries written and removed.
    Recorded { commit: CommitId, plan: ApplyPlan },
    /// The scope already matches the commit: nothing recorded.
    AlreadyMatches,
}

/// A restore or a revert refused or failed.
#[derive(Debug, thiserror::Error)]
pub enum RecoverError {
    /// Refused by its plan, nothing recorded (an unknown commit, one off the
    /// root's line, the Root commit, nothing at the path, an untracked path,
    /// a file kept whole outside any database group, a nested repository's
    /// objects, a revert of nothing).
    #[error(transparent)]
    Refused(#[from] PlanRefusal),
    /// A revert refused: the root's queue is failing (a restore goes on).
    #[error(transparent)]
    TakeFailing(#[from] TakeFailing),
    #[error(transparent)]
    Integrate(#[from] IntegrateError),
    #[error(transparent)]
    Client(#[from] ClientError),
    #[error(transparent)]
    Engine(#[from] tree_actor::Error),
}

impl Domains {
    /// The commit `rev` names on the root's line (`Recording::resolve`).
    ///
    /// # Errors
    ///
    /// [`RecoverError::Refused`] with `UnknownCommit` or `NotOnLine`.
    pub fn resolve(&self, rev: &str) -> Result<CommitId, RecoverError> {
        let recording = self.recording();
        let commit = recording.resolve(rev).map_err(refused_or_failed)?;
        let on_line = TreeStore::new(recording)
            .on_line(commit)
            .map_err(|e| match e {
                StoreError::Stopped => RecoverError::Engine(tree_actor::Error::Stopped),
                other => RecoverError::Engine(tree_actor::Error::Io(std::io::Error::other(other))),
            })?;
        if !on_line {
            return Err(PlanRefusal::NotOnLine(commit).into());
        }
        Ok(commit)
    }

    /// The restore's plan against the root as saved now: what `--dry-run`
    /// prints and [`Domains::restore`] writes.
    ///
    /// # Errors
    ///
    /// [`RecoverError::Refused`]; the engine's.
    pub fn plan_restore(
        &self,
        scope: &RestoreScope,
        from: CommitId,
    ) -> Result<ApplyPlan, RecoverError> {
        self.recording()
            .plan_restore(TreeId::Root, scope, from)
            .map_err(refused_or_failed)
    }

    /// `restore`: finishes what a kill left ([`Domains::finish_integrations`]),
    /// takes the root's queue until quiet (a failing take is logged and the
    /// restore goes on: entries behind it are judged against it), plans
    /// against the root as it then is, and writes the plan as one Apply step
    /// of an integrator's client labelled `writer`, attached to the root and
    /// detached after it.
    ///
    /// # Errors
    ///
    /// [`RecoverError::Refused`]; Clients' and the engine's.
    pub fn restore(
        &mut self,
        by: &IntegratorCap,
        writer: &ClientLabel,
        scope: &RestoreScope,
        from: CommitId,
    ) -> Result<Restored, RecoverError> {
        self.finish_integrations(by)?;
        if let Err(failing) = self.take_until_quiet() {
            eprintln!(
                "tree TakeFailing: tree={} entry={}: {}; the restore goes on",
                failing.tree, failing.entry, failing.reason
            );
        }
        let plan = self.plan_restore(scope, from)?;
        if plan.is_empty() {
            return Ok(Restored::AlreadyMatches);
        }
        let binding = self.bind_writer(by, TreeId::Root, writer)?;
        let source = Source::Restore {
            from,
            scope: scope.clone(),
        };
        let applied = self.apply_through(&binding, &plan, &source);
        let detached = self.detach_as(by, &binding.client);
        let applied = applied?;
        detached?;
        Ok(match applied {
            Applied::Unchanged => Restored::AlreadyMatches,
            Applied::Recorded { .. } => Restored::Recorded {
                commit: self.recording().head_commit(TreeId::Root)?,
                plan,
            },
        })
    }

    /// The revert's plan: what `--dry-run` prints (it cannot say whether the
    /// change will land).
    ///
    /// # Errors
    ///
    /// [`RecoverError::Refused`]; the engine's.
    pub fn plan_revert(&self, commit: CommitId) -> Result<ApplyPlan, RecoverError> {
        self.recording()
            .plan_revert(commit)
            .map_err(refused_or_failed)
    }

    /// `revert`: [`Domains::integrate`] under [`revert_key`] at `commit`,
    /// its plan [`Domains::plan_revert`]'s. A second revert of one commit
    /// answers the first one's outcome and records nothing.
    ///
    /// # Errors
    ///
    /// [`RecoverError::Refused`]; [`RecoverError::TakeFailing`] before
    /// anything is recorded; the integration's.
    pub fn revert(
        &mut self,
        by: &IntegratorCap,
        writer: &ClientLabel,
        commit: CommitId,
    ) -> Result<Integrated, RecoverError> {
        self.finish_integrations(by)?;
        self.take_until_quiet()?;
        let plan = self.plan_revert(commit)?;
        let source = Source::Revert { commit };
        Ok(self.integrate(by, writer, revert_key(commit), commit, &plan, &source)?)
    }
}

/// A plan refused, or the engine's failure.
fn refused_or_failed(error: PlanError) -> RecoverError {
    match error {
        PlanError::Refused(refused) => RecoverError::Refused(refused),
        PlanError::Engine(e) => RecoverError::Engine(e),
    }
}
