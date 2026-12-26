use agentfs_contracts::caps::{Minter, PublishCap};
use agentfs_contracts::phase::PhaseRecord;
use agentfs_contracts::replication::line::{LineCommit, LineState, encode};
use agentfs_contracts::replication::{BuiltPoint, Carried, CommitId};
use agentfs_contracts::volume::VolumeId;

use super::*;

fn label(text: &str) -> Label {
    Label::parse(text).unwrap()
}

fn value(n: u8) -> LineValue {
    let volume = VolumeId("3f1c2a4e-9b7d-4c1e-8a2f-6d5e4c3b2a10".parse().unwrap());
    let line = LineCommit::create(
        volume,
        Carried {
            at: BuiltPoint(1),
            root: CommitId::from_bytes([1; 20]),
            collisions: Vec::new(),
            rows: Vec::new(),
            verify: None,
            evidence: None,
        },
    );
    LineValue::decoded(CommitId::from_bytes([n; 20]), &encode(&line))
        .unwrap()
        .0
}

/// The last landed value.
fn l() -> LineValue {
    value(1)
}

/// The pending value.
fn p() -> LineValue {
    value(2)
}

fn pod() -> Label {
    label("pod-a")
}

#[allow(
    clippy::disallowed_methods,
    reason = "a test mints its own grants, as the host does"
)]
fn grant() -> TakeGrant {
    TakeGrant::attached(&PublishCap::mint(&Minter::new()), pod())
}

/// The line a kept cache settled at.
fn k() -> LineValue {
    value(5)
}

fn laying_out(line: Option<LineValue>, pending: Option<LineValue>) -> Phase {
    Phase::LayingOut {
        pod: pod(),
        line,
        pending,
        kept: None,
    }
}

/// A lay-out from the cache kept at [`k`].
fn reopening(line: Option<LineValue>, pending: Option<LineValue>) -> Phase {
    Phase::LayingOut {
        pod: pod(),
        line,
        pending,
        kept: Some(k()),
    }
}

fn serving(pending: Option<LineValue>) -> Phase {
    Phase::Serving {
        hold: pod(),
        line: l(),
        pending,
    }
}

fn leaving(pending: Option<LineValue>, blocked: Option<Blocked>) -> Phase {
    Phase::Leaving {
        hold: pod(),
        line: l(),
        pending,
        blocked,
    }
}

fn fenced(view_open: bool, saved: bool) -> Phase {
    Phase::Fenced {
        hold: pod(),
        view_open,
        saved,
    }
}

/// One sample of each phase kind and of each case its fields make, named.
fn phases() -> Vec<(&'static str, Option<Phase>)> {
    vec![
        ("absent", None),
        ("laying out", Some(laying_out(None, None))),
        (
            "laying out, take pending",
            Some(laying_out(None, Some(p()))),
        ),
        ("laying out, take landed", Some(laying_out(Some(l()), None))),
        ("laying out, kept", Some(reopening(None, None))),
        (
            "laying out, kept, take landed",
            Some(reopening(Some(l()), None)),
        ),
        (
            "laying out, stage pending",
            Some(laying_out(Some(l()), Some(p()))),
        ),
        ("serving", Some(serving(None))),
        ("serving, stage pending", Some(serving(Some(p())))),
        (
            "leaving, building",
            Some(leaving(None, Some(Blocked::Building))),
        ),
        ("leaving, built", Some(leaving(None, None))),
        (
            "leaving, forks live",
            Some(leaving(None, Some(Blocked::ForksLive))),
        ),
        ("leaving, release pending", Some(leaving(Some(p()), None))),
        ("settled", Some(Phase::Settled { line: Some(l()) })),
        ("fenced, open", Some(fenced(true, false))),
        ("fenced, open, saved", Some(fenced(true, true))),
        ("fenced, closed", Some(fenced(false, false))),
        ("fenced, closed, saved", Some(fenced(false, true))),
        ("removing", Some(Phase::Removing)),
    ]
}

