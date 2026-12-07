//! The mirror over a scripted `Remote`: every arm of `offer`, `finish` and
//! `wait`, the owner memo, the backoff's reset and `changed`.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use agentfs_contracts::TreeId;
use agentfs_contracts::name::VolumeName;
use agentfs_contracts::replication::RowRef;

use super::*;

/// What the fake remote was asked, and what it answers next.
#[derive(Default)]
struct Script {
    pushes: Vec<Vec<RefPush>>,
    owner_reads: Vec<(RemoteRef, CommitId)>,
    answers: VecDeque<Result<PushReport, RemoteError>>,
    owners: Vec<(CommitId, TipOwner)>,
}

#[derive(Clone, Default)]
struct Fake(Rc<RefCell<Script>>);

impl Fake {
    fn answer(&self, answer: Result<PushReport, RemoteError>) {
        self.0.borrow_mut().answers.push_back(answer);
    }

    fn pushes(&self) -> Vec<Vec<RefPush>> {
        self.0.borrow().pushes.clone()
    }
}

impl Remote for Fake {
    fn push(&mut self, pushes: &[RefPush]) -> Result<PushReport, RemoteError> {
        let mut script = self.0.borrow_mut();
        script.pushes.push(pushes.to_vec());
        script.answers.pop_front().unwrap_or_else(|| {
            Ok(PushReport::Sent(
                pushes
                    .iter()
                    .map(|p| (p.name.clone(), Applied::Created))
                    .collect(),
            ))
        })
    }

    fn owner_of(&mut self, at: &RemoteRef, tip: CommitId) -> Result<TipOwner, RemoteError> {
        let mut script = self.0.borrow_mut();
        script.owner_reads.push((at.clone(), tip));
        Ok(script
            .owners
            .iter()
            .find(|(c, _)| *c == tip)
            .map_or(TipOwner::Unmarked, |(_, o)| *o))
    }
}

const SCHEDULE: RetrySchedule = RetrySchedule {
    base: Duration::from_millis(50),
    cap: Duration::from_millis(200),
};

fn commit(n: u8) -> CommitId {
    CommitId::from_bytes([n; 20])
}

fn volume_id(n: u128) -> VolumeId {
    VolumeId(uuid::Uuid::from_u128(n))
}

fn identity() -> VolumeIdentity {
    VolumeIdentity {
        name: VolumeName::parse("vol-a").unwrap(),
        id: volume_id(1),
    }
}

fn prefix() -> Prefix {
    Prefix::of(&identity().name)
}

fn mirror(published: Option<&str>) -> (Mirror<Fake>, Fake) {
    let fake = Fake::default();
    let mirror = Mirror::new(
        RemoteName::parse("origin").unwrap(),
        published.map(|p| PublishedName::parse(p).unwrap()),
        identity(),
        SCHEDULE,
        fake.clone(),
    );
    (mirror, fake)
}

fn carried(at: u64, root: u8) -> Carried {
    Carried {
        at: BuiltPoint(at),
        root: commit(root),
        collisions: Vec::new(),
        rows: vec![(RowRef::Volume, commit(100 + root))],
        verify: None,
        evidence: None,
    }
}

fn root_ref() -> RemoteRef {
    prefix().carried(CarriedRef::Root)
}

fn outcome(offered: &Option<Offered>) -> &Outcome {
    &offered.as_ref().expect("an attempt").settled.outcome
}

#[test]
fn the_first_push_carries_every_ref_and_the_published_branch() {
    let (mut m, fake) = mirror(Some("main"));
    let mut c = carried(1, 1);
    c.collisions = vec![(TreeId::Root, commit(9))];
    c.verify = Some(commit(7));
    let offered = m.offer(&c, Woke::Built);
    assert_eq!(
        outcome(&offered),
        &Outcome::Pushed {
            root_held: true,
            diverged: vec![],
            refused: vec![]
        }
    );
    assert!(
        !offered.unwrap().changed,
        "a clean first push shows nothing"
    );
    let sent = &fake.pushes()[0];
    let names: Vec<&str> = sent.iter().map(|p| p.name.as_str()).collect();
    let v = format!("v{}", agentfs_contracts::replication::MAJOR);
    assert_eq!(
        names,
        [
            format!("refs/agentfs/vol-a/{v}/root"),
            "refs/heads/main".to_owned(),
            format!("refs/agentfs/vol-a/{v}/rows/volume"),
            format!("refs/notes/agentfs/vol-a/{v}/verify"),
            format!("refs/agentfs/vol-a/{v}/collisions/root/{}", commit(9)),
        ]
    );
    assert_eq!(sent[1].new, commit(1));
    assert_eq!(sent[4].rule, Rule::CreateOnly);
    assert!(sent[..4].iter().all(|p| p.rule == Rule::FastForward));
    assert_eq!(m.seen(), Some(BuiltPoint(1)));
    assert_eq!(
        m.wait(),
        Wait::Built {
            after: BuiltPoint(1)
        }
    );
}

