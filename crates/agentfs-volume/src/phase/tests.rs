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

fn laying_out(line: Option<LineValue>, pending: Option<LineValue>) -> Phase {
    Phase::LayingOut {
        pod: pod(),
        line,
        pending,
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
        "laying out" => &[
            "published",
            "unpublished",
            "resumed",
            "read",
            "read none",
            "failed",
            "built",
            "fork ended",
        ],
        "laying out, take pending" | "laying out, stage pending" => PENDING,
        "laying out, take landed" => &[
            "published",
            "unpublished",
            "resumed",
            "judged line",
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
        "removing" => &["published", "unpublished", "resumed", "failed"],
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
            "absent" | "laying out" | "settled" | "fenced, closed, saved" | "removing"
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
        Some(Phase::Removing)
    );
    assert_eq!(
        run(Some(&built), PhaseEvent::Reached(false)).next,
        Some(fenced(false, false))
    );
}

#[test]
fn settled_goes_to_removing() {
    let landed = run(
        Some(&leaving(Some(p()), None)),
        PhaseEvent::Written(WriteOutcome::Landed {
            line: p(),
            diverged: 0,
        }),
    );
    assert_eq!(landed.next, Some(Phase::Removing));
    assert_eq!(landed.effects, vec![Effect::Remove]);
    let settled = Phase::Settled { line: Some(l()) };
    for event in [PhaseEvent::Evict, PhaseEvent::Resumed] {
        let stepped = run(Some(&settled), event);
        assert_eq!(stepped.next, Some(Phase::Removing));
        assert_eq!(stepped.effects, vec![Effect::Remove]);
    }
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
        if phase.pending().is_some() {
            assert_eq!(resumed.effects, vec![Effect::Judge], "{name}");
        } else if landed {
            assert_eq!(resumed.effects, vec![Effect::Confirm], "{name}");
        }
    }
    let settled = run(Some(&laying_out(None, None)), PhaseEvent::Resumed);
    assert_eq!(settled.next, Some(Phase::Removing));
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
/// serving, Unpublish, release, removal.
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
        &[Effect::Remove],
        None,
    );
    assert_eq!(walk(PhaseEvent::Unpublished, &[], None), Some(Answer::Ok));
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
