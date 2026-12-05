//! An integrator's change on a keyed fork (M6 slice S1b; docs/library/service.md
//! once it lands): a revert or a patch is a real fork of the root made at
//! the commit it was written against, holding one Apply step written by a
//! client of the launcher `integrator`, landed by the ordinary fork rules.
//! The root's queue is taken until quiet first and after the Apply, so the
//! outcome is read before the call returns; a rerun after a kill finds the
//! fork by its key and finishes the job. The service wires; Trees, the
//! engine's step and the referee decide.

use agentfs_contracts::TreeId;
use agentfs_contracts::apply::Source;
use agentfs_contracts::caps::IntegratorCap;
use agentfs_contracts::clients::ClientError;
use agentfs_contracts::name::{ClientLabel, ForkKey};
use agentfs_contracts::paths::TreeName;
use agentfs_contracts::replication::CommitId;
use agentfs_contracts::trees::TreeError;
use agentfs_engine::tree_actor::{self, ApplyPlan};

use crate::domains::Domains;

/// Where an integrator's change on a fork stands when the call returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Integrated {
    /// In the root, at `at` (its fast-forward or landing merge).
    Landed { at: CommitId },
    /// Lost whole to a later write of a line it writes: kept under
    /// `refs/collisions/root/<kept>`; `paths` are its collisions' paths.
    Lost {
        kept: CommitId,
        paths: Vec<TreeName>,
    },
    /// Recorded, its landing not decided: the root's take failed after the
    /// Apply (`failing`); the next start's takes decide it.
    Waiting { failing: bool },
    /// The plan wrote nothing (every entry already as it writes them): no
    /// Apply recorded, the fork ended.
    Unchanged,
}

/// The root's queue holds an entry whose take keeps failing: every later
/// entry waits behind it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("the take of {entry} into {tree} keeps failing: {reason}")]
pub struct TakeFailing {
    pub tree: TreeId,
    /// The failing entry's queue ref.
    pub entry: String,
    pub reason: String,
}

/// An integration that did not run to an outcome.
#[derive(Debug, thiserror::Error)]
pub enum IntegrateError {
    /// Trees refused the fork's start: `base` is not on the root's line.
    #[error("commit {0} is not on the root's line")]
    NotOnLine(CommitId),
    /// The root's queue was failing before anything was recorded.
    #[error(transparent)]
    TakeFailing(#[from] TakeFailing),
    #[error(transparent)]
    Trees(TreeError),
    #[error(transparent)]
    Client(#[from] ClientError),
    #[error(transparent)]
    Engine(#[from] tree_actor::Error),
}

impl Domains {
    /// Takes the root's queue until quiet ([`Domains::take_until_quiet`]),
    /// then the keyed fork `key` of the root made at `base`
    /// (`Trees::create_at`, as `by`): an open one found by the key, else
    /// made. While the fork holds no Apply (`Recording::outcome(fork, base)`
    /// is `Unwritten`; never "the fork's head is `base`": a start holding a
    /// lock is one agentfs commit past it), its one writer writes the Apply
    /// step of `plan` as `source`: the integrator's client on the fork whose
    /// view host died with a kill, rebound, else a new one labelled `writer`.
    /// Then the client detached, the key ended (the fork drops at the next
    /// settle), the root's queue taken until quiet again, and the outcome
    /// read. A key whose fork has ended answers that fork's outcome and
    /// records nothing; an ended fork that holds no Apply answers
    /// [`Integrated::Unchanged`] (its Apply wrote nothing). An integrator's
    /// fork's writer ends only here, after its Apply step returned, so an
    /// open fork that holds no Apply never has an ended writer.
    ///
    /// # Errors
    ///
    /// [`IntegrateError::TakeFailing`] when a root entry's take fails before
    /// anything is recorded; `NotOnLine`; Trees', Clients' and the engine's.
    #[expect(
        unused_variables,
        reason = "the interface of M6 slice S1b; its body lands with the slice"
    )]
    pub fn integrate(
        &mut self,
        by: &IntegratorCap,
        writer: &ClientLabel,
        key: ForkKey,
        base: CommitId,
        plan: &ApplyPlan,
        source: &Source,
    ) -> Result<Integrated, IntegrateError> {
        unimplemented!("M6 slice S1b: Domains::integrate")
    }

    /// Takes until no take can land now: history settled
    /// (`Recording::settle`), then `Recording::progress` until it answers
    /// `Empty`, or `Waiting` (every entry left is held, or refused by the
    /// rules: nothing more lands before another event), with
    /// [`Domains::settle`] after each landing. Drives the takes itself
    /// whether or not a staged volume's take worker runs: the engine makes
    /// a volume's takes one at a time, whichever thread asks. Never waits on
    /// a timer.
    ///
    /// # Errors
    ///
    /// [`TakeFailing`]: `progress` answered `Failed` while an entry of the
    /// root's queue is failing (`TakeFailures::failing`), naming it; nothing
    /// more is taken by this call. A failing entry of a fork's queue alone
    /// (a sync) is no error: it is logged where it is judged.
    pub fn take_until_quiet(&mut self) -> Result<(), TakeFailing> {
        unimplemented!("M6 slice S1b: Domains::take_until_quiet")
    }

    /// Finishes what a kill left of the integrator's work, from the keys
    /// and the rows alone, as `by`: each open fork keyed `revert/<C>` is
    /// finished as a rerun of that revert would (its plan
    /// `Recording::plan_revert(C)`), when it holds its Apply already or an
    /// integrator's client is still attached to it; one that holds no Apply
    /// and has no client is left open, for the next `revert C` to finish.
    /// Then each integrator's client attached to the root (a restore's) is
    /// ended: a restore killed before its Apply wrote nothing, and one
    /// killed after it is recorded. A fork keyed `patch/...` is left to the
    /// next patch run, which plans it from the inbox. Called by `restore`
    /// and `revert` first, and by a mount and a host after the stage and
    /// before binding any view, so no integrator's client is left to block
    /// a drain. Answers each fork it finished with its outcome.
    ///
    /// # Errors
    ///
    /// As [`Domains::integrate`].
    #[expect(
        unused_variables,
        reason = "the interface of M6 slice S1b; its body lands with the slice"
    )]
    pub fn finish_integrations(
        &mut self,
        by: &IntegratorCap,
    ) -> Result<Vec<(ForkKey, Integrated)>, IntegrateError> {
        unimplemented!("M6 slice S1b: Domains::finish_integrations")
    }
}
