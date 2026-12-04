//! `restore` and `revert` on a tree volume (M6 slice S1b;
//! docs/runbooks/recovery-and-undo.md once it lands), the library's calls
//! the CLI's commands are made on. A restore is a plain write at the root's
//! head by an integrator's client: one Apply step, no fork, nothing judged.
//! A revert is an integrator's change on the keyed fork `revert/<C>` made
//! at C ([`Domains::integrate`]). Both run with nothing serving the volume.

use agentfs_contracts::apply::RestoreScope;
use agentfs_contracts::caps::IntegratorCap;
use agentfs_contracts::clients::ClientError;
use agentfs_contracts::name::{ClientLabel, ForkKey};
use agentfs_contracts::replication::CommitId;
use agentfs_engine::tree_actor::{self, ApplyPlan, PlanRefusal};

use crate::domains::Domains;
use crate::integrate::{IntegrateError, Integrated, TakeFailing};

/// `revert/<C>`: the key of the fork a revert of `commit` is made on. The
/// one home of the format.
#[expect(
    unused_variables,
    reason = "the interface of M6 slice S1b; its body lands with the slice"
)]
pub fn revert_key(commit: CommitId) -> ForkKey {
    unimplemented!("M6 slice S1b: revert_key")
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
    /// a group member until slice S5, a nested repository's objects, a
    /// revert of nothing).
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
    #[expect(
        unused_variables,
        reason = "the interface of M6 slice S1b; its body lands with the slice"
    )]
    pub fn resolve(&self, rev: &str) -> Result<CommitId, RecoverError> {
        unimplemented!("M6 slice S1b: Domains::resolve")
    }

    /// The restore's plan against the root as saved now: what `--dry-run`
    /// prints and [`Domains::restore`] writes.
    ///
    /// # Errors
    ///
    /// [`RecoverError::Refused`]; the engine's.
    #[expect(
        unused_variables,
        reason = "the interface of M6 slice S1b; its body lands with the slice"
    )]
    pub fn plan_restore(
        &self,
        scope: &RestoreScope,
        from: CommitId,
    ) -> Result<ApplyPlan, RecoverError> {
        unimplemented!("M6 slice S1b: Domains::plan_restore")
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
    #[expect(
        unused_variables,
        reason = "the interface of M6 slice S1b; its body lands with the slice"
    )]
    pub fn restore(
        &mut self,
        by: &IntegratorCap,
        writer: &ClientLabel,
        scope: &RestoreScope,
        from: CommitId,
    ) -> Result<Restored, RecoverError> {
        unimplemented!("M6 slice S1b: Domains::restore")
    }

    /// The revert's plan: what `--dry-run` prints (it cannot say whether the
    /// change will land).
    ///
    /// # Errors
    ///
    /// [`RecoverError::Refused`]; the engine's.
    #[expect(
        unused_variables,
        reason = "the interface of M6 slice S1b; its body lands with the slice"
    )]
    pub fn plan_revert(&self, commit: CommitId) -> Result<ApplyPlan, RecoverError> {
        unimplemented!("M6 slice S1b: Domains::plan_revert")
    }

    /// `revert`: [`Domains::integrate`] under [`revert_key`] at `commit`,
    /// its plan [`Domains::plan_revert`]'s. A second revert of one commit
    /// answers the first one's outcome and records nothing.
    ///
    /// # Errors
    ///
    /// [`RecoverError::Refused`]; [`RecoverError::TakeFailing`] before
    /// anything is recorded; the integration's.
    #[expect(
        unused_variables,
        reason = "the interface of M6 slice S1b; its body lands with the slice"
    )]
    pub fn revert(
        &mut self,
        by: &IntegratorCap,
        writer: &ClientLabel,
        commit: CommitId,
    ) -> Result<Integrated, RecoverError> {
        unimplemented!("M6 slice S1b: Domains::revert")
    }
}
