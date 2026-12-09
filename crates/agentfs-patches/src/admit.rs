//! The inbox's one judge (docs/patches.md, "Serving the queue over git";
//! docs/target-architecture/future/remote-backed-rework.md, "The chart's git
//! server as a full remote"): whether a producer's push may add or replace
//! patches in a volume's inbox, judged whole before git keeps anything. Both
//! `agentfs serve-git`'s `pre-receive` and the chart's git server's
//! (`agentfs server-hook pre-receive`, for a producer login) run it; each
//! reads the verdicts and the pushed patches its own way and hands them here.
//!
//! A push is admitted only when every update creates or replaces an
//! `inbox/<n>` under the volume's prefix, no number has landed, each new tip
//! reads as a patch with no unfit reason, the producer may offer, and a
//! barrier is added or replaced only by one that may place barriers.
//!
//! The interface is frozen by milestone 2's interface commit; slice S5 moves
//! `serve-git`'s judge here and writes the bodies.
#![allow(
    unused_variables,
    dead_code,
    reason = "milestone 2's interface commit froze the interface; slice S5 writes the bodies"
)]

use alloc::string::String;

use agentfs_contracts::patches::{InboxPatch, PatchNumber, PatchesRow, ProducerRights, Unfit};
use agentfs_contracts::remote::ProposedUpdate;
use agentfs_contracts::replication::{CommitId, Prefix};

/// The pushed patches, read where git holds them in quarantine.
pub trait PatchReader {
    /// The patch `number` whose tip is `tip`, read from its commit alone.
    ///
    /// # Errors
    ///
    /// Why `tip` cannot be read as a commit.
    fn read_patch(&mut self, number: PatchNumber, tip: CommitId) -> Result<InboxPatch, String>;
}

/// Why a producer's push is refused whole.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InboxRefusal {
    /// `deleting <name> is not allowed`
    Deletion { name: String },
    /// `<name> is not a ref producers write: only <prefix>inbox/<n>`
    NotInbox { name: String },
    /// `patch <n> has landed: its number is not used again`
    Landed { number: PatchNumber },
    /// `patch <n>: its tip cannot be read as a commit: <why>`
    Unreadable { number: PatchNumber, why: String },
    /// `patch <n>: <the hold it would get>`
    Unfit { number: PatchNumber, unfit: Unfit },
    /// `may not offer patch <n> (the offer right is needed)`
    NoOffer { number: PatchNumber },
    /// `may not offer or replace barrier patch <n> (the barrier right is needed)`
    NoBarrier { number: PatchNumber },
}

/// The refusal's line, which git relays to the producer: each variant's
/// text above.
impl core::fmt::Display for InboxRefusal {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        todo!()
    }
}

/// A producer's push to the inbox under `prefix`, judged whole against the
/// verdicts in `row` (the volume's Patches row: a landed number is never used
/// again).
///
/// # Errors
///
/// The first [`InboxRefusal`] in the push's order.
pub fn inbox(
    prefix: &Prefix,
    updates: &[ProposedUpdate],
    rights: ProducerRights,
    row: &PatchesRow,
    reader: &mut dyn PatchReader,
) -> Result<(), InboxRefusal> {
    todo!()
}
