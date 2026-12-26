//! Live patches' takes (ledger R19; docs/patches.md, "Live patches"): what
//! the root's take reads from a live patch's Apply and what it writes beside
//! it. The actor knows no domain: [`LiveRows`], the store adapter's
//! (`crate::store`), writes its verdict's row and its fork's end, which the
//! take records in its own step (R19.4).

use agentfs_contracts::patches::PatchNumber;
use agentfs_contracts::replication::CommitId;
use agentfs_contracts::tree::TreeId;

use super::outside::OutsideTaken;
use super::{Result, RowWrite, TreeActor};

/// The live patch a root entry lands: its number and tip, from its Apply's
/// `Agentfs-Source` and `Agentfs-Land: live` trailers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LivePatch {
    pub number: PatchNumber,
    pub tip: CommitId,
}

/// A live patch's take, decided: landed as a fast-forward to `at` (the
/// root's next commit, the patch's Apply); held `moved`, the root's head
/// found being `head`, nothing written (R19.1); or held
/// `not_fast_forward`: the head is its parent, but the crossing rules would
/// take part of its fork out (its start left out `paths`, a nested
/// repository's locks the root holds), so it cannot land as a fast-forward
/// and is never merged, nothing written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LiveOutcome {
    Landed { at: CommitId },
    Moved { head: CommitId },
    NotFastForward { paths: Vec<String> },
}

/// The rows a live patch's take writes, and whether they record its
/// verdict.
#[derive(Debug, Default)]
pub struct LiveWrites {
    pub rows: Vec<RowWrite>,
    /// False for a superseded tip (its number landed at another tip): its
    /// verdict is not recorded, so it is neither counted nor said.
    pub recorded: bool,
}

/// The store adapter's half of a take that settles what came from outside:
/// a live patch, or a files branch's commit.
pub trait LiveRows: Send + Sync {
    /// The rows the take's step writes (R19.4): the Patches row with
    /// `patch`'s verdict for `outcome`, and the end of its fork `fork`
    /// while that is open. A number that landed keeps its `landed` verdict:
    /// no other tip's verdict replaces it, and [`LiveWrites::recorded`] is
    /// false.
    ///
    /// # Errors
    ///
    /// A row that cannot be read or written.
    fn verdict(
        &self,
        actor: &TreeActor,
        fork: TreeId,
        patch: LivePatch,
        outcome: &LiveOutcome,
    ) -> Result<LiveWrites>;

    /// The rows the take of a change made outside writes: the files
    /// branch's, its commit settled with its verdict.
    ///
    /// # Errors
    ///
    /// A row that cannot be read or written.
    fn settled(&self, actor: &TreeActor, taken: &OutsideTaken) -> Result<Vec<RowWrite>>;
}