/// One sample of each event kind and of each case its fields make, named.
fn events() -> Vec<(&'static str, PhaseEvent)> {
    let summary = LineSummary {
        value: l(),
        hold: None,
        state: LineState::Released,
    };
    vec![
        (
            "published",
            PhaseEvent::Published {
                pod: pod(),
                grant: grant(),
            },
        ),
        ("unpublished", PhaseEvent::Unpublished),
        ("resumed", PhaseEvent::Resumed),
        ("read", PhaseEvent::Read(Some(summary))),
        ("read none", PhaseEvent::Read(None)),
        (
            "written pending",
            PhaseEvent::Written(WriteOutcome::Landed {
                line: p(),
                diverged: 0,
            }),
        ),
        (
            "written other",
            PhaseEvent::Written(WriteOutcome::Landed {
                line: value(3),
                diverged: 0,
            }),
        ),
        ("judge next", PhaseEvent::Written(WriteOutcome::JudgeNext)),
        ("judged pending", PhaseEvent::Judged(Judgment::Landed(p()))),
        ("judged line", PhaseEvent::Judged(Judgment::Landed(l()))),
        ("not landed", PhaseEvent::Judged(Judgment::NotLanded)),
        ("behind", PhaseEvent::Judged(Judgment::Behind(value(7)))),
        (
            "overtaken",
            PhaseEvent::Judged(Judgment::Overtaken {
                by: Some(label("pod-b")),
            }),
        ),
        ("reached", PhaseEvent::Reached(true)),
        ("not reached", PhaseEvent::Reached(false)),
        ("failed", PhaseEvent::Failed(Blocked::HomeUnreachable)),
        ("laid out", PhaseEvent::LaidOut),
        ("patches run", PhaseEvent::PatchesRun),
        ("view opened", PhaseEvent::ViewOpened),
        ("view closed", PhaseEvent::ViewClosed),
        ("built", PhaseEvent::Built),
        ("fork ended", PhaseEvent::ForkEnded),
        ("saved", PhaseEvent::Saved),
        ("evict", PhaseEvent::Evict),
    ]
}

/// The events each phase sample decides; every other event is refused.
fn decided(phase: &str) -> &'static [&'static str] {
    const PENDING: &[&str] = &[
        "published",
        "unpublished",
        "resumed",
        "written pending",
        "judge next",
        "judged pending",
        "not landed",
        "behind",
        "overtaken",
        "failed",
        "built",
        "fork ended",
    ];
    const LEAVING: &[&str] = &[
        "published",
        "unpublished",
        "resumed",
        "judged line",
        "behind",
        "overtaken",
        "reached",
        "not reached",
        "failed",
        "built",
        "view closed",
        "fork ended",
    ];
    const FENCED: &[&str] = &[
        "published",
        "unpublished",
        "resumed",
        "built",
        "view closed",
        "saved",
        "failed",
        "fork ended",
    ];
    match phase {
        "absent" => &["published", "unpublished", "resumed"],
        "laying out" | "laying out, kept" => &[
            "published",
            "unpublished",
            "resumed",
            "read",
            "read none",
            "failed",
            "built",
            "fork ended",
            "evict",
        ],
        "laying out, take pending" | "laying out, stage pending" => PENDING,
        "laying out, take landed" | "laying out, kept, take landed" => &[
            "published",
            "unpublished",
            "resumed",
            "judged line",
            "behind",
            "overtaken",
            "failed",
            "built",
            "laid out",
            "patches run",
            "view opened",
            "fork ended",
        ],
        "serving" => &[
            "published",
            "unpublished",
            "resumed",
            "judged line",
            "behind",
            "overtaken",
            "failed",
            "built",
            "view opened",
            "fork ended",
        ],
        "serving, stage pending" => &[
            "published",
            "unpublished",
            "resumed",
            "written pending",
            "judge next",
            "judged pending",
            "not landed",
            "behind",
            "overtaken",
            "failed",
            "built",
            "view opened",
            "fork ended",
        ],
        "leaving, building" | "leaving, built" | "leaving, forks live" => LEAVING,
        "leaving, release pending" => &[
            "published",
            "unpublished",
            "resumed",
            "written pending",
            "judge next",
            "judged pending",
            "not landed",
            "behind",
            "overtaken",
            "failed",
            "built",
            "view closed",
            "fork ended",
        ],
        "settled" => &["published", "unpublished", "resumed", "evict"],
        "fenced, open" | "fenced, open, saved" | "fenced, closed" | "fenced, closed, saved" => {
            FENCED
        }
        "removing" => &["published", "unpublished", "resumed", "failed", "evict"],
        other => panic!("no table row for {other}"),
    }
}

