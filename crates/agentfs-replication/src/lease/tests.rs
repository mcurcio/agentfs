//! The lease over in-memory ports: the one pending and the grants. Its tests
//! on real git are agentfs-transport's (`tests/lease.rs`).

use std::collections::BTreeMap;

use agentfs_contracts::audit::UnixNanos;
use agentfs_contracts::caps::{Minter, PublishCap};
use agentfs_contracts::name::VolumeName;
use agentfs_contracts::phase::{Phase, PhaseRecord, PhaseStamp, PhaseStore, StoreError, Writer};
use agentfs_contracts::remote::{Expect, LineReadError};
use agentfs_contracts::replication::BuiltPoint;
use agentfs_contracts::replication::line::encode;
use agentfs_contracts::volume::VolumeId;

use super::*;

/// A home and a kept repository in memory.
#[derive(Default)]
struct Fake {
    refs: BTreeMap<String, CommitId>,
    lines: BTreeMap<CommitId, LineCommit>,
    next: u8,
    pushes: Vec<Vec<RefUpdate>>,
    /// Each push answers this, and changes nothing, while set.
    refuse: Option<Pushed>,
    /// Commits the kept repository lacks: a line commit naming one is
    /// refused, as `git commit-tree` refuses a missing parent.
    missing: std::collections::BTreeSet<CommitId>,
    /// Each fetch fails with this while set (the home down).
    fetch_fails: Option<RemoteFailure>,
    /// Whether a fetch brings the `missing` commits (the home holds them).
    home_holds: bool,
    fetches: usize,
    /// Each commit with an ancestor of it.
    after: std::collections::BTreeSet<(CommitId, CommitId)>,
}

impl Remote for Fake {
    fn list(&mut self, patterns: &[&str]) -> Result<BTreeMap<String, CommitId>, RemoteFailure> {
        Ok(self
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

    /// As git's: a ref the home lacks is refused.
    fn fetch(&mut self, refs: &[RemoteRef], _: Depth) -> Result<(), RemoteFailure> {
        self.fetches += 1;
        if let Some(failure) = &self.fetch_fails {
            return Err(failure.clone());
        }
        if let Some(absent) = refs.iter().find(|r| !self.refs.contains_key(r.as_str())) {
            return Err(RemoteFailure::NotSent {
                label: AlarmLabel::Unreachable,
                message: format!("couldn't find remote ref {}", absent.as_str()),
            });
        }
        if self.home_holds {
            self.missing.clear();
        }
        Ok(())
    }

    fn push(&mut self, updates: &[RefUpdate], atomic: bool) -> Result<Pushed, RemoteFailure> {
        assert!(atomic);
        self.pushes.push(updates.to_vec());
        if let Some(refused) = &self.refuse {
            return Ok(refused.clone());
        }
        let holds = updates.iter().all(|u| {
            let now = self.refs.get(u.name().as_str());
            match u.expect() {
                Expect::Absent => now.is_none(),
                Expect::Lease(was) => now == Some(&was.commit()),
                Expect::Forward => true,
            }
        });
        if !holds {
            return Ok(Pushed::NotLanded {
                label: AlarmLabel::SwapLost,
                message: "stale info".into(),
            });
        }
        for u in updates {
            self.refs.insert(u.name().as_str().to_owned(), u.to());
        }
        Ok(Pushed::Landed)
    }
}

impl LineObjects for Fake {
    fn write_line(&mut self, line: &LineCommit) -> Result<LineValue, LocalFailure> {
        if let Some(absent) = parents(line).iter().find(|p| self.missing.contains(p)) {
            return Err(LocalFailure {
                message: format!("fatal: {absent:?} is not a valid object"),
            });
        }
        self.next += 1;
        let at = CommitId::from_bytes([self.next; 20]);
        self.lines.insert(at, line.clone());
        Ok(LineValue::decoded(at, &encode(line)).unwrap().0)
    }

    fn read_line(&mut self, at: CommitId) -> Result<(LineValue, LineCommit), LineReadError> {
        let line = self.lines.get(&at).cloned().ok_or_else(|| {
            LineReadError::Local(LocalFailure {
                message: "no such line".into(),
            })
        })?;
        Ok(LineValue::decoded(at, &encode(&line))?)
    }

    fn reaches(&mut self, tip: CommitId, of: CommitId) -> Result<bool, LocalFailure> {
        Ok((tip == of || self.after.contains(&(tip, of))) && !self.missing.contains(&tip))
    }

    fn owner(
        &mut self,
        _: CommitId,
    ) -> Result<agentfs_contracts::replication::TipOwner, LocalFailure> {
        unreachable!("the lease reads owners from its line")
    }
}

/// A phase record in memory: the only way to a [`Recorded`].
#[derive(Default)]
struct Memory(Option<PhaseRecord>);

impl PhaseStore for Memory {
    type Lock = ();

    fn read(&self) -> Result<Option<PhaseRecord>, StoreError> {
        Ok(self.0.clone())
    }

    fn write(&mut self, phase: Phase, by: Writer, (): &()) -> Result<PhaseRecord, StoreError> {
        let stamp = PhaseStamp {
            at: UnixNanos(1),
            node: label("node"),
            pid: 1,
            by,
        };
        let record = PhaseRecord {
            version: PhaseRecord::VERSION,
            volume: VolumeId(uuid::Uuid::nil()),
            phase,
            created: stamp.clone(),
            changed: stamp,
        };
        self.0 = Some(record.clone());
        Ok(record)
    }
}

/// The test's own minter: a test is its own composition root.
#[allow(
    clippy::disallowed_methods,
    reason = "a test is its own composition root"
)]
fn minter() -> Minter {
    Minter::new()
}

