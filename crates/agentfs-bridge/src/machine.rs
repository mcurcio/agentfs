//! One request's machine (docs/library/bridge.md, "One request's states"):
//! [`step`] takes the request's state and one observation and gives the
//! next state and the actions its driver carries out, in order. Every
//! write an action asks for is a compare-and-swap or deduplicated by its
//! key, so a driver that restarts and steps again from what it reads
//! repeats nothing harmful. Also the order requests are submitted in
//! ([`next_to_submit`]), the dedup by tip ([`already_queued`]) and a
//! number's verdict for one tip, a duplicate's followed ([`verdict_of`]).

use alloc::vec;
use alloc::vec::Vec;

use agentfs_contracts::bridge::{
    CheckInput, CheckVerdict, MOVED_ALERT, Outcome, PreviewKey, Refusal, RequestId, RuleRefusal,
    Slot, State, Trigger, VolumeRefs,
};
use agentfs_contracts::patches::{HoldReason, PatchNumber, PatchesRow, Verdict};
use agentfs_contracts::replication::CommitId;

/// What the driver saw happen to one request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Observation {
    /// Its head or base moved, or it was retargeted onto the files branch.
    RequestMoved,
    /// Its binding or check input may have changed: the root's head moved.
    InputChanged,
    /// The preview's result on the root's head: what it binds and checks, or
    /// why the request is refused.
    Previewed(Result<PreviewKey, Refusal>),
    /// A check concluded.
    CheckConcluded(CheckVerdict),
    /// The approval rule judged for the preview of `key`.
    Rule {
        key: PreviewKey,
        result: Result<(), RuleRefusal>,
    },
    /// The rule judged again on the head, the reviews and the root's head
    /// read fresh, just before a submit: the fresh preview's `key` and `tip`.
    Fresh {
        key: PreviewKey,
        tip: CommitId,
        result: Result<(), RuleRefusal>,
    },
    /// The tip of `key`'s preview was pushed to `inbox/<number>`.
    Submitted {
        number: PatchNumber,
        tip: CommitId,
        key: PreviewKey,
    },
    /// The Patches row's verdict for `number` at `tip` (a duplicate's
    /// followed, [`verdict_of`]), with the `moved` holds in a row the chain
    /// shows (`crate::moved`).
    Verdict {
        number: PatchNumber,
        tip: CommitId,
        verdict: Verdict,
        moved_in_a_row: u32,
    },
    /// The rule failed after the submit.
    Withdraw(Trigger),
    /// The skip was answered: `skip` is what the remote holds at the number
    /// now, the empty patch pushed or, when the lease was refused, what
    /// replaced the tip; `None` when nothing is there.
    SkipAnswered { skip: Option<CommitId> },
    /// The row read while withdrawing, each time it moves: its verdict at
    /// the number for the withdrawn tip and for the skip, if any (each a
    /// duplicate's followed).
    Rows {
        original: Option<Verdict>,
        skip: Option<Verdict>,
    },
    /// The outcome of a landing was reported.
    Reported,
    /// The request was closed.
    Closed,
}

/// An alert the bridge raises.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Alert {
    /// One request was held `moved` `MOVED_ALERT` times in a row or more.
    MovedRepeatedly,
}

/// What the driver does next for a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Preview the request on the root's head now.
    Preview,
    /// Post a preview record of `key` on the head, unless one of that key is
    /// already its latest.
    PostPreview(PreviewKey),
    /// Run the check of `input`, unless one ran.
    RunCheck(CheckInput),
    /// Judge the approval rule for `key`'s preview.
    JudgeRule(PreviewKey),
    /// Read the head, the reviews and the root's head fresh, preview again,
    /// and judge the rule again.
    ReadFresh,
    /// Push `tip`, `key`'s preview's, to the inbox at `slot`, unless a tip
    /// of the same id is already queued or judged (`already_queued`).
    Submit {
        slot: Slot,
        tip: CommitId,
        key: PreviewKey,
    },
    /// Watch `rows/patches` for this patch's verdict.
    WatchRows,
    /// Withdraw: `--skip number --live`, leased on `tip`, on the root's head
    /// fetched fresh.
    Skip {
        number: PatchNumber,
        tip: CommitId,
    },
    /// Read `rows/patches` at `number` for `tip`'s verdict and `skip`'s,
    /// now and each time it moves.
    ReadRows {
        number: PatchNumber,
        tip: CommitId,
        skip: Option<CommitId>,
    },
    /// Project the root onto the files branch, the request's head as its
    /// second parent: the landed root, or the root that already holds the
    /// request's change.
    ProjectMerged,
    /// Report the outcome: a comment and a final record.
    Report(Outcome),
    Alert(Alert),
}

/// The inbox slot a request's submit takes: the number a `moved` hold left,
/// else the next.
fn slot(replace: Option<PatchNumber>) -> Slot {
    replace.map_or(Slot::Next, Slot::Replace)
}

