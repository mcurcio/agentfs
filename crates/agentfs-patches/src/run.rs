//! One run of the patch queue (docs/patches.md): the order, the gaps, the
//! duplicates, the barriers and which verdicts are final, and how the queue
//! stands after a run.

use alloc::format;
use alloc::vec::Vec;

use agentfs_contracts::name::ForkKey;
use agentfs_contracts::patches::{
    HoldReason, InboxPatch, PatchAccept, PatchAuthor, PatchNumber, PatchRecord, PatchesEvent,
    PatchesRow, QueueCounts, QueueStop, StopReason, Unfit, Verdict,
};
use agentfs_contracts::paths::TreeName;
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
    /// A live patch (ledger R19): its take lands it only as a fast-forward
    /// of the root from `base`, or holds it `moved`, and records its verdict
    /// in its own step.
    pub live: bool,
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
    /// A live run reached at-start patch `at`, which only a start judges
    /// (ledger R19.3): the run ends, nothing recorded, and every later patch
    /// waits behind it. `waiting` is the first later live patch with no
    /// final verdict, if any: what `PatchWaiting` names.
    AtStart {
        at: PatchNumber,
        waiting: Option<PatchNumber>,
    },
    /// Nothing more to do in this run.
    Done,
}

/// `patch/<n>/<tip>`: the key of the fork patch `number` at `tip` is taken
/// on. A replaced patch (another tip) is a new key, judged afresh. The one
/// home of the format.
pub fn fork_key(number: PatchNumber, tip: CommitId) -> ForkKey {
    // Invariant: `patch/`, ten digits, `/` and forty hex digits are 57 bytes
    // of printable ASCII, inside every bound `ForkKey::parse` checks.
    ForkKey::parse(&format!("patch/{number}/{tip}")).expect("a patch's fork key is a fork key")
}

/// How the queue stands for `row` and the inbox's patches: what the
/// gauges read. `queued` counts the inbox's numbers whose tip the row holds
/// no final verdict for (none, `Held { NotJudged }`, `Waiting`, or a
/// verdict for another tip that is not `landed`: a moved landed ref is
/// ignored, as the run ignores it); `held` the row's `Held` records whose
/// tip is the inbox's tip for that number (`not_judged` among them);
/// `blocked` whether `row.stopped` is set.
pub fn counts(row: &PatchesRow, inbox: &[InboxPatch]) -> QueueCounts {
    let mut counts = QueueCounts {
        queued: 0,
        held: 0,
        blocked: row.stopped.is_some(),
    };
    for patch in inbox {
        let record = row.patches.get(&patch.number);
        let decided = record.is_some_and(|record| {
            matches!(record.verdict, Verdict::Landed { .. })
                || (record.tip == patch.tip && is_final(&record.verdict))
        });
        if !decided {
            counts.queued += 1;
        }
        if record.is_some_and(|record| {
            record.tip == patch.tip && matches!(record.verdict, Verdict::Held { .. })
        }) {
            counts.held += 1;
        }
    }
    counts
}

/// One run: the row as it was when the run began (or as the store answered
/// its last step, [`PatchRun::synced`]), the inbox's patches, and how far
/// the run has walked. Each patch number is acted on at most once
/// per run, so a run ends.
#[derive(Debug, Clone)]
pub struct PatchRun {
    row: PatchesRow,
    /// Sorted by number, one patch per number.
    inbox: Vec<InboxPatch>,
    accept: PatchAccept,
    /// A live run, while the volume serves: it stops at the first at-start
    /// patch it has not judged ([`Next::AtStart`]).
    live: bool,
    /// The last number the walk acted on or passed over.
    walked: Option<PatchNumber>,
    /// A stop was named or recorded: the rest stays queued.
    ended: bool,
}

impl PatchRun {
    /// A run over `inbox` (any order: the run sorts it by number) from `row`.
    pub fn new(row: PatchesRow, mut inbox: Vec<InboxPatch>, accept: PatchAccept) -> Self {
        inbox.sort_by_key(|patch| patch.number);
        inbox.dedup_by_key(|patch| patch.number);
        Self {
            row,
            inbox,
            accept,
            live: false,
            walked: None,
            ended: false,
        }
    }

