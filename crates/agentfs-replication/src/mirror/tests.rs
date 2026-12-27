//! The mirror over an in-memory remote and kept repository: every arm of
//! `offer`, `finish` and `wait`, the owner memo, the backoff's reset and
//! `changed`, and a push judged by listing again.

use std::cell::RefCell;
use std::collections::{BTreeSet, VecDeque};
use std::rc::Rc;

use agentfs_contracts::TreeId;
use agentfs_contracts::name::VolumeName;
use agentfs_contracts::remote::{Expect, LineReadError};
use agentfs_contracts::replication::RowRef;
use agentfs_contracts::replication::line::{LineCommit, LineValue};

use super::*;
use agentfs_contracts::replication::RetrySchedule;

/// The remote's refs, what this side holds, and what each call is asked
/// and answers.
#[derive(Default)]
struct Script {
    /// The remote's refs.
    refs: BTreeMap<String, CommitId>,
    /// `(tip, of)`: `of` is an ancestor of `tip`.
    ancestry: Vec<(CommitId, CommitId)>,
    /// What the kept repository and the state area hold beyond this
    /// volume's own commits (`holds`).
    held: BTreeSet<CommitId>,
    /// Each commit's owner, read once held.
    owners: Vec<(CommitId, TipOwner)>,
    pushes: Vec<Vec<RefUpdate>>,
    lists: usize,
    fetches: Vec<Vec<RemoteRef>>,
    owner_reads: Vec<CommitId>,
    /// The next list calls' failures, in order.
    list_failures: VecDeque<RemoteFailure>,
    /// Refs a hook refuses: never updated.
    refused: BTreeSet<String>,
    /// Refs another writer moves while a push runs, before it applies.
    racing: Vec<(String, CommitId)>,
    /// What every push says, whatever it did; none: the truth.
    says: Option<Pushed>,
    /// Updates a push says it applied but drops.
    drops: BTreeSet<String>,
}

#[derive(Clone, Default)]
struct Fake(Rc<RefCell<Script>>);

impl Fake {
    fn set(&self, name: &RemoteRef, commit: CommitId) {
        self.0
            .borrow_mut()
            .refs
            .insert(name.as_str().to_owned(), commit);
    }

    fn get(&self, name: &RemoteRef) -> Option<CommitId> {
        self.0.borrow().refs.get(name.as_str()).copied()
    }

    fn fail_list(&self, failure: RemoteFailure) {
        self.0.borrow_mut().list_failures.push_back(failure);
    }

    fn pushes(&self) -> Vec<Vec<RefUpdate>> {
        self.0.borrow().pushes.clone()
    }

    fn reached(&self, tip: CommitId, of: CommitId) -> bool {
        tip == of || self.0.borrow().ancestry.contains(&(tip, of))
    }
}

impl Remote for Fake {
    fn list(&mut self, patterns: &[&str]) -> Result<BTreeMap<String, CommitId>, RemoteFailure> {
        let mut script = self.0.borrow_mut();
        script.lists += 1;
        if let Some(failure) = script.list_failures.pop_front() {
            return Err(failure);
        }
        Ok(script
            .refs
            .iter()
            .filter(|(name, _)| {
                patterns.iter().any(|p| match p.strip_suffix('*') {
                    Some(under) => name.starts_with(under),
                    None => name.as_str() == *p,
                })
            })
            .map(|(n, c)| (n.clone(), *c))
            .collect())
    }

    fn fetch(&mut self, refs: &[RemoteRef], depth: Depth) -> Result<(), RemoteFailure> {
        assert_eq!(depth, Depth::One, "an owner read fetches the tip alone");
        let mut script = self.0.borrow_mut();
        script.fetches.push(refs.to_vec());
        for name in refs {
            if let Some(tip) = script.refs.get(name.as_str()).copied() {
                script.held.insert(tip);
            }
        }
        Ok(())
    }