#[test]
fn only_a_moved_root_collision_or_volume_row_makes_an_attempt_due() {
    let (mut m, fake) = mirror(None);
    assert!(m.offer(&carried(1, 1), Woke::Built).is_some());
    // Rows only, the volume row unmoved: seen, not attempted.
    let mut rows_only = carried(2, 1);
    rows_only
        .rows
        .push((RowRef::Clients(TreeId::Root), commit(200)));
    assert!(m.offer(&rows_only, Woke::Built).is_none());
    assert_eq!(m.seen(), Some(BuiltPoint(2)));
    assert_eq!(fake.pushes().len(), 1);
    // A collision: due.
    let mut collided = rows_only.clone();
    collided.at = BuiltPoint(3);
    collided.collisions = vec![(TreeId::Root, commit(9))];
    assert!(m.offer(&collided, Woke::Built).is_some());
    // The root: due, and carries the rows the skipped point moved.
    assert!(m.offer(&carried(4, 2), Woke::Built).is_some());
    assert_eq!(fake.pushes().len(), 3);
    // The volume row alone (a stage): due, so a start's `VolumeStaged`
    // reaches the remote before any save.
    let mut staged = carried(5, 2);
    staged.rows = vec![(RowRef::Volume, commit(201))];
    assert!(m.offer(&staged, Woke::Built).is_some());
    assert_eq!(fake.pushes().len(), 4);
}

#[test]
fn a_failure_waits_for_the_schedule_and_its_success_resets_it() {
    let (mut m, fake) = mirror(None);
    let failed = || {
        Err(RemoteError::Failed {
            kind: PushFailureKind::Unreachable,
            message: "no such path".into(),
        })
    };
    fake.answer(failed());
    let first = m.offer(&carried(1, 1), Woke::Built).unwrap();
    assert!(first.changed);
    assert!(matches!(
        first.settled.outcome,
        Outcome::Failed { kind: PushFailureKind::Unreachable, retry_in, .. } if retry_in == Duration::from_millis(50)
    ));
    assert_eq!(
        m.wait(),
        Wait::Retry {
            at_most: Duration::from_millis(50)
        }
    );
    // A built event during the backoff is not due.
    assert!(m.offer(&carried(2, 2), Woke::Built).is_none());
    // The retry: the same failure again is not a change, the wait doubles.
    fake.answer(failed());
    let again = m.offer(&carried(2, 2), Woke::Retry).unwrap();
    assert!(!again.changed);
    assert_eq!(
        m.wait(),
        Wait::Retry {
            at_most: Duration::from_millis(100)
        }
    );
    fake.answer(failed());
    fake.answer(failed());
    m.offer(&carried(2, 2), Woke::Retry);
    m.offer(&carried(2, 2), Woke::Retry);
    assert_eq!(
        m.wait(),
        Wait::Retry {
            at_most: Duration::from_millis(200)
        }
    );
    // A success resets the count and shows the change.
    let settled = m.offer(&carried(2, 2), Woke::Retry).unwrap();
    assert!(settled.changed);
    assert_eq!(
        m.wait(),
        Wait::Built {
            after: BuiltPoint(2)
        }
    );
    fake.answer(failed());
    m.offer(&carried(3, 3), Woke::Built);
    assert_eq!(
        m.wait(),
        Wait::Retry {
            at_most: Duration::from_millis(50)
        }
    );
}

#[test]
fn a_cancelled_attempt_is_due_again_at_once() {
    let (mut m, fake) = mirror(None);
    fake.answer(Err(RemoteError::Cancelled));
    let cancelled = m.offer(&carried(1, 1), Woke::Built).unwrap();
    assert_eq!(cancelled.settled.outcome, Outcome::Cancelled);
    assert!(!cancelled.changed);
    assert_eq!(
        m.wait(),
        Wait::Built {
            after: BuiltPoint(1)
        }
    );
    assert!(m.offer(&carried(1, 1), Woke::Built).is_some());
}