    /// A live run over `inbox` from `row` (ledger R19.3): as [`PatchRun::new`],
    /// but it stops at the first at-start patch with no final verdict for
    /// its tip, and judges nothing past it.
    pub fn live(row: PatchesRow, inbox: Vec<InboxPatch>, accept: PatchAccept) -> Self {
        Self {
            live: true,
            ..Self::new(row, inbox, accept)
        }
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
        while !self.ended {
            let expected = match self.walked {
                None => PatchNumber::FIRST,
                Some(last) => match PatchNumber::new(last.get() + 1) {
                    Some(next) => next,
                    None => return Next::Done,
                },
            };
            let Some(at) = self.inbox.iter().position(|p| p.number >= expected) else {
                return Next::Done;
            };
            let number = self.inbox[at].number;
            if number != expected {
                self.ended = true;
                return Next::Stop(QueueStop {
                    at: expected,
                    reason: StopReason::Gap,
                });
            }
            self.walked = Some(number);
            if self.live && !self.inbox[at].live && !self.final_for(&self.inbox[at]) {
                self.ended = true;
                let waiting = self.inbox[at + 1..]
                    .iter()
                    .find(|p| p.live && !self.final_for(p))
                    .map(|p| p.number);
                return Next::AtStart {
                    at: number,
                    waiting,
                };
            }
            if let Some(next) = self.decide(at) {
                return next;
            }
        }
        Next::Done
    }

    /// What the patch at `at` in the inbox needs, `None` to pass it over.
    fn decide(&self, at: usize) -> Option<Next> {
        let patch = &self.inbox[at];
        let earlier = &self.inbox[..at];
        let decided = |verdict| {
            Some(Next::Decide {
                number: patch.number,
                tip: patch.tip,
                verdict,
            })
        };
        if self.final_for(patch) {
            return None;
        }
        if let Some(of) = earlier.iter().find(|e| e.tip == patch.tip) {
            return decided(Verdict::Duplicate { of: of.number });
        }
        if let Some(behind) = earlier.iter().find(|e| e.barrier && self.holds(e)) {
            return decided(Verdict::Waiting {
                behind: behind.number,
            });
        }
        let Some(base) = patch.base.filter(|_| patch.unfit.is_none()) else {
            return decided(unfit_verdict(patch.unfit.as_ref()));
        };
        if patch.empty {
            return decided(Verdict::Skipped);
        }
        if self.accept != PatchAccept::CleanMerge {
            return decided(held(HoldReason::NotJudged, Vec::new()));
        }
        Some(Next::Take(Take {
            number: patch.number,
            tip: patch.tip,
            base,
            key: fork_key(patch.number, patch.tip),
            author: patch.author.clone(),
            live: patch.live,
        }))
    }

    /// The row holds a final verdict for `patch`'s tip, or `landed` for its
    /// number whatever the tip: the walk passes it over.
    fn final_for(&self, patch: &InboxPatch) -> bool {
        self.row.patches.get(&patch.number).is_some_and(|record| {
            matches!(record.verdict, Verdict::Landed { .. })
                || (record.tip == patch.tip && is_final(&record.verdict))
        })
    }

    /// The row holds `patch` held, at the tip the inbox holds now.
    fn holds(&self, patch: &InboxPatch) -> bool {
        self.row.patches.get(&patch.number).is_some_and(|record| {
            record.tip == patch.tip && matches!(record.verdict, Verdict::Held { .. })
        })
    }

    /// The row with patch `number`'s verdict (at `tip`) and the run's stop
    /// cleared, and the event to record with it; no row when the row
    /// already holds this verdict at this tip and no stop (nothing to
    /// record: a verdict judged again at every run, `waiting` or
    /// `not_judged`, adds no row step while it stands). A number that
    /// landed at another tip keeps its `landed` record: a superseded tip's
    /// verdict never replaces it (no row).
    pub fn judged(
        &mut self,
        number: PatchNumber,
        tip: CommitId,
        verdict: Verdict,
    ) -> (Option<PatchesRow>, PatchesEvent) {
        let event = PatchesEvent::PatchJudged {
            number,
            tip,
            verdict: verdict.clone(),
        };
        if self.superseded(number, tip) {
            return (None, event);
        }
        let record = PatchRecord {
            tip,
            verdict: verdict.clone(),
        };
        let unchanged =
            self.row.stopped.is_none() && self.row.patches.get(&number) == Some(&record);
        self.row.patches.insert(number, record);
        self.row.stopped = None;
        ((!unchanged).then(|| self.row.clone()), event)
    }

