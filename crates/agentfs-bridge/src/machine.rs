//! One request's machine (docs/library/bridge.md, "One request's states"):
//! [`step`] takes the request's state and one observation and gives the
//! next state and the actions its driver carries out, in order. Every
//! write an action asks for is a compare-and-swap or deduplicated by its
//! key, so a driver that restarts and steps again from what it reads
//! repeats nothing harmful. Also the order requests are submitted in
//! ([`next_to_submit`]) and the dedup by tip ([`already_queued`]).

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
    /// The approval rule judged.
    Rule(Result<(), RuleRefusal>),
    /// The rule judged again on the head, the reviews and the root's head
    /// read fresh, just before a submit.
    Fresh(Result<(), RuleRefusal>),
    /// Its tip was pushed to `inbox/<number>`.
    Submitted { number: PatchNumber, tip: CommitId },
    /// The Patches row's verdict for `number` at `tip`, with the `moved`
    /// holds in a row the chain shows (`crate::moved`).
    Verdict {
        number: PatchNumber,
        tip: CommitId,
        verdict: Verdict,
        moved_in_a_row: u32,
    },
    /// The rule failed after the submit.
    Withdraw(Trigger),
    /// The skip was answered, accepted or refused alike.
    SkipAnswered,
    /// The row read after a withdrawal: its verdict for the withdrawn tip,
    /// if any.
    Rows(Option<Verdict>),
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
    /// Judge the approval rule.
    JudgeRule,
    /// Read the head, the reviews and the root's head fresh, and judge the
    /// rule again.
    ReadFresh,
    /// Push the tip to the inbox at `slot`, unless a tip of the same id is
    /// already queued or judged (`already_queued`).
    Submit(Slot),
    /// Watch `rows/patches` for this patch's verdict.
    WatchRows,
    /// Withdraw: `--skip number --live`, leased on `tip`.
    Skip {
        number: PatchNumber,
        tip: CommitId,
    },
    /// Read `rows/patches` for `tip`'s verdict at `number`.
    ReadRows {
        number: PatchNumber,
        tip: CommitId,
    },
    /// Project the landed root onto the files branch, the request's
    /// approved head as its second parent.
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
/// with no action.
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
                        vec![Action::JudgeRule],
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
        Observation::Rule(result) => match (state, result) {
            (State::Validated { key, replace }, Ok(())) => (
                State::Approved {
                    key: *key,
                    replace: *replace,
                },
                vec![Action::ReadFresh],
            ),
            (State::Approved { key, replace }, Err(_)) => (
                State::Validated {
                    key: *key,
                    replace: *replace,
                },
                Vec::new(),
            ),
            _ => unchanged(),
        },
        Observation::Fresh(result) => match (state, result) {
            (State::Approved { replace, .. }, Ok(())) => {
                (state.clone(), vec![Action::Submit(slot(*replace))])
            }
            (State::Approved { key, replace }, Err(_)) => (
                State::Validated {
                    key: *key,
                    replace: *replace,
                },
                Vec::new(),
            ),
            _ => unchanged(),
        },
        Observation::Submitted { number, tip } => match state {
            State::Approved { key, .. } => (
                State::Queued {
                    number: *number,
                    tip: *tip,
                    key: *key,
                },
                vec![Action::WatchRows],
            ),
            _ => unchanged(),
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
        Observation::SkipAnswered => match state {
            State::Withdrawing { number, tip, .. } => (
                state.clone(),
                vec![Action::ReadRows {
                    number: *number,
                    tip: *tip,
                }],
            ),
            _ => unchanged(),
        },
        Observation::Rows(verdict) => match state {
            State::Withdrawing { trigger, .. } => match verdict {
                Some(Verdict::Landed { at }) => (
                    State::Reported(Outcome::LandedBeforeWithdrawal { at: *at }),
                    vec![
                        Action::ProjectMerged,
                        Action::Report(Outcome::LandedBeforeWithdrawal { at: *at }),
                    ],
                ),
                _ if *trigger == Trigger::Closed => (
                    State::Closed,
                    vec![Action::Report(Outcome::Withdrawn(Trigger::Closed))],
                ),
                _ => (
                    State::Published { replace: None },
                    vec![
                        Action::Report(Outcome::Withdrawn(*trigger)),
                        Action::Preview,
                    ],
                ),
            },
            _ => unchanged(),
        },
        Observation::Reported => match state {
            State::Landed { at, .. } => (State::Reported(Outcome::Landed { at: *at }), Vec::new()),
            _ => unchanged(),
        },
        Observation::Closed => match state {
            State::Queued { number, tip, .. } => withdraw(*number, *tip, Trigger::Closed),
            State::Withdrawing { .. } => unchanged(),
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
        },
        vec![Action::Skip { number, tip }],
    )
}