#[test]
fn another_volumes_commit_holds_the_prefix() {
    let (mut m, fake) = mirror(Some("main"));
    fake.0.borrow_mut().owners = vec![(commit(50), TipOwner::Volume(volume_id(2)))];
    fake.answer(Ok(PushReport::Stopped(vec![(root_ref(), commit(50))])));
    let held = m.offer(&carried(1, 1), Woke::Built).unwrap();
    assert_eq!(
        held.settled.outcome,
        Outcome::HeldBy {
            holder: volume_id(2)
        }
    );
    assert!(held.changed);
    assert_eq!(fake.pushes().len(), 1, "nothing is sent");
    // The owner is read once: a commit's trailer never changes.
    fake.answer(Ok(PushReport::Stopped(vec![(root_ref(), commit(50))])));
    let again = m.offer(&carried(2, 2), Woke::Built).unwrap();
    assert!(!again.changed);
    assert_eq!(fake.0.borrow().owner_reads.len(), 1);
    // HeldBy does not back off.
    assert_eq!(
        m.wait(),
        Wait::Built {
            after: BuiltPoint(2)
        }
    );
}

/// The root's holder first; a row's holder when the root is gone.
#[test]
fn the_roots_holder_is_named_first() {
    let (mut m, fake) = mirror(None);
    let row = prefix().carried(CarriedRef::Row(RowRef::Volume));
    fake.0.borrow_mut().owners = vec![
        (commit(50), TipOwner::Volume(volume_id(2))),
        (commit(60), TipOwner::Volume(volume_id(3))),
    ];
    fake.answer(Ok(PushReport::Stopped(vec![
        (row.clone(), commit(60)),
        (root_ref(), commit(50)),
    ])));
    let held = m.offer(&carried(1, 1), Woke::Built).unwrap();
    assert_eq!(
        held.settled.outcome,
        Outcome::HeldBy {
            holder: volume_id(2)
        }
    );
    fake.answer(Ok(PushReport::Stopped(vec![(row, commit(60))])));
    let held = m.offer(&carried(2, 2), Woke::Built).unwrap();
    assert_eq!(
        held.settled.outcome,
        Outcome::HeldBy {
            holder: volume_id(3)
        }
    );
}

#[test]
fn a_moved_ref_is_saved_and_the_published_branch_only_reported() {
    let (mut m, fake) = mirror(Some("main"));
    let published = RemoteRef::published(&PublishedName::parse("main").unwrap());
    // Ours (this volume's id) and unmarked commits are divergences.
    fake.0.borrow_mut().owners = vec![(commit(51), TipOwner::Volume(volume_id(1)))];
    fake.answer(Ok(PushReport::Stopped(vec![
        (root_ref(), commit(50)),
        (published.clone(), commit(51)),
    ])));
    let offered = m.offer(&carried(1, 1), Woke::Built).unwrap();
    let save = prefix().diverged(CarriedRef::Root, commit(50));
    assert_eq!(
        offered.settled.outcome,
        Outcome::Pushed {
            root_held: false,
            diverged: vec![
                Divergence {
                    at: root_ref(),
                    found: commit(50),
                    saved_as: Some(save.clone())
                },
                Divergence {
                    at: published.clone(),
                    found: commit(51),
                    saved_as: None
                },
            ],
            refused: vec![],
        }
    );
    assert!(offered.changed);
    // The published branch is never an owner read.
    assert_eq!(fake.0.borrow().owner_reads, vec![(root_ref(), commit(50))]);
    let second = &fake.pushes()[1];
    let names: Vec<&RemoteRef> = second.iter().map(|p| &p.name).collect();
    assert_eq!(names[0], &save);
    assert_eq!(second[0].new, commit(1));
    assert!(!names.contains(&&root_ref()));
    assert!(!names.contains(&&published));
    // The published branch never counts (docs/remotes.md, "Settled"): the
    // remote holds every carried ref, so the attempt settles.
    assert!(settles(&offered.settled.outcome));
    assert!(m.settled(BuiltPoint(1)));
    // Divergence does not back off.
    assert_eq!(
        m.wait(),
        Wait::Built {
            after: BuiltPoint(1)
        }
    );
}