    /// Whether patch `number` landed at a tip other than `tip`: a verdict
    /// of `tip` is then superseded, never recorded ([`PatchRun::judged`]
    /// keeps the landing), and neither counted nor reported as a verdict.
    pub fn superseded(&self, number: PatchNumber, tip: CommitId) -> bool {
        self.row.superseded(number, tip)
    }

    /// The run's row replaced by `row`, the row as the store holds it after
    /// a step (`PatchStore::record`): a verdict another writer recorded
    /// since the run began (a live take's, ledger R19.4) is then the run's
    /// too, and the walk passes a number it landed.
    pub fn synced(&mut self, row: PatchesRow) {
        self.row = row;
    }

    /// Patch `number`'s verdict at `tip` folded into the run's row as
    /// [`PatchRun::judged`] folds it, for a verdict already recorded in its
    /// take's own step (a live patch, ledger R19.4): the event to report, and
    /// no row to record.
    pub fn recorded(
        &mut self,
        number: PatchNumber,
        tip: CommitId,
        verdict: Verdict,
    ) -> PatchesEvent {
        self.judged(number, tip, verdict).1
    }

    /// The row with the run's stop and the event to record with it; `None`
    /// when the row already holds this stop (nothing to record).
    pub fn stopped(&mut self, stop: QueueStop) -> Option<(PatchesRow, PatchesEvent)> {
        self.ended = true;
        if self.row.stopped.as_ref() == Some(&stop) {
            return None;
        }
        self.row.stopped = Some(stop.clone());
        Some((self.row.clone(), PatchesEvent::QueueStopped(stop)))
    }

    /// The row with its stop cleared and the event to record with it, for a
    /// run that reached its end with no stop (`Next::Done`); `None` when
    /// the row holds no stop (nothing to record).
    pub fn cleared(&mut self) -> Option<(PatchesRow, PatchesEvent)> {
        self.row.stopped.take()?;
        Some((self.row.clone(), PatchesEvent::QueueCleared))
    }

    /// The row as the run's verdicts leave it so far.
    pub fn row(&self) -> &PatchesRow {
        &self.row
    }
}

/// Final for its tip: never judged again while the inbox holds that tip.
/// `waiting` and `not_judged` are judged again at every run.
fn is_final(verdict: &Verdict) -> bool {
    match verdict {
        Verdict::Landed { .. } | Verdict::Duplicate { .. } | Verdict::Skipped => true,
        Verdict::Held { reason, .. } => *reason != HoldReason::NotJudged,
        Verdict::Waiting { .. } => false,
    }
}

/// The hold for an unfit patch; a patch with no base and no reason read is
/// held `unsupported` (a root commit, as [`Unfit::Unsupported`] says).
fn unfit_verdict(unfit: Option<&Unfit>) -> Verdict {
    match unfit {
        Some(Unfit::MergeCommit) => held(HoldReason::MergeCommit, Vec::new()),
        Some(Unfit::TooLarge { .. }) => held(HoldReason::TooLarge, Vec::new()),
        Some(Unfit::Unsupported { paths }) => held(
            HoldReason::Unsupported,
            // A git path is always a tree path; one that is not is dropped
            // from the record, never the hold.
            paths
                .iter()
                .filter_map(|path| TreeName::new(path.as_str()).ok())
                .collect(),
        ),
        None => held(HoldReason::Unsupported, Vec::new()),
    }
}