fn label(text: &str) -> Label {
    Label::parse(text).unwrap()
}

fn identity() -> VolumeIdentity {
    VolumeIdentity {
        name: VolumeName::parse("vol").unwrap(),
        id: VolumeId(uuid::Uuid::from_u128(7)),
    }
}

fn tips(root: u8) -> Carried {
    Carried {
        at: BuiltPoint(u64::from(root)),
        root: CommitId::from_bytes([200 + root; 20]),
        collisions: Vec::new(),
        rows: Vec::new(),
        verify: None,
        evidence: None,
    }
}

/// `pending` recorded as a serving cache's.
fn recorded(pending: PendingLine) -> Recorded<PendingLine> {
    let phase = Phase::Serving {
        hold: label("pod-a"),
        line: pending.value,
        pending: Some(pending.value),
    };
    Memory::default().record(phase, pending, &()).unwrap()
}

/// A lease of `hold` on a home whose line is a create.
fn created(hold: &str) -> (HomeLease<Fake>, Landed) {
    let mut lease = HomeLease::new(Fake::default(), identity(), label(hold));
    let first = lease.create(&tips(1)).unwrap();
    (lease, first)
}

/// `send` after a write that did not land sends the same value again,
/// leased at the same previous value: no new pending is built while one is
/// unresolved (F10). Mutation: `send` writes a fresh line commit for each
/// attempt → red.
#[test]
fn one_pending_at_a_time() {
    let (mut lease, first) = created("pod-a");
    let seen = lease.read().unwrap().unwrap();
    let grant = TakeGrant::attached(&PublishCap::mint(&minter()), label("pod-a"));
    let take = lease.prepare_take(&seen, &grant).unwrap();
    let take = recorded(take);
    lease.remote().refuse = Some(Pushed::NotLanded {
        label: AlarmLabel::Unreachable,
        message: "lost".into(),
    });
    assert!(matches!(lease.send(&take), WriteResult::JudgeNext { .. }));
    assert_eq!(lease.judge(&take).unwrap(), Judged::NotLanded);
    lease.remote().refuse = None;
    let WriteResult::Landed { line, .. } = lease.send(&take) else {
        panic!("the same pending lands");
    };
    assert_eq!(line.value(), &take.get().value);
    let sent: Vec<(CommitId, Expect)> = lease.remote().pushes[1..]
        .iter()
        .map(|push| {
            let line = push.last().unwrap();
            (line.to(), line.expect())
        })
        .collect();
    let same = (take.get().value.commit(), Expect::Lease(*first.value()));
    assert_eq!(sent, [same, same]);
}

