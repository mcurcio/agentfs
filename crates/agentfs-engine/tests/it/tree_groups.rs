//! Database groups on one tree (docs/trees.md, "Members and points"): a
//! member is an ordinary file of the tree's untracked area whose calls a
//! view reports; each trigger records one point, every member's written
//! pieces copied at one instant, before the call returns. Each test does
//! the file operations a view does on the area, between the reports, as
//! SQLite's calls would make them, and reads every point back from history
//! through its pieces alone.
#![allow(
    clippy::disallowed_methods,
    reason = "a test is its own composition root and reads the store History writes"
)]
#![cfg_attr(
    not(feature = "failpoints"),
    allow(unused_imports, dead_code, reason = "two tests need failpoints")
)]

use std::fs::{self, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use agentfs_clients::ClientsService;
use agentfs_contracts::TreeId;
use agentfs_contracts::caps::{LaunchCap, LaunchScope, Minter};
use agentfs_contracts::clients::{Binding, Clients, Consistency, Grant};
use agentfs_contracts::name::{ClientLabel, LauncherId};
use agentfs_contracts::pod::PodContext;
use agentfs_contracts::ports::{Event, EventSink};
use agentfs_engine::session::{Sessions, TreeSession};
use agentfs_engine::store::TreeStore;
use agentfs_engine::tree_actor::Recording;
use agentfs_trees::TreesService;
use trees::{ATTRS, fanned, identity};

use crate::trees;

const ROOT: TreeId = TreeId::Root;
const PIECE: usize = 4096;
const RULES: &str = "*.db* agentfs.commit=fsync agentfs.group=sqlite\n*.log agentfs.commit=fsync\n";

#[derive(Clone, Default)]
struct Events(std::rc::Rc<std::cell::RefCell<Vec<Event>>>);

impl EventSink for Events {
    fn publish(&mut self, event: Event) {
        self.0.borrow_mut().push(event);
    }
}

type Service = ClientsService<TreeStore, Sessions, TreesService<TreeStore, Events>, Events>;

/// One run of a volume: its recording, sessions, Clients and one writer's
/// session on the root.
struct Run {
    recording: Arc<Recording>,
    session: TreeSession,
    _clients: Service,
}

fn cap() -> LaunchCap {
    LaunchCap::mint(
        &Minter::new(),
        LauncherId::parse("cli").unwrap(),
        LaunchScope::Root,
    )
}

/// A volume with [`RULES`] in its git directory, made and reopened.
fn volume(dir: &Path) {
    drop(Recording::create(dir, &identity(), None, &PodContext::default()).expect("creates"));
    let info = dir.join("history.git/info");
    fs::create_dir_all(&info).unwrap();
    fs::write(info.join("attributes"), RULES).unwrap();
}

fn open(dir: &Path) -> Run {
    let recording = Recording::open(dir, &PodContext::default()).expect("opens");
    let store = TreeStore::new(Arc::clone(&recording));
    let events = Events::default();
    let forks = TreesService::restore(store.clone(), events.clone()).unwrap();
    let sessions = Sessions::new(Arc::clone(&recording));
    let mut clients =
        ClientsService::restore(store, sessions.clone(), forks, events, Minter::new()).unwrap();
    let binding: Binding = clients
        .attach(
            Grant::live_read_write(ROOT, Consistency::PerFile),
            ClientLabel::parse("w").unwrap(),
            PodContext::default(),
            sessions.open(),
            &cap(),
        )
        .unwrap();
    let session = sessions.session(binding.session).expect("bound");
    Run {
        recording,
        session,
        _clients: clients,
    }
}

impl Run {
    fn area(&self) -> PathBuf {
        self.session.untracked_area().unwrap().path().to_owned()
    }

    /// `bytes` written at `at` to member `path`'s area file through open
    /// `handle`, reported before (as the view does).
    fn write(&self, path: &str, handle: u64, at: u64, bytes: &[u8]) {
        let mut call = self.session.member(path).unwrap();
        call.writing(handle, at..at + bytes.len() as u64).unwrap();
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(self.area().join(path))
            .unwrap();
        file.write_all_at(bytes, at).unwrap();
    }

    fn open_member(&self, path: &str) -> u64 {
        let file = self.area().join(path);
        if !file.exists() {
            fs::write(&file, b"").unwrap();
        }
        self.session.member(path).unwrap().opened().unwrap()
    }

    fn sync(&self, path: &str, handle: u64) {
        self.session.member(path).unwrap().synced(handle).unwrap();
    }

    fn close(&self, path: &str, handle: u64) {
        self.session.member(path).unwrap().closed(handle).unwrap();
    }

    fn unlink(&self, path: &str) {
        fs::remove_file(self.area().join(path)).unwrap();
        self.session.member(path).unwrap().unlinked().unwrap();
    }

    fn truncate(&self, path: &str, handle: u64, to: u64) {
        let mut call = self.session.member(path).unwrap();
        call.truncating(handle, to).unwrap();
        OpenOptions::new()
            .write(true)
            .open(self.area().join(path))
            .unwrap()
            .set_len(to)
            .unwrap();
        call.truncated(handle, to).unwrap();
    }

    fn settle(&self) {
        self.recording.settle().unwrap();
    }

    /// The root's points once every record is built, newest first.
    fn points(&self, dir: &Path) -> Vec<String> {
        self.settle();
        points(dir)
    }
}

fn git(dir: &Path, args: &[&str]) -> Vec<u8> {
    let out = Command::new("git")
        .env("GIT_DIR", dir.join("history.git"))
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    out.stdout
}

fn text(dir: &Path, args: &[&str]) -> String {
    String::from_utf8(git(dir, args)).unwrap()
}

/// The root's commits whose subject is a point's, newest first.
fn points(dir: &Path) -> Vec<String> {
    text(dir, &["log", "--format=%H %s", "root"])
        .lines()
        .filter(|line| line[41..].starts_with("Point by "))
        .map(|line| line[..40].to_owned())
        .collect()
}

/// Member `name`'s bytes at `commit`, read back from its pieces alone, in
/// index order, cut to the length its `lines/` leaf holds; `None` where the
/// commit holds no member of that name.
fn member_at(dir: &Path, commit: &str, name: &str) -> Option<Vec<u8>> {
    let leaf = format!("{commit}:lines/{}", fanned(name));
    let out = Command::new("git")
        .env("GIT_DIR", dir.join("history.git"))
        .args(["cat-file", "-p", &leaf])
        .output()
        .unwrap();
    if !out.status.success() {
        return None;
    }
    let leaf: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let kept = &leaf[3]["pieces"];
    assert_eq!(kept["piece"], PIECE, "{leaf}");
    let length = kept["length"].as_u64().unwrap() as usize;
    let folder = format!("pieces/{}", fanned(name));
    let listed = text(dir, &["ls-tree", "-r", commit, &format!("{folder}/")]);
    let mut bytes = Vec::new();
    let mut count = 0;
    for line in listed.lines() {
        let (_, path) = line.split_once('\t').unwrap();
        let index = path[folder.len() + 1..].replace('/', "");
        assert_eq!(
            usize::from_str_radix(&index, 16).unwrap(),
            count,
            "every index"
        );
        let oid = line.split_whitespace().nth(2).unwrap();
        bytes.extend(git(dir, &["cat-file", "blob", oid]));
        count += 1;
    }
    assert_eq!(
        count,
        length.div_ceil(PIECE),
        "exactly ceil(length/4096) pieces"
    );
    assert_eq!(bytes.len(), length);
    Some(bytes)
}

fn format_of(dir: &Path, commit: &str) -> String {
    text(dir, &["log", "-1", "--format=%B", commit])
        .lines()
        .find(|line| line.starts_with("Agentfs-Format:"))
        .unwrap()
        .to_owned()
}

fn page(seed: u8) -> Vec<u8> {
    (0..PIECE)
        .map(|i| (i as u8).wrapping_mul(7) ^ seed)
        .collect()
}

/// One rollback transaction as SQLite's `delete` mode makes it: the
/// `-journal` written and synced, the database written and synced while
/// the journal is hot (no point), then the journal unlinked: one point,
/// holding the database and no journal, before the unlink returns.
#[test]
fn a_rollback_transaction_is_one_point_at_the_journals_unlink() {
    let tmp = tempfile::tempdir().unwrap();
    volume(tmp.path());
    let run = open(tmp.path());
    let db = run.open_member("s.db");
    run.write("s.db", db, 0, &[page(1), page(2)].concat());
    run.sync("s.db", db);
    let first = run.points(tmp.path());
    assert_eq!(first.len(), 1, "a sync outside a hot journal is a point");

    let journal = run.open_member("s.db-journal");
    run.write("s.db-journal", journal, 0, &page(9));
    run.sync("s.db-journal", journal);
    run.write("s.db", db, PIECE as u64, &page(3));
    run.sync("s.db", db);
    assert_eq!(
        run.points(tmp.path()).len(),
        1,
        "no point while the journal is hot"
    );
    run.close("s.db-journal", journal);
    run.unlink("s.db-journal");
    let after = run.points(tmp.path());
    assert_eq!(after.len(), 2, "the unlink is the commit: one point");
    run.settle();
    let point = &after[0];
    assert_eq!(
        member_at(tmp.path(), point, "s.db").unwrap(),
        [page(1), page(3)].concat()
    );
    assert_eq!(member_at(tmp.path(), point, "s.db-journal"), None);
    assert_eq!(format_of(tmp.path(), point), "Agentfs-Format: envelope-3");
    // The earlier point is still its own instant.
    assert_eq!(
        member_at(tmp.path(), &first[0], "s.db").unwrap(),
        [page(1), page(2)].concat()
    );
    // A point writes only the pieces its calls changed: the first stays.
    let piece = |commit: &str, index: &str| {
        text(
            tmp.path(),
            &[
                "rev-parse",
                &format!("{commit}:pieces/{}/{index}", fanned("s.db")),
            ],
        )
    };
    assert_eq!(piece(point, "00/00/00/00"), piece(&first[0], "00/00/00/00"));
    assert_ne!(piece(point, "00/00/00/01"), piece(&first[0], "00/00/00/01"));
}

/// WAL mode at `FULL`: a commit is the `-wal`'s fsync, a point holding the
/// log beside the database; a checkpoint's fsync of the database is one
/// too, and the log's reset is in the next.
#[test]
fn a_wal_commit_is_a_point_with_its_log() {
    let tmp = tempfile::tempdir().unwrap();
    volume(tmp.path());
    let run = open(tmp.path());
    let db = run.open_member("w.db");
    run.write("w.db", db, 0, &page(1));
    let wal = run.open_member("w.db-wal");
    run.write("w.db-wal", wal, 0, &[page(6), page(7)].concat());
    run.sync("w.db-wal", wal);
    let made = run.points(tmp.path());
    assert_eq!(made.len(), 1, "the log's fsync is the commit");
    assert_eq!(
        member_at(tmp.path(), &made[0], "w.db-wal").unwrap(),
        [page(6), page(7)].concat(),
        "the -wal in the point"
    );
    assert_eq!(member_at(tmp.path(), &made[0], "w.db").unwrap(), page(1));
    // The checkpoint: the database written and synced, then the log reset.
    run.write("w.db", db, 0, &page(7));
    run.sync("w.db", db);
    run.truncate("w.db-wal", wal, 0);
    run.close("w.db-wal", wal);
    run.close("w.db", db);
    let made = run.points(tmp.path());
    assert_eq!(made.len(), 3, "the checkpoint's sync, then the last close");
    assert_eq!(member_at(tmp.path(), &made[1], "w.db").unwrap(), page(7));
    assert_eq!(member_at(tmp.path(), &made[0], "w.db-wal").unwrap(), b"");
}

/// A point another trigger makes while the `-journal` is hot holds the hot
/// journal beside its database, both at one instant, and no `-shm`.
#[test]
fn a_point_inside_a_transaction_holds_the_hot_journal_beside_its_database() {
    let tmp = tempfile::tempdir().unwrap();
    volume(tmp.path());
    let run = open(tmp.path());
    // Members live in tracked directories: `d` is one.
    run.session.lock().unwrap().mkdir("d", ATTRS).unwrap();
    fs::create_dir_all(run.area().join("d")).unwrap();
    let db = run.open_member("d/s.db");
    run.write("d/s.db", db, 0, &page(1));
    let journal = run.open_member("d/s.db-journal");
    run.write("d/s.db-journal", journal, 0, &page(8));
    run.sync("d/s.db-journal", journal);
    run.write("d/s.db", db, 0, &page(2));
    fs::write(run.area().join("d/s.db-shm"), b"rebuilt").unwrap();
    // The group's last write-open closes with the journal hot.
    run.close("d/s.db", db);
    run.close("d/s.db-journal", journal);
    let made = run.points(tmp.path());
    assert_eq!(made.len(), 1);
    run.settle();
    assert_eq!(member_at(tmp.path(), &made[0], "d/s.db").unwrap(), page(2));
    assert_eq!(
        member_at(tmp.path(), &made[0], "d/s.db-journal").unwrap(),
        page(8),
        "the hot journal beside its database"
    );
    let listed = text(tmp.path(), &["ls-tree", "-r", "--name-only", &made[0]]);
    assert!(!listed.contains("s.db-shm"), "{listed}");
}

/// A cut deletes the pieces past the new length and rewrites the last; a
/// growth past a hole stores every index, the hole's as zeros; an empty
/// member has no folder.
#[test]
fn truncates_and_holes_restore_exactly() {
    let tmp = tempfile::tempdir().unwrap();
    volume(tmp.path());
    let run = open(tmp.path());
    let log = run.open_member("app.log");
    run.write("app.log", log, 0, &[page(1), page(2), page(3)].concat());
    run.sync("app.log", log);
    run.truncate("app.log", log, PIECE as u64 + 10);
    run.sync("app.log", log);
    run.write("app.log", log, 4 * PIECE as u64, b"tail");
    run.sync("app.log", log);
    run.truncate("app.log", log, 0);
    run.sync("app.log", log);
    run.settle();
    let made = run.points(tmp.path());
    assert_eq!(made.len(), 4);
    let cut = [page(1), page(2)[..10].to_vec()].concat();
    assert_eq!(member_at(tmp.path(), &made[2], "app.log").unwrap(), cut);
    let mut grown = cut.clone();
    grown.resize(4 * PIECE, 0);
    grown.extend(b"tail");
    assert_eq!(member_at(tmp.path(), &made[1], "app.log").unwrap(), grown);
    assert_eq!(member_at(tmp.path(), &made[0], "app.log").unwrap(), b"");
    let listed = text(tmp.path(), &["ls-tree", "-r", "--name-only", &made[0]]);
    assert!(
        !listed.contains("pieces/"),
        "an empty member has no folder: {listed}"
    );
}

/// A stop that was not clean: the next open records each group whole, a
/// write no call reported included, before any call; a clean stop's open
/// makes no point.
#[test]
fn an_open_after_a_stop_that_was_not_clean_makes_a_recovery_point() {
    let tmp = tempfile::tempdir().unwrap();
    volume(tmp.path());
    let run = open(tmp.path());
    let db = run.open_member("s.db");
    run.write("s.db", db, 0, &page(1));
    run.sync("s.db", db);
    let area = run.area();
    drop(run);
    assert!(
        tmp.path().join("clean-stop").exists(),
        "a clean stop's mark"
    );
    // A clean stop's open makes no point.
    let run = open(tmp.path());
    assert_eq!(run.points(tmp.path()).len(), 1);
    drop(run);
    // As a kill leaves it: no mark, and bytes no point holds.
    fs::remove_file(tmp.path().join("clean-stop")).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(area.join("s.db"))
        .unwrap()
        .write_all_at(&page(5), PIECE as u64)
        .unwrap();
    let run = open(tmp.path());
    let made = run.points(tmp.path());
    assert_eq!(made.len(), 2, "the recovery point");
    run.settle();
    assert_eq!(
        member_at(tmp.path(), &made[0], "s.db").unwrap(),
        [page(1), page(5)].concat()
    );
    let subject = text(tmp.path(), &["log", "-1", "--format=%s", &made[0]]);
    assert!(subject.starts_with("Point by agentfs"), "{subject}");
}

/// A point's copy that fails leaves no point and its batches unread; the
/// group's next point copies every member whole.
#[cfg(feature = "failpoints")]
#[test]
fn a_copy_cut_short_leaves_no_point_and_the_next_copies_all() {
    for place in ["tree.point_copy", "tree.point_before_step"] {
        let tmp = tempfile::tempdir().unwrap();
        volume(tmp.path());
        let run = open(tmp.path());
        let db = run.open_member("s.db");
        // Two batches: past one MiB, first at its full length.
        let big: Vec<u8> = (0..(1 << 20) + PIECE).map(|i| (i % 251) as u8).collect();
        run.write("s.db", db, 0, &vec![1; big.len()]);
        run.sync("s.db", db);
        run.write("s.db", db, 0, &big);
        let failing = agentfs_failpoints::configure(&format!("{place}=error")).unwrap();
        let failed = run.session.member("s.db").unwrap().synced(db);
        assert!(failed.is_err(), "{place}: the sync fails");
        drop(failing);
        assert_eq!(run.points(tmp.path()).len(), 1, "{place}: no point");
        // The next point holds every member whole, the failed copy's
        // writes among them.
        run.write("s.db", db, 0, &page(4));
        run.sync("s.db", db);
        run.settle();
        let made = run.points(tmp.path());
        assert_eq!(made.len(), 2, "{place}");
        let mut want = big.clone();
        want[..PIECE].copy_from_slice(&page(4));
        assert_eq!(
            member_at(tmp.path(), &made[0], "s.db").unwrap(),
            want,
            "{place}"
        );
        drop(run);
        // Reopened after a kill: the lost batches are never read.
        fs::remove_file(tmp.path().join("clean-stop")).ok();
        let run = open(tmp.path());
        run.settle();
        assert_eq!(
            run.points(tmp.path()).len(),
            3,
            "{place}: the recovery point"
        );
    }
}
