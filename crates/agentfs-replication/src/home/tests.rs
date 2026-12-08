//! The home's mirror over a scripted `Home`: a held attempt leases the line
//! at its snapshot, another hold fences the writer, a moved line or a
//! refusal is retried, and a planned stop releases the line.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::Duration;

use agentfs_contracts::TreeId;
use agentfs_contracts::name::VolumeName;
use agentfs_contracts::replication::{
    CreateError, Created, Floors, HomeState, PushReport, Remote, RemoteRef, RowRef, Taken,
};
use agentfs_contracts::volume::VolumeId;

use super::*;
use crate::settles;

/// One line push the fake was sent: its pushes, the value leased, the
/// release sent.
type LinePush = (Vec<RefPush>, CommitId, Option<(HolderRecord, CommitId)>);

/// Another writer's move, run before a line push is answered.
type BeforePush = Box<dyn FnOnce(&mut Script)>;

/// What the fake home holds, what it was asked, and what it answers next.
#[derive(Default)]
struct Script {
    holder: Option<Holder>,
    line: Option<LineSnapshot>,
    /// `(tip, of)`: `of` is an ancestor of `tip` (besides equality).
    ancestors: Vec<(CommitId, CommitId)>,
    owner: Option<TipOwner>,
    reads: usize,
    fetches: usize,
    /// Each line push: its pushes, the value leased, the release sent.
    lines: Vec<LinePush>,
    saves: Vec<Vec<RefPush>>,
    line_answers: VecDeque<Result<LinePushed, RemoteError>>,
    save_answers: VecDeque<Result<PushReport, RemoteError>>,
    /// Run before a line push is answered: another writer's move.
    before_push: Option<BeforePush>,
    next: u8,
}

#[derive(Clone, Default)]
struct Fake(Rc<RefCell<Script>>);

impl Fake {
    fn with<T>(&self, f: impl FnOnce(&mut Script) -> T) -> T {
        f(&mut self.0.borrow_mut())
    }
}

impl Remote for Fake {
    fn push(&mut self, pushes: &[RefPush]) -> Result<PushReport, RemoteError> {
        self.with(|s| {
            s.saves.push(pushes.to_vec());
            s.save_answers.pop_front().unwrap_or_else(|| {
                Ok(PushReport::Sent(
                    pushes
                        .iter()
                        .map(|p| (p.name.clone(), Applied::Created))
                        .collect(),
                ))
            })
        })
    }

    fn owner_of(&mut self, _at: &RemoteRef, _tip: CommitId) -> Result<TipOwner, RemoteError> {
        unreachable!("a home's mirror reads no owner")
    }
}

impl Home for Fake {
    fn create(&mut self, _carried: &Carried, _id: VolumeId) -> Result<Created, CreateError> {
        unreachable!("a mirror never creates")
    }

    fn read(&mut self) -> Result<HomeSeen, RemoteError> {
        self.with(|s| {
            s.reads += 1;
            Ok(match &s.line {
                None => HomeSeen::NoPrefix,
                Some(line) => HomeSeen::Seen(HomeState {
                    owner: s.owner.unwrap_or(TipOwner::Volume(volume_id(1))),
                    holder: s.holder.clone(),
                    line: line.value,
                }),
            })
        })
    }

    fn take(
        &mut self,
        _expect: Option<CommitId>,
        _record: &HolderRecord,
    ) -> Result<Taken, RemoteError> {
        unreachable!("a mirror never takes")
    }

    fn fetch_line(&mut self) -> Result<LineSnapshot, RemoteError> {
        self.with(|s| {
            s.fetches += 1;
            Ok(s.line.clone().expect("a line"))
        })
    }

    fn holds(&mut self, tip: CommitId, of: CommitId) -> Result<bool, RemoteError> {
        Ok(tip == of || self.with(|s| s.ancestors.contains(&(tip, of))))
    }

