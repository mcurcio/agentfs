//! One run of the patch queue (M6 slice S3a): the order, the gaps, the
//! duplicates, the barriers and which verdicts are final.

use alloc::vec::Vec;

use agentfs_contracts::name::ForkKey;
use agentfs_contracts::patches::{
    InboxPatch, PatchAccept, PatchAuthor, PatchNumber, PatchesEvent, PatchesRow, QueueStop, Verdict,
};
use agentfs_contracts::replication::CommitId;

/// A patch the run takes: the service integrates it under `key`, a keyed
/// fork of the root made at `base`, then hands the outcome's verdict to
/// [`PatchRun::judged`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Take {
    pub number: PatchNumber,
    pub tip: CommitId,
    pub base: CommitId,
    pub key: ForkKey,
    pub author: PatchAuthor,
}

/// What the run does next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Next {
    /// Integrate this patch, then record its verdict.
    Take(Take),
    /// Record this verdict, decided without a fork: held unfit or not
    /// judged, waiting behind a held barrier, a duplicate, or skipped.
    Decide {
        number: PatchNumber,
        tip: CommitId,
        verdict: Verdict,
    },
    /// Record this stop; the run ends and the rest stays queued.
    Stop(QueueStop),
    /// Nothing more to do in this run.
    Done,
}

/// `patch/<n>/<tip>`: the key of the fork patch `number` at `tip` is taken
/// on. A replaced patch (another tip) is a new key, judged afresh. The one
/// home of the format.
#[expect(
    unused_variables,
    reason = "the interface of M6 slice S3a; its body lands with the slice"
)]
pub fn fork_key(number: PatchNumber, tip: CommitId) -> ForkKey {
    unimplemented!("M6 slice S3a: fork_key")
}

/// One run: the row as it was when the run began, the inbox's patches, and
/// how far the run has walked. Each patch number is acted on at most once
/// per run, so a run ends.
#[derive(Debug, Clone)]
#[expect(
    dead_code,
    reason = "the interface of M6 slice S3a; its body lands with the slice"
)]
pub struct PatchRun {
    row: PatchesRow,
    inbox: Vec<InboxPatch>,
    accept: PatchAccept,
    walked: Option<PatchNumber>,
}

impl PatchRun {
    /// A run over `inbox` (any order: the run sorts it by number) from `row`.
    #[expect(
        unused_variables,
        reason = "the interface of M6 slice S3a; its body lands with the slice"
    )]
    pub fn new(row: PatchesRow, inbox: Vec<InboxPatch>, accept: PatchAccept) -> Self {
        unimplemented!("M6 slice S3a: PatchRun::new")
    }

    /// The next action, the walk moved past the patch it names. In number
    /// order from 1, a number is passed over when the row holds a final
    /// verdict for the tip the inbox holds now (landed, duplicate, skipped,
    /// or held for any reason but `not_judged`), or holds `landed` whatever
    /// tip the inbox holds now (a moved landed ref is ignored); a number
    /// missing below a higher queued one stops the run (`gap`); an unfit tip
    /// is held for its reason; an empty one is skipped; a tip an earlier
    /// number holds is a duplicate of it; a patch after a held barrier waits
    /// behind it; under `PatchAccept::Approval` or `Command` every other
    /// patch is held `not_judged`; else it is taken.
    pub fn next_action(&mut self) -> Next {
        unimplemented!("M6 slice S3a: PatchRun::next_action")
    }

    /// The row with patch `number`'s verdict (at `tip`) and the run's stop
    /// cleared, and the event to record with it.
    #[expect(
        unused_variables,
        reason = "the interface of M6 slice S3a; its body lands with the slice"
    )]
    pub fn judged(
        &mut self,
        number: PatchNumber,
        tip: CommitId,
        verdict: Verdict,
    ) -> (PatchesRow, PatchesEvent) {
        unimplemented!("M6 slice S3a: PatchRun::judged")
    }

    /// The row with the run's stop and the event to record with it; `None`
    /// when the row already holds this stop (nothing to record).
    #[expect(
        unused_variables,
        reason = "the interface of M6 slice S3a; its body lands with the slice"
    )]
    pub fn stopped(&mut self, stop: QueueStop) -> Option<(PatchesRow, PatchesEvent)> {
        unimplemented!("M6 slice S3a: PatchRun::stopped")
    }

    /// The row as the run's verdicts leave it so far.
    pub fn row(&self) -> &PatchesRow {
        &self.row
    }
}
