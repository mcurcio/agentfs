use super::*;

fn commit(n: u8) -> CommitId {
    CommitId::from_bytes([n; 20])
}

fn label(text: &str) -> Label {
    Label::parse(text).unwrap()
}

fn volume() -> VolumeId {
    VolumeId("3f1c2a4e-9b7d-4c1e-8a2f-6d5e4c3b2a10".parse().unwrap())
}

fn tips() -> Carried {
    Carried {
        at: BuiltPoint(42),
        root: commit(1),
        collisions: vec![(TreeId::Fork(3), commit(7)), (TreeId::Root, commit(8))],
        rows: vec![
            (RowRef::Volume, commit(2)),
            (RowRef::Trees(ForkId(3)), commit(3)),
            (RowRef::Clients(TreeId::Fork(3)), commit(4)),
            (RowRef::Clients(TreeId::Root), commit(1)),
            (RowRef::Patches, commit(5)),
        ],
        verify: Some(commit(6)),
        evidence: None,
    }
}

fn every_kind() -> Vec<LineCommit> {
    let previous = LineValue(commit(9));
    vec![
        LineCommit::create(volume(), tips()),
        LineCommit::take(volume(), label("pod-b"), previous, None, tips()),
        LineCommit::take(
            volume(),
            label("pod-b"),
            previous,
            Some(label("pod-a")),
            tips(),
        ),
        LineCommit::stage(volume(), label("pod-b"), previous, tips()),
        LineCommit::release(volume(), label("pod-b"), previous, tips()),
    ]
}

/// Every kind decodes to what was encoded, every tip in its order.
/// Mutation: drop the `from` trailer from `encode` → the take from pod-a
/// decodes with no `from`, red.
#[test]
fn codec_round_trips_every_kind() {
    for line in every_kind() {
        let message = encode(&line);
        assert_eq!(decode(&message), Ok(line.clone()), "{message}");
    }
}

/// The wire form, pinned: a reader outside this crate (the chart's
/// `pre-receive`) reads these trailers.
#[test]
fn the_message_is_pinned() {
    let line = LineCommit::stage(
        volume(),
        label("pod-b"),
        LineValue(commit(9)),
        Carried {
            at: BuiltPoint(7),
            root: commit(1),
            collisions: vec![(TreeId::Fork(3), commit(7))],
            rows: vec![(RowRef::Volume, commit(2))],
            verify: None,
            evidence: Some(commit(6)),
        },
    );
    let (c1, c2, c6, c7, c9) = (commit(1), commit(2), commit(6), commit(7), commit(9));
    assert_eq!(
        encode(&line),
        format!(
            "agentfs line stage\n\n\
             Agentfs-Volume-Id: 3f1c2a4e-9b7d-4c1e-8a2f-6d5e4c3b2a10\n\
             Agentfs-Line-Kind: stage\n\
             Agentfs-Line-State: held\n\
             Agentfs-Line-Hold: pod-b\n\
             Agentfs-Line-Previous: {c9}\n\
             Agentfs-Line-Built: 7\n\
             Agentfs-Line-Tip: root {c1}\n\
             Agentfs-Line-Tip: rows/volume {c2}\n\
             Agentfs-Line-Tip: collisions/fork/3/{c7} {c7}\n\
             Agentfs-Line-Tip: verify-evidence {c6}\n"
        )
    );
}

/// A take's one parent is the value it replaced, so it can be built from a
/// line read at depth 1; every other kind's parents are its tips, each once.
/// Mutation: return the tips for a take too → red.
#[test]
fn a_takes_one_parent_is_its_previous() {
    let [create, take, _, stage, release] = every_kind().try_into().unwrap();
    assert_eq!(parents(&take), vec![commit(9)]);
    let tips = vec![
        commit(1),
        commit(2),
        commit(3),
        commit(4),
        commit(5),
        commit(7),
        commit(8),
        commit(6),
    ];
    for line in [create, stage, release] {
        assert_eq!(parents(&line), tips, "{:?}", line.kind());
    }
}

/// The state, hold, previous value and `from` must agree with the kind.
/// Mutation: skip the state check in `Fields::line` → the first case
/// decodes, red.
#[test]
fn decode_refuses_what_disagrees_with_the_kind() {
    let take = encode(&every_kind()[2]);
    let create = encode(&every_kind()[0]);
    let stage = encode(&every_kind()[3]);
    let hold = "Agentfs-Line-Hold: pod-b\n";
    for (why, message) in [
        (
            "released take",
            take.replace("State: held", "State: released"),
        ),
        ("take without a hold", take.replace(hold, "")),
        (
            "create with a hold",
            create.replace("Kind: create\n", &format!("Kind: create\n{hold}")),
        ),
        (
            "stage with a from",
            stage.replace(hold, &format!("{hold}Agentfs-Line-From: pod-a\n")),
        ),
        (
            "kind unlike the subject",
            stage.replace("Kind: stage", "Kind: take"),
        ),
    ] {
        assert!(decode(&message).is_err(), "{why} decoded:\n{message}");
    }
}

/// Anything not written by `encode` is refused.
#[test]
fn decode_refuses_what_encode_never_writes() {
    let good = encode(&every_kind()[3]);
    let root = format!("Agentfs-Line-Tip: root {}\n", commit(1));
    for (why, message) in [
        (
            "another subject",
            good.replace("agentfs line", "agentfs holder"),
        ),
        ("no blank line", good.replacen("\n\n", "\n", 1)),
        ("unknown trailer", format!("{good}Agentfs-Line-Other: x\n")),
        ("repeated tip", format!("{good}{root}")),
        ("no root", good.replace(&root, "")),
        ("bad commit", good.replace(&commit(1).to_string(), "xyz")),
        ("bad row", good.replace("rows/volume", "rows/nothing")),
        (
            "collision naming another commit",
            good.replace(
                &format!("{} {}", commit(7), commit(7)),
                &format!("{} {}", commit(7), commit(1)),
            ),
        ),
    ] {
        assert!(decode(&message).is_err(), "{why} decoded:\n{message}");
    }
}

/// A value is made from a decoded message and serialises as its commit.
#[test]
fn a_value_is_its_commit() {
    let line = &every_kind()[3];
    let (value, decoded) = LineValue::decoded(commit(5), &encode(line)).unwrap();
    assert_eq!((value.commit(), &decoded), (commit(5), line));
    assert!(LineValue::decoded(commit(5), "agentfs holder\n\n").is_err());
    assert_eq!(
        serde_json::to_string(&value).unwrap(),
        format!("\"{}\"", commit(5))
    );
}