/// Every grant against a released line, a line held by A, and one held by
/// C: from released any grant for this hold; from held, an attached grant
/// for this hold, or an operator's naming the holder. Mutation: let an
/// `Operator` grant naming A take from C → red.
#[test]
fn take_needs_its_grant() {
    let minter = minter();
    let publish = PublishCap::mint(&minter);
    let attached = |pod: &str| TakeGrant::attached(&publish, label(pod));
    let operator = |from: &str| TakeGrant::operator(&minter, label(from));
    // Released: a create.
    let (mut lease, _) = created("pod-b");
    let released = lease.read().unwrap().unwrap();
    assert!(lease.prepare_take(&released, &attached("pod-b")).is_ok());
    assert!(lease.prepare_take(&released, &operator("pod-a")).is_ok());
    assert_eq!(
        lease.prepare_take(&released, &attached("pod-x")),
        Err(TakeRefused::OtherPod {
            granted: label("pod-x")
        })
    );
    // Held by A, and held by C.
    for holder in ["pod-a", "pod-c"] {
        let (mut other, _) = created(holder);
        let seen = other.read().unwrap().unwrap();
        let take = other
            .prepare_take(&seen, &TakeGrant::attached(&publish, label(holder)))
            .unwrap();
        let WriteResult::Landed { .. } = other.send(&recorded(take)) else {
            panic!("{holder} takes");
        };
        let held = other.read().unwrap().unwrap();
        assert_eq!(held.line.hold(), Some(&label(holder)));
        let mut lease = HomeLease::new(Fake::default(), identity(), label("pod-b"));
        lease.remote().lines = other.remote().lines.clone();
        let taken = lease.prepare_take(&held, &attached("pod-b")).unwrap();
        assert_eq!(taken.line.from(), Some(&label(holder)));
        assert_eq!(taken.line.previous(), Some(&held.value));
        let by_operator = lease.prepare_take(&held, &operator("pod-a"));
        if holder == "pod-a" {
            assert!(by_operator.is_ok());
        } else {
            assert_eq!(
                by_operator,
                Err(TakeRefused::NotGranted {
                    held_by: label(holder)
                })
            );
        }
        assert!(matches!(
            lease.prepare_take(&held, &attached("pod-x")),
            Err(TakeRefused::OtherPod { .. })
        ));
    }
}

/// A line of another volume is refused at a read and at a take (I5).
#[test]
fn another_volumes_line_is_refused() {
    let (mut other, _) = created("pod-a");
    let seen = other.read().unwrap().unwrap();
    let mut lease = HomeLease::new(
        Fake::default(),
        VolumeIdentity {
            id: VolumeId(uuid::Uuid::from_u128(8)),
            ..identity()
        },
        label("pod-a"),
    );
    lease.remote().refs = other.remote().refs.clone();
    lease.remote().lines = other.remote().lines.clone();
    let found = identity().id;
    assert_eq!(lease.read().unwrap_err(), LeaseError::OtherVolume { found });
    let grant = TakeGrant::attached(&PublishCap::mint(&minter()), label("pod-a"));
    assert_eq!(
        lease.prepare_take(&seen, &grant),
        Err(TakeRefused::OtherVolume { found })
    );
    assert_eq!(
        lease.create(&tips(1)).unwrap_err(),
        CreateRefused::OtherVolume { found }
    );
}