/// A queued patch's verdict: landed (projected and reported), `moved` (a
/// new preview on the new root, re-queued at the same number with no new
/// review while the rule holds), held for another reason (reported), or
/// consumed with nothing to land. `None` for a verdict judged again at
/// every run (waiting behind a barrier).
fn judged(
    number: PatchNumber,
    tip: CommitId,
    verdict: &Verdict,
    moved_in_a_row: u32,
) -> Option<(State, Vec<Action>)> {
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
        Verdict::Skipped | Verdict::Duplicate { .. } => (
            State::Reported(Outcome::NothingToLand),
            vec![Action::Report(Outcome::NothingToLand)],
        ),
        Verdict::Waiting { .. } => return None,
    })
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
            (validated(), vec![Action::JudgeRule])
        );
        let (state, actions) = step(&state, &Observation::Rule(Ok(())));
        assert_eq!(
            (state.clone(), actions),
            (approved(), vec![Action::ReadFresh])
        );
        let (state, actions) = step(&state, &Observation::Fresh(Ok(())));
        assert_eq!(
            (state.clone(), actions),
            (approved(), vec![Action::Submit(Slot::Next)])
        );
        let (state, actions) = step(
            &state,
            &Observation::Submitted {
                number: n(4),
                tip: tip(9),
            },
        );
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
            Refusal::TooLarge { paths: 1 },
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
        let refused = Observation::Rule(Err(RuleRefusal::NotApproved));
        assert_eq!(step(&validated(), &refused), (validated(), Vec::new()));
        assert_eq!(step(&approved(), &refused), (validated(), Vec::new()));
        assert_eq!(
            step(&approved(), &Observation::Rule(Ok(()))),
            (approved(), Vec::new())
        );
        let stale = Observation::Fresh(Err(RuleRefusal::NotAtHead));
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
        let (state, _) = step(&state, &Observation::Rule(Ok(())));
        let (_, actions) = step(&state, &Observation::Fresh(Ok(())));
        assert_eq!(actions, [Action::Submit(Slot::Replace(n(4)))]);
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
        for nothing in [Verdict::Skipped, Verdict::Duplicate { of: n(1) }] {
            let (state, actions) = step(&queued(), &verdict(nothing, 0));
            assert_eq!(state, State::Reported(Outcome::NothingToLand));
            assert_eq!(actions, [Action::Report(Outcome::NothingToLand)]);
        }
        let waiting = Verdict::Waiting { behind: n(1) };
        assert_eq!(
            step(&queued(), &verdict(waiting, 0)),
            (queued(), Vec::new())
        );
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
    fn a_withdrawal_skips_then_always_reads_the_row() {
        for trigger in [
            Trigger::HeadMoved,
            Trigger::Dismissed,
            Trigger::ChangesRequested,
            Trigger::Retargeted,
            Trigger::Closed,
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
            let (state, actions) = step(&state, &Observation::SkipAnswered);
            assert_eq!(state, withdrawing(trigger));
            assert_eq!(
                actions,
                [Action::ReadRows {
                    number: n(4),
                    tip: tip(9)
                }]
            );
            // Landed before the withdrawal: the landing stands, projected.
            let landed = Observation::Rows(Some(Verdict::Landed { at: tip(5) }));
            let (after, actions) = step(&state, &landed);
            assert_eq!(
                after,
                State::Reported(Outcome::LandedBeforeWithdrawal { at: tip(5) })
            );
            assert_eq!(
                actions,
                [
                    Action::ProjectMerged,
                    Action::Report(Outcome::LandedBeforeWithdrawal { at: tip(5) })
                ]
            );
            // Not landed: withdrawn; a closed request ends, any other is
            // previewed again.
            let (after, actions) = step(&state, &Observation::Rows(Some(Verdict::Skipped)));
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
            assert_eq!(step(&state, &Observation::Rows(None)).0, after);
        }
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
        // Withdrawing already: nothing more.
        let state = withdrawing(Trigger::Dismissed);
        assert_eq!(
            step(&state, &Observation::RequestMoved),
            (state.clone(), Vec::new())
        );
        assert_eq!(
            step(&state, &Observation::Closed),
            (state.clone(), Vec::new())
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
                State::Withdrawing { .. } => assert_eq!(after, state),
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
            (Observation::Rule(Ok(())), |s| {
                matches!(s, State::Validated { .. })
            }),
            (Observation::Fresh(Ok(())), |s| {
                matches!(s, State::Approved { .. })
            }),
            (
                Observation::Submitted {
                    number: n(4),
                    tip: tip(9),
                },
                |s| matches!(s, State::Approved { .. }),
            ),
            (verdict(Verdict::Landed { at: tip(5) }, 0), |s| {
                matches!(s, State::Queued { .. })
            }),
            (Observation::SkipAnswered, |s| {
                matches!(s, State::Withdrawing { .. })
            }),
            (Observation::Rows(None), |s| {
                matches!(s, State::Withdrawing { .. })
            }),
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
