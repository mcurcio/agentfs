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
    /// Takes the root's queue until quiet, then the keyed fork `key` of
    /// the root made at `base` (`Trees::create_at`): an open one found by
    /// the key, else made. Its writer is the integrator's client labelled
    /// `writer`, or, on a fork a kill left, the client holding its writer
    /// claim, rebound. Unless the fork holds its Apply already
    /// (`Recording::outcome`), the Apply step of `plan` as `source`; the
    /// client detached; the root's queue taken until quiet again; the
    /// outcome read; the fork ended by key (it drops at the next settle).
    /// A key whose fork has ended answers that fork's outcome and records
    /// nothing.
    ///
    /// # Errors
    ///
    /// [`IntegrateError::TakeFailing`] when the root's take fails before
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

    /// Takes the root's queue until no entry is left (`Recording::progress`
    /// until `Empty`, waiting on `Recording::wait_for_work` while one waits),
    /// settling after each landing. Beside the take worker of a staged
    /// volume, takes run one at a time all the same.
    ///
    /// # Errors
    ///
    /// [`TakeFailing`]: a take failed, naming its entry; nothing more is
    /// taken by this call.
    pub fn take_until_quiet(&mut self) -> Result<(), TakeFailing> {
        unimplemented!("M6 slice S1b: Domains::take_until_quiet")
    }

    /// Finishes what a kill left of the integrator's work, from the keys
    /// alone: each integrator client attached to the root (a restore's) is
    /// ended; each open fork keyed `revert/<C>` is finished as a rerun of
    /// that revert would; a fork keyed `patch/...` is left to the next
    /// patch run. Called by every integrator entry point first, and by a
    /// mount and a host after the stage and before binding any view, so no
    /// integrator client is left to block a drain. Answers each fork it
    /// finished with its outcome.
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