fn run(now: Option<&Phase>, event: PhaseEvent) -> Stepped {
    step(now, event).unwrap()
}

#[test]
fn every_pair_is_decided() {
    for (phase_name, phase) in phases() {
        let decides = decided(phase_name);
        for (event_name, event) in events() {
            let result = step(phase.as_ref(), event.clone());
            if decides.contains(&event_name) {
                assert!(
                    result.is_ok(),
                    "{phase_name} on {event_name}: refused, {result:?}"
                );
            } else {
                assert_eq!(
                    result,
                    Err(Refused {
                        phase: phase.clone().map(Box::new),
                        event: Box::new(event),
                    }),
                    "{phase_name} on {event_name}: decided"
                );
            }
        }
    }
}

#[test]
fn unpublish_answer_is_the_table() {
    for (name, phase) in phases() {
        let answer = run(phase.as_ref(), PhaseEvent::Unpublished).answer;
        let ok = matches!(
            name,
            "absent"
                | "laying out"
                | "laying out, kept"
                | "settled"
                | "fenced, closed, saved"
                | "removing"
        );
        assert_eq!(answer == Some(Answer::Ok), ok, "{name}: {answer:?}");
        assert!(
            matches!(answer, Some(Answer::Ok | Answer::Aborted(_))),
            "{name}: {answer:?}"
        );
        // Every OK but a saved fence's agrees with the plugin's one rule; a
        // saved, closed fence answers OK as it goes to `Removing`.
        if name != "fenced, closed, saved" {
            let record = phase.clone().map(|phase| PhaseRecord {
                version: PhaseRecord::VERSION,
                volume: VolumeId(uuid::Uuid::nil()),
                phase,
                created: stamp(),
                changed: stamp(),
            });
            assert_eq!(PhaseRecord::settled(record.as_ref()), ok, "{name}");
        }
    }
}

fn stamp() -> agentfs_contracts::phase::PhaseStamp {
    agentfs_contracts::phase::PhaseStamp {
        at: agentfs_contracts::audit::UnixNanos(1),
        node: label("node-a"),
        pid: 1,
        by: agentfs_contracts::phase::Writer::Host,
    }
}

#[test]
fn laying_out_after_take_leaves() {
    let left = run(Some(&laying_out(Some(l()), None)), PhaseEvent::Unpublished);
    assert_eq!(left.next, Some(leaving(None, Some(Blocked::Building))));
    assert_eq!(left.effects, vec![Effect::CloseView]);
    assert_eq!(left.answer, Some(Answer::Aborted(Some(Blocked::Building))));
    // A take or a stage pending holds the cache until it resolves.
    for now in [
        laying_out(None, Some(p())),
        laying_out(Some(l()), Some(p())),
    ] {
        let held = run(Some(&now), PhaseEvent::Unpublished);
        assert_eq!(held.next, Some(now));
        assert_eq!(held.answer, Some(Answer::Aborted(None)));
        assert!(held.effects.is_empty());
    }
}

