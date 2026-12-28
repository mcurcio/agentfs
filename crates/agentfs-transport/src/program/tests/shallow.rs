//! Which pushes read the kept repository's shallow marks: only one whose
//! history is not all on this side.

use agentfs_contracts::name::{Label, VolumeName};
use agentfs_contracts::replication::{BuiltPoint, Carried, CarriedRef};
use agentfs_contracts::volume::VolumeId;

use super::*;

fn prefix() -> Prefix {
    Prefix::of(&VolumeName::parse("vol").unwrap())
}

fn hold(name: &str) -> Label {
    Label::parse(name).unwrap()
}

fn volume() -> VolumeId {
    VolumeId(uuid::Uuid::from_u128(7))
}

fn tips(root: CommitId) -> Carried {
    Carried {
        at: BuiltPoint(1),
        root,
        collisions: Vec::new(),
        rows: Vec::new(),
        verify: None,
        evidence: None,
    }
}

/// B reads A's take of the line at depth 1, so the created line before it is
/// missing here. In turn, B pushes:
/// - a commit of its own, whole here: the marks are passed over, so git
///   reads the commit-graph;
/// - its take of the line: the marks are read. The push before it left them,
///   and without them git could not walk past A's take;
/// - a line of its own tips over that take. It sends nothing that is missing
///   but replaces a value whose history is, so it would read the marks; once
///   the full history is fetched it passes over them.
///
/// No push edits a mark. Mutations: pass over no mark, or always → red; ask
/// of the sent commits alone → red; drop the marks once passed over → red.
#[test]
fn a_push_reads_the_marks_only_without_its_history() {
    let home = TestHome::new().unwrap();
    let (a_node, b_node) = (Node::new(), Node::new());
    let mut a = a_node.open(&home.url());
    let root = a_commit(&a, "root");
    let made = a
        .write_line(&LineCommit::create(volume(), tips(root)))
        .unwrap();
    let sent = a.push(&[RefUpdate::line(&prefix(), &made, None)], true);
    assert_eq!(sent, Ok(Pushed::Landed));
    let take = LineCommit::take(volume(), hold("pod-a"), made, None, tips(root));
    let a_take = a.write_line(&take).unwrap();
    let sent = a.push(&[RefUpdate::line(&prefix(), &a_take, Some(&made))], true);
    assert_eq!(sent, Ok(Pushed::Landed));

    let mut b = b_node.open(&home.url());
    let log = b_node.dir.path().join("pushes");
    let wrapper = b_node.dir.path().join("git");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nif [ \"$1\" = push ]; then echo \"${{GIT_SHALLOW_FILE-read}}\" >> {}; fi\nexec {} \"$@\"\n",
            shell_quoted(&log),
            shell_quoted(&b.git),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    b.git = wrapper;
    let last = || {
        let log = std::fs::read_to_string(&log).unwrap();
        log.lines().last().unwrap().to_owned()
    };

    b.fetch(&[prefix().line()], Depth::One).unwrap();
    let marks = b.kept.join("shallow");
    let marked = std::fs::read_to_string(&marks).unwrap();
    assert_eq!(marked, format!("{a_take}\n"));

    let own = a_commit(&b, "own");
    let save = prefix().diverged(CarriedRef::Root, own);
    assert_eq!(
        b.push(&[RefUpdate::forward(save, own)], true),
        Ok(Pushed::Landed)
    );
    assert_eq!(last(), "", "its history is here");

    let take = LineCommit::take(
        volume(),
        hold("pod-b"),
        a_take,
        Some(hold("pod-a")),
        tips(root),
    );
    let b_take = b.write_line(&take).unwrap();
    let sent = b.push(&[RefUpdate::line(&prefix(), &b_take, Some(&a_take))], true);
    assert_eq!(sent, Ok(Pushed::Landed));
    assert_eq!(last(), "read", "what it takes is not here");

    let stage = LineCommit::stage(volume(), hold("pod-b"), b_take, tips(own));
    let next = b.write_line(&stage).unwrap();
    let update = [RefUpdate::line(&prefix(), &next, Some(&b_take))];
    assert!(!b.history_held(&update), "what it replaces is not here");

    b.fetch(&[prefix().line()], Depth::Full).unwrap();
    assert_eq!(b.push(&update, true), Ok(Pushed::Landed));
    assert_eq!(last(), "", "the history is fetched");
    assert_eq!(std::fs::read_to_string(&marks).unwrap(), marked);
}

/// B reads the line A released, at depth 1, so it is marked. The home loses
/// that release and goes back to A's take, which B reads too; B holds the
/// release's history by then, but not that of the take. B sends the release
/// again, the same commit: its own mark is left out, or the home refuses it
/// (`shallow update not allowed`), and the take's is read, or git cannot
/// walk it. Mutations: read every mark, or none, in place of the ones left →
/// red.
#[test]
fn a_line_the_home_lost_goes_again_without_its_own_mark() {
    let home = TestHome::new().unwrap();
    let (a_node, b_node) = (Node::new(), Node::new());
    let mut a = a_node.open(&home.url());
    let root = a_commit(&a, "root");
    let made = a
        .write_line(&LineCommit::create(volume(), tips(root)))
        .unwrap();
    let take = LineCommit::take(volume(), hold("pod-a"), made, None, tips(root));
    let a_take = a.write_line(&take).unwrap();
    let release = LineCommit::release(volume(), hold("pod-a"), a_take, tips(root));
    let released = a.write_line(&release).unwrap();
    for (line, was) in [(made, None), (a_take, Some(made)), (released, Some(a_take))] {
        let sent = a.push(&[RefUpdate::line(&prefix(), &line, was.as_ref())], true);
        assert_eq!(sent, Ok(Pushed::Landed));
    }

    let mut b = b_node.open(&home.url());
    b.fetch(&[prefix().line()], Depth::One).unwrap();
    b.fetch(&[prefix().line()], Depth::Full).unwrap();
    home.operator_write(prefix().line().as_str(), &a_take.to_string())
        .unwrap();
    b.fetch(&[prefix().line()], Depth::One).unwrap();
    let update = [RefUpdate::line(&prefix(), &released, Some(&a_take))];
    assert_eq!(b.push(&update, true), Ok(Pushed::Landed));
    let marks = std::fs::read_to_string(b.kept.join("shallow")).unwrap();
    assert_eq!(marks.lines().count(), 2, "no push edits a mark");
}

/// B takes the line A released and reads its own take back, so it is marked;
/// the home loses the take, and B takes again within the second: the same
/// commit, whose history was never here. Its mark is left out, since the
/// release's own mark ends the walk, and that one is read. Mutation: leave
/// out only marks on commits whose whole history is here → red.
#[test]
fn a_take_the_home_lost_goes_again_without_its_own_mark() {
    let home = TestHome::new().unwrap();
    let (a_node, b_node) = (Node::new(), Node::new());
    let mut a = a_node.open(&home.url());
    let root = a_commit(&a, "root");
    let made = a
        .write_line(&LineCommit::create(volume(), tips(root)))
        .unwrap();
    let release = LineCommit::release(volume(), hold("pod-a"), made, tips(root));
    let released = a.write_line(&release).unwrap();
    for (line, was) in [(made, None), (released, Some(made))] {
        let sent = a.push(&[RefUpdate::line(&prefix(), &line, was.as_ref())], true);
        assert_eq!(sent, Ok(Pushed::Landed));
    }

    let mut b = b_node.open(&home.url());
    b.fetch(&[prefix().line()], Depth::One).unwrap();
    let take = LineCommit::take(volume(), hold("pod-b"), released, None, tips(root));
    let take = b.write_line(&take).unwrap();
    let update = [RefUpdate::line(&prefix(), &take, Some(&released))];
    assert_eq!(b.push(&update, true), Ok(Pushed::Landed));
    b.fetch(&[prefix().line()], Depth::One).unwrap();
    let marks = std::fs::read_to_string(b.kept.join("shallow")).unwrap();
    assert!(marks.contains(&take.to_string()), "it was read back");
    home.operator_write(prefix().line().as_str(), &released.to_string())
        .unwrap();
    b.fetch(&[prefix().line()], Depth::One).unwrap();
    assert_eq!(b.push(&update, true), Ok(Pushed::Landed));
}