    fn push(&mut self, updates: &[RefUpdate], atomic: bool) -> Result<Pushed, RemoteFailure> {
        assert!(!atomic, "a mirror's push is not atomic");
        let racing = std::mem::take(&mut self.0.borrow_mut().racing);
        for (name, to) in racing {
            self.0.borrow_mut().refs.insert(name, to);
        }
        self.0.borrow_mut().pushes.push(updates.to_vec());
        let mut landed = true;
        for update in updates {
            let name = update.name().as_str().to_owned();
            let now = self.0.borrow().refs.get(&name).copied();
            let applies = !self.0.borrow().refused.contains(&name)
                && match update.expect() {
                    Expect::Absent => now.is_none(),
                    Expect::Forward => now.is_none_or(|now| self.reached(update.to(), now)),
                    Expect::Lease(_) => unreachable!("a mirror never leases"),
                };
            if applies {
                if !self.0.borrow().drops.contains(&name) {
                    self.0.borrow_mut().refs.insert(name, update.to());
                }
            } else {
                landed = false;
            }
        }
        if let Some(says) = self.0.borrow().says.clone() {
            return Ok(says);
        }
        Ok(if landed {
            Pushed::Landed
        } else {
            Pushed::NotLanded {
                label: AlarmLabel::HookRefused,
                message: "hook declined".into(),
            }
        })
    }
}

impl LineObjects for Fake {
    fn write_line(&mut self, _: &LineCommit) -> Result<LineValue, LocalFailure> {
        unreachable!("a mirror writes no line")
    }

    fn read_line(&mut self, _: CommitId) -> Result<(LineValue, LineCommit), LineReadError> {
        unreachable!("a mirror reads no line")
    }

    fn reaches(&mut self, tip: CommitId, of: CommitId) -> Result<bool, LocalFailure> {
        Ok(self.reached(tip, of))
    }