#[test]
fn overtaken_unbuilt_leaving_fences() {
    let unbuilt = leaving(None, Some(Blocked::Building));
    let judged = run(
        Some(&unbuilt),
        PhaseEvent::Judged(Judgment::Overtaken { by: None }),
    );
    assert_eq!(judged.next, Some(unbuilt.clone()));
    assert_eq!(judged.effects, vec![Effect::Reach]);
    let reached = run(Some(&unbuilt), PhaseEvent::Reached(true));
    assert_eq!(reached.next, Some(fenced(false, false)));
    assert_eq!(reached.effects, vec![Effect::SaveFenced]);
    // Built, the line reaching every tip settles; short of one, fences.
    let built = leaving(None, None);
    assert_eq!(
        run(Some(&built), PhaseEvent::Reached(true)).next,
        Some(Phase::Settled { line: Some(l()) })
    );
    assert_eq!(
        run(Some(&built), PhaseEvent::Reached(false)).next,
        Some(fenced(false, false))
    );
}

/// A settled cache is kept, at the release that settled it, and its host
/// ends; only an eviction removes it. Mutation: emit `Remove` at settle →
/// red.
#[test]
fn settled_keeps_the_cache() {
    let landed = run(
        Some(&leaving(Some(p()), None)),
        PhaseEvent::Written(WriteOutcome::Landed {
            line: p(),
            diverged: 0,
        }),
    );
    let settled = Phase::Settled { line: Some(p()) };
    assert_eq!(landed.next, Some(settled.clone()));
    assert_eq!(landed.effects, vec![Effect::Keep]);
    // A lay-out with no take settles kept as the cache it began from.
    let unpublished = run(Some(&reopening(None, None)), PhaseEvent::Unpublished);
    assert_eq!(unpublished.next, Some(Phase::Settled { line: Some(k()) }));
    assert_eq!(unpublished.effects, vec![Effect::Keep]);
    assert_eq!(unpublished.answer, Some(Answer::Ok));
    // A resumed host waits for its Publish; an Unpublish ends it; neither
    // removes anything.
    let resumed = run(Some(&settled), PhaseEvent::Resumed);
    assert_eq!(resumed.next, Some(settled.clone()));
    assert!(resumed.effects.is_empty());
    let unpublished = run(Some(&settled), PhaseEvent::Unpublished);
    assert_eq!(unpublished.next, Some(settled.clone()));
    assert_eq!(unpublished.effects, vec![Effect::Keep]);
    for now in [settled, laying_out(None, None), Phase::Removing] {
        let evicted = run(Some(&now), PhaseEvent::Evict);
        assert_eq!(evicted.next, Some(Phase::Removing), "{now:?}");
        assert_eq!(evicted.effects, vec![Effect::Remove], "{now:?}");
    }
    for (name, phase) in phases() {
        for (event_name, event) in events() {
            if let Ok(stepped) = step(phase.as_ref(), event) {
                assert!(
                    !stepped.effects.contains(&Effect::Remove)
                        || matches!(phase, Some(Phase::Fenced { .. } | Phase::Removing))
                        || event_name == "evict",
                    "{name} on {event_name}: removed with no eviction"
                );
            }
        }
    }
}

/// A Publish of a kept cache whose home's line is still the value it
/// settled at reopens it: the take lands, and the state area is served as
/// it is. Mutation: emit `LayOut` when the take's previous is `kept` → red.
#[test]
fn a_kept_cache_reopens_its_line() {
    let published = run(
        Some(&Phase::Settled { line: Some(k()) }),
        PhaseEvent::Published {
            pod: pod(),
            grant: grant(),
        },
    );
    assert_eq!(published.next, Some(reopening(None, None)));
    assert_eq!(published.effects, vec![Effect::Read]);
    let read = run(
        Some(&reopening(None, None)),
        PhaseEvent::Read(Some(LineSummary {
            value: k(),
            hold: None,
            state: LineState::Released,
        })),
    );
    assert_eq!(read.next, Some(reopening(None, None)));
    assert_eq!(read.effects, vec![Effect::Take, Effect::Send]);
    let landed = run(
        Some(&reopening(None, Some(p()))),
        PhaseEvent::Written(WriteOutcome::Landed {
            line: p(),
            diverged: 0,
        }),
    );
    assert_eq!(landed.next, Some(reopening(Some(p()), None)));
    assert_eq!(landed.effects, vec![Effect::Reopen]);
    let judged = run(
        Some(&reopening(None, Some(p()))),
        PhaseEvent::Judged(Judgment::Landed(p())),
    );
    assert_eq!(judged.effects, vec![Effect::Reopen]);
    // A restart reopens it again: nothing was laid out over it.
    let confirmed = run(
        Some(&reopening(Some(l()), None)),
        PhaseEvent::Judged(Judgment::Landed(l())),
    );
    assert_eq!(confirmed.effects, vec![Effect::Reopen]);
    assert_eq!(
        run(Some(&reopening(Some(l()), None)), PhaseEvent::LaidOut).effects,
        vec![Effect::RunPatches]
    );
}

