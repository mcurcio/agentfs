//! The Trees domain's contract (docs/trees.md, "Forks: keys, end and the
//! drop"): a fork's lifecycle. Storage, space and pinned snapshots are not
//! built (docs/target-architecture/domains/trees.md).

use serde::{Deserialize, Serialize};

use crate::caps::{IntegratorCap, LaunchCap};
use crate::name::{ForkKey, LauncherId};
use crate::pod::PodContext;
use crate::ports::StoreError;
use crate::replication::CommitId;
use crate::tree::{ForkId, TreeId};

/// How a fork's changes land in its upstream.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Landing {
    /// The default and the only landing M1 builds (the owner, 2026-11-12: "The
    /// default should be automated landing"); approvals arrive with their slice.
    Automatic,
    /// A change waits for an approval before it lands. Not built: `Trees::create` refuses it
    /// (`TreeError::ApprovalNotBuilt`) before anything is written, so no row holds it.
    Approval,
}

/// A fork's settings, given at create and kept with its row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ForkSettings {
    pub landing: Landing,
}

/// Where a fork is in its life (docs/trees.md, "Forks: keys, end and the drop").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ForkPhase {
    Open,
    /// It will not be written again; it drops once its upstream's queue holds
    /// nothing of it and no live child names it.
    Ended,
    /// Its branch and working tree are gone; its row stays on record.
    Dropped,
}

/// What Trees knows of a fork: its row's value.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ForkFacts {
    pub fork: ForkId,
    pub upstream: TreeId,
    pub created_by: LauncherId,
    pub key: Option<ForkKey>,
    pub settings: ForkSettings,
    pub phase: ForkPhase,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TreeError {
    #[error("no such upstream tree")]
    UpstreamUnknown,
    /// A fork as upstream: nested forks are deferred.
    #[error("forks of forks are not built")]
    NestedNotBuilt,
    /// `create` with settings that need an approval.
    #[error("landing approvals are not built: a fork that needs approval cannot be created yet")]
    ApprovalNotBuilt,
    /// A fork launcher ending another launcher's fork.
    #[error("not this launcher's fork")]
    NotPermitted,
    #[error("the fork has ended")]
    Ended,
    #[error("no fork under that key")]
    KeyUnknown,
    #[error("no such fork")]
    ForkUnknown,
    #[error("the fork's row could not be recorded: {0:?}")]
    Io(crate::volume::IoKind),
    #[error("the volume has stopped; reopen it")]
    Stopped,
    /// [`Trees::create_at`] at a commit that is not on the root's line
    /// (the first-parent chain of `refs/heads/root`): nothing written.
    #[error("commit {0} is not on the root's line")]
    NotOnLine(CommitId),
}

impl From<StoreError> for TreeError {
    /// A write that changed nothing for want of room or I/O is `Io`; a row
    /// the store does not hold is `ForkUnknown` (`create` reads `Refused` as
    /// `UpstreamUnknown` before this); a stopped or damaged store leaves the
    /// volume unable to record.
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::NotDurable(kind) => Self::Io(kind),
            StoreError::Refused(_) => Self::ForkUnknown,
            StoreError::Stopped | StoreError::Damaged(_) => Self::Stopped,
        }
    }
}

/// Published by Trees, each once its row is durable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreesEvent {
    ForkCreated(ForkId),
    ForkEnded(ForkId),
    ForkDropped(ForkId),
}

/// Clients' one question to Trees (docs/library/domains.md, C2).
pub trait ForkLookup {
    fn facts(&self, fork: ForkId) -> Option<ForkFacts>;
}

/// The Trees domain (docs/trees.md, "Forks: keys, end and the drop").
pub trait Trees: ForkLookup {
    /// One step: the fork's branch at its upstream's saved head and its row
    /// (`ForkCreated`, carrying `at`, the launcher's pod context). A second
    /// create under a key Trees holds for an open fork returns that fork and
    /// writes nothing.
    ///
    /// # Errors
    ///
    /// `ApprovalNotBuilt` for `Landing::Approval`, checked first: nothing is
    /// written and no fork number is taken. `UpstreamUnknown`;
    /// `NestedNotBuilt` for a fork upstream; `Ended` for a key whose fork has
    /// ended; `Io`, `Stopped`.
    fn create(
        &mut self,
        upstream: TreeId,
        key: Option<ForkKey>,
        settings: ForkSettings,
        by: &LaunchCap,
        at: &PodContext,
    ) -> Result<ForkId, TreeError>;

    /// One step: a keyed fork of the root whose branch starts at `base`, a
    /// commit of the root's line, its files read as `base` holds them (git
    /// lock files and temporary objects left out: R17.4), its row
    /// (`ForkCreated`, carrying `at`), created by the integrator launcher
    /// with automatic landing. A second call under a key Trees holds for an
    /// open fork returns that fork and writes nothing, whatever `base`.
    ///
    /// # Errors
    ///
    /// `Ended` for a key whose fork has ended (its outcome is read from
    /// history, never redone); `NotOnLine(base)` when the store answers that
    /// `base` is not on the root's line, nothing written and no fork number
    /// taken; `Io`, `Stopped`.
    fn create_at(
        &mut self,
        key: ForkKey,
        base: CommitId,
        by: &IntegratorCap,
        at: &PodContext,
    ) -> Result<ForkId, TreeError>;

    /// Ends an unkeyed fork (`ForkEnded`, carrying `at`); only its creating
    /// launcher or the volume's own. Idempotent. The fork drops once nothing
    /// holds it (`ForkDropped`).
    ///
    /// # Errors
    ///
    /// `ForkUnknown`, `NotPermitted` (another's fork, or a keyed one), `Io`,
    /// `Stopped`.
    fn end(&mut self, fork: ForkId, by: &LaunchCap, at: &PodContext) -> Result<(), TreeError>;

    /// Ends a keyed fork (`ForkEnded`, carrying `at`), for any launcher
    /// presenting the key. Idempotent.
    ///
    /// # Errors
    ///
    /// `KeyUnknown`, `Io`, `Stopped`.
    fn end_keyed(
        &mut self,
        key: &ForkKey,
        by: &LaunchCap,
        at: &PodContext,
    ) -> Result<(), TreeError>;

    /// Every fork not yet dropped.
    fn live(&self) -> Vec<ForkId>;
}