/// The number a `moved` hold left in states before the submit.
fn replacing(state: &State) -> Option<PatchNumber> {
    match state {
        State::Published { replace }
        | State::Previewed { replace, .. }
        | State::Validated { replace, .. }
        | State::Approved { replace, .. } => *replace,
        _ => None,
    }
}

/// A request's next state and its actions, from its `state` and one
/// `observation`. An observation a state does not expect leaves it as it is,
/// with no action; so does a rule's or a fresh read's judgement of another
/// preview than the state's. A submit that answers once the request has
/// moved on is taken back at once.
pub fn step(state: &State, observation: &Observation) -> (State, Vec<Action>) {
    let unchanged = || (state.clone(), Vec::new());
    match observation {
        Observation::RequestMoved => match state {
            State::Queued { number, tip, .. } => withdraw(*number, *tip, Trigger::HeadMoved),
            State::Withdrawing { .. } | State::Closed => unchanged(),
            _ => (
                State::Published {
                    replace: replacing(state),
                },
                vec![Action::Preview],
            ),
        },
        Observation::InputChanged => match state {
            State::Published { .. }
            | State::Refused(_)
            | State::Previewed { .. }
            | State::Validated { .. }
            | State::CheckFailed { .. }
            | State::Approved { .. } => (
                State::Published {
                    replace: replacing(state),
                },
                vec![Action::Preview],
            ),
            // Once queued, the queue judges a moved root (`moved`).
            _ => unchanged(),
        },
        Observation::Previewed(result) => match (state, result) {
            (State::Published { replace }, Ok(key)) => (
                State::Previewed {
                    key: *key,
                    replace: *replace,
                },
                vec![Action::PostPreview(*key), Action::RunCheck(key.input)],
            ),
            (State::Published { .. }, Err(refusal)) => (
                State::Refused(refusal.clone()),
                vec![Action::Report(Outcome::Refused(refusal.clone()))],
            ),
            _ => unchanged(),
        },
        Observation::CheckConcluded(verdict) => match state {
            State::Previewed { key, replace } if verdict.input == key.input => {
                if verdict.passed {
                    (
                        State::Validated {
                            key: *key,
                            replace: *replace,
                        },
                        vec![Action::JudgeRule(*key)],
                    )
                } else {
                    (
                        State::CheckFailed { key: *key },
                        vec![Action::Report(Outcome::CheckFailed)],
                    )
                }
            }
            _ => unchanged(),
        },
        Observation::Rule {
            key: judged,
            result,
        } => match (state, result) {
            (State::Validated { key, replace }, Ok(())) if key == judged => (
                State::Approved {
                    key: *key,
                    replace: *replace,
                },
                vec![Action::ReadFresh],
            ),
            (State::Approved { key, replace }, Err(_)) if key == judged => (
                State::Validated {
                    key: *key,
                    replace: *replace,
                },
                Vec::new(),
            ),
            _ => unchanged(),
        },
        Observation::Fresh {
            key: judged,
            tip,
            result,
        } => match (state, result) {
            (State::Approved { key, replace }, Ok(())) if key == judged => (
                state.clone(),
                vec![Action::Submit {
                    slot: slot(*replace),
                    tip: *tip,
                    key: *key,
                }],
            ),
            (State::Approved { key, replace }, Err(_)) if key == judged => (
                State::Validated {
                    key: *key,
                    replace: *replace,
                },
                Vec::new(),
            ),
            _ => unchanged(),
        },
        Observation::Submitted {
            number,
            tip,
            key: submitted,
        } => match state {
            State::Approved { key, .. } if key == submitted => (
                State::Queued {
                    number: *number,
                    tip: *tip,
                    key: *key,
                },
                vec![Action::WatchRows],
            ),
            // The same push seen again.
            State::Queued {
                number: queued,
                tip: queued_tip,
                ..
            }
            | State::Withdrawing {
                number: queued,
                tip: queued_tip,
                ..
            }
            | State::Landed {
                number: queued,
                tip: queued_tip,
                ..
            }
            | State::Held {
                number: queued,
                tip: queued_tip,
                ..
            } if queued == number && queued_tip == tip => unchanged(),
            State::Closed => withdraw(*number, *tip, Trigger::Closed),
            // The request moved on while the push was in flight.
            _ => withdraw(*number, *tip, Trigger::Superseded),
        },
        Observation::Verdict {
            number,
            tip,
            verdict,
            moved_in_a_row,
        } => match state {
            State::Queued {
                number: queued,
                tip: queued_tip,
                ..
            } if queued == number && queued_tip == tip => {
                judged(*number, *tip, verdict, *moved_in_a_row).unwrap_or_else(unchanged)
            }
            _ => unchanged(),
        },
        Observation::Withdraw(trigger) => match state {
            State::Queued { number, tip, .. } => withdraw(*number, *tip, *trigger),
            State::Approved { key, replace } => (
                State::Validated {
                    key: *key,
                    replace: *replace,
                },
                Vec::new(),
            ),
            _ => unchanged(),
        },
        Observation::SkipAnswered { skip } => match state {
            State::Withdrawing {
                number,
                tip,
                trigger,
                ..
            } => (
                State::Withdrawing {
                    number: *number,
                    tip: *tip,
                    trigger: *trigger,
                    skip: *skip,
                },
                vec![Action::ReadRows {
                    number: *number,
                    tip: *tip,
                    skip: *skip,
                }],
            ),
            _ => unchanged(),
        },
        Observation::Rows { original, skip } => match state {
            State::Withdrawing { trigger, .. } => {
                withdrawn(*trigger, original.as_ref(), skip.as_ref()).unwrap_or_else(unchanged)
            }
            _ => unchanged(),
        },
        Observation::Reported => match state {
            State::Landed { at, .. } => (State::Reported(Outcome::Landed { at: *at }), Vec::new()),
            _ => unchanged(),
        },
        Observation::Closed => match state {
            State::Queued { number, tip, .. } => withdraw(*number, *tip, Trigger::Closed),
            // It closes once the row records the withdrawal's end.
            State::Withdrawing {
                number, tip, skip, ..
            } => (
                State::Withdrawing {
                    number: *number,
                    tip: *tip,
                    trigger: Trigger::Closed,
                    skip: *skip,
                },
                Vec::new(),
            ),
            _ => (State::Closed, Vec::new()),
        },
    }
}