/// A landed value read back from the objects it was prepared in is the
/// value the lease landed, line and all, and builds the same next write;
/// a value the objects lack is refused. Mutation: refuse every read-back,
/// or answer one for a value the objects lack → red.
#[test]
fn a_landed_value_reads_back_from_its_objects() {
    let (mut lease, first) = created("pod-a");
    let read = Landed::read_back(lease.remote(), first.value()).unwrap();
    assert_eq!(read, first);
    let (absent, _) =
        LineValue::decoded(CommitId::from_bytes([99; 20]), &encode(first.line())).unwrap();
    assert!(Landed::read_back(lease.remote(), &absent).is_err());
}

/// A release over tips the cache lacks (a take's, before its lay-out's
/// fetch) fetches the line's history first: written once the home holds
/// them; a fetch that fails (the home down) is a remote failure, retried;
/// one that brings nothing is local. Never a line commit written over a
/// missing parent. Mutation: write without fetching → red.
#[test]
fn a_line_over_missing_tips_fetches_them_first() {
    let down = RemoteFailure::NotSent {
        label: AlarmLabel::Unreachable,
        message: "down".into(),
    };
    for (fails, holds) in [(true, true), (false, false), (false, true)] {
        let (mut lease, first) = created("pod-a");
        lease.remote().missing.insert(tips(2).root);
        lease.remote().home_holds = holds;
        lease.remote().fetch_fails = fails.then(|| down.clone());
        let released = lease.prepare_release(&first, &tips(2));
        match (fails, holds) {
            (true, _) => assert_eq!(released.unwrap_err(), LeaseError::Remote(down.clone())),
            (false, false) => assert!(
                matches!(released, Err(LeaseError::Local(_))),
                "{released:?}"
            ),
            (false, true) => {
                let pending = released.unwrap();
                assert_eq!(pending.line.tips(), &tips(2));
            }
        }
        assert_eq!(lease.remote().fetches, 1, "fails {fails}, holds {holds}");
    }
}

/// A line commit over a commit the cache lacks while the home has no line
/// to fetch it from (a create's own tips missing, a line deleted on the
/// home) is a local failure, the cache's own, and nothing is fetched: never
/// a remote failure retried for good. Mutation: fetch whatever the home
/// lacks → red (a remote failure).
#[test]
fn a_missing_parent_with_no_line_to_fetch_is_local() {
    let mut lease = HomeLease::new(Fake::default(), identity(), label("pod-a"));
    lease.remote().missing.insert(tips(1).root);
    assert!(
        matches!(lease.create(&tips(1)), Err(CreateRefused::Local(_))),
        "a create over a tip the cache lost"
    );
    assert_eq!(lease.remote().fetches, 0);
    let (mut lease, first) = created("pod-a");
    let line = lease.prefix.line();
    lease.remote().refs.remove(line.as_str());
    lease.remote().missing.insert(tips(2).root);
    assert!(
        matches!(
            lease.prepare_release(&first, &tips(2)),
            Err(LeaseError::Local(_))
        ),
        "a release once the home's line is gone"
    );
    assert_eq!(lease.remote().fetches, 0);
}

/// A lease of `pod-a` whose take, then a stage of each of `roots`, landed;
/// each root follows the ones before it.
fn staged(roots: &[u8]) -> (HomeLease<Fake>, Vec<Landed>) {
    let (mut lease, _) = created("pod-a");
    let seen = lease.read().unwrap().unwrap();
    let grant = TakeGrant::attached(&PublishCap::mint(&minter()), label("pod-a"));
    let take = recorded(lease.prepare_take(&seen, &grant).unwrap());
    let mut values = Vec::new();
    let WriteResult::Landed { line, .. } = lease.send(&take) else {
        panic!("the take lands");
    };
    values.push(line);
    let mut before = vec![1];
    for root in roots {
        for of in &before {
            let pair = (tips(*root).root, tips(*of).root);
            lease.remote().after.insert(pair);
        }
        before.push(*root);
        let from = values.last().unwrap().clone();
        let stage = recorded(lease.prepare_stage(&from, &tips(*root)).unwrap());
        let WriteResult::Landed { line, diverged } = lease.send(&stage) else {
            panic!("stage {root} lands");
        };
        assert!(diverged.is_empty());
        values.push(line);
    }
    (lease, values)
}

