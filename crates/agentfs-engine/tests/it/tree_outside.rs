//! A change made outside the volume (docs/trees.md, "A change made
//! outside"): one step and no fork left, landed or refused whole as a
//! fork's change is, its files branch's row settled in the take's own step,
//! and queued across a restart.

use std::path::{Path, PathBuf};

use agentfs_contracts::TreeId;
use agentfs_contracts::branch::{
    BranchEvent, BranchRow, BranchSource, BranchVerdict, Place, Publish, Settled, Told,
};
use agentfs_contracts::name::RemoteName;
use agentfs_contracts::paths::TreeName;
use agentfs_contracts::ports::BranchStore;
use agentfs_contracts::replication::CommitId;
use agentfs_engine::inbox::PatchChange;
use agentfs_engine::store::TreeStore;
use agentfs_engine::tree_actor::OutsideChange;

use crate::tree_apply::{Volume, git, save};

const ROOT: TreeId = TreeId::Root;
const LINES: &[u8] = b"one\ntwo\nthree\nfour\nfive\n";

fn commit(n: u8) -> CommitId {
    CommitId::from_bytes([n; 20])
}

fn source(n: u8) -> BranchSource {
    BranchSource {
        remote: RemoteName::parse("origin").unwrap(),
        commit: commit(n),
        also: Vec::new(),
    }
}

/// Someone else's repository, sharing nothing with the volume's.
struct Outside(PathBuf);

impl Outside {
    fn new(dir: &Path) -> Self {
        let path = dir.join("outside.git");
        git2::Repository::init_bare(&path).unwrap();
        Self(path)
    }

    fn file(&self, path: &str, bytes: &[u8]) -> PatchChange {
        let blob = git2::Repository::open_bare(&self.0)
            .unwrap()
            .blob(bytes)
            .unwrap();
        PatchChange::File {
            path: TreeName::new(path).unwrap(),
            to: Some((blob, 0o100644)),
        }
    }

    fn plan(&self, v: &Volume, base: CommitId, changes: &[PatchChange]) -> OutsideChange {
        v.rec.plan_outside(&self.0, base, changes, vec![]).unwrap()
    }
}

/// The row as a followed branch has it: commit `n` settled on `version`.
fn follow(v: &Volume, n: u8, version: CommitId) {
    let mut store = TreeStore::new(v.rec.clone());
    let publish = Publish {
        commit: commit(n),
        version,
        on: commit(n),
        at: 0,
    };
    let place = Place {
        remote: "origin".into(),
        branch: "main".into(),
        folder: "config".into(),
    };
    for event in [
        BranchEvent::Placed(place),
        BranchEvent::Sending(publish),
        BranchEvent::Confirmed,
    ] {
        store.record(&event).unwrap();
    }
}

fn row(v: &Volume) -> BranchRow {
    BranchStore::load(&TreeStore::new(v.rec.clone()))
        .unwrap()
        .unwrap()
}

fn volume(dir: &Path) -> (Volume, Outside, CommitId) {
    let mut v = Volume::create(&dir.join("state"));
    let agent = v.agent();
    save(&agent, "a", LINES);
    save(&agent, "d/b", b"x\n");
    let base = v.head();
    follow(&v, 1, base);
    (v, Outside::new(dir), base)
}

/// The whole change lands beside a later edit in one step, with no fork
/// made, and its verdict is in the row once it has.
#[test]
fn r20_it_lands_beside_a_live_edit_and_leaves_no_fork() {
    let dir = tempfile::tempdir().unwrap();
    let (mut v, outside, base) = volume(dir.path());
    save(&v.agent(), "a", b"one\ntwo\nthree\nfour\nFIVE\n");
    let theirs = [
        outside.file("a", b"one\nTWO\nthree\nfour\nfive\n"),
        outside.file("new/c", b"c\n"),
        PatchChange::File {
            path: TreeName::new("d/b").unwrap(),
            to: None,
        },
    ];
    let change = outside.plan(&v, base, &theirs);
    v.rec.record_outside(&change, &source(2)).unwrap();
    assert_eq!(v.rec.outside_queued().unwrap(), [source(2)]);
    v.take_all();

    assert_eq!(v.read(ROOT, "a").unwrap(), b"one\nTWO\nthree\nfour\nFIVE\n");
    assert_eq!(v.read(ROOT, "new/c").unwrap(), b"c\n");
    assert_eq!(v.read(ROOT, "d/b"), None);
    assert_eq!(v.rec.outside_queued().unwrap(), []);
    let state = dir.path().join("state");
    let trees = git(
        &state,
        &["for-each-ref", "--format=%(refname)", "refs/heads/"],
    );
    assert_eq!(trees, "refs/heads/root", "no fork was made");

    let row = row(&v);
    let settled = row.settled.unwrap();
    assert_eq!(settled.commit, commit(2));
    // What it stands for is the change's own commit, on its base.
    let own = settled.beneath.to_string();
    assert_eq!(
        git(&state, &["rev-parse", &format!("{own}^")]),
        base.to_string()
    );
    let merged = git(&state, &["rev-parse", "refs/heads/root^2"]);
    assert_eq!(merged, own);
    assert_eq!(
        row.untold,
        [Told {
            commit: commit(2),
            also: vec![],
            on: commit(1),
            verdict: BranchVerdict::Landed,
        }]
    );
    let message = git(&state, &["log", "-1", "--format=%B", &own]);
    let named = format!("Agentfs-Source: {}", source(2));
    assert!(message.contains(&named), "{message}");
}