/// A kept cache whose home's line moved since it settled (another node
/// served the volume) is laid out anew over its kept history: only the
/// difference is fetched. Mutation: emit `Reopen` when the line moved →
/// red.
#[test]
fn a_moved_line_lays_out_over_the_kept_history() {
    let read = run(
        Some(&reopening(None, None)),
        PhaseEvent::Read(Some(LineSummary {
            value: value(9),
            hold: None,
            state: LineState::Released,
        })),
    );
    assert_eq!(read.next, Some(laying_out(None, None)));
    assert_eq!(read.effects, vec![Effect::Take, Effect::Send]);
    let landed = run(
        Some(&laying_out(None, Some(p()))),
        PhaseEvent::Written(WriteOutcome::Landed {
            line: p(),
            diverged: 0,
        }),
    );
    assert_eq!(landed.effects, vec![Effect::FetchHistory, Effect::LayOut]);
    // Overtaken once a take landed: nothing laid out is kept whole.
    let overtaken = run(
        Some(&reopening(Some(l()), Some(p()))),
        PhaseEvent::Judged(Judgment::Overtaken { by: None }),
    );
    assert_eq!(overtaken.next, Some(Phase::Settled { line: None }));
    assert_eq!(overtaken.effects, vec![Effect::Keep]);
}

/// A restarted serving cache serves its views before the home answers: the
/// record proves its stage landed, so a home that is down holds no view. Its
/// confirm judges the line meanwhile; overtaken, the cache is fenced with its
/// view open and keeps recording under `fenced/`. Mutation: drop `OpenView`
/// from a resumed `Serving` → red.
#[test]
fn a_resumed_serving_cache_serves_at_once() {
    let resumed = run(Some(&serving(None)), PhaseEvent::Resumed);
    assert_eq!(resumed.next, Some(serving(None)));
    assert_eq!(resumed.effects, vec![Effect::OpenView, Effect::Confirm]);
    let resumed = run(Some(&serving(Some(p()))), PhaseEvent::Resumed);
    assert_eq!(resumed.effects, vec![Effect::OpenView, Effect::Judge]);
    let overtaken = run(
        Some(&serving(None)),
        PhaseEvent::Judged(Judgment::Overtaken {
            by: Some(label("pod-b")),
        }),
    );
    assert_eq!(overtaken.next, Some(fenced(true, false)));
    assert_eq!(overtaken.effects, vec![Effect::SaveFenced]);
}

#[test]
fn restart_never_takes() {
    for (name, phase) in phases() {
        let resumed = run(phase.as_ref(), PhaseEvent::Resumed);
        assert!(!resumed.effects.contains(&Effect::Take), "{name}");
        let Some(phase) = phase else { continue };
        let landed = matches!(
            phase,
            Phase::LayingOut { line: Some(_), .. } | Phase::Serving { .. } | Phase::Leaving { .. }
        );
        // A serving record proves its stage landed: its views open at once.
        let open: &[Effect] = if matches!(phase, Phase::Serving { .. }) {
            &[Effect::OpenView]
        } else {
            &[]
        };
        if phase.pending().is_some() {
            assert_eq!(resumed.effects, [open, &[Effect::Judge]].concat(), "{name}");
        } else if landed {
            assert_eq!(
                resumed.effects,
                [open, &[Effect::Confirm]].concat(),
                "{name}"
            );
        }
    }
    let settled = run(Some(&laying_out(None, None)), PhaseEvent::Resumed);
    assert_eq!(settled.next, Some(Phase::Settled { line: None }));
    assert_eq!(settled.effects, vec![Effect::Keep]);
}