/// `--skip number --live` leased on `tip`, for `trigger`.
fn withdraw(number: PatchNumber, tip: CommitId, trigger: Trigger) -> (State, Vec<Action>) {
    (
        State::Withdrawing {
            number,
            tip,
            trigger,
            skip: None,
        },
        vec![Action::Skip { number, tip }],
    )
}

/// Whether a verdict is final for its tip: anything but one judged again at
/// every run (`waiting`, `not_judged`) or a duplicate not followed.
fn is_final(verdict: &Verdict) -> bool {
    !matches!(
        verdict,
        Verdict::Waiting { .. }
            | Verdict::Duplicate { .. }
            | Verdict::Held {
                reason: HoldReason::NotJudged,
                ..
            }
    )
}

/// How a withdrawal ends, from the row's verdicts at its number for the
/// withdrawn tip (`original`) and for the skip; `None` while neither has a
/// final verdict. The tip landed: the landing stands. The skip judged, or
/// the tip judged otherwise (it can no longer land): withdrawn.
fn withdrawn(
    trigger: Trigger,
    original: Option<&Verdict>,
    skip: Option<&Verdict>,
) -> Option<(State, Vec<Action>)> {
    let closed = trigger == Trigger::Closed;
    if let Some(Verdict::Landed { at }) = original {
        let outcome = Outcome::LandedBeforeWithdrawal { at: *at };
        let state = if closed {
            State::Closed
        } else {
            State::Reported(outcome.clone())
        };
        return Some((state, vec![Action::ProjectMerged, Action::Report(outcome)]));
    }
    let ended = skip.is_some_and(is_final) || original.is_some_and(is_final);
    if !ended {
        return None;
    }
    Some(if closed {
        (
            State::Closed,
            vec![Action::Report(Outcome::Withdrawn(Trigger::Closed))],
        )
    } else {
        (
            State::Published { replace: None },
            vec![Action::Report(Outcome::Withdrawn(trigger)), Action::Preview],
        )
    })
}

/// A queued patch's verdict: landed (projected and reported), `moved` (a
/// new preview on the new root, re-queued at the same number with no new
/// review while the rule holds), held for another final reason (reported),
/// or `skipped`, its change already in the root (projected as merged and
/// reported, so the request leaves the forge's open set). `None` for a
/// verdict that is not final: judged again at every run (`waiting`,
/// `not_judged`), or a duplicate the driver did not follow.
fn judged(
    number: PatchNumber,
    tip: CommitId,
    verdict: &Verdict,
    moved_in_a_row: u32,
) -> Option<(State, Vec<Action>)> {
    if !is_final(verdict) {
        return None;
    }
    Some(match verdict {
        Verdict::Landed { at } => (
            State::Landed {
                number,
                tip,
                at: *at,
            },
            vec![
                Action::ProjectMerged,
                Action::Report(Outcome::Landed { at: *at }),
            ],
        ),
        Verdict::Held {
            reason: HoldReason::Moved,
            ..
        } => {
            let mut actions = vec![Action::Preview];
            if moved_in_a_row >= MOVED_ALERT {
                actions.push(Action::Alert(Alert::MovedRepeatedly));
            }
            (
                State::Published {
                    replace: Some(number),
                },
                actions,
            )
        }
        Verdict::Held { reason, .. } => (
            State::Held {
                number,
                tip,
                reason: *reason,
            },
            vec![Action::Report(Outcome::Held(*reason))],
        ),
        _ => (
            State::Reported(Outcome::NothingToLand),
            vec![
                Action::ProjectMerged,
                Action::Report(Outcome::NothingToLand),
            ],
        ),
    })
}