/// Changed on both sides: nothing of it lands, and it is kept. A second
/// change made over it, on the very line it lost, is judged on that change
/// and not as if the first had never been.
#[test]
fn r20_a_clash_lands_nothing_and_the_next_is_judged_on_it() {
    let dir = tempfile::tempdir().unwrap();
    let (mut v, outside, base) = volume(dir.path());
    let ours = b"one\nours\nthree\nfour\nfive\n";
    save(&v.agent(), "a", ours);
    let theirs = [
        outside.file("a", b"one\ntheirs\nthree\nfour\nfive\n"),
        outside.file("d/b", b"y\n"),
    ];
    let change = outside.plan(&v, base, &theirs);
    v.rec.record_outside(&change, &source(2)).unwrap();
    v.take_all();
    assert_eq!(v.read(ROOT, "a").unwrap(), ours);
    assert_eq!(v.read(ROOT, "d/b").unwrap(), b"x\n");
    let lost = row(&v).settled.unwrap();
    assert_eq!(
        row(&v).untold[0].verdict,
        BranchVerdict::Conflict {
            paths: vec!["a".into()]
        }
    );

    // Another file of the refused change, and nothing of its clash: it
    // lands alone.
    let next = [outside.file("d/b", b"z\n")];
    let change = outside.plan(&v, lost.beneath, &next);
    v.rec.record_outside(&change, &source(3)).unwrap();
    v.take_all();
    assert_eq!(v.read(ROOT, "a").unwrap(), ours);
    assert_eq!(row(&v).settled.unwrap().commit, commit(3));
    assert_eq!(row(&v).untold.len(), 2);
}

/// A path that cannot be recorded refuses the rest of its change too, on an
/// upstream that never moved as well.
#[test]
fn r20_a_path_it_cannot_record_refuses_the_whole_change() {
    let dir = tempfile::tempdir().unwrap();
    let (v, outside, base) = volume(dir.path());
    let theirs = [outside.file("a", b"theirs\n")];
    let change = v
        .rec
        .plan_outside(&outside.0, base, &theirs, vec!["module".into()])
        .unwrap();
    assert!(!change.is_empty());
    v.rec.record_outside(&change, &source(2)).unwrap();
    v.take_all();
    assert_eq!(v.read(ROOT, "a").unwrap(), LINES);
    assert_eq!(
        row(&v).untold[0].verdict,
        BranchVerdict::Unsupported {
            paths: vec!["module".into()]
        }
    );
    let nothing = outside.plan(&v, base, &[outside.file("a", LINES)]);
    assert!(nothing.is_empty() && nothing.unsupported().is_empty());
}

/// Recorded and not yet taken when the volume stopped: queued again as it
/// was, and taken once.
#[test]
fn r20_it_stays_queued_across_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let (v, outside, base) = volume(dir.path());
    let change = outside.plan(&v, base, &[outside.file("a", b"theirs\n")]);
    v.rec.record_outside(&change, &source(2)).unwrap();
    drop(v);
    // Its bytes are the journal's: the branch's repository may be gone.
    std::fs::remove_dir_all(&outside.0).unwrap();

    let v = Volume::open(&dir.path().join("state"));
    assert_eq!(v.rec.outside_queued().unwrap(), [source(2)]);
    v.take_all();
    assert_eq!(v.read(ROOT, "a").unwrap(), b"theirs\n");
    let after = row(&v);
    assert_eq!(after.untold.len(), 1);
    drop(v);

    let v = Volume::open(&dir.path().join("state"));
    assert_eq!(v.rec.outside_queued().unwrap(), []);
    v.take_all();
    assert_eq!(row(&v), after);
    let Settled {
        commit: settled, ..
    } = after.settled.unwrap();
    assert_eq!(settled, commit(2));
}