    fn owner(&mut self, commit: CommitId) -> Result<TipOwner, LocalFailure> {
        let mut script = self.0.borrow_mut();
        if !script.held.contains(&commit) {
            return Err(LocalFailure {
                message: "not held".into(),
            });
        }
        script.owner_reads.push(commit);
        Ok(script
            .owners
            .iter()
            .find(|(c, _)| *c == commit)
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
        Pace::of_mirror(Some(Duration::ZERO)),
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

fn volume_row() -> RemoteRef {
    prefix().carried(CarriedRef::Row(RowRef::Volume))
}

fn published() -> RemoteRef {
    RemoteRef::published(&PublishedName::parse("main").unwrap())
}

fn outcome(offered: &Option<Offered>) -> &Outcome {
    &offered.as_ref().expect("an attempt").settled.outcome
}

fn clean() -> Outcome {
    Outcome::Pushed {
        root_held: true,
        diverged: vec![],
        refused: vec![],
    }
}

fn unreachable_remote() -> RemoteFailure {
    RemoteFailure::NotSent {
        label: AlarmLabel::Unreachable,
        message: "no such path".into(),
    }
}

/// The first attempt creates every ref: the root, the published branch,
/// rows and notes forwarded, a collision ref created only if absent.
#[test]
fn the_first_push_carries_every_ref_and_the_published_branch() {
    let (mut m, fake) = mirror(Some("main"));
    let mut c = carried(1, 1);
    c.collisions = vec![(TreeId::Root, commit(9))];
    c.verify = Some(commit(7));
    let offered = m.offer(&c, Woke::Built);
    assert_eq!(outcome(&offered), &clean());
    assert!(
        !offered.unwrap().changed,
        "a clean first push shows nothing"
    );
    let sent = &fake.pushes()[0];
    let names: Vec<&str> = sent.iter().map(|u| u.name().as_str()).collect();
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
    assert_eq!(sent[1].to(), commit(1));
    assert_eq!(sent[4].expect(), Expect::Absent);
    assert!(sent[..4].iter().all(|u| u.expect() == Expect::Forward));
    assert_eq!(fake.get(&published()), Some(commit(1)));
    assert_eq!(m.seen(), Some(BuiltPoint(1)));
    assert_eq!(
        m.wait(),
        Wait::Built {
            after: BuiltPoint(1)
        }
    );
}

/// A remote holding an ancestor is forwarded; one holding the value gets
/// nothing, and no push is sent at all.
#[test]
fn an_ancestor_is_forwarded_and_an_equal_ref_left() {
    let (mut m, fake) = mirror(None);
    m.offer(&carried(1, 1), Woke::Built);
    fake.0.borrow_mut().ancestry = vec![(commit(2), commit(1)), (commit(102), commit(101))];
    let offered = m.offer(&carried(2, 2), Woke::Built);
    assert_eq!(outcome(&offered), &clean());
    assert_eq!(fake.get(&root_ref()), Some(commit(2)));
    assert!(fake.0.borrow().owner_reads.is_empty());
    let pushes = fake.pushes().len();
    // The same values again, at the stop: the remote holds them.
    let mut moved_rows = carried(3, 2);
    moved_rows.rows = vec![(RowRef::Volume, commit(102))];
    assert_eq!(outcome(&m.settle(&moved_rows)), &clean());
    assert_eq!(fake.pushes().len(), pushes, "nothing to send");
}

#[test]
fn only_a_moved_root_collision_or_volume_row_makes_an_attempt_due() {
    let (mut m, _fake) = mirror(None);
    assert!(m.offer(&carried(1, 1), Woke::Built).is_some());
    // Rows only, the volume row unmoved: seen, not attempted.
    let mut rows_only = carried(2, 1);
    rows_only
        .rows
        .push((RowRef::Clients(TreeId::Root), commit(200)));
    assert!(m.offer(&rows_only, Woke::Built).is_none());
    assert_eq!(m.seen(), Some(BuiltPoint(2)));
    // A collision: due.
    let mut collided = rows_only.clone();
    collided.at = BuiltPoint(3);
    collided.collisions = vec![(TreeId::Root, commit(9))];
    assert!(m.offer(&collided, Woke::Built).is_some());
    // The root: due, and carries the rows the skipped point moved.
    assert!(m.offer(&carried(4, 2), Woke::Built).is_some());
    // The volume row alone (a stage): due, so a start's `VolumeStaged`
    // reaches the remote before any save.
    let mut staged = carried(5, 2);
    staged.rows = vec![(RowRef::Volume, commit(201))];
    assert!(m.offer(&staged, Woke::Built).is_some());
}

#[test]
fn a_failure_waits_for_the_schedule_and_its_success_resets_it() {
    let (mut m, fake) = mirror(None);
    fake.fail_list(unreachable_remote());
    let first = m.offer(&carried(1, 1), Woke::Built).unwrap();
    assert!(first.changed);
    assert!(matches!(
        first.settled.outcome,
        Outcome::Failed { label: AlarmLabel::Unreachable, retry_in, .. } if retry_in == Duration::from_millis(50)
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
    fake.fail_list(unreachable_remote());
    let again = m.offer(&carried(2, 2), Woke::Retry).unwrap();
    assert!(!again.changed);
    assert_eq!(
        m.wait(),
        Wait::Retry {
            at_most: Duration::from_millis(100)
        }
    );
    fake.fail_list(unreachable_remote());
    fake.fail_list(unreachable_remote());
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
    fake.fail_list(unreachable_remote());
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
    fake.fail_list(RemoteFailure::Cancelled);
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

/// A found commit this side lacks is fetched alone and read for its owner:
/// another volume's holds the prefix, and nothing is sent. Mutation: judge
/// a fetched tip's owner as ours (skip the holder) → the root is saved and
/// pushed, red.
#[test]
fn a_foreign_prefix_is_held_by() {
    let (mut m, fake) = mirror(Some("main"));
    fake.set(&root_ref(), commit(50));
    fake.0.borrow_mut().owners = vec![(commit(50), TipOwner::Volume(volume_id(2)))];
    let held = m.offer(&carried(1, 1), Woke::Built).unwrap();
    assert_eq!(
        held.settled.outcome,
        Outcome::HeldBy {
            holder: volume_id(2)
        }
    );
    assert!(held.changed);
    assert!(fake.pushes().is_empty(), "nothing is sent");
    assert_eq!(fake.0.borrow().fetches, vec![vec![root_ref()]]);
    // The owner is read once: a commit's trailer never changes.
    let again = m.offer(&carried(2, 2), Woke::Built).unwrap();
    assert!(!again.changed);
    assert_eq!(fake.0.borrow().owner_reads.len(), 1);
    assert_eq!(fake.0.borrow().fetches.len(), 1);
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
    fake.set(&volume_row(), commit(60));
    fake.set(&root_ref(), commit(50));
    fake.0.borrow_mut().owners = vec![
        (commit(50), TipOwner::Volume(volume_id(2))),
        (commit(60), TipOwner::Volume(volume_id(3))),
    ];
    let held = m.offer(&carried(1, 1), Woke::Built).unwrap();
    assert_eq!(
        held.settled.outcome,
        Outcome::HeldBy {
            holder: volume_id(2)
        }
    );
    fake.0.borrow_mut().refs.remove(root_ref().as_str());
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
    // Ours (this volume's id) and unmarked commits are divergences; one
    // this side holds is read without a fetch.
    fake.set(&root_ref(), commit(50));
    fake.set(&published(), commit(51));
    fake.0.borrow_mut().owners = vec![(commit(50), TipOwner::Volume(volume_id(1)))];
    fake.0.borrow_mut().held.insert(commit(50));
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
                    at: published(),
                    found: commit(51),
                    saved_as: None
                },
            ],
            refused: vec![],
        }
    );
    assert!(offered.changed);
    // The published branch is never an owner read, and nothing was
    // fetched.
    assert_eq!(fake.0.borrow().owner_reads, vec![commit(50)]);
    assert!(fake.0.borrow().fetches.is_empty());
    let sent: Vec<RemoteRef> = fake.pushes()[0].iter().map(|u| u.name().clone()).collect();
    assert!(sent.contains(&save));
    assert!(!sent.contains(&root_ref()));
    assert!(!sent.contains(&published()));
    assert_eq!(fake.get(&save), Some(commit(1)));
    assert_eq!(fake.get(&root_ref()), Some(commit(50)), "left as it is");
    // The published branch never counts (docs/remotes.md, "Settled"): the
    // remote holds every carried ref, so the attempt settles.
    assert!(settles(&offered.settled.outcome));
    assert!(m.stop_may_end(BuiltPoint(1)));
    // Divergence does not back off.
    assert_eq!(
        m.wait(),
        Wait::Built {
            after: BuiltPoint(1)
        }
    );
    // A later value forwards its save.
    fake.0.borrow_mut().ancestry = vec![(commit(2), commit(1))];
    m.offer(&carried(2, 2), Woke::Built);
    assert_eq!(fake.get(&save), Some(commit(2)));
}

/// A ref another writer moved while the push ran ends the attempt as a
/// failure, retried. Mutation: take every ref that does not hold its value
/// as refused → `Pushed`, red.
#[test]
fn a_ref_moved_during_the_attempt_is_a_failure() {
    let (mut m, fake) = mirror(None);
    fake.0.borrow_mut().racing = vec![(volume_row().as_str().to_owned(), commit(60))];
    let offered = m.offer(&carried(1, 1), Woke::Built).unwrap();
    assert!(
        matches!(
            offered.settled.outcome,
            Outcome::Failed {
                label: AlarmLabel::NonFastForward,
                ..
            }
        ),
        "{:?}",
        offered.settled
    );
    assert!(matches!(m.wait(), Wait::Retry { .. }));
}

#[test]
fn a_save_that_itself_diverged_is_only_reported_and_the_rest_sent() {
    let (mut m, fake) = mirror(Some("main"));
    let save = prefix().diverged(CarriedRef::Root, commit(50));
    fake.set(&root_ref(), commit(50));
    fake.set(&save, commit(70));
    fake.0.borrow_mut().held.insert(commit(50));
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
    let sent: Vec<RemoteRef> = fake.pushes()[0].iter().map(|u| u.name().clone()).collect();
    assert!(!sent.contains(&save), "the diverged save is left as it is");
    assert!(
        sent.contains(&published()),
        "the published branch still goes"
    );
    assert!(sent.contains(&volume_row()));
    // Divergence does not back off.
    assert!(matches!(m.wait(), Wait::Built { .. }));
}

#[test]
fn a_refused_root_is_not_held() {
    let (mut m, fake) = mirror(None);
    fake.0
        .borrow_mut()
        .refused
        .insert(root_ref().as_str().to_owned());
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
    assert_eq!(
        fake.get(&volume_row()),
        Some(commit(101)),
        "the rest landed"
    );
}

/// What a push says is never its result: a push that says it landed but
/// dropped a ref has that ref refused, and one that says it did not land
/// but did has nothing refused. Mutation: take a ref as landed from the
/// push's report → red.
#[test]
fn a_mirror_reads_its_result_by_listing() {
    let (mut m, fake) = mirror(None);
    fake.0
        .borrow_mut()
        .drops
        .insert(root_ref().as_str().to_owned());
    let offered = m.offer(&carried(1, 1), Woke::Built).unwrap();
    assert!(
        matches!(
            &offered.settled.outcome,
            Outcome::Pushed { root_held: false, refused, .. } if refused.len() == 1 && refused[0].0 == root_ref()
        ),
        "{:?}",
        offered.settled
    );
    let (mut m, fake) = mirror(None);
    fake.0.borrow_mut().says = Some(Pushed::NotLanded {
        label: AlarmLabel::Unreachable,
        message: "the connection was lost".into(),
    });
    let offered = m.offer(&carried(1, 1), Woke::Built);
    assert_eq!(outcome(&offered), &clean());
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
    fake.0.borrow_mut().ancestry = vec![(commit(222), commit(101))];
    assert!(m.finish(&rows).is_some());
    // After a failure: attempted again, never retried within it.
    fake.fail_list(unreachable_remote());
    m.offer(&carried(4, 4), Woke::Built);
    let lists = fake.0.borrow().lists;
    assert!(m.finish(&carried(4, 4)).is_some());
    assert!(fake.0.borrow().lists > lists);
    // Held by another volume: nothing more at the stop.
    let (mut held, fake) = mirror(None);
    fake.set(&root_ref(), commit(50));
    fake.0.borrow_mut().owners = vec![(commit(50), TipOwner::Volume(volume_id(2)))];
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
    assert_eq!(fake.0.borrow().lists, 0);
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
        label: AlarmLabel::Unreachable,
        message: String::new(),
        retry_in: Duration::ZERO,
    }));
    // A mirror is settled through a point only by an attempt at or past it.
    let (mut m, _fake) = mirror(None);
    assert!(!m.stop_may_end(BuiltPoint(1)));
    m.offer(&carried(2, 1), Woke::Built);
    assert!(m.stop_may_end(BuiltPoint(1)));
    assert!(m.stop_may_end(BuiltPoint(2)));
    assert!(!m.stop_may_end(BuiltPoint(3)));
}

/// A settling stop attempts until the remote is settled through its point:
/// a holder is attempted again, as `finish` would not, and a settled point
/// is not.
#[test]
fn a_settling_stop_attempts_until_settled() {
    let (mut m, fake) = mirror(None);
    fake.set(&root_ref(), commit(50));
    fake.0.borrow_mut().owners = vec![(commit(50), TipOwner::Volume(volume_id(2)))];
    m.offer(&carried(1, 1), Woke::Built);
    assert!(m.finish(&carried(1, 1)).is_none(), "finish skips a holder");
    assert!(!m.stop_may_end(BuiltPoint(1)));
    let again = m.settle(&carried(1, 1)).expect("attempted again");
    assert!(matches!(again.settled.outcome, Outcome::HeldBy { .. }));
    // The holder gone: the next attempt pushes and settles.
    fake.0.borrow_mut().refs.clear();
    let pushed = m.settle(&carried(1, 1)).expect("attempted again");
    assert!(settles(&pushed.settled.outcome), "{:?}", pushed.settled);
    assert!(m.stop_may_end(BuiltPoint(1)));
    assert!(m.settle(&carried(1, 1)).is_none(), "settled: nothing to do");
    assert_eq!(fake.pushes().len(), 1);
}