/// The row's verdict at `number` for `tip`: `None` when the row holds none
/// for that tip there. A `Duplicate { of }` is followed to the verdict of
/// `of` when the row holds it for the same tip, at most as many steps as
/// the row has records; a duplicate it cannot follow is given as it is.
pub fn verdict_of(row: &PatchesRow, number: PatchNumber, tip: CommitId) -> Option<Verdict> {
    let mut record = row.patches.get(&number).filter(|r| r.tip == tip)?;
    for _ in 0..row.patches.len() {
        let Verdict::Duplicate { of } = record.verdict else {
            break;
        };
        match row.patches.get(&of).filter(|r| r.tip == tip) {
            Some(next) => record = next,
            None => break,
        }
    }
    Some(record.verdict.clone())
}

/// The number that already holds `tip`: an inbox patch or a record of the
/// row. A submit of a tip already there is not sent again.
pub fn already_queued(tip: CommitId, refs: &VolumeRefs, row: &PatchesRow) -> Option<PatchNumber> {
    refs.inbox
        .iter()
        .find(|(_, queued)| **queued == tip)
        .map(|(number, _)| *number)
        .or_else(|| {
            row.patches
                .iter()
                .find(|(_, record)| record.tip == tip)
                .map(|(number, _)| *number)
        })
}