    fn push_line(
        &mut self,
        pushes: &[RefPush],
        expect: &LineSnapshot,
        release: Option<(&HolderRecord, CommitId)>,
    ) -> Result<LinePushed, RemoteError> {
        let mut s = self.0.borrow_mut();
        s.lines.push((
            pushes.to_vec(),
            expect.value,
            release.map(|(r, v)| (r.clone(), v)),
        ));
        if let Some(before) = s.before_push.take() {
            before(&mut s);
        }
        if let Some(answer) = s.line_answers.pop_front() {
            return answer;
        }
        // The lease: the line, and the holder for a release.
        let line = s.line.clone().expect("a line");
        let holder_held =
            release.is_none_or(|(_, v)| s.holder.as_ref().map(|h| h.value) == Some(v));
        if line.value != expect.value || !holder_held {
            return Ok(LinePushed::LeaseLost);
        }
        s.next += 1;
        let value = commit(200 + s.next);
        let mut carried = line.carried.clone();
        for push in pushes {
            match carried.iter_mut().find(|(n, _)| *n == push.name) {
                Some((_, tip)) => *tip = push.new,
                None => carried.push((push.name.clone(), push.new)),
            }
        }
        s.line = Some(LineSnapshot {
            value,
            carried,
            ..line
        });
        if let Some((record, _)) = release {
            s.holder = Some(Holder {
                value: commit(199),
                record: record.clone(),
            });
        }
        Ok(LinePushed::Landed(value))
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

fn label(text: &str) -> Label {
    Label::parse(text).unwrap()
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

fn holder(pod: &str, state: HolderState, value: u8) -> Holder {
    Holder {
        value: commit(value),
        record: HolderRecord {
            volume: volume_id(1),
            pod: label(pod),
            state,
            from: None,
            node: Some(label("node-a")),
        },
    }
}

/// A line at `value` holding the root `root` and the volume row `row`.
fn line(value: u8, root: u8, row: u8) -> LineSnapshot {
    LineSnapshot {
        value: commit(value),
        root: commit(root),
        owner: TipOwner::Volume(volume_id(1)),
        carried: vec![
            (prefix().carried(CarriedRef::Root), commit(root)),
            (
                prefix().carried(CarriedRef::Row(RowRef::Volume)),
                commit(row),
            ),
        ],
        floors: Floors::default(),
    }
}

fn carried(at: u64, root: u8, row: u8) -> Carried {
    Carried {
        at: BuiltPoint(at),
        root: commit(root),
        collisions: Vec::new(),
        rows: vec![(RowRef::Volume, commit(row))],
        verify: None,
        evidence: None,
    }
}

/// The home's mirror as the hold `p1`, over a home holding `line`, held by
/// `p1`, every root and row value past 1 on the line's history.
fn held_by_me(snapshot: Option<LineSnapshot>) -> (HomeMirror<Fake>, Fake) {
    let fake = Fake::default();
    fake.with(|s| {
        s.holder = Some(holder("p1", HolderState::Held, 90));
        s.line = Some(line(50, 1, 101));
        for tip in 1..=30u8 {
            for of in 1..tip {
                s.ancestors.push((commit(tip), commit(of)));
                s.ancestors.push((commit(100 + tip), commit(100 + of)));
            }
        }
    });
    let mirror = HomeMirror::new(
        RemoteName::parse("home").unwrap(),
        identity(),
        label("p1"),
        SCHEDULE,
        fake.clone(),
        snapshot,
        None,
    );
    (mirror, fake)
}

fn outcome(offered: &Option<Offered>) -> &Outcome {
    &offered.as_ref().expect("an attempt").settled.outcome
}

/// Every held attempt sends the line leased at the snapshot it last landed
/// (the first at the start's own snapshot, fetched by no read), and moves
/// it to what landed; nothing else is ever leased from a listing.
#[test]
fn every_held_attempt_leases_line_at_its_snapshot() {
    let (mut m, fake) = held_by_me(Some(line(50, 1, 101)));
    let first = m.offer(&carried(1, 2, 102), Woke::Built);
    assert!(matches!(
        outcome(&first),
        Outcome::Held {
            released: false,
            ..
        }
    ));
    assert_eq!(
        fake.with(|s| s.fetches),
        0,
        "the start's snapshot is leased"
    );
    let landed = fake.with(|s| s.line.clone().unwrap().value);
    assert_eq!(fake.with(|s| s.lines[0].1), commit(50));
    let second = m.offer(&carried(2, 3, 102), Woke::Built);
    assert_eq!(
        outcome(&second),
        &Outcome::Held {
            line: fake.with(|s| s.line.clone().unwrap().value),
            released: false,
            published: None,
        }
    );
    assert_eq!(fake.with(|s| s.lines[1].1), landed, "leased at what landed");
    assert_eq!(fake.with(|s| s.fetches), 0);
    // The home's published branch is never a home's ref.
    assert!(fake.with(|s| {
        s.lines
            .iter()
            .flat_map(|l| &l.0)
            .all(|p| !p.name.is_published())
    }));
    // A home whose line moved past the snapshot (a restart's first read):
    // the line fetched, then leased.
    fake.with(|s| {
        let mut moved = s.line.clone().unwrap();
        moved.value = commit(77);
        s.line = Some(moved);
    });
    let third = m.offer(&carried(3, 4, 102), Woke::Built);
    assert!(matches!(outcome(&third), Outcome::Held { .. }));
    assert_eq!(fake.with(|s| s.fetches), 1);
    assert_eq!(fake.with(|s| s.lines[2].1), commit(77));
    assert!(!m.stop_may_end(BuiltPoint(3)), "only a release ends a stop");
    assert!(settles(outcome(&third)));
}

/// Another hold on `holder` fences the writer: the line is never pushed,
/// and only the values the line lacks are saved, under `fenced/<own hold>/`.
#[test]
fn another_hold_fences_and_saves_only_what_the_line_lacks() {
    let (mut m, fake) = held_by_me(None);
    fake.with(|s| s.holder = Some(holder("p2", HolderState::Held, 91)));
    let mut c = carried(1, 5, 101);
    c.collisions = vec![(TreeId::Root, commit(9))];
    let offered = m.offer(&c, Woke::Built);
    let hold = label("p1");
    assert_eq!(
        outcome(&offered),
        &Outcome::Fenced {
            by: Some(label("p2")),
            saved: vec![
                prefix().fenced(&hold, CarriedRef::Root),
                prefix().fenced_collision(&hold, TreeId::Root, commit(9)),
            ],
        }
    );
    assert!(
        fake.with(|s| s.lines.is_empty()),
        "the line is never pushed"
    );
    let saves = fake.with(|s| s.saves[0].clone());
    assert_eq!(saves[0].new, commit(5));
    assert_eq!(saves[1].rule, Rule::CreateOnly);
    assert!(!settles(outcome(&offered)), "a fenced writer is unsettled");
    assert!(
        m.stop_may_end(BuiltPoint(1)),
        "its stop may end: its tail is saved"
    );
    // A tail the line already holds saves nothing.
    let (mut behind, fake) = held_by_me(None);
    fake.with(|s| s.holder = Some(holder("p2", HolderState::Held, 91)));
    let offered = behind.offer(&carried(1, 1, 101), Woke::Built);
    assert_eq!(
        outcome(&offered),
        &Outcome::Fenced {
            by: Some(label("p2")),
            saved: vec![]
        }
    );
    assert!(fake.with(|s| s.saves.is_empty()));
}

/// Two fenced writers save apart, each under its own hold, so neither save
/// ever stops the other's.
#[test]
fn two_fenced_holds_save_apart() {
    let mut names = Vec::new();
    for pod in ["p1", "p3"] {
        let fake = Fake::default();
        fake.with(|s| {
            s.holder = Some(holder("p2", HolderState::Held, 91));
            s.line = Some(line(50, 1, 101));
        });
        let mut m = HomeMirror::new(
            RemoteName::parse("home").unwrap(),
            identity(),
            label(pod),
            SCHEDULE,
            fake.clone(),
            None,
            None,
        );
        m.offer(&carried(1, 7, 107), Woke::Built);
        names.extend(
            fake.with(|s| s.saves[0].clone())
                .into_iter()
                .map(|p| p.name),
        );
    }
    let unique: std::collections::BTreeSet<_> = names.iter().collect();
    assert_eq!(unique.len(), names.len(), "{names:?}");
    assert!(names[0].as_str().contains("/fenced/p1/"));
    assert!(names[2].as_str().contains("/fenced/p3/"));
}

/// A carried ref the line holds off this hold's history (an operator wrote
/// under the holder) is a moved line: nothing is sent or saved, the attempt
/// is retried on the schedule even while idle, and it does not settle.
#[test]
fn a_moved_line_ref_is_not_settled() {
    let (mut m, fake) = held_by_me(None);
    fake.with(|s| s.line = Some(line(50, 40, 101)));
    let offered = m.offer(&carried(1, 2, 102), Woke::Built);
    assert_eq!(
        outcome(&offered),
        &Outcome::LineMoved {
            refs: vec![prefix().carried(CarriedRef::Root)]
        }
    );
    assert!(fake.with(|s| s.lines.is_empty() && s.saves.is_empty()));
    assert!(!settles(outcome(&offered)));
    assert!(matches!(m.wait(), Wait::Retry { .. }));
    assert!(m.offer(&carried(1, 2, 102), Woke::Built).is_none());
    assert!(m.offer(&carried(1, 2, 102), Woke::Retry).is_some());
}

/// A home that refuses the push (a hook, a quota) is a failure on the
/// retry schedule: the tail is pushed again while the volume is idle.
#[test]
fn a_refused_attempt_is_retried_while_idle() {
    let (mut m, fake) = held_by_me(None);
    fake.with(|s| {
        s.line_answers
            .push_back(Ok(LinePushed::Refused("hook said no".into())))
    });
    let offered = m.offer(&carried(1, 2, 102), Woke::Built);
    assert!(
        matches!(
            outcome(&offered),
            Outcome::Failed {
                kind: PushFailureKind::Refused,
                ..
            }
        ),
        "{:?}",
        outcome(&offered)
    );
    assert!(matches!(m.wait(), Wait::Retry { .. }));
    let again = m.offer(&carried(1, 2, 102), Woke::Retry);
    assert!(matches!(outcome(&again), Outcome::Held { .. }));
}

/// A lease lost to another writer between the read and the push is read
/// again in the same attempt: a take found then fences the writer; a line
/// moved under the same holder is fetched and judged again.
#[test]
fn a_lost_lease_reads_the_home_again() {
    let (mut m, fake) = held_by_me(None);
    fake.with(|s| {
        s.before_push = Some(Box::new(|s: &mut Script| {
            s.holder = Some(holder("p2", HolderState::Held, 92));
            let mut moved = s.line.clone().unwrap();
            moved.value = commit(60);
            s.line = Some(moved);
        }))
    });
    let offered = m.offer(&carried(1, 2, 102), Woke::Built);
    assert!(
        matches!(outcome(&offered), Outcome::Fenced { by: Some(by), .. } if *by == label("p2")),
        "{:?}",
        outcome(&offered)
    );
    // The old holder's last attempt moved the root past this start's: the
    // line moved, nothing sent.
    let (mut m, fake) = held_by_me(None);
    fake.with(|s| {
        s.before_push = Some(Box::new(|s: &mut Script| {
            s.line = Some(line(61, 20, 101));
        }))
    });
    let offered = m.offer(&carried(1, 2, 102), Woke::Built);
    assert_eq!(
        outcome(&offered),
        &Outcome::LineMoved {
            refs: vec![prefix().carried(CarriedRef::Root)]
        }
    );
    assert_eq!(fake.with(|s| s.lines.len()), 1);
}

/// A planned stop releases the line: one push with the line and `holder`
/// written `{p1, released}`, leased at `{p1, held}`. Only a release (or a
/// fenced writer's saves) ends the stop. A leaving restarted after its
/// release finds it and writes nothing.
#[test]
fn the_stop_releases_the_line_leased_at_its_hold() {
    let (mut m, fake) = held_by_me(None);
    m.offer(&carried(1, 2, 102), Woke::Built);
    assert!(!m.stop_may_end(BuiltPoint(1)));
    let released = m.settle(&carried(2, 2, 103)).expect("attempted");
    assert!(matches!(
        released.settled.outcome,
        Outcome::Held { released: true, .. }
    ));
    assert!(m.stop_may_end(BuiltPoint(2)));
    let (_, _, release) = fake.with(|s| s.lines[1].clone());
    let (record, leased) = release.expect("a release");
    assert_eq!(leased, commit(90), "leased at the holder read");
    assert_eq!(record.pod, label("p1"));
    assert_eq!(record.state, HolderState::Released);
    assert_eq!(record.from, Some((label("p1"), HolderState::Held)));
    assert!(m.settle(&carried(2, 2, 103)).is_none(), "settled");
    // The leaving restarted: its own release found, nothing written.
    let mut again = HomeMirror::new(
        RemoteName::parse("home").unwrap(),
        identity(),
        label("p1"),
        SCHEDULE,
        fake.clone(),
        None,
        None,
    );
    let found = again.settle(&carried(2, 2, 103)).expect("attempted");
    assert!(matches!(
        found.settled.outcome,
        Outcome::Held { released: true, .. }
    ));
    assert_eq!(fake.with(|s| (s.lines.len(), s.saves.len())), (2, 0));
    assert!(again.stop_may_end(BuiltPoint(2)));
}

/// Another volume's prefix holds nothing of this volume's; a home with no
/// line is a failure retried.
#[test]
fn another_volume_or_no_line_sends_nothing() {
    let (mut m, fake) = held_by_me(None);
    fake.with(|s| s.owner = Some(TipOwner::Volume(volume_id(9))));
    let offered = m.offer(&carried(1, 2, 102), Woke::Built);
    assert_eq!(
        outcome(&offered),
        &Outcome::HeldBy {
            holder: volume_id(9)
        }
    );
    let (mut m, fake) = held_by_me(None);
    fake.with(|s| s.line = None);
    let offered = m.offer(&carried(1, 2, 102), Woke::Built);
    assert!(matches!(outcome(&offered), Outcome::Failed { .. }));
    assert!(fake.with(|s| s.lines.is_empty() && s.saves.is_empty()));
}

/// A home's published branch is pushed after the line, in a push of its
/// own: someone else's commit there is reported, left as it is, and the
/// attempt is still held.
#[test]
fn a_stopped_published_branch_never_fails_a_home_attempt() {
    use agentfs_contracts::name::PublishedName;
    let fake = Fake::default();
    fake.with(|s| {
        s.holder = Some(holder("p1", HolderState::Held, 90));
        s.line = Some(line(50, 1, 101));
        s.ancestors.push((commit(2), commit(1)));
        s.ancestors.push((commit(102), commit(101)));
    });
    let main = PublishedName::parse("main").unwrap();
    let mut m = HomeMirror::new(
        RemoteName::parse("home").unwrap(),
        identity(),
        label("p1"),
        SCHEDULE,
        fake.clone(),
        None,
        Some(main.clone()),
    );
    let branch = RemoteRef::published(&main);
    fake.with(|s| {
        s.save_answers
            .push_back(Ok(PushReport::Stopped(vec![(branch.clone(), commit(77))])));
    });
    let attempt = m.offer(&carried(1, 2, 102), Woke::Built);
    assert_eq!(
        outcome(&attempt),
        &Outcome::Held {
            line: fake.with(|s| s.line.clone().unwrap().value),
            released: false,
            published: Some(Divergence {
                at: branch.clone(),
                found: commit(77),
                saved_as: None,
            }),
        }
    );
    assert!(settles(outcome(&attempt)));
    // The branch went alone, after the line, at the root.
    let pushed = fake.with(|s| s.saves.clone());
    assert_eq!(pushed.len(), 1);
    assert_eq!(pushed[0].len(), 1);
    assert_eq!(pushed[0][0].name, branch);
    assert_eq!(pushed[0][0].new, commit(2));
    assert_eq!(fake.with(|s| s.lines.len()), 1);
}