/// The home's line and root put back to `at`'s.
fn put_back(lease: &mut HomeLease<Fake>, at: &Landed) {
    let line = lease.prefix.line().as_str().to_owned();
    let root = lease.prefix.carried(CarriedRef::Root).as_str().to_owned();
    let refs = &mut lease.remote().refs;
    refs.insert(line, at.value().commit());
    refs.insert(root, at.line().tips().root);
}

/// A home that lost this hold's last writes is behind, whether the writer
/// has a write pending or none, and the write built from the value it is at
/// lands, moving the tip forward with nothing saved beside it. Mutation:
/// judge the line another's, or save a tip the home holds an older value of
/// under `diverged/` → red.
#[test]
fn a_home_that_lost_writes_is_behind_and_goes_forward() {
    let (mut lease, values) = staged(&[2, 3]);
    let [_, older, last] = &values[..] else {
        panic!("a take and two stages");
    };
    let next = recorded(lease.prepare_stage(last, &tips(3)).unwrap());
    put_back(&mut lease, older);
    assert_eq!(
        lease.confirm(last.value()).unwrap(),
        Judged::Behind(older.clone())
    );
    assert!(matches!(lease.send(&next), WriteResult::JudgeNext { .. }));
    assert_eq!(lease.judge(&next).unwrap(), Judged::Behind(older.clone()));
    // The line went back and the root did not, or the reverse: either way
    // the next write names the same root and the home ends at it.
    for root in [1, 2, 3] {
        put_back(&mut lease, older);
        let name = lease.prefix.carried(CarriedRef::Root).as_str().to_owned();
        let at = tips(root).root;
        lease.remote().refs.insert(name.clone(), at);
        let again = recorded(lease.prepare_stage(older, &tips(3)).unwrap());
        let WriteResult::Landed { diverged, .. } = lease.send(&again) else {
            panic!("the write from the older value lands, the root at {root}");
        };
        assert!(diverged.is_empty(), "the root at {root}: {diverged:?}");
        assert_eq!(lease.remote().refs[&name], tips(3).root);
    }
    // A tip the line names already is brought forward too.
    let (mut lease, values) = staged(&[2]);
    let name = lease.prefix.carried(CarriedRef::Root).as_str().to_owned();
    lease.remote().refs.insert(name.clone(), tips(1).root);
    let release = recorded(lease.prepare_release(&values[1], &tips(2)).unwrap());
    assert!(matches!(lease.send(&release), WriteResult::Landed { .. }));
    assert_eq!(lease.remote().refs[&name], tips(2).root);
}

/// A save under `diverged/` that this writer's does not follow keeps its
/// value: the writer's goes beside it, and later ones forward that one.
/// Mutation: push over the save there → red (the real git refuses it for
/// ever).
#[test]
fn a_save_that_is_not_this_writers_keeps_its_value() {
    let (mut lease, values) = staged(&[2]);
    let root = lease.prefix.carried(CarriedRef::Root).as_str().to_owned();
    let (operator, stray) = (tips(50).root, tips(51).root);
    lease.remote().refs.insert(root, operator);
    let first = lease.prefix.diverged(CarriedRef::Root, operator);
    let second = lease.prefix.diverged(CarriedRef::Root, stray);
    lease.remote().refs.insert(first.as_str().to_owned(), stray);
    let mut from = values[1].clone();
    for tip in [3, 4] {
        let pair = (tips(4).root, tips(3).root);
        lease.remote().after.insert(pair);
        let stage = recorded(lease.prepare_stage(&from, &tips(tip)).unwrap());
        let WriteResult::Landed { line, diverged } = lease.send(&stage) else {
            panic!("the line moves");
        };
        assert_eq!(diverged[0].saved_as.as_ref(), Some(&second));
        assert_eq!(lease.remote().refs[first.as_str()], stray);
        assert_eq!(lease.remote().refs[second.as_str()], tips(tip).root);
        from = line;
    }
}