#[test]
fn a_second_push_that_stops_is_a_failure() {
    let (mut m, fake) = mirror(None);
    fake.answer(Ok(PushReport::Stopped(vec![(root_ref(), commit(50))])));
    fake.answer(Ok(PushReport::Stopped(vec![(
        prefix().carried(CarriedRef::Row(RowRef::Volume)),
        commit(60),
    )])));
    let offered = m.offer(&carried(1, 1), Woke::Built).unwrap();
    assert!(matches!(
        offered.settled.outcome,
        Outcome::Failed {
            kind: PushFailureKind::NonFastForward,
            ..
        }
    ));
    assert!(matches!(m.wait(), Wait::Retry { .. }));
}

#[test]
fn a_save_that_itself_diverged_is_only_reported_and_the_rest_sent() {
    let (mut m, fake) = mirror(Some("main"));
    let published = RemoteRef::published(&PublishedName::parse("main").unwrap());
    let save = prefix().diverged(CarriedRef::Root, commit(50));
    fake.answer(Ok(PushReport::Stopped(vec![(root_ref(), commit(50))])));
    fake.answer(Ok(PushReport::Stopped(vec![(save.clone(), commit(70))])));
    let offered = m.offer(&carried(1, 1), Woke::Built).unwrap();
    assert_eq!(
        offered.settled.outcome,
        Outcome::Pushed {
            root_held: false,
            diverged: vec![Divergence {
                at: root_ref(),
                found: commit(50),
                saved_as: None
            }],
            refused: vec![],
        }
    );
    let pushes = fake.pushes();
    assert_eq!(pushes.len(), 3);
    let third: Vec<&RemoteRef> = pushes[2].iter().map(|p| &p.name).collect();
    assert!(
        !third.contains(&&save),
        "the diverged save is left as it is"
    );
    assert!(
        third.contains(&&published),
        "the published branch still goes"
    );
    assert!(third.contains(&&prefix().carried(CarriedRef::Row(RowRef::Volume))));
    // Divergence does not back off.
    assert!(matches!(m.wait(), Wait::Built { .. }));
}

#[test]
fn a_third_push_that_stops_is_a_failure() {
    let (mut m, fake) = mirror(None);
    let save = prefix().diverged(CarriedRef::Root, commit(50));
    fake.answer(Ok(PushReport::Stopped(vec![(root_ref(), commit(50))])));
    fake.answer(Ok(PushReport::Stopped(vec![(save, commit(70))])));
    fake.answer(Ok(PushReport::Stopped(vec![(
        prefix().carried(CarriedRef::Row(RowRef::Volume)),
        commit(60),
    )])));
    let offered = m.offer(&carried(1, 1), Woke::Built).unwrap();
    assert!(matches!(
        offered.settled.outcome,
        Outcome::Failed {
            kind: PushFailureKind::NonFastForward,
            ..
        }
    ));
}

#[test]
fn a_refused_root_is_not_held() {
    let (mut m, fake) = mirror(None);
    fake.answer(Ok(PushReport::Sent(vec![(
        root_ref(),
        Applied::Refused("hook declined".into()),
    )])));
    let offered = m.offer(&carried(1, 1), Woke::Built).unwrap();
    assert_eq!(
        offered.settled.outcome,
        Outcome::Pushed {
            root_held: false,
            diverged: vec![],
            refused: vec![(root_ref(), "hook declined".into())]
        }
    );
    assert!(offered.changed);
}

#[test]
fn the_stops_last_attempt_skips_only_a_settled_point() {
    let (mut m, fake) = mirror(None);
    m.offer(&carried(1, 1), Woke::Built);
    // The same values at a later point: settled, nothing to do.
    assert!(m.finish(&carried(2, 1)).is_none());
    assert_eq!(m.seen(), Some(BuiltPoint(2)));
    // Rows moved: one attempt, whatever the due rule says.
    let mut rows = carried(3, 1);
    rows.rows = vec![(RowRef::Volume, commit(222))];
    assert!(m.finish(&rows).is_some());
    assert_eq!(fake.pushes().len(), 2);
    // After a failure: attempted again, never retried within it.
    fake.answer(Err(RemoteError::Failed {
        kind: PushFailureKind::Unreachable,
        message: "x".into(),
    }));
    m.offer(&carried(4, 4), Woke::Built);
    assert!(m.finish(&carried(4, 4)).is_some());
    assert_eq!(fake.pushes().len(), 4);
    // Held by another volume: nothing more at the stop.
    let (mut held, fake) = mirror(None);
    fake.0.borrow_mut().owners = vec![(commit(50), TipOwner::Volume(volume_id(2)))];
    fake.answer(Ok(PushReport::Stopped(vec![(root_ref(), commit(50))])));
    held.offer(&carried(1, 1), Woke::Built);
    assert!(held.finish(&carried(2, 1)).is_none());
}

