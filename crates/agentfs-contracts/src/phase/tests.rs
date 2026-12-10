use std::cell::RefCell;

use super::*;
use crate::remote::LocalFailure;
use crate::replication::line::{LineCommit, encode};
use crate::replication::{BuiltPoint, Carried, CommitId};

fn label(text: &str) -> Label {
    Label::parse(text).unwrap()
}

fn volume() -> VolumeId {
    VolumeId("3f1c2a4e-9b7d-4c1e-8a2f-6d5e4c3b2a10".parse().unwrap())
}

fn line() -> LineCommit {
    LineCommit::create(
        volume(),
        Carried {
            at: BuiltPoint(1),
            root: CommitId::from_bytes([1; 20]),
            collisions: Vec::new(),
            rows: Vec::new(),
            verify: None,
            evidence: None,
        },
    )
}

fn value(n: u8) -> LineValue {
    LineValue::decoded(CommitId::from_bytes([n; 20]), &encode(&line()))
        .unwrap()
        .0
}

fn stamp() -> PhaseStamp {
    PhaseStamp {
        at: UnixNanos(5),
        node: label("node-a"),
        pid: 7,
        by: Writer::Host,
    }
}

fn record(phase: Phase) -> PhaseRecord {
    PhaseRecord {
        version: PhaseRecord::VERSION,
        volume: volume(),
        phase,
        created: stamp(),
        changed: stamp(),
    }
}

/// The NodeUnpublish table's OK row, and nothing else. Mutation: count a
/// `LayingOut` whose take landed as settled (drop `line.is_none()`) → red.
#[test]
fn settled_follows_the_unpublish_table() {
    let (pod, v) = (label("pod-b"), value(3));
    let cases = [
        (None, true),
        (Some(Phase::Settled { line: None }), true),
        (Some(Phase::Settled { line: Some(v) }), true),
        (Some(Phase::Removing), true),
        (
            Some(Phase::LayingOut {
                pod: pod.clone(),
                line: None,
                pending: None,
                kept: None,
            }),
            true,
        ),
        (
            Some(Phase::LayingOut {
                pod: pod.clone(),
                line: None,
                pending: Some(v),
                kept: None,
            }),
            false,
        ),
        (
            Some(Phase::LayingOut {
                pod: pod.clone(),
                line: Some(v),
                pending: None,
                kept: None,
            }),
            false,
        ),
        (
            Some(Phase::Serving {
                hold: pod.clone(),
                line: v,
                pending: None,
            }),
            false,
        ),
        (
            Some(Phase::Leaving {
                hold: pod.clone(),
                line: v,
                pending: None,
                blocked: None,
            }),
            false,
        ),
        (
            Some(Phase::Fenced {
                hold: pod.clone(),
                view_open: false,
                saved: true,
            }),
            false,
        ),
    ];
    for (phase, settled) in cases {
        let record = phase.clone().map(record);
        assert_eq!(PhaseRecord::settled(record.as_ref()), settled, "{phase:?}");
    }
}

/// `phase.json`'s form, pinned: the plugin and a restarted host read it.
#[test]
fn the_record_is_pinned() {
    let v = value(3);
    let leaving = record(Phase::Leaving {
        hold: label("pod-b"),
        line: v,
        pending: None,
        blocked: Some(Blocked::HomeUnreachable),
    });
    let text = serde_json::to_string(&leaving).unwrap();
    let stamp = r#"{"at":5,"node":"node-a","pid":7,"by":"host"}"#;
    assert_eq!(
        text,
        format!(
            r#"{{"version":1,"volume":"3f1c2a4e-9b7d-4c1e-8a2f-6d5e4c3b2a10","phase":{{"kind":"leaving","hold":"pod-b","line":"{v}","pending":null,"blocked":"home_unreachable"}},"created":{stamp},"changed":{stamp}}}"#
        )
    );
    assert_eq!(serde_json::from_str::<PhaseRecord>(&text).unwrap(), leaving);
    assert!(
        serde_json::from_str::<PhaseRecord>(&text.replace(r#""pid""#, r#""other":1,"pid""#))
            .is_err()
    );
    // A lay-out from a kept cache names the line it settled at; a record
    // written before `kept` existed reads as none.
    let (k, p) = (value(4), value(5));
    let reopening = record(Phase::LayingOut {
        pod: label("pod-b"),
        line: None,
        pending: Some(p),
        kept: Some(k),
    });
    let text = serde_json::to_string(&reopening).unwrap();
    assert_eq!(
        text,
        format!(
            r#"{{"version":1,"volume":"3f1c2a4e-9b7d-4c1e-8a2f-6d5e4c3b2a10","phase":{{"kind":"laying_out","pod":"pod-b","line":null,"pending":"{p}","kept":"{k}"}},"created":{stamp},"changed":{stamp}}}"#
        )
    );
    assert_eq!(
        serde_json::from_str::<PhaseRecord>(&text).unwrap(),
        reopening
    );
    let before = text.replace(&format!(r#","kept":"{k}""#), "");
    let Phase::LayingOut { kept, .. } = serde_json::from_str::<PhaseRecord>(&before).unwrap().phase
    else {
        panic!("{before}");
    };
    assert_eq!(kept, None);
}

/// An in-memory store and kept repository.
#[derive(Default)]
struct Memory {
    record: RefCell<Option<PhaseRecord>>,
}

impl PhaseStore for Memory {
    type Lock = ();

    fn read(&self) -> Result<Option<PhaseRecord>, StoreError> {
        Ok(self.record.borrow().clone())
    }

    fn write(&mut self, phase: Phase, _: Writer, (): &()) -> Result<PhaseRecord, StoreError> {
        let written = record(phase);
        *self.record.borrow_mut() = Some(written.clone());
        Ok(written)
    }
}

struct Objects;

impl LineObjects for Objects {
    fn write_line(&mut self, _: &LineCommit) -> Result<LineValue, LocalFailure> {
        unreachable!("not written here")
    }

    fn read_line(&mut self, at: CommitId) -> Result<(LineValue, LineCommit), LineReadError> {
        Ok(LineValue::decoded(at, &encode(&line()))?)
    }

    fn reaches(&mut self, _: CommitId, _: CommitId) -> Result<bool, LocalFailure> {
        unreachable!("not asked here")
    }

    fn owner(&mut self, _: CommitId) -> Result<crate::replication::TipOwner, LocalFailure> {
        unreachable!("not asked here")
    }
}

/// A pending line is recorded only by a phase that holds it, and a
/// restarted host reads it back. Mutation: drop the check in `record` → the
/// first `record` writes, red.
#[test]
fn a_pending_line_is_recorded_only_with_its_phase() {
    let mut store = Memory::default();
    let pending = PendingLine {
        line: line(),
        value: value(4),
    };
    let pod = label("pod-b");
    let without = Phase::LayingOut {
        pod: pod.clone(),
        line: None,
        pending: Some(value(5)),
        kept: None,
    };
    assert_eq!(
        store.record(without, pending.clone(), &()),
        Err(StoreError::NotPending)
    );
    assert_eq!(store.read(), Ok(None));
    assert_eq!(store.recorded(&mut Objects), Ok(None));

    let with = Phase::LayingOut {
        pod,
        line: None,
        pending: Some(value(4)),
        kept: None,
    };
    let recorded = store.record(with, pending.clone(), &()).unwrap();
    assert_eq!(recorded.get(), &pending);
    assert_eq!(
        store
            .recorded(&mut Objects)
            .unwrap()
            .map(Recorded::into_inner),
        Some(pending)
    );
}
