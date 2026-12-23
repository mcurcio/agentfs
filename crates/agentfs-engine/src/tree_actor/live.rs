//! Live patches' takes (ledger R19; docs/patches.md, "Live patches"): what
//! the root's take reads from a live patch's Apply and what it writes beside
//! it. The actor knows no domain: [`LiveRows`], the store adapter's
//! (`crate::store`), says whether a patch's fork has ended and writes its
//! verdict's row, which the take records in its own step (R19.4).

use agentfs_contracts::patches::PatchNumber;
use agentfs_contracts::replication::CommitId;
use agentfs_contracts::tree::TreeId;

use super::{Result, RowWrite, TreeActor};

/// The live patch a root entry lands: its number and tip, from its Apply's
/// `Agentfs-Source` and `Agentfs-Land: live` trailers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LivePatch {
    pub number: PatchNumber,
    pub tip: CommitId,
}

/// A live patch's take, decided: landed as a fast-forward to `at` (the
/// root's next commit, the patch's Apply), or held `moved`, the root's head
/// found being `head`, nothing written (R19.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveOutcome {
    Landed { at: CommitId },
    Moved { head: CommitId },
}

/// The store adapter's half of a live patch's take.
pub trait LiveRows: Send + Sync {
    /// Whether `fork`'s writes have ended (its Trees row is no longer open,
    /// or no row tracks it): a live patch's take waits until its fork has
    /// ended, so the take's step leaves its fork ended, its entry removed
    /// and its verdict recorded together (R19.4).
    fn ended(&self, actor: &TreeActor, fork: TreeId) -> bool;

    /// The rows the take's step writes: the Patches row with `patch`'s
    /// verdict for `outcome`.
    ///
    /// # Errors
    ///
    /// A row that cannot be read or written.
    fn verdict(
        &self,
        actor: &TreeActor,
        patch: LivePatch,
        outcome: LiveOutcome,
    ) -> Result<Vec<RowWrite>>;
}