#[test]
fn removing_only_from_settled_or_saved_fence() {
    for (name, phase) in phases() {
        let Some(Phase::Fenced { view_open, .. }) = phase else {
            continue;
        };
        for (event_name, event) in events() {
            if let Ok(stepped) = step(phase.as_ref(), event)
                && stepped.next == Some(Phase::Removing)
            {
                assert!(
                    !view_open,
                    "{name} on {event_name}: removed with its view open"
                );
            }
        }
    }
    assert_eq!(
        run(Some(&fenced(true, false)), PhaseEvent::Saved).next,
        Some(fenced(true, true))
    );
    let closed = run(Some(&fenced(false, false)), PhaseEvent::Saved);
    assert_eq!(closed.next, Some(Phase::Removing));
    assert_eq!(closed.effects, vec![Effect::Remove]);
}

#[test]
fn publish_while_leaving_waits() {
    for blocked in [
        None,
        Some(Blocked::Building),
        Some(Blocked::HomeUnreachable),
    ] {
        let now = leaving(None, blocked);
        let stepped = run(
            Some(&now),
            PhaseEvent::Published {
                pod: label("pod-b"),
                grant: grant(),
            },
        );
        assert_eq!(stepped.next, Some(now));
        assert!(stepped.effects.is_empty());
        assert_eq!(stepped.answer, Some(Answer::Unavailable(blocked)));
    }
}

/// A volume's whole stay on one node: Publish, take, lay-out, stage,
/// serving, Unpublish, release, kept; then a Publish that reopens it.
#[test]
fn a_cache_walks_from_publish_to_removal() {
    let mut now: Option<Phase> = None;
    let mut walk = |event: PhaseEvent, effects: &[Effect], recorded: Option<Phase>| {
        let stepped = run(now.as_ref(), event);
        assert_eq!(stepped.effects, effects);
        // The host records a prepared write's pending itself.
        now = recorded.or(stepped.next);
        stepped.answer
    };
    let answer = walk(
        PhaseEvent::Published {
            pod: pod(),
            grant: grant(),
        },
        &[Effect::Read],
        None,
    );
    assert_eq!(answer, Some(Answer::Unavailable(None)));
    let summary = LineSummary {
        value: value(9),
        hold: None,
        state: LineState::Released,
    };
    walk(
        PhaseEvent::Read(Some(summary)),
        &[Effect::Take, Effect::Send],
        Some(laying_out(None, Some(l()))),
    );
    walk(
        PhaseEvent::Written(WriteOutcome::Landed {
            line: l(),
            diverged: 0,
        }),
        &[Effect::FetchHistory, Effect::LayOut],
        None,
    );
    walk(PhaseEvent::LaidOut, &[Effect::RunPatches], None);
    walk(
        PhaseEvent::PatchesRun,
        &[Effect::Stage, Effect::Send],
        Some(laying_out(Some(l()), Some(p()))),
    );
    walk(
        PhaseEvent::Written(WriteOutcome::Landed {
            line: p(),
            diverged: 0,
        }),
        &[Effect::OpenView],
        None,
    );
    walk(PhaseEvent::ViewOpened, &[], None);
    let answer = walk(
        PhaseEvent::Published {
            pod: pod(),
            grant: grant(),
        },
        &[],
        None,
    );
    assert_eq!(answer, Some(Answer::Ok));
    let answer = walk(PhaseEvent::Unpublished, &[Effect::CloseView], None);
    assert_eq!(answer, Some(Answer::Aborted(Some(Blocked::Building))));
    walk(PhaseEvent::ViewClosed, &[], None);
    walk(
        PhaseEvent::Built,
        &[Effect::Release, Effect::Send],
        Some(Phase::Leaving {
            hold: pod(),
            line: p(),
            pending: Some(value(4)),
            blocked: None,
        }),
    );
    walk(
        PhaseEvent::Written(WriteOutcome::Landed {
            line: value(4),
            diverged: 0,
        }),
        &[Effect::Keep],
        None,
    );
    assert_eq!(
        walk(PhaseEvent::Unpublished, &[Effect::Keep], None),
        Some(Answer::Ok)
    );
    let answer = walk(
        PhaseEvent::Published {
            pod: pod(),
            grant: grant(),
        },
        &[Effect::Read],
        None,
    );
    assert_eq!(answer, Some(Answer::Unavailable(None)));
    let summary = LineSummary {
        value: value(4),
        hold: None,
        state: LineState::Released,
    };
    walk(
        PhaseEvent::Read(Some(summary)),
        &[Effect::Take, Effect::Send],
        Some(Phase::LayingOut {
            pod: pod(),
            line: None,
            pending: Some(value(6)),
            kept: Some(value(4)),
        }),
    );
    walk(
        PhaseEvent::Written(WriteOutcome::Landed {
            line: value(6),
            diverged: 0,
        }),
        &[Effect::Reopen],
        None,
    );
    walk(PhaseEvent::LaidOut, &[Effect::RunPatches], None);
}