/// The next request to submit: one at a time, none while one is queued or
/// withdrawing (`busy`), in the order of approval (each approved request's
/// review time, then its review id).
pub fn next_to_submit(approved: &[(RequestId, i64, u64)], busy: bool) -> Option<RequestId> {
    if busy {
        return None;
    }
    approved
        .iter()
        .min_by_key(|(_, at, review)| (*at, *review))
        .map(|(request, _, _)| *request)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentfs_contracts::apply::ObjectId;
    use agentfs_contracts::bridge::BindingDigest;
    use agentfs_contracts::patches::PatchRecord;

    fn key(byte: u8) -> PreviewKey {
        PreviewKey {
            binding: BindingDigest(ObjectId::from_bytes([byte; 20])),
            input: CheckInput(ObjectId::from_bytes([byte; 20])),
        }
    }

    fn n(number: u64) -> PatchNumber {
        PatchNumber::new(number).unwrap()
    }

    fn tip(byte: u8) -> CommitId {
        CommitId::from_bytes([byte; 20])
    }

    fn published() -> State {
        State::Published { replace: None }
    }

    fn previewed() -> State {
        State::Previewed {
            key: key(1),
            replace: None,
        }
    }

    fn validated() -> State {
        State::Validated {
            key: key(1),
            replace: None,
        }
    }

    fn approved() -> State {
        State::Approved {
            key: key(1),
            replace: None,
        }
    }

    fn queued() -> State {
        State::Queued {
            number: n(4),
            tip: tip(9),
            key: key(1),
        }
    }

    fn withdrawing(trigger: Trigger) -> State {
        State::Withdrawing {
            number: n(4),
            tip: tip(9),
            trigger,
            skip: None,
        }
    }

    fn rule(byte: u8, result: Result<(), RuleRefusal>) -> Observation {
        Observation::Rule {
            key: key(byte),
            result,
        }
    }

    fn fresh(byte: u8, result: Result<(), RuleRefusal>) -> Observation {
        Observation::Fresh {
            key: key(byte),
            tip: tip(9),
            result,
        }
    }

    fn submitted(byte: u8) -> Observation {
        Observation::Submitted {
            number: n(4),
            tip: tip(9),
            key: key(byte),
        }
    }

    fn submit(slot: Slot, byte: u8) -> Action {
        Action::Submit {
            slot,
            tip: tip(9),
            key: key(byte),
        }
    }

    fn moved_verdict() -> Verdict {
        Verdict::Held {
            reason: HoldReason::Moved,
            paths: Vec::new(),
            head: Some(tip(3)),
        }
    }

    fn verdict(verdict: Verdict, moved: u32) -> Observation {
        Observation::Verdict {
            number: n(4),
            tip: tip(9),
            verdict,
            moved_in_a_row: moved,
        }
    }

    /// Every state but the one at hand, for "an unexpected observation
    /// changes nothing".
    fn all_states() -> Vec<State> {
        vec![
            published(),
            State::Refused(Refusal::NoProjection),
            previewed(),
            validated(),
            State::CheckFailed { key: key(1) },
            approved(),
            queued(),
            State::Landed {
                number: n(4),
                tip: tip(9),
                at: tip(5),
            },
            State::Held {
                number: n(4),
                tip: tip(9),
                reason: HoldReason::Conflict,
            },
            withdrawing(Trigger::HeadMoved),
            State::Reported(Outcome::CheckFailed),
            State::Closed,
        ]
    }

    #[test]
    fn a_request_walks_from_published_to_landed() {
        let (state, actions) = step(&published(), &Observation::Previewed(Ok(key(1))));
        assert_eq!(state, previewed());
        assert_eq!(
            actions,
            [Action::PostPreview(key(1)), Action::RunCheck(key(1).input)]
        );
        let passed = CheckVerdict {
            input: key(1).input,
            passed: true,
        };
        let (state, actions) = step(&state, &Observation::CheckConcluded(passed));
        assert_eq!(
            (state.clone(), actions),
            (validated(), vec![Action::JudgeRule(key(1))])
        );
        let (state, actions) = step(&state, &rule(1, Ok(())));
        assert_eq!(
            (state.clone(), actions),
            (approved(), vec![Action::ReadFresh])
        );
        let (state, actions) = step(&state, &fresh(1, Ok(())));
        assert_eq!(
            (state.clone(), actions),
            (approved(), vec![submit(Slot::Next, 1)])
        );
        let (state, actions) = step(&state, &submitted(1));
        assert_eq!(
            (state.clone(), actions),
            (queued(), vec![Action::WatchRows])
        );
        let (state, actions) = step(&state, &verdict(Verdict::Landed { at: tip(5) }, 0));
        assert_eq!(
            state,
            State::Landed {
                number: n(4),
                tip: tip(9),
                at: tip(5)
            }
        );
        assert_eq!(
            actions,
            [
                Action::ProjectMerged,
                Action::Report(Outcome::Landed { at: tip(5) })
            ]
        );
        let (state, actions) = step(&state, &Observation::Reported);
        assert_eq!(state, State::Reported(Outcome::Landed { at: tip(5) }));
        assert!(actions.is_empty());
        let (state, _) = step(&state, &Observation::Closed);
        assert_eq!(state, State::Closed);
    }

    #[test]
    fn a_refused_preview_is_reported_and_waits_for_a_change() {
        for refusal in [
            Refusal::NotOnFilesBranch,
            Refusal::NoProjection,
            Refusal::BaseNotProjection,
            Refusal::VolumeChanged { paths: Vec::new() },
            Refusal::NotProjected {
                commit: tip(1),
                paths: Vec::new(),
            },
            Refusal::UnsupportedEntry {
                commit: tip(1),
                paths: Vec::new(),
            },
            Refusal::TooLarge { paths: 1 },
            Refusal::TooManyCommits { commits: 251 },
            Refusal::TooManyRuns,
            Refusal::PartialRuns,
            Refusal::RulesUnreadable,
        ] {
            let (state, actions) =
                step(&published(), &Observation::Previewed(Err(refusal.clone())));
            assert_eq!(state, State::Refused(refusal.clone()));
            assert_eq!(actions, [Action::Report(Outcome::Refused(refusal.clone()))]);
            let (state, actions) = step(&state, &Observation::RequestMoved);
            assert_eq!((state, actions), (published(), vec![Action::Preview]));
        }
    }

    #[test]
    fn a_failed_check_is_reported_and_another_inputs_check_is_not_this_ones() {
        let failed = CheckVerdict {
            input: key(1).input,
            passed: false,
        };
        let (state, actions) = step(&previewed(), &Observation::CheckConcluded(failed));
        assert_eq!(state, State::CheckFailed { key: key(1) });
        assert_eq!(actions, [Action::Report(Outcome::CheckFailed)]);
        let other = CheckVerdict {
            input: key(2).input,
            passed: true,
        };
        assert_eq!(
            step(&previewed(), &Observation::CheckConcluded(other)),
            (previewed(), Vec::new())
        );
        // A new input after a failure previews again.
        assert_eq!(
            step(&state, &Observation::InputChanged),
            (published(), vec![Action::Preview])
        );
    }

    #[test]
    fn the_rule_failing_keeps_or_returns_a_request_to_validated() {
        let refused = rule(1, Err(RuleRefusal::NotApproved));
        assert_eq!(step(&validated(), &refused), (validated(), Vec::new()));
        assert_eq!(step(&approved(), &refused), (validated(), Vec::new()));
        assert_eq!(
            step(&approved(), &rule(1, Ok(()))),
            (approved(), Vec::new())
        );
        let stale = fresh(1, Err(RuleRefusal::NotAtHead));
        assert_eq!(step(&approved(), &stale), (validated(), Vec::new()));
        assert_eq!(
            step(&approved(), &Observation::Withdraw(Trigger::Dismissed)),
            (validated(), Vec::new())
        );
    }

    #[test]
    fn a_moved_hold_requeues_at_its_number_with_no_new_review() {
        let (state, actions) = step(&queued(), &verdict(moved_verdict(), 1));
        assert_eq!(
            state,
            State::Published {
                replace: Some(n(4))
            }
        );
        assert_eq!(actions, [Action::Preview]);
        // The number carries through the preview, the check and the rule to
        // the submit's `--replace N`.
        let (state, _) = step(&state, &Observation::Previewed(Ok(key(2))));
        let passed = CheckVerdict {
            input: key(2).input,
            passed: true,
        };
        let (state, _) = step(&state, &Observation::CheckConcluded(passed));
        let (state, _) = step(&state, &rule(2, Ok(())));
        let (_, actions) = step(&state, &fresh(2, Ok(())));
        assert_eq!(actions, [submit(Slot::Replace(n(4)), 2)]);
        // At the alert's count it alerts too.
        let (_, actions) = step(&queued(), &verdict(moved_verdict(), MOVED_ALERT));
        assert_eq!(
            actions,
            [Action::Preview, Action::Alert(Alert::MovedRepeatedly)]
        );
    }

    #[test]
    fn other_verdicts_are_reported_and_a_waiting_one_waits() {
        let held = Verdict::Held {
            reason: HoldReason::Conflict,
            paths: Vec::new(),
            head: None,
        };
        let (state, actions) = step(&queued(), &verdict(held, 0));
        assert_eq!(
            state,
            State::Held {
                number: n(4),
                tip: tip(9),
                reason: HoldReason::Conflict
            }
        );
        assert_eq!(
            actions,
            [Action::Report(Outcome::Held(HoldReason::Conflict))]
        );
        // Skipped: the change is already the root's, so the request is
        // projected as merged and leaves the forge's open set.
        let (state, actions) = step(&queued(), &verdict(Verdict::Skipped, 0));
        assert_eq!(state, State::Reported(Outcome::NothingToLand));
        assert_eq!(
            actions,
            [
                Action::ProjectMerged,
                Action::Report(Outcome::NothingToLand)
            ]
        );
        // Verdicts judged again at every run, and a duplicate not followed,
        // keep it queued, so it can still be withdrawn.
        let not_judged = Verdict::Held {
            reason: HoldReason::NotJudged,
            paths: Vec::new(),
            head: None,
        };
        for waits in [
            Verdict::Waiting { behind: n(1) },
            not_judged,
            Verdict::Duplicate { of: n(1) },
        ] {
            assert_eq!(step(&queued(), &verdict(waits, 0)), (queued(), Vec::new()));
            assert_eq!(
                step(&queued(), &Observation::Withdraw(Trigger::Dismissed)).0,
                withdrawing(Trigger::Dismissed)
            );
        }
        // Another number's or another tip's verdict is not this patch's.
        let other = Observation::Verdict {
            number: n(5),
            tip: tip(9),
            verdict: Verdict::Landed { at: tip(5) },
            moved_in_a_row: 0,
        };
        assert_eq!(step(&queued(), &other), (queued(), Vec::new()));
        let other = Observation::Verdict {
            number: n(4),
            tip: tip(8),
            verdict: Verdict::Landed { at: tip(5) },
            moved_in_a_row: 0,
        };
        assert_eq!(step(&queued(), &other), (queued(), Vec::new()));
    }

    #[test]
    fn a_withdrawal_waits_for_the_rows_verdict_on_the_skip_or_the_tip() {
        let skip = Some(tip(7));
        for trigger in [
            Trigger::HeadMoved,
            Trigger::Dismissed,
            Trigger::ChangesRequested,
            Trigger::Retargeted,
            Trigger::Closed,
            Trigger::Superseded,
        ] {
            let (state, actions) = step(&queued(), &Observation::Withdraw(trigger));
            assert_eq!(state, withdrawing(trigger));
            assert_eq!(
                actions,
                [Action::Skip {
                    number: n(4),
                    tip: tip(9)
                }]
            );
            let (state, actions) = step(&state, &Observation::SkipAnswered { skip });
            let waiting = State::Withdrawing {
                number: n(4),
                tip: tip(9),
                trigger,
                skip,
            };
            assert_eq!(state, waiting);
            assert_eq!(
                actions,
                [Action::ReadRows {
                    number: n(4),
                    tip: tip(9),
                    skip
                }]
            );
            // Nothing recorded yet, or only a verdict judged again at every
            // run: it stays withdrawing, however often the row is read.
            for (original, skipped) in [
                (None, None),
                (Some(Verdict::Waiting { behind: n(1) }), None),
                (None, Some(Verdict::Waiting { behind: n(1) })),
            ] {
                let rows = Observation::Rows {
                    original,
                    skip: skipped,
                };
                assert_eq!(step(&state, &rows), (waiting.clone(), Vec::new()));
            }
            // Landed before the withdrawal: the landing stands, projected.
            let landed = Observation::Rows {
                original: Some(Verdict::Landed { at: tip(5) }),
                skip: None,
            };
            let (after, actions) = step(&state, &landed);
            let outcome = Outcome::LandedBeforeWithdrawal { at: tip(5) };
            if trigger == Trigger::Closed {
                assert_eq!(after, State::Closed);
            } else {
                assert_eq!(after, State::Reported(outcome.clone()));
            }
            assert_eq!(actions, [Action::ProjectMerged, Action::Report(outcome)]);
            // The skip judged, or the tip judged otherwise: withdrawn; a
            // closed request ends, any other is previewed again.
            let held = Verdict::Held {
                reason: HoldReason::Conflict,
                paths: Vec::new(),
                head: None,
            };
            for rows in [
                Observation::Rows {
                    original: None,
                    skip: Some(Verdict::Skipped),
                },
                Observation::Rows {
                    original: Some(held),
                    skip: None,
                },
            ] {
                let (after, actions) = step(&state, &rows);
                if trigger == Trigger::Closed {
                    assert_eq!(after, State::Closed);
                    assert_eq!(actions, [Action::Report(Outcome::Withdrawn(trigger))]);
                } else {
                    assert_eq!(after, published());
                    assert_eq!(
                        actions,
                        [Action::Report(Outcome::Withdrawn(trigger)), Action::Preview]
                    );
                }
            }
        }
    }

    #[test]
    fn a_close_while_withdrawing_closes_after_the_rows_verdict() {
        let state = State::Withdrawing {
            number: n(4),
            tip: tip(9),
            trigger: Trigger::Dismissed,
            skip: Some(tip(7)),
        };
        let (state, actions) = step(&state, &Observation::Closed);
        assert!(actions.is_empty());
        assert!(
            matches!(
                state,
                State::Withdrawing {
                    trigger: Trigger::Closed,
                    skip: Some(_),
                    ..
                }
            ),
            "{state:?}"
        );
        let landed = Observation::Rows {
            original: Some(Verdict::Landed { at: tip(5) }),
            skip: None,
        };
        assert_eq!(step(&state, &landed).0, State::Closed);
        let skipped = Observation::Rows {
            original: None,
            skip: Some(Verdict::Skipped),
        };
        assert_eq!(
            step(&state, &skipped),
            (
                State::Closed,
                vec![Action::Report(Outcome::Withdrawn(Trigger::Closed))]
            )
        );
    }

    #[test]
    fn a_rule_or_fresh_read_of_another_preview_is_refused() {
        // The rule judged an older preview: not this one's approval.
        assert_eq!(
            step(&validated(), &rule(2, Ok(()))),
            (validated(), Vec::new())
        );
        assert_eq!(
            step(&approved(), &rule(2, Err(RuleRefusal::NotApproved))),
            (approved(), Vec::new())
        );
        // A fresh read whose preview differs submits nothing.
        assert_eq!(
            step(&approved(), &fresh(2, Ok(()))),
            (approved(), Vec::new())
        );
        assert_eq!(
            step(&approved(), &fresh(2, Err(RuleRefusal::NotAtHead))),
            (approved(), Vec::new())
        );
    }

    #[test]
    fn a_submit_answering_after_the_request_moved_on_is_skipped() {
        // Each state a request can reach while its push is in flight.
        for state in [
            published(),
            State::Refused(Refusal::NoProjection),
            previewed(),
            validated(),
            State::CheckFailed { key: key(1) },
            State::Reported(Outcome::CheckFailed),
            State::Approved {
                key: key(2),
                replace: None,
            },
        ] {
            assert_eq!(
                step(&state, &submitted(1)),
                (
                    withdrawing(Trigger::Superseded),
                    vec![Action::Skip {
                        number: n(4),
                        tip: tip(9)
                    }]
                ),
                "{state:?}"
            );
        }
        // Closed: taken back, and it ends closed.
        assert_eq!(
            step(&State::Closed, &submitted(1)).0,
            withdrawing(Trigger::Closed)
        );
        // The same push seen again changes nothing.
        for state in [queued(), withdrawing(Trigger::HeadMoved)] {
            assert_eq!(step(&state, &submitted(1)), (state.clone(), Vec::new()));
        }
        // A push to another number while queued is not this request's tip.
        let other = Observation::Submitted {
            number: n(5),
            tip: tip(8),
            key: key(1),
        };
        assert_eq!(
            step(&queued(), &other).0,
            State::Withdrawing {
                number: n(5),
                tip: tip(8),
                trigger: Trigger::Superseded,
                skip: None,
            }
        );
    }

    #[test]
    fn a_duplicate_follows_the_verdict_of_the_patch_it_repeats() {
        use agentfs_contracts::patches::PatchRecord;
        let mut row = PatchesRow::default();
        let record = |verdict| PatchRecord {
            tip: tip(9),
            verdict,
        };
        row.patches
            .insert(n(1), record(Verdict::Landed { at: tip(5) }));
        row.patches
            .insert(n(2), record(Verdict::Duplicate { of: n(1) }));
        row.patches
            .insert(n(3), record(Verdict::Duplicate { of: n(2) }));
        row.patches.insert(
            n(4),
            PatchRecord {
                tip: tip(8),
                verdict: Verdict::Skipped,
            },
        );
        row.patches
            .insert(n(5), record(Verdict::Duplicate { of: n(4) }));
        row.patches
            .insert(n(6), record(Verdict::Duplicate { of: n(6) }));
        let landed = Some(Verdict::Landed { at: tip(5) });
        assert_eq!(verdict_of(&row, n(3), tip(9)), landed);
        assert_eq!(verdict_of(&row, n(2), tip(9)), landed);
        assert_eq!(verdict_of(&row, n(1), tip(8)), None, "another tip");
        // One whose patch holds another tip, or a loop, stays a duplicate.
        assert_eq!(
            verdict_of(&row, n(5), tip(9)),
            Some(Verdict::Duplicate { of: n(4) })
        );
        assert_eq!(
            verdict_of(&row, n(6), tip(9)),
            Some(Verdict::Duplicate { of: n(6) })
        );
    }

    #[test]
    fn a_moved_head_or_a_close_withdraws_a_queued_request() {
        assert_eq!(
            step(&queued(), &Observation::RequestMoved).0,
            withdrawing(Trigger::HeadMoved)
        );
        assert_eq!(
            step(&queued(), &Observation::Closed).0,
            withdrawing(Trigger::Closed)
        );
        // Withdrawing already: nothing more; a close only marks it closed.
        let state = withdrawing(Trigger::Dismissed);
        assert_eq!(
            step(&state, &Observation::RequestMoved),
            (state.clone(), Vec::new())
        );
        assert_eq!(
            step(&state, &Observation::Closed),
            (withdrawing(Trigger::Closed), Vec::new())
        );
    }

    #[test]
    fn a_moved_root_previews_again_before_the_submit_and_not_after() {
        for state in [
            published(),
            State::Refused(Refusal::RulesUnreadable),
            previewed(),
            validated(),
            State::CheckFailed { key: key(1) },
            approved(),
        ] {
            assert_eq!(
                step(&state, &Observation::InputChanged),
                (published(), vec![Action::Preview]),
                "{state:?}"
            );
        }
        for state in [queued(), withdrawing(Trigger::HeadMoved), State::Closed] {
            assert_eq!(
                step(&state, &Observation::InputChanged),
                (state.clone(), Vec::new())
            );
        }
        // A replaced number survives a new preview.
        let replacing = State::Validated {
            key: key(1),
            replace: Some(n(4)),
        };
        assert_eq!(
            step(&replacing, &Observation::InputChanged).0,
            State::Published {
                replace: Some(n(4))
            }
        );
        assert_eq!(
            step(&replacing, &Observation::RequestMoved).0,
            State::Published {
                replace: Some(n(4))
            }
        );
    }

    #[test]
    fn a_close_before_the_submit_ends_the_request() {
        for state in all_states() {
            let (after, _) = step(&state, &Observation::Closed);
            match state {
                State::Queued { .. } => assert_eq!(after, withdrawing(Trigger::Closed)),
                State::Withdrawing { .. } => assert_eq!(after, withdrawing(Trigger::Closed)),
                _ => assert_eq!(after, State::Closed, "{state:?}"),
            }
        }
    }

    #[test]
    fn an_unexpected_observation_changes_nothing() {
        let passed = CheckVerdict {
            input: key(1).input,
            passed: true,
        };
        type Expects = fn(&State) -> bool;
        let cases: Vec<(Observation, Expects)> = vec![
            (Observation::Previewed(Ok(key(1))), |s| {
                matches!(s, State::Published { .. })
            }),
            (Observation::CheckConcluded(passed), |s| {
                matches!(s, State::Previewed { .. })
            }),
            (rule(1, Ok(())), |s| matches!(s, State::Validated { .. })),
            (fresh(1, Ok(())), |s| matches!(s, State::Approved { .. })),
            (verdict(Verdict::Landed { at: tip(5) }, 0), |s| {
                matches!(s, State::Queued { .. })
            }),
            (Observation::SkipAnswered { skip: None }, |s| {
                matches!(s, State::Withdrawing { .. })
            }),
            (
                Observation::Rows {
                    original: Some(Verdict::Skipped),
                    skip: None,
                },
                |s| matches!(s, State::Withdrawing { .. }),
            ),
            (Observation::Reported, |s| matches!(s, State::Landed { .. })),
        ];
        for (observation, expects) in cases {
            for state in all_states().into_iter().filter(|s| !expects(s)) {
                assert_eq!(
                    step(&state, &observation),
                    (state.clone(), Vec::new()),
                    "{state:?} on {observation:?}"
                );
            }
        }
    }

    #[test]
    fn a_tip_already_queued_or_judged_is_not_submitted_again() {
        let mut refs = VolumeRefs::default();
        refs.inbox.insert(n(2), tip(9));
        let mut row = PatchesRow::default();
        row.patches.insert(
            n(1),
            PatchRecord {
                tip: tip(8),
                verdict: Verdict::Skipped,
            },
        );
        assert_eq!(already_queued(tip(9), &refs, &row), Some(n(2)));
        assert_eq!(already_queued(tip(8), &refs, &row), Some(n(1)));
        assert_eq!(already_queued(tip(7), &refs, &row), None);
    }

    #[test]
    fn requests_are_submitted_one_at_a_time_in_the_order_of_approval() {
        let approved = [
            (RequestId(3), 200, 30),
            (RequestId(1), 100, 50),
            (RequestId(2), 100, 40),
        ];
        assert_eq!(next_to_submit(&approved, false), Some(RequestId(2)));
        assert_eq!(next_to_submit(&approved, true), None);
        assert_eq!(next_to_submit(&[], false), None);
    }
}