fn held(reason: HoldReason, paths: Vec<TreeName>) -> Verdict {
    Verdict::Held {
        reason,
        paths,
        head: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commit(byte: u8) -> CommitId {
        CommitId::from_bytes([byte; 20])
    }

    fn number(n: u64) -> PatchNumber {
        PatchNumber::new(n).expect("a patch number")
    }

    fn author() -> PatchAuthor {
        PatchAuthor {
            name: "producer".to_owned(),
            email: "producer@example.com".to_owned(),
            seconds: 1_700_000_000,
            offset_minutes: 0,
        }
    }

    /// Patch `n` at tip `tip`, written against commit 0xBB.
    fn patch(n: u64, tip: u8) -> InboxPatch {
        InboxPatch {
            number: number(n),
            tip: commit(tip),
            base: Some(commit(0xBB)),
            author: author(),
            barrier: false,
            live: false,
            empty: false,
            unfit: None,
        }
    }

    fn barrier(n: u64, tip: u8) -> InboxPatch {
        InboxPatch {
            barrier: true,
            ..patch(n, tip)
        }
    }

    fn landed() -> Verdict {
        Verdict::Landed { at: commit(0xEE) }
    }

    fn held(reason: HoldReason) -> Verdict {
        Verdict::Held {
            reason,
            paths: Vec::new(),
            head: None,
        }
    }

    fn row(records: &[(u64, u8, Verdict)]) -> PatchesRow {
        PatchesRow {
            patches: records
                .iter()
                .map(|(n, tip, verdict)| {
                    (
                        number(*n),
                        PatchRecord {
                            tip: commit(*tip),
                            verdict: verdict.clone(),
                        },
                    )
                })
                .collect(),
            stopped: None,
        }
    }

    fn take(n: u64, tip: u8) -> Next {
        Next::Take(Take {
            number: number(n),
            tip: commit(tip),
            base: commit(0xBB),
            key: fork_key(number(n), commit(tip)),
            author: author(),
            live: false,
        })
    }

    fn decide(n: u64, tip: u8, verdict: Verdict) -> Next {
        Next::Decide {
            number: number(n),
            tip: commit(tip),
            verdict,
        }
    }

    /// Plays the service: each take's verdict from `outcome`, each verdict
    /// and stop folded into the row. The actions the run named, then the row.
    fn drive(
        mut run: PatchRun,
        outcome: impl Fn(&Take) -> Verdict,
    ) -> (Vec<Next>, Vec<PatchesEvent>, PatchesRow) {
        let mut actions = Vec::new();
        let mut events = Vec::new();
        loop {
            let next = run.next_action();
            actions.push(next.clone());
            match next {
                Next::Take(take) => {
                    let (_, event) = run.judged(take.number, take.tip, outcome(&take));
                    events.push(event);
                }
                Next::Decide {
                    number,
                    tip,
                    verdict,
                } => {
                    let (_, event) = run.judged(number, tip, verdict);
                    events.push(event);
                }
                Next::Stop(stop) => {
                    events.extend(run.stopped(stop).map(|(_, event)| event));
                    assert_eq!(run.next_action(), Next::Done, "a stop ends the run");
                    break;
                }
                Next::AtStart { .. } => {
                    assert_eq!(
                        run.next_action(),
                        Next::Done,
                        "an at-start patch ends a live run"
                    );
                    break;
                }
                Next::Done => break,
            }
            assert!(actions.len() < 100, "a run ends");
        }
        (actions, events, run.row().clone())
    }

    fn actions(row: PatchesRow, inbox: Vec<InboxPatch>, accept: PatchAccept) -> Vec<Next> {
        drive(PatchRun::new(row, inbox, accept), |_| landed()).0
    }

    #[test]
    fn counts_read_the_queue_the_held_and_the_stop() {
        let mut before = row(&[
            (1, 1, landed()),
            (2, 2, held(HoldReason::Conflict)),
            (3, 3, held(HoldReason::NotJudged)),
            (4, 4, Verdict::Waiting { behind: number(2) }),
            (5, 5, Verdict::Skipped),
            (6, 9, held(HoldReason::Conflict)),
        ]);
        let inbox = vec![
            // Landed, its ref moved: ignored.
            patch(1, 7),
            patch(2, 2),
            patch(3, 3),
            patch(4, 4),
            patch(5, 5),
            // Replaced since it was held: queued, not held.
            patch(6, 6),
            patch(7, 7),
        ];
        assert_eq!(
            counts(&before, &inbox),
            QueueCounts {
                queued: 4,
                held: 2,
                blocked: false,
            }
        );
        before.stopped = Some(QueueStop {
            at: number(8),
            reason: StopReason::Gap,
        });
        assert!(counts(&before, &inbox).blocked);
        assert_eq!(
            counts(&PatchesRow::default(), &[]),
            QueueCounts::default(),
            "an empty queue reads zero"
        );
    }

    #[test]
    fn fork_key_is_patch_number_and_tip() {
        let key = fork_key(number(7), commit(0xAB));
        assert_eq!(
            key.as_str(),
            format!("patch/0000000007/{}", "ab".repeat(20))
        );
        assert_ne!(
            key,
            fork_key(number(7), commit(0xAC)),
            "a new tip is a new key"
        );
    }

    #[test]
    fn patches_are_taken_in_number_order_whatever_the_inbox_order() {
        let got = actions(
            PatchesRow::default(),
            vec![patch(3, 3), patch(1, 1), patch(2, 2)],
            PatchAccept::CleanMerge,
        );
        assert_eq!(got, vec![take(1, 1), take(2, 2), take(3, 3), Next::Done]);
    }

    #[test]
    fn rule_1_a_missing_number_below_a_queued_one_stops_the_run() {
        let (got, events, row) = drive(
            PatchRun::new(
                PatchesRow::default(),
                vec![patch(1, 1), patch(3, 3), patch(4, 4)],
                PatchAccept::CleanMerge,
            ),
            |_| landed(),
        );
        let gap = QueueStop {
            at: number(2),
            reason: StopReason::Gap,
        };
        assert_eq!(got, vec![take(1, 1), Next::Stop(gap.clone())]);
        assert_eq!(
            events.last(),
            Some(&PatchesEvent::QueueStopped(gap.clone()))
        );
        assert_eq!(row.stopped, Some(gap));
        assert!(!row.patches.contains_key(&number(3)), "nothing past a gap");
    }

    #[test]
    fn rule_1_a_missing_first_number_is_a_gap() {
        let got = actions(
            PatchesRow::default(),
            vec![patch(2, 2)],
            PatchAccept::CleanMerge,
        );
        assert_eq!(
            got,
            vec![Next::Stop(QueueStop {
                at: PatchNumber::FIRST,
                reason: StopReason::Gap,
            })]
        );
    }

    #[test]
    fn rule_2_final_verdicts_for_the_same_tip_are_passed_over() {
        let before = row(&[
            (1, 1, landed()),
            (2, 2, held(HoldReason::Conflict)),
            (3, 1, Verdict::Duplicate { of: number(1) }),
            (4, 4, Verdict::Skipped),
            (5, 5, held(HoldReason::Unsupported)),
        ]);
        let inbox = vec![
            patch(1, 1),
            patch(2, 2),
            patch(3, 1),
            patch(4, 4),
            patch(5, 5),
            patch(6, 6),
        ];
        let (got, events, after) = drive(
            PatchRun::new(before.clone(), inbox, PatchAccept::CleanMerge),
            |_| landed(),
        );
        assert_eq!(got, vec![take(6, 6), Next::Done]);
        assert_eq!(events.len(), 1, "no event for a patch passed over");
        assert_eq!(
            after.patches.get(&number(2)),
            before.patches.get(&number(2))
        );
    }

    #[test]
    fn rule_2_a_landed_number_whose_ref_moved_is_passed_over() {
        let got = actions(
            row(&[(1, 1, landed())]),
            vec![patch(1, 9), patch(2, 2)],
            PatchAccept::CleanMerge,
        );
        assert_eq!(got, vec![take(2, 2), Next::Done]);
    }

    #[test]
    fn rule_3_a_tip_an_earlier_number_holds_is_a_duplicate_of_it() {
        let got = actions(
            PatchesRow::default(),
            vec![patch(1, 1), patch(2, 2), patch(3, 1), patch(4, 2)],
            PatchAccept::CleanMerge,
        );
        assert_eq!(
            got,
            vec![
                take(1, 1),
                take(2, 2),
                decide(3, 1, Verdict::Duplicate { of: number(1) }),
                decide(4, 2, Verdict::Duplicate { of: number(2) }),
                Next::Done,
            ]
        );
    }

    #[test]
    fn rule_4_a_held_barrier_holds_every_later_patch_and_nothing_else_does() {
        // Patch 1 is held but no barrier: patch 2 is still taken. Barrier 3
        // is held: 4 and 5 wait behind it.
        let (got, _, _) = drive(
            PatchRun::new(
                PatchesRow::default(),
                vec![
                    patch(1, 1),
                    patch(2, 2),
                    barrier(3, 3),
                    patch(4, 4),
                    patch(5, 5),
                ],
                PatchAccept::CleanMerge,
            ),
            |take| {
                if take.number == number(1) || take.number == number(3) {
                    held(HoldReason::Conflict)
                } else {
                    landed()
                }
            },
        );
        let behind = Verdict::Waiting { behind: number(3) };
        assert_eq!(
            got,
            vec![
                take(1, 1),
                take(2, 2),
                take(3, 3),
                decide(4, 4, behind.clone()),
                decide(5, 5, behind),
                Next::Done,
            ]
        );
    }

    #[test]
    fn rule_4_a_barrier_that_landed_holds_nothing() {
        let got = actions(
            row(&[(1, 1, landed())]),
            vec![barrier(1, 1), patch(2, 2)],
            PatchAccept::CleanMerge,
        );
        assert_eq!(got, vec![take(2, 2), Next::Done]);
    }

    #[test]
    fn rule_4_a_held_barrier_from_an_earlier_run_still_holds() {
        let got = actions(
            row(&[
                (1, 1, held(HoldReason::Conflict)),
                (2, 2, Verdict::Waiting { behind: number(1) }),
            ]),
            vec![barrier(1, 1), patch(2, 2)],
            PatchAccept::CleanMerge,
        );
        assert_eq!(
            got,
            vec![
                decide(2, 2, Verdict::Waiting { behind: number(1) }),
                Next::Done
            ]
        );
    }

    #[test]
    fn rule_5_an_unfit_patch_is_held_for_its_reason_with_its_paths() {
        let unfit = |n, unfit| InboxPatch {
            unfit: Some(unfit),
            ..patch(n, n as u8)
        };
        let got = actions(
            PatchesRow::default(),
            vec![
                unfit(1, Unfit::MergeCommit),
                unfit(2, Unfit::TooLarge { paths: 5000 }),
                unfit(
                    3,
                    Unfit::Unsupported {
                        paths: vec!["keyed-db/x".to_owned()],
                    },
                ),
            ],
            PatchAccept::CleanMerge,
        );
        assert_eq!(
            got,
            vec![
                decide(1, 1, held(HoldReason::MergeCommit)),
                decide(2, 2, held(HoldReason::TooLarge)),
                decide(
                    3,
                    3,
                    Verdict::Held {
                        reason: HoldReason::Unsupported,
                        paths: vec![TreeName::new("keyed-db/x").expect("a tree name")],
                        head: None,
                    }
                ),
                Next::Done,
            ]
        );
    }

    #[test]
    fn rule_5_a_patch_with_no_base_is_held_unsupported() {
        let got = actions(
            PatchesRow::default(),
            vec![InboxPatch {
                base: None,
                ..patch(1, 1)
            }],
            PatchAccept::CleanMerge,
        );
        assert_eq!(
            got,
            vec![decide(1, 1, held(HoldReason::Unsupported)), Next::Done]
        );
    }

    #[test]
    fn rule_6_an_empty_patch_is_skipped() {
        let got = actions(
            PatchesRow::default(),
            vec![
                InboxPatch {
                    empty: true,
                    ..patch(1, 1)
                },
                patch(2, 2),
            ],
            PatchAccept::CleanMerge,
        );
        assert_eq!(
            got,
            vec![decide(1, 1, Verdict::Skipped), take(2, 2), Next::Done]
        );
    }

    #[test]
    fn rule_7_without_clean_merge_every_patch_is_held_not_judged() {
        for accept in [PatchAccept::Approval, PatchAccept::Command] {
            let got = actions(
                PatchesRow::default(),
                vec![patch(1, 1), patch(2, 2)],
                accept,
            );
            assert_eq!(
                got,
                vec![
                    decide(1, 1, held(HoldReason::NotJudged)),
                    decide(2, 2, held(HoldReason::NotJudged)),
                    Next::Done,
                ],
                "{accept:?}"
            );
        }
    }

    #[test]
    fn rule_8_a_fit_patch_is_taken_at_its_base_under_its_key() {
        let mut run = PatchRun::new(
            PatchesRow::default(),
            vec![patch(1, 1)],
            PatchAccept::CleanMerge,
        );
        assert_eq!(run.next_action(), take(1, 1));
    }

    #[test]
    fn a_replaced_held_tip_is_taken_again() {
        let got = actions(
            row(&[(1, 1, held(HoldReason::Conflict))]),
            vec![patch(1, 2)],
            PatchAccept::CleanMerge,
        );
        assert_eq!(got, vec![take(1, 2), Next::Done]);
    }

    #[test]
    fn a_second_run_over_the_same_row_decides_nothing() {
        let inbox = vec![
            patch(1, 1),
            patch(2, 2),
            patch(3, 1),
            InboxPatch {
                empty: true,
                ..patch(4, 4)
            },
            InboxPatch {
                unfit: Some(Unfit::MergeCommit),
                ..patch(5, 5)
            },
            patch(6, 6),
        ];
        let outcome = |take: &Take| {
            if take.number == number(2) {
                held(HoldReason::Conflict)
            } else {
                landed()
            }
        };
        let (first, _, row) = drive(
            PatchRun::new(
                PatchesRow::default(),
                inbox.clone(),
                PatchAccept::CleanMerge,
            ),
            outcome,
        );
        assert_eq!(first.len(), 7, "every patch decided once: {first:?}");
        let (second, events, again) = drive(
            PatchRun::new(row.clone(), inbox, PatchAccept::CleanMerge),
            outcome,
        );
        assert_eq!(second, vec![Next::Done]);
        assert!(events.is_empty());
        assert_eq!(again, row);
    }

    #[test]
    fn not_judged_is_judged_again_every_run() {
        let inbox = vec![patch(1, 1)];
        let (_, _, row) = drive(
            PatchRun::new(PatchesRow::default(), inbox.clone(), PatchAccept::Approval),
            |_| landed(),
        );
        let (again, _, _) = drive(
            PatchRun::new(row.clone(), inbox.clone(), PatchAccept::Approval),
            |_| landed(),
        );
        assert_eq!(
            again,
            vec![decide(1, 1, held(HoldReason::NotJudged)), Next::Done]
        );
        let (now_clean, _, _) = drive(PatchRun::new(row, inbox, PatchAccept::CleanMerge), |_| {
            landed()
        });
        assert_eq!(now_clean, vec![take(1, 1), Next::Done]);
    }

    fn live(n: u64, tip: u8) -> InboxPatch {
        InboxPatch {
            live: true,
            ..patch(n, tip)
        }
    }

    fn take_live(n: u64, tip: u8) -> Next {
        let Next::Take(take) = take(n, tip) else {
            unreachable!()
        };
        Next::Take(Take { live: true, ..take })
    }

    /// R19.3: a live run takes live patches in number order and stops at
    /// the first at-start patch it has not judged, naming the first live
    /// patch behind it; nothing past it is judged, not even a duplicate.
    /// Mutation: let the live run decide an at-start patch → red.
    #[test]
    fn r19_3_a_live_run_stops_at_the_first_at_start_patch() {
        let (got, events, row) = drive(
            PatchRun::live(
                PatchesRow::default(),
                vec![live(1, 1), patch(2, 2), live(3, 3), live(4, 1)],
                PatchAccept::CleanMerge,
            ),
            |_| landed(),
        );
        assert_eq!(
            got,
            vec![
                take_live(1, 1),
                Next::AtStart {
                    at: number(2),
                    waiting: Some(number(3)),
                },
            ]
        );
        assert_eq!(events.len(), 1, "an at-start patch records nothing");
        assert!(row.stopped.is_none(), "no stop is recorded");
        assert!(!row.patches.contains_key(&number(3)));
    }

    /// R19.3: an at-start patch already judged is passed over; one at the end
    /// of the queue stops the run with nothing waiting behind it.
    #[test]
    fn r19_3_a_judged_at_start_patch_is_passed_over() {
        let (got, _, _) = drive(
            PatchRun::live(
                row(&[(1, 1, landed())]),
                vec![patch(1, 1), live(2, 2), patch(3, 3)],
                PatchAccept::CleanMerge,
            ),
            |_| landed(),
        );
        assert_eq!(
            got,
            vec![
                take_live(2, 2),
                Next::AtStart {
                    at: number(3),
                    waiting: None,
                },
            ]
        );
    }

    /// A start's run takes live and at-start patches alike, each as itself.
    #[test]
    fn r19_a_start_run_takes_live_patches_too() {
        let got = actions(
            PatchesRow::default(),
            vec![live(1, 1), patch(2, 2)],
            PatchAccept::CleanMerge,
        );
        assert_eq!(got, vec![take_live(1, 1), take(2, 2), Next::Done]);
    }

    /// `moved` is final for its tip, and a replaced tip is taken again.
    #[test]
    fn r19_1_a_moved_hold_is_final_for_its_tip() {
        let moved = Verdict::Held {
            reason: HoldReason::Moved,
            paths: Vec::new(),
            head: Some(commit(0xCC)),
        };
        let got = actions(
            row(&[(1, 1, moved.clone())]),
            vec![live(1, 1)],
            PatchAccept::CleanMerge,
        );
        assert_eq!(got, vec![Next::Done]);
        let got = actions(
            row(&[(1, 1, moved)]),
            vec![live(1, 2)],
            PatchAccept::CleanMerge,
        );
        assert_eq!(got, vec![take_live(1, 2), Next::Done]);
    }

    /// A superseded tip's verdict never replaces its number's `landed`
    /// record (the admission refuses a landed number's replacement by it).
    /// Mutation: drop the guard in `judged` → red.
    #[test]
    fn a_landed_number_keeps_its_verdict_over_another_tips() {
        let mut run = PatchRun::live(
            row(&[(1, 2, landed())]),
            vec![live(1, 2)],
            PatchAccept::CleanMerge,
        );
        let moved = Verdict::Held {
            reason: HoldReason::Moved,
            paths: Vec::new(),
            head: Some(commit(0xCC)),
        };
        assert!(run.superseded(number(1), commit(1)), "another tip landed");
        assert!(!run.superseded(number(1), commit(2)), "the landed tip");
        assert!(!run.superseded(number(2), commit(1)), "no record");
        let (row, _) = run.judged(number(1), commit(1), moved);
        assert!(row.is_none(), "nothing recorded");
        assert_eq!(run.row().patches[&number(1)].tip, commit(2));
        assert_eq!(run.row().patches[&number(1)].verdict, landed());
    }

    #[test]
    fn cleared_clears_a_left_stop_once() {
        let mut before = row(&[]);
        before.stopped = Some(QueueStop {
            at: number(1),
            reason: StopReason::Gap,
        });
        let mut run = PatchRun::new(before, Vec::new(), PatchAccept::CleanMerge);
        let (after, event) = run.cleared().unwrap();
        assert_eq!(after.stopped, None);
        assert_eq!(event, PatchesEvent::QueueCleared);
        assert_eq!(run.cleared(), None, "nothing left to clear");
    }

    #[test]
    fn judged_again_unchanged_records_nothing() {
        let not_judged = held(HoldReason::NotJudged);
        let before = row(&[(1, 1, not_judged.clone())]);
        let mut run = PatchRun::new(before, Vec::new(), PatchAccept::Approval);
        let (after, _) = run.judged(number(1), commit(1), not_judged.clone());
        assert_eq!(after, None, "the row already holds it");
        let (after, _) = run.judged(number(1), commit(2), not_judged);
        assert!(after.is_some(), "another tip is recorded");
    }

    #[test]
    fn judged_replaces_one_record_never_shrinks_and_clears_the_stop() {
        let mut before = row(&[(1, 1, landed()), (2, 2, held(HoldReason::Conflict))]);
        before.stopped = Some(QueueStop {
            at: number(2),
            reason: StopReason::Failed {
                detail: "apply".to_owned(),
            },
        });
        let mut run = PatchRun::new(before, Vec::new(), PatchAccept::CleanMerge);
        let (after, event) = run.judged(number(2), commit(3), landed());
        let after = after.unwrap();
        assert_eq!(after.patches.len(), 2);
        assert_eq!(after.patches[&number(1)].verdict, landed());
        assert_eq!(
            after.patches[&number(2)],
            PatchRecord {
                tip: commit(3),
                verdict: landed()
            }
        );
        assert_eq!(after.stopped, None);
        assert_eq!(
            event,
            PatchesEvent::PatchJudged {
                number: number(2),
                tip: commit(3),
                verdict: landed()
            }
        );
        assert_eq!(run.row(), &after);
    }

    #[test]
    fn stopped_records_a_stop_once_and_ends_the_run() {
        let stop = QueueStop {
            at: number(1),
            reason: StopReason::Failed {
                detail: "take".to_owned(),
            },
        };
        let mut run = PatchRun::new(
            PatchesRow::default(),
            vec![patch(1, 1), patch(2, 2)],
            PatchAccept::CleanMerge,
        );
        assert_eq!(run.next_action(), take(1, 1));
        let (after, event) = run.stopped(stop.clone()).expect("a new stop");
        assert_eq!(after.stopped, Some(stop.clone()));
        assert_eq!(event, PatchesEvent::QueueStopped(stop.clone()));
        assert_eq!(run.next_action(), Next::Done, "the rest stays queued");

        let mut again = PatchRun::new(after, vec![patch(1, 1)], PatchAccept::CleanMerge);
        assert_eq!(again.stopped(stop), None, "the row already holds it");
    }
}