#[test]
fn nothing_is_attempted_before_an_offer() {
    let (m, fake) = mirror(None);
    assert_eq!(
        m.wait(),
        Wait::Built {
            after: BuiltPoint(0)
        }
    );
    assert!(m.last().is_none());
    assert!(m.seen().is_none());
    assert_eq!(m.remote().as_str(), "origin");
    assert!(fake.pushes().is_empty());
}

/// Settled counts saves: a pushed attempt with every divergence saved
/// settles; a refusal, an unsaved divergence, a holder, a failure or a
/// cancel does not.
#[test]
fn settled_counts_saves() {
    let diverged = |saved: bool| Divergence {
        at: root_ref(),
        found: commit(2),
        saved_as: saved.then(|| prefix().diverged(CarriedRef::Root, commit(2))),
    };
    let pushed = |diverged: Vec<Divergence>, refused: Vec<(RemoteRef, String)>| Outcome::Pushed {
        root_held: false,
        diverged,
        refused,
    };
    assert!(settles(&pushed(vec![], vec![])));
    assert!(settles(&pushed(vec![diverged(true)], vec![])));
    assert!(!settles(&pushed(vec![diverged(false)], vec![])));
    assert!(!settles(&pushed(vec![], vec![(root_ref(), "hook".into())])));
    assert!(!settles(&Outcome::HeldBy {
        holder: volume_id(9)
    }));
    assert!(!settles(&Outcome::Cancelled));
    assert!(!settles(&Outcome::Failed {
        kind: PushFailureKind::Unreachable,
        message: String::new(),
        retry_in: Duration::ZERO,
    }));
    // A mirror is settled through a point only by an attempt at or past it.
    let (mut m, _fake) = mirror(None);
    assert!(!m.settled(BuiltPoint(1)));
    m.offer(&carried(2, 1), Woke::Built);
    assert!(m.settled(BuiltPoint(1)));
    assert!(m.settled(BuiltPoint(2)));
    assert!(!m.settled(BuiltPoint(3)));
}

/// A settling stop attempts until the remote is settled through its point:
/// a holder is attempted again, as `finish` would not, and a settled point
/// is not.
#[test]
fn a_settling_stop_attempts_until_settled() {
    let (mut m, fake) = mirror(None);
    fake.0.borrow_mut().owners = vec![(commit(50), TipOwner::Volume(volume_id(2)))];
    fake.answer(Ok(PushReport::Stopped(vec![(root_ref(), commit(50))])));
    m.offer(&carried(1, 1), Woke::Built);
    assert!(m.finish(&carried(1, 1)).is_none(), "finish skips a holder");
    assert!(!m.settled(BuiltPoint(1)));
    fake.answer(Ok(PushReport::Stopped(vec![(root_ref(), commit(50))])));
    let again = m.settle(&carried(1, 1)).expect("attempted again");
    assert!(matches!(again.settled.outcome, Outcome::HeldBy { .. }));
    // The holder gone: the next attempt pushes and settles.
    let pushed = m.settle(&carried(1, 1)).expect("attempted again");
    assert!(settles(&pushed.settled.outcome), "{:?}", pushed.settled);
    assert!(m.settled(BuiltPoint(1)));
    assert!(m.settle(&carried(1, 1)).is_none(), "settled: nothing to do");
    assert_eq!(fake.pushes().len(), 3);
}

