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
        retries: Vec::new(),
        patterns: Vec::new(),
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
    // One step: the row's event is the landing's own.
    let event = |rev: &str| {
        git(
            &state,
            &[
                "log",
                "-1",
                "--format=%(trailers:key=Agentfs-Event,valueonly)",
                rev,
            ],
        )
    };
    let landed = event("refs/heads/root");
    assert!(!landed.is_empty());
    assert_eq!(event("refs/agentfs/branch"), landed);
}

/// Changed on both sides: nothing of it lands, and it is kept. A second
/// change made over it, holding the line it lost, is judged on that change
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

    // The refused line as its author left it, and another of the same file:
    // only what this change did is judged, and it lands alone.
    let next = [outside.file("a", b"one\ntheirs\nthree\nfour\nFIVE\n")];
    let change = outside.plan(&v, lost.beneath, &next);
    v.rec.record_outside(&change, &source(3)).unwrap();
    v.take_all();
    assert_eq!(
        v.read(ROOT, "a").unwrap(),
        b"one\nours\nthree\nfour\nFIVE\n"
    );
    assert_eq!(v.read(ROOT, "d/b").unwrap(), b"x\n");
    assert_eq!(row(&v).settled.unwrap().commit, commit(3));
    assert_eq!(row(&v).untold.len(), 2);
    assert_eq!(row(&v).untold[1].verdict, BranchVerdict::Landed);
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

fn removed(path: &str) -> PatchChange {
    PatchChange::File {
        path: TreeName::new(path).unwrap(),
        to: None,
    }
}

fn link(outside: &Outside, path: &str, target: &[u8]) -> PatchChange {
    let PatchChange::File { path, to } = outside.file(path, target) else {
        unreachable!("a file");
    };
    PatchChange::File {
        path,
        to: to.map(|(blob, _)| (blob, 0o120000)),
    }
}

/// What no program could make in the volume is refused like any other path
/// it cannot record: one that landed would keep the volume from opening.
#[test]
fn r20_a_name_the_volume_could_not_write_refuses_the_whole_change() {
    let dir = tempfile::tempdir().unwrap();
    let (v, outside, base) = volume(dir.path());
    let wide = "\u{5b57}".repeat(86);
    let long = vec!["n".repeat(250); 13].join("/");
    let deep = vec!["d"; 300].join("/");
    let bad = [
        outside.file(&wide, b"x\n"),
        outside.file(&long, b"x\n"),
        outside.file(&deep, b"x\n"),
        link(&outside, "empty", b""),
        link(&outside, "nul", b"a\0b"),
        link(&outside, "far", &[b'a'; 5000]),
    ];
    for one in &bad {
        let both = [outside.file("a", b"theirs\n"), one.clone()];
        let change = outside.plan(&v, base, &both);
        assert_eq!(change.unsupported(), [one.path().as_str().to_owned()]);
        assert!(!change.is_empty());
    }
    // The longest of each is a name like any other.
    let fits = [
        outside.file(&"n".repeat(255), b"x\n"),
        outside.file(&vec!["d"; 256].join("/"), b"x\n"),
        outside.file(&vec!["n".repeat(250); 12].join("/"), b"x\n"),
        link(&outside, "far", &[b'a'; 4095]),
    ];
    let change = outside.plan(&v, base, &fits);
    assert!(change.unsupported().is_empty());
    v.rec.record_outside(&change, &source(2)).unwrap();
    v.take_all();
    assert_eq!(row(&v).untold[0].verdict, BranchVerdict::Landed);
    drop(v);
    let v = Volume::open(&dir.path().join("state"));
    assert_eq!(v.read(ROOT, &"n".repeat(255)).unwrap(), b"x\n");
}

/// A file over the largest the volume records is refused like any other path
/// it cannot record.
#[test]
fn r20_a_file_over_the_largest_refuses_the_whole_change() {
    let dir = tempfile::tempdir().unwrap();
    let (v, outside, base) = volume(dir.path());
    v.rec.set_largest_file(Some(100)).unwrap();
    let both = [
        outside.file("fits", &[b'x'; 100]),
        outside.file("large", &[b'x'; 101]),
    ];
    let change = outside.plan(&v, base, &both);
    assert_eq!(change.unsupported(), ["large"]);
}