/// A line that is an older value of the cache's own hold is where it goes
/// on, never a takeover: its pending is dropped, and it stages, or releases,
/// again from that value. Mutation: fence, or keep the pending → red.
#[test]
fn a_home_that_lost_writes_is_sent_them_again() {
    let older = value(7);
    let behind = |now: Phase| run(Some(&now), PhaseEvent::Judged(Judgment::Behind(older)));
    for pending in [None, Some(p())] {
        let stepped = behind(serving(pending));
        assert_eq!(
            stepped.next,
            Some(Phase::Serving {
                hold: pod(),
                line: older,
                pending: None
            })
        );
        assert_eq!(
            stepped.effects,
            vec![Effect::OpenView, Effect::Stage, Effect::Send]
        );
    }
    let left = |blocked| {
        Some(Phase::Leaving {
            hold: pod(),
            line: older,
            pending: None,
            blocked,
        })
    };
    // A stop settles only on a release that landed.
    for (now, blocked) in [
        (leaving(Some(p()), None), None),
        (leaving(None, None), None),
        (leaving(None, Some(Blocked::ForksLive)), None),
    ] {
        let stepped = behind(now);
        assert_eq!(stepped.next, left(blocked));
        assert_eq!(stepped.effects, vec![Effect::Release, Effect::Send]);
    }
    let building = behind(leaving(None, Some(Blocked::Building)));
    assert_eq!(building.next, left(Some(Blocked::Building)));
    assert_eq!(building.effects, vec![Effect::CloseView]);
    // A lay-out goes on from the value: its stage again, or laid out again.
    let staged = behind(laying_out(Some(l()), Some(p())));
    assert_eq!(staged.next, Some(laying_out(Some(older), None)));
    assert_eq!(staged.effects, vec![Effect::Stage, Effect::Send]);
    let laid = behind(laying_out(Some(l()), None));
    assert_eq!(laid.next, Some(laying_out(Some(older), None)));
    assert_eq!(laid.effects, vec![Effect::FetchHistory, Effect::LayOut]);
    assert_eq!(
        behind(reopening(Some(l()), None)).effects,
        vec![Effect::Reopen]
    );
    // No take landed: nothing was served, and the next Publish reads again.
    assert_eq!(
        behind(laying_out(None, Some(p()))).next,
        Some(Phase::Settled { line: None })
    );
}

/// A fork's end while a cache lays out (a settle after a take, a `fork
/// end`) changes nothing: the host feeds it after any call that may end a
/// fork, before the cache serves too.
#[test]
fn fork_ended_while_laying_out_stays() {
    for (name, phase) in phases() {
        if !name.starts_with("laying out") {
            continue;
        }
        let stepped = run(phase.as_ref(), PhaseEvent::ForkEnded);
        assert_eq!(stepped.next, phase, "{name}");
        assert!(stepped.effects.is_empty(), "{name}");
        assert_eq!(stepped.answer, None, "{name}");
    }
}