/// A stopped volume row diverges the whole attempt: another start holds
/// the line, so the second push sends every carried ref and collision only
/// as its save named after the row's found value, never the published
/// branch, and nothing at its own name. The attempt settles, and the next
/// attempt, with the row still held, moves the same saves forward.
#[test]
fn a_stopped_volume_row_diverges_the_whole_attempt() {
    let (mut m, fake) = mirror(Some("main"));
    let published = RemoteRef::published(&PublishedName::parse("main").unwrap());
    let row = prefix().carried(CarriedRef::Row(RowRef::Volume));
    let line = commit(60);
    let mut c = carried(1, 1);
    c.rows.push((RowRef::Clients(TreeId::Root), commit(120)));
    c.collisions = vec![(TreeId::Root, commit(9))];
    c.verify = Some(commit(7));
    // Ours: the line's holder is this volume, on another node.
    fake.0.borrow_mut().owners = vec![(line, TipOwner::Volume(volume_id(1)))];
    // Only the row stopped: the root would fast-forward, and must not.
    fake.answer(Ok(PushReport::Stopped(vec![(row.clone(), line)])));
    let offered = m.offer(&c, Woke::Built).unwrap();
    let Outcome::Pushed {
        root_held,
        diverged,
        refused,
    } = &offered.settled.outcome
    else {
        panic!("{:?}", offered.settled.outcome);
    };
    assert!(!root_held);
    assert!(refused.is_empty());
    let second = &fake.pushes()[1];
    let names: Vec<&str> = second.iter().map(|p| p.name.as_str()).collect();
    let saves = [
        prefix().diverged(CarriedRef::Root, line),
        prefix().diverged(CarriedRef::Row(RowRef::Volume), line),
        prefix().diverged(CarriedRef::Row(RowRef::Clients(TreeId::Root)), line),
        prefix().diverged(CarriedRef::Verify, line),
        prefix().diverged_collision(TreeId::Root, commit(9), line),
    ];
    assert_eq!(
        names,
        saves.iter().map(RemoteRef::as_str).collect::<Vec<_>>(),
        "only saves, every one named after the line's holder"
    );
    assert!(!names.contains(&published.as_str()));
    assert_eq!(second[0].new, commit(1), "the root's save holds our root");
    assert_eq!(second[4].rule, Rule::CreateOnly);
    assert_eq!(diverged.len(), 5);
    assert!(diverged.iter().all(|d| d.saved_as.is_some()));
    assert_eq!(diverged[0].at, root_ref());
    assert_eq!(diverged[0].found, line, "the root's claim held: the line");
    assert!(settles(&offered.settled.outcome), "saves settle");
    assert!(m.settled(BuiltPoint(1)));
    // The next attempt: the row still held, the root moved on.
    fake.answer(Ok(PushReport::Stopped(vec![
        (row, line),
        (root_ref(), commit(70)),
    ])));
    let next = m.offer(&carried(2, 2), Woke::Built).unwrap();
    let Outcome::Pushed { diverged, .. } = &next.settled.outcome else {
        panic!("{:?}", next.settled.outcome);
    };
    assert_eq!(diverged[0].found, commit(70), "a stopped ref's own value");
    let third = &fake.pushes()[3];
    assert_eq!(third[0].name, prefix().diverged(CarriedRef::Root, line));
    assert_eq!(third[0].new, commit(2), "the same save, moved forward");
    assert_eq!(fake.pushes().len(), 4, "one fenced start, one set of saves");
}

/// In an attempt that diverged whole, a save that itself diverged is only
/// reported, and the rest go in a third push.
#[test]
fn a_fenced_save_that_diverged_is_left() {
    let (mut m, fake) = mirror(None);
    let row = prefix().carried(CarriedRef::Row(RowRef::Volume));
    let line = commit(60);
    let root_save = prefix().diverged(CarriedRef::Root, line);
    fake.answer(Ok(PushReport::Stopped(vec![(row, line)])));
    fake.answer(Ok(PushReport::Stopped(vec![(root_save, commit(80))])));
    let offered = m.offer(&carried(1, 1), Woke::Built).unwrap();
    let Outcome::Pushed { diverged, .. } = &offered.settled.outcome else {
        panic!("{:?}", offered.settled.outcome);
    };
    assert_eq!(diverged[0].saved_as, None, "left as it is");
    assert!(diverged[1].saved_as.is_some());
    let pushes = fake.pushes();
    let third: Vec<&RemoteRef> = pushes[2].iter().map(|p| &p.name).collect();
    assert_eq!(
        third,
        [&prefix().diverged(CarriedRef::Row(RowRef::Volume), line)]
    );
    assert!(!settles(&offered.settled.outcome));
}