/// A file in the place of a directory that holds what the branch does not
/// show is refused, naming that path; the rest of the change is kept, so the
/// next one is judged on it and carries nothing refused in.
#[test]
fn r20_a_directory_with_hidden_files_is_never_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let mut v = Volume::create(&dir.path().join("state"));
    let agent = v.agent();
    save(&agent, "a", LINES);
    save(&agent, "r/x", b"x\n");
    save(&agent, "r/.git/HEAD", b"ref: refs/heads/main\n");
    let base = v.head();
    follow(&v, 1, base);
    let outside = Outside::new(dir.path());

    let theirs = [
        outside.file("a", b"one\nTWO\nthree\nfour\nfive\n"),
        removed("r/x"),
        outside.file("r", b"a file now\n"),
    ];
    let change = outside.plan(&v, base, &theirs);
    assert_eq!(change.unsupported(), ["r".to_owned()]);
    v.rec.record_outside(&change, &source(2)).unwrap();
    v.take_all();
    assert_eq!(v.read(ROOT, "a").unwrap(), LINES);
    assert_eq!(v.read(ROOT, "r/x").unwrap(), b"x\n");

    let beneath = row(&v).settled.unwrap().beneath;
    let next = [
        outside.file("a", b"one\nTWO\nthree\nfour\nFIVE\n"),
        // Taken back: the volume never held it.
        removed("r"),
    ];
    let change = outside.plan(&v, beneath, &next);
    assert!(change.unsupported().is_empty());
    v.rec.record_outside(&change, &source(3)).unwrap();
    v.take_all();
    assert_eq!(v.read(ROOT, "a").unwrap(), b"one\ntwo\nthree\nfour\nFIVE\n");
}

/// A file made a link, or a link a file, is one change of one path: it lands
/// on a root that moved elsewhere, and on one that did not.
#[test]
fn r20_a_file_made_a_link_lands_beside_other_edits() {
    for moved in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (mut v, outside, base) = volume(dir.path());
        if moved {
            save(&v.agent(), "d/b", b"y\n");
        }
        let change = outside.plan(&v, base, &[link(&outside, "a", b"d/b")]);
        v.rec.record_outside(&change, &source(2)).unwrap();
        v.take_all();
        assert_eq!(row(&v).untold[0].verdict, BranchVerdict::Landed, "{moved}");

        let beneath = row(&v).settled.unwrap().beneath;
        if moved {
            save(&v.agent(), "d/b", b"z\n");
        }
        let change = outside.plan(&v, beneath, &[outside.file("a", b"a file\n")]);
        v.rec.record_outside(&change, &source(3)).unwrap();
        v.take_all();
        assert_eq!(row(&v).untold[1].verdict, BranchVerdict::Landed, "{moved}");
        assert_eq!(v.read(ROOT, "a").unwrap(), b"a file\n");
    }
}

/// Changed live too, the path it made a link is a clash.
#[test]
fn r20_a_file_made_a_link_clashes_with_its_live_edit() {
    let dir = tempfile::tempdir().unwrap();
    let (mut v, outside, base) = volume(dir.path());
    let ours = b"one\nours\nthree\nfour\nfive\n";
    save(&v.agent(), "a", ours);
    let change = outside.plan(&v, base, &[link(&outside, "a", b"d/b")]);
    v.rec.record_outside(&change, &source(2)).unwrap();
    v.take_all();
    assert!(row(&v).untold[0].verdict.held());
    assert_eq!(v.read(ROOT, "a").unwrap(), ours);
}

/// A source whose branch the volume does not follow is refused before
/// anything is recorded: no take could settle it.
#[test]
fn r20_a_branch_not_followed_records_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut v = Volume::create(&dir.path().join("state"));
    save(&v.agent(), "a", LINES);
    let outside = Outside::new(dir.path());
    let base = v.head();
    let change = outside.plan(&v, base, &[outside.file("a", b"theirs\n")]);
    assert!(v.rec.record_outside(&change, &source(2)).is_err());
    follow(&v, 1, base);
    let mut other = source(2);
    other.remote = RemoteName::parse("other").unwrap();
    assert!(v.rec.record_outside(&change, &other).is_err());
    assert_eq!(v.rec.outside_queued().unwrap(), []);
}
