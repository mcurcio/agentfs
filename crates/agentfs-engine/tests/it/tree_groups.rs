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
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use agentfs_clients::ClientsService;
use agentfs_contracts::TreeId;
use agentfs_contracts::caps::{LaunchCap, LaunchScope, Minter};
use agentfs_contracts::clients::{Binding, ClientId, Clients, Consistency, FileOwner, Grant};
use agentfs_contracts::name::{ClientLabel, LauncherId};
use agentfs_contracts::pod::PodContext;
use agentfs_contracts::ports::{Event, EventSink};
use agentfs_engine::session::{MemberAt, MemberCall, MemberJob, Sessions, TreeSession};
use agentfs_engine::store::TreeStore;
use agentfs_engine::tree_actor::Recording;
use agentfs_engine::tree_actor::baseline::Compaction;
use agentfs_trees::TreesService;
use trees::{ATTRS, fanned, identity, stderr_of, writer};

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

type Forks = TreesService<TreeStore, Events>;
type Service = ClientsService<TreeStore, Sessions, Forks, Events>;

/// One run of a volume: its recording, store, Clients and one writer's
/// session on one tree.
struct Run {
    recording: Arc<Recording>,
    store: TreeStore,
    session: TreeSession,
    clients: Service,
    client: ClientId,
    cap: LaunchCap,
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
    open_on(dir, |_| ROOT)
}

/// The volume opened with a writer's session on the tree `tree` picks,
/// given the volume's Trees (a fork it makes).
fn open_on(dir: &Path, tree: impl FnOnce(&mut Forks) -> TreeId) -> Run {
    attach(
        Recording::open(dir, &PodContext::default()).expect("opens"),
        tree,
    )
}

/// A writer's session on `recording`'s tree that `tree` picks.
fn attach(recording: Arc<Recording>, tree: impl FnOnce(&mut Forks) -> TreeId) -> Run {
    let store = TreeStore::new(Arc::clone(&recording));
    let events = Events::default();
    let mut forks = TreesService::restore(store.clone(), events.clone()).unwrap();
    let tree = tree(&mut forks);
    drop(forks);
    let forks = TreesService::restore(store.clone(), events.clone()).unwrap();
    let sessions = Sessions::new(Arc::clone(&recording));
    let mut clients = ClientsService::restore(
        store.clone(),
        sessions.clone(),
        forks,
        events,
        Minter::new(),
    )
    .unwrap();
    let cap = cap();
    let binding: Binding = clients
        .attach(
            Grant::live_read_write(tree, Consistency::PerFile),
            ClientLabel::parse("w").unwrap(),
            PodContext::default(),
            sessions.open(),
            &cap,
        )
        .unwrap();
    let session = sessions.session(binding.session).expect("bound");
    Run {
        recording,
        store,
        session,
        clients,
        client: binding.client,
        cap,
    }
}

fn owner() -> FileOwner {
    FileOwner {
        uid: rustix::process::getuid().as_raw(),
        gid: rustix::process::getgid().as_raw(),
    }
}

impl Run {
    fn area(&self) -> PathBuf {
        self.session.untracked_area().unwrap().path().to_owned()
    }

    fn call(&self, path: &str) -> agentfs_engine::session::MemberCall<'_> {
        self.session.member(MemberAt::Name(path)).unwrap()
    }

    /// `bytes` written at `at` to member `path`'s area file through open
    /// `handle`, reported before (as the view does).
    fn write(&self, path: &str, handle: u64, at: u64, bytes: &[u8]) {
        let mut call = self.call(path);
        call.writing(handle, at..at + bytes.len() as u64).unwrap();
        let file = OpenOptions::new()
            .write(true)
            .open(self.area().join(path))
            .unwrap();
        file.write_all_at(bytes, at).unwrap();
        call.wrote(handle, at == 0 && bytes.first() == Some(&0))
            .unwrap();
    }

    /// A write-open of member `path`: made by the call when it is free,
    /// else opened.
    fn open_member(&self, path: &str) -> u64 {
        let mut call = self.call(path);
        if self.area().join(path).exists() {
            call.opened().unwrap()
        } else {
            call.create(0o644, owner()).unwrap().1
        }
    }

    fn sync(&self, path: &str, handle: u64) {
        self.call(path).synced(handle).unwrap();
    }

    fn close(&self, path: &str, handle: u64) {
        self.call(path).closed(handle).unwrap();
    }

    fn unlink(&self, path: &str) {
        self.call(path).unlink().unwrap();
    }

    fn rename(&self, from: &str, to: &str) {
        self.session
            .member(MemberAt::Rename { from, to })
            .unwrap()
            .rename()
            .unwrap();
    }

    fn truncate(&self, path: &str, handle: u64, to: u64) {
        let mut call = self.call(path);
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

/// Calls that leave a group as history holds it commit nothing at any
/// trigger, as a file's save of nothing (R8.2): the same bytes written
/// again, a log made and unlinked, a cut and its regrowth. One byte that
/// differs after them is a point, and it holds the group whole.
#[test]
fn a_point_of_an_unchanged_group_commits_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    volume(tmp.path());
    let run = open(tmp.path());
    let db = run.open_member("s.db");
    let held = [page(1), page(2), b"tail".to_vec()].concat();
    run.write("s.db", db, 0, &held);
    run.sync("s.db", db);
    run.close("s.db", db);
    let first = run.points(tmp.path());
    assert_eq!(first.len(), 1);

    let db = run.open_member("s.db");
    run.write("s.db", db, 0, &page(1)[..100]);
    run.sync("s.db", db);
    assert_eq!(run.points(tmp.path()), first, "the same bytes, synced");
    run.write("s.db", db, PIECE as u64, &page(2));
    run.close("s.db", db);
    assert_eq!(run.points(tmp.path()), first, "the same bytes, closed");

    // A reader of a database in WAL mode: its last close unlinks the log.
    let db = run.open_member("s.db");
    let wal = run.open_member("s.db-wal");
    run.close("s.db-wal", wal);
    run.unlink("s.db-wal");
    run.close("s.db", db);
    assert_eq!(run.points(tmp.path()), first, "a log made and unlinked");

    let db = run.open_member("s.db");
    run.truncate("s.db", db, PIECE as u64);
    run.write("s.db", db, PIECE as u64, &held[PIECE..]);
    run.sync("s.db", db);
    assert_eq!(run.points(tmp.path()), first, "cut and written back");

    run.write("s.db", db, 7, b"x");
    run.sync("s.db", db);
    let made = run.points(tmp.path());
    assert_eq!(made.len(), 2, "a byte changed");
    let mut changed = held;
    changed[7] = b'x';
    assert_eq!(member_at(tmp.path(), &made[0], "s.db").unwrap(), changed);
}

/// A member cut and grown back to its length between two points reads as
/// zeros where no call wrote: the point holds them, not the bytes the cut
/// removed.
#[test]
fn a_member_cut_and_grown_back_is_recorded_as_it_reads() {
    let tmp = tempfile::tempdir().unwrap();
    volume(tmp.path());
    let run = open(tmp.path());
    let db = run.open_member("s.db");
    run.write("s.db", db, 0, &[page(1), page(2), page(3)].concat());
    run.sync("s.db", db);
    run.truncate("s.db", db, PIECE as u64);
    run.truncate("s.db", db, 3 * PIECE as u64);
    run.sync("s.db", db);
    let made = run.points(tmp.path());
    assert_eq!(made.len(), 2);
    let recorded = member_at(tmp.path(), &made[0], "s.db").unwrap();
    assert!(
        recorded == [page(1), vec![0; 2 * PIECE]].concat(),
        "the member is recorded as it reads, zeros past the cut"
    );
}

/// A stop that was not clean, with every group as its last point holds
/// it: the recovery commits nothing (a save of nothing, R8.2), and the
/// group's next point holds every member whole. A member's mode, length
/// or one byte changed, or a member no point holds, makes the recovery
/// point.
#[test]
fn a_recovery_point_of_an_unchanged_group_commits_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    volume(tmp.path());
    let run = open(tmp.path());
    let db = run.open_member("s.db");
    run.write("s.db", db, 0, &[page(1), page(2)].concat());
    run.write("s.db", db, 2 * PIECE as u64, b"tail");
    run.sync("s.db", db);
    let wal = run.open_member("s.db-wal");
    run.write("s.db-wal", wal, 0, &page(3));
    run.sync("s.db-wal", wal);
    let area = run.area();
    assert_eq!(run.points(tmp.path()).len(), 2);
    run.recording.kill();
    drop(run);
    let run = open(tmp.path());
    assert_eq!(run.points(tmp.path()).len(), 2, "nothing changed: no point");
    // The recovery compared every byte, so the next point copies what is
    // written after it, and still holds the whole group.
    let db = run.open_member("s.db");
    run.write("s.db", db, 0, &page(4));
    run.sync("s.db", db);
    let made = run.points(tmp.path());
    assert_eq!(made.len(), 3);
    assert_eq!(
        member_at(tmp.path(), &made[0], "s.db").unwrap(),
        [page(4), page(2), b"tail".to_vec()].concat()
    );
    assert_eq!(
        member_at(tmp.path(), &made[0], "s.db-wal").unwrap(),
        page(3)
    );
    run.recording.kill();
    drop(run);
    type Edit<'a> = (&'a str, &'a dyn Fn(&Path));
    let edits: [Edit<'_>; 4] = [
        ("a byte", &|area| {
            OpenOptions::new()
                .write(true)
                .open(area.join("s.db-wal"))
                .unwrap()
                .write_all_at(b"x", 100)
                .unwrap();
        }),
        ("a length", &|area| {
            OpenOptions::new()
                .write(true)
                .open(area.join("s.db"))
                .unwrap()
                .set_len(2 * PIECE as u64)
                .unwrap();
        }),
        ("a mode", &|area| {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(area.join("s.db"), fs::Permissions::from_mode(0o600)).unwrap();
        }),
        ("a member no point holds", &|area| {
            fs::write(area.join("s.db-journal"), b"hot").unwrap();
        }),
    ];
    let mut points = 3;
    for (what, edit) in edits {
        edit(&area);
        let run = open(tmp.path());
        points += 1;
        assert_eq!(
            run.points(tmp.path()).len(),
            points,
            "{what}: the recovery point"
        );
        run.recording.kill();
        drop(run);
        let run = open(tmp.path());
        assert_eq!(run.points(tmp.path()).len(), points, "{what}: then none");
        run.recording.kill();
        drop(run);
    }
}

/// `journal_mode=persist` and EXCLUSIVE locking keep the `-journal` and
/// zero its header: the write that leaves its first byte zero while in use
/// is the transaction's commit, one point after it, holding the database
/// and the journal with its header zeroed; no point at the fsyncs before.
#[test]
fn a_header_zeroed_while_in_use_is_one_point_after_the_write() {
    let tmp = tempfile::tempdir().unwrap();
    volume(tmp.path());
    let run = open(tmp.path());
    let db = run.open_member("s.db");
    run.write("s.db", db, 0, &page(1));
    run.sync("s.db", db);
    assert_eq!(run.points(tmp.path()).len(), 1);
    let journal = run.open_member("s.db-journal");
    for (n, seed) in [(2, 2), (3, 4)] {
        run.write("s.db-journal", journal, 0, &page(9));
        run.sync("s.db-journal", journal);
        run.write("s.db", db, 0, &page(seed));
        run.sync("s.db", db);
        assert_eq!(run.points(tmp.path()).len(), n - 1, "none while in use");
        run.write("s.db-journal", journal, 0, &[0]);
        let made = run.points(tmp.path());
        assert_eq!(made.len(), n, "the zeroed header is the commit");
        let mut zeroed = page(9);
        zeroed[0] = 0;
        assert_eq!(member_at(tmp.path(), &made[0], "s.db").unwrap(), page(seed));
        assert_eq!(
            member_at(tmp.path(), &made[0], "s.db-journal").unwrap(),
            zeroed
        );
    }
    run.close("s.db-journal", journal);
    run.close("s.db", db);
    assert_eq!(run.points(tmp.path()).len(), 3, "nothing changed since");
}

/// A kill inside a rollback transaction leaves a hot `-journal`. After the
/// recovery point, the group's first open finds it hot, as SQLite does:
/// the rollback's writes and fsyncs make no point; its unlink makes one.
#[test]
fn a_hot_journal_at_the_first_open_is_one_point_at_its_rollback() {
    let tmp = tempfile::tempdir().unwrap();
    volume(tmp.path());
    let run = open(tmp.path());
    let db = run.open_member("s.db");
    run.write("s.db", db, 0, &page(1));
    run.sync("s.db", db);
    let journal = run.open_member("s.db-journal");
    run.write("s.db-journal", journal, 0, &page(9));
    run.sync("s.db-journal", journal);
    run.write("s.db", db, 0, &page(2));
    run.recording.kill();
    drop(run);
    let run = open(tmp.path());
    let recovered = run.points(tmp.path());
    assert_eq!(recovered.len(), 2, "the recovery point");
    let db = run.open_member("s.db");
    run.write("s.db", db, 0, &page(1));
    run.sync("s.db", db);
    assert_eq!(run.points(tmp.path()).len(), 2, "the rollback is in use");
    run.unlink("s.db-journal");
    let made = run.points(tmp.path());
    assert_eq!(made.len(), 3, "the journal's unlink is the commit");
    assert_eq!(member_at(tmp.path(), &made[0], "s.db").unwrap(), page(1));
    assert_eq!(member_at(tmp.path(), &made[0], "s.db-journal"), None);
}

/// A point that cannot begin (no file handle for the area) is owed: the
/// next sync, with no write between, makes it, and a program that only
/// reads after it, or a clean stop, never finds the change unrecorded.
#[cfg(feature = "failpoints")]
#[test]
fn a_point_that_never_began_is_made_by_the_next_call() {
    for next in ["sync", "read", "stop"] {
        let tmp = tempfile::tempdir().unwrap();
        volume(tmp.path());
        let run = open(tmp.path());
        let db = run.open_member("s.db");
        run.write("s.db", db, 0, &page(1));
        run.sync("s.db", db);
        run.settle();
        run.write("s.db", db, 0, &page(2));
        let failing = agentfs_failpoints::configure("tree.point_begin=error").unwrap();
        assert!(
            run.call("s.db").synced(db).is_err(),
            "{next}: the sync fails"
        );
        drop(failing);
        assert_eq!(run.points(tmp.path()).len(), 1, "{next}: no point");
        match next {
            "sync" => run.sync("s.db", db),
            "read" => {
                let wal = run.open_member("s.db-wal");
                run.close("s.db-wal", wal);
                run.unlink("s.db-wal");
                run.close("s.db", db);
            }
            _ => {}
        }
        if next != "stop" {
            run.settle();
        }
        drop(run);
        let made = points(tmp.path());
        assert_eq!(
            member_at(tmp.path(), &made[0], "s.db").unwrap(),
            page(2),
            "{next}: the change is recorded"
        );
    }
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
        let failed = run.call("s.db").synced(db);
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
            2,
            "{place}: no recovery point of a group its last point holds"
        );
    }
}

/// A bound on a hang, never a coordination: each answer comes on an event.
const HANG: Duration = Duration::from_secs(10);

const WORKER: &str = "AGENTFS_TREE_GROUPS_WORKER";
const SCENARIO: &str = "AGENTFS_TREE_GROUPS_SCENARIO";

/// Runs [`kill_worker`]'s `scenario` on the volume at `dir` in a child
/// process, kills it once it says `ACK`, and returns once the state area's
/// lease is free: a kill, as a crash leaves the volume.
fn run_killed(dir: &Path, scenario: &str) {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test_name!("kill_worker").as_str(), "--nocapture"])
        .env(WORKER, dir)
        .env(SCENARIO, scenario)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    loop {
        line.clear();
        assert_ne!(
            output.read_line(&mut line).unwrap(),
            0,
            "{scenario}: the worker exited before its acknowledgement"
        );
        if line.trim() == "ACK" {
            break;
        }
    }
    child.kill().unwrap();
    child.wait().unwrap();
    trees::wait_for_lease(dir);
}

/// The child of [`run_killed`]: one scenario's calls, each returned, then
/// `ACK`, then it waits for its kill.
#[test]
fn kill_worker() {
    let Some(dir) = std::env::var_os(WORKER) else {
        return;
    };
    let dir = PathBuf::from(dir);
    let scenario = std::env::var(SCENARIO).unwrap();
    let mut keep: Vec<Box<dyn std::any::Any>> = Vec::new();
    match scenario.as_str() {
        // A group adopted by its first file, written, never pointed.
        "adopted" => {
            let run = open(&dir);
            let db = run.open_member("s.db");
            run.write("s.db", db, 0, &page(1));
            keep.push(Box::new(run));
        }
        // The same, then a checkpoint past the group's record.
        "compacted" => {
            let compaction = Compaction::new();
            let recording =
                Recording::open_with(&dir, &PodContext::default(), compaction.upkeep()).unwrap();
            let run = serve(recording, |_| ROOT);
            let db = run.open_member("s.db");
            run.write("s.db", db, 0, &page(2));
            compaction
                .compact_at(&run.recording, |rec| {
                    rec.actor()?.mkdir(ROOT, "d", ATTRS, &writer("w"))?;
                    Ok(())
                })
                .unwrap();
            keep.push(Box::new(run));
        }
        // A `-wal` pointed, then unlinked with no point.
        "gone" => {
            let run = open(&dir);
            let db = run.open_member("s.db");
            run.write("s.db", db, 0, &page(1));
            let wal = run.open_member("s.db-wal");
            run.write("s.db-wal", wal, 0, &page(6));
            run.sync("s.db-wal", wal);
            run.close("s.db-wal", wal);
            run.unlink("s.db-wal");
            keep.push(Box::new(run));
        }
        // A database renamed onto a free name, both groups' points failed.
        #[cfg(feature = "failpoints")]
        "renamed" => {
            let run = open(&dir);
            let db = run.open_member("s.db");
            run.write("s.db", db, 0, &page(1));
            run.sync("s.db", db);
            run.close("s.db", db);
            let failing = agentfs_failpoints::configure("tree.point_before_step=error@*").unwrap();
            let renamed = run
                .session
                .member(MemberAt::Rename {
                    from: "s.db",
                    to: "r.db",
                })
                .unwrap()
                .rename();
            assert!(renamed.is_err(), "both points failed");
            assert!(run.area().join("r.db").exists(), "the area's rename");
            keep.push(Box::new(failing));
            keep.push(Box::new(run));
        }
        // A fork's point of `s.db` (a new `-wal` among its members) taken
        // into the root, killed by the failpoint the parent sets while its
        // members are placed.
        #[cfg(feature = "failpoints")]
        "take" => {
            let root = open(&dir);
            let db = root.open_member("s.db");
            root.write("s.db", db, 0, &[page(1), page(2)].concat());
            root.close("s.db", db);
            root.settle();
            let fork: TreeId = new_fork(&root).into();
            let on_fork = attach(Arc::clone(&root.recording), |_| fork);
            let db = on_fork.open_member("s.db");
            on_fork.write("s.db", db, PIECE as u64, &page(7));
            let wal = on_fork.open_member("s.db-wal");
            on_fork.write("s.db-wal", wal, 0, &page(8));
            on_fork.close("s.db-wal", wal);
            on_fork.close("s.db", db);
            on_fork.settle();
            let _ = root.recording.take_next(ROOT);
            panic!("the take's placement was not killed");
        }
        other => panic!("no scenario {other}"),
    }
    println!("ACK");
    std::io::Write::flush(&mut std::io::stdout()).unwrap();
    loop {
        std::thread::park();
    }
}

/// [`open_on`] over a recording already open.
fn serve(recording: Arc<Recording>, tree: impl FnOnce(&mut Forks) -> TreeId) -> Run {
    attach(recording, tree)
}

/// (1) A group adopted by its first file, killed before any point: the open
/// after knows it from its record and makes its recovery point.
#[test]
fn a_group_adopted_before_its_first_point_is_recovered() {
    let tmp = tempfile::tempdir().unwrap();
    volume(tmp.path());
    run_killed(tmp.path(), "adopted");
    let run = open(tmp.path());
    let made = run.points(tmp.path());
    assert_eq!(made.len(), 1, "the recovery point");
    assert_eq!(member_at(tmp.path(), &made[0], "s.db").unwrap(), page(1));
    assert!(
        run.recording
            .actor()
            .unwrap()
            .unadopted()
            .unwrap()
            .is_empty()
    );
}

/// (2) A compaction past a group's record keeps the group in its
/// checkpoint: the open after a kill still recovers it.
#[test]
fn a_compaction_keeps_an_adopted_group() {
    let tmp = tempfile::tempdir().unwrap();
    volume(tmp.path());
    run_killed(tmp.path(), "compacted");
    let run = open(tmp.path());
    let made = run.points(tmp.path());
    assert_eq!(made.len(), 1, "the recovery point");
    assert_eq!(member_at(tmp.path(), &made[0], "s.db").unwrap(), page(2));
}

/// (3) A member pointed, then unlinked with no point: the recovery point
/// after a kill holds the group without it.
#[test]
fn a_member_made_and_gone_before_a_kill_is_not_in_the_recovery_point() {
    let tmp = tempfile::tempdir().unwrap();
    volume(tmp.path());
    run_killed(tmp.path(), "gone");
    let run = open(tmp.path());
    let made = run.points(tmp.path());
    assert_eq!(made.len(), 2, "the -wal's point, then the recovery point");
    assert_eq!(
        member_at(tmp.path(), &made[1], "s.db-wal").unwrap(),
        page(6)
    );
    assert_eq!(member_at(tmp.path(), &made[0], "s.db").unwrap(), page(1));
    assert_eq!(member_at(tmp.path(), &made[0], "s.db-wal"), None);
}

/// A job for [`TreeSession::member_then`] from a closure of the call.
fn job(
    f: impl for<'c> FnOnce(Result<MemberCall<'c>, agentfs_engine::tree_actor::Error>) + Send + 'static,
) -> MemberJob {
    Box::new(f)
}

fn thread_name() -> Option<String> {
    std::thread::current().name().map(str::to_owned)
}

/// (4) Member calls queued with `member_then` run on their group's worker,
/// in arrival order, never on the caller's thread.
#[test]
fn member_calls_run_on_their_groups_worker_in_order() {
    let tmp = tempfile::tempdir().unwrap();
    volume(tmp.path());
    let run = open(tmp.path());
    let (ran, order) = mpsc::channel();
    let (go, gone) = mpsc::channel::<()>();
    {
        let ran = ran.clone();
        run.session
            .member_then(
                MemberAt::Name("s.db"),
                job(move |call| {
                    let held = call.is_ok();
                    let _ = gone.recv_timeout(HANG);
                    ran.send((0, thread_name(), held)).unwrap();
                }),
            )
            .unwrap();
    }
    for n in 1..5 {
        let ran = ran.clone();
        run.session
            .member_then(
                MemberAt::Name("s.db"),
                job(move |call| ran.send((n, thread_name(), call.is_ok())).unwrap()),
            )
            .unwrap();
    }
    go.send(()).unwrap();
    for n in 0..5 {
        assert_eq!(
            order.recv_timeout(HANG).unwrap(),
            (n, Some("tree-group".to_owned()), true),
            "job {n}"
        );
    }
}

/// (5) A call held on one group's worker holds no other group: another
/// group's call runs to its point meanwhile.
#[test]
fn a_held_group_holds_only_its_own_worker() {
    let tmp = tempfile::tempdir().unwrap();
    volume(tmp.path());
    let run = open(tmp.path());
    let (inside, entered) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    run.session
        .member_then(
            MemberAt::Name("a.db"),
            job(move |call| {
                let _call = call.unwrap();
                inside.send(()).unwrap();
                let _ = released.recv_timeout(HANG);
            }),
        )
        .unwrap();
    entered.recv_timeout(HANG).unwrap();
    let (done, finished) = mpsc::channel();
    let area = run.area();
    run.session
        .member_then(
            MemberAt::Name("b.db"),
            job(move |call| {
                let result = (|| -> Result<(), agentfs_engine::tree_actor::Error> {
                    let mut call = call?;
                    let (fd, h) = call.create(0o644, owner())?;
                    call.writing(h, 0..5)?;
                    std::fs::File::from(fd).write_all_at(b"other", 0)?;
                    call.wrote(h, false)?;
                    call.synced(h)?;
                    call.closed(h)?;
                    Ok(())
                })();
                drop(area);
                done.send(result.map_err(|e| e.to_string())).unwrap();
            }),
        )
        .unwrap();
    assert_eq!(
        finished
            .recv_timeout(HANG)
            .expect("not held by a.db's call"),
        Ok(())
    );
    release.send(()).unwrap();
    let made = run.points(tmp.path());
    assert_eq!(made.len(), 1);
    assert_eq!(member_at(tmp.path(), &made[0], "b.db").unwrap(), b"other");
}

/// The identity (the leaf's first element) of `name` at `commit`.
fn identity_at(dir: &Path, commit: &str, name: &str) -> serde_json::Value {
    let leaf = git(
        dir,
        &[
            "cat-file",
            "-p",
            &format!("{commit}:lines/{}", fanned(name)),
        ],
    );
    serde_json::from_slice::<serde_json::Value>(&leaf).unwrap()[0].clone()
}

/// (6) A member renamed from one group into another makes one point
/// holding both groups, one commit, so the change lands or loses whole
/// (rule 3e): the group it left without it, the group it joined with it,
/// the file keeping its identity. A failed step records neither group.
#[test]
fn a_rename_between_two_groups_makes_one_point_of_both() {
    let tmp = tempfile::tempdir().unwrap();
    volume(tmp.path());
    let run = open(tmp.path());
    let a = run.open_member("a.db");
    run.write("a.db", a, 0, &page(1));
    let wal = run.open_member("a.db-wal");
    run.write("a.db-wal", wal, 0, &page(2));
    run.sync("a.db-wal", wal);
    run.close("a.db-wal", wal);
    run.close("a.db", a);
    let b = run.open_member("b.db");
    run.write("b.db", b, 0, &page(3));
    run.sync("b.db", b);
    run.close("b.db", b);
    let before = run.points(tmp.path());
    run.rename("a.db-wal", "b.db-wal");
    let made = run.points(tmp.path());
    assert_eq!(made.len(), before.len() + 1, "one point of both groups");
    let point = &made[0];
    assert_eq!(member_at(tmp.path(), point, "a.db").unwrap(), page(1));
    assert_eq!(member_at(tmp.path(), point, "a.db-wal"), None);
    assert_eq!(member_at(tmp.path(), point, "b.db").unwrap(), page(3));
    assert_eq!(member_at(tmp.path(), point, "b.db-wal").unwrap(), page(2));
    let wal_point = before
        .iter()
        .find(|c| member_at(tmp.path(), c, "a.db-wal").is_some())
        .unwrap();
    assert_eq!(
        identity_at(tmp.path(), point, "b.db-wal"),
        identity_at(tmp.path(), wal_point, "a.db-wal"),
        "the file moved, its identity kept"
    );
    // Both groups' next points stand on it.
    let b = run.open_member("b.db");
    run.write("b.db", b, 0, &page(4));
    run.sync("b.db", b);
    let made = run.points(tmp.path());
    assert_eq!(
        member_at(tmp.path(), &made[0], "b.db-wal").unwrap(),
        page(2)
    );
    assert_eq!(member_at(tmp.path(), &made[0], "b.db").unwrap(), page(4));
}

/// (6b) A rename between two groups whose step fails records neither
/// group's point: the call fails, and each group's next point copies all.
#[cfg(feature = "failpoints")]
#[test]
fn a_failed_rename_between_two_groups_records_neither() {
    let tmp = tempfile::tempdir().unwrap();
    volume(tmp.path());
    let run = open(tmp.path());
    let a = run.open_member("a.db");
    run.write("a.db", a, 0, &page(1));
    let wal = run.open_member("a.db-wal");
    run.write("a.db-wal", wal, 0, &page(2));
    run.sync("a.db-wal", wal);
    run.close("a.db-wal", wal);
    run.close("a.db", a);
    let b = run.open_member("b.db");
    run.write("b.db", b, 0, &page(3));
    run.sync("b.db", b);
    run.close("b.db", b);
    let before = run.points(tmp.path()).len();
    let failing = agentfs_failpoints::configure("tree.point_before_step=error").unwrap();
    let renamed = run
        .session
        .member(MemberAt::Rename {
            from: "a.db-wal",
            to: "b.db-wal",
        })
        .unwrap()
        .rename();
    drop(failing);
    assert!(renamed.is_err(), "the step failed");
    assert_eq!(
        run.points(tmp.path()).len(),
        before,
        "neither group's point"
    );
    let b = run.open_member("b.db");
    run.write("b.db", b, 0, &page(4));
    run.sync("b.db", b);
    let made = run.points(tmp.path());
    assert_eq!(made.len(), before + 1);
    assert_eq!(
        member_at(tmp.path(), &made[0], "b.db-wal").unwrap(),
        page(2)
    );
}

/// (7) A client's end closes its member write-opens, on their group's
/// worker: the last one makes the group's point.
#[test]
fn a_clients_end_closes_its_member_opens_with_a_point() {
    let tmp = tempfile::tempdir().unwrap();
    volume(tmp.path());
    let mut run = open(tmp.path());
    let db = run.open_member("s.db");
    run.write("s.db", db, 0, &page(4));
    assert!(run.points(tmp.path()).is_empty());
    run.clients
        .detach(&run.client, &run.cap, &PodContext::default())
        .unwrap();
    run.recording.wait_group_worker_ended(ROOT, "s.db");
    let made = run.points(tmp.path());
    assert_eq!(made.len(), 1, "the last close's point");
    assert_eq!(member_at(tmp.path(), &made[0], "s.db").unwrap(), page(4));
}

/// (8) A member pointed is not the tracked half's: no node by name or
/// number, not listed; the views serve it from the untracked area.
#[test]
fn a_member_is_not_presented_as_a_tracked_entry() {
    let tmp = tempfile::tempdir().unwrap();
    volume(tmp.path());
    let run = open(tmp.path());
    run.session.lock().unwrap().mkdir("d", ATTRS).unwrap();
    let db = run.open_member("s.db");
    run.write("s.db", db, 0, &page(1));
    run.sync("s.db", db);
    assert_eq!(run.points(tmp.path()).len(), 1);
    let guard = run.session.lock().unwrap();
    assert!(guard.is_member("s.db"));
    assert!(guard.is_member("s.db-wal"), "a free name of the group");
    assert!(!guard.is_member("d"));
    assert!(matches!(
        guard.node("s.db"),
        Err(agentfs_engine::tree_actor::Error::NotFound)
    ));
    let object = guard.object_at("s.db").unwrap();
    assert!(guard.node_at(object).is_err());
    let listed: Vec<String> = guard
        .children("", 0, 100)
        .unwrap()
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    assert_eq!(listed, ["d"]);
}

/// (14) A group with a name taken by a file it never adopted is not
/// adopted: its new names stay untracked and are said; moved out and back
/// in, it is adopted whole.
#[test]
fn a_group_is_adopted_whole() {
    let tmp = tempfile::tempdir().unwrap();
    volume(tmp.path());
    let run = open(tmp.path());
    let area = run.area();
    // As `*.db -agentfs` once left it: an untracked database.
    fs::write(area.join("x.db"), page(7)).unwrap();
    {
        let guard = run.session.lock().unwrap();
        assert!(!guard.is_member("x.db"));
        assert!(!guard.is_member("x.db-journal"));
    }
    assert!(matches!(
        run.session.member(MemberAt::Name("x.db-journal")),
        Err(agentfs_engine::tree_actor::Error::Invalid)
    ));
    let (refused, _) = mpsc::channel::<()>();
    assert!(
        run.session
            .member_then(
                MemberAt::Name("x.db-journal"),
                job(move |_| refused.send(()).unwrap())
            )
            .is_err()
    );
    assert_eq!(
        run.recording.actor().unwrap().unadopted().unwrap(),
        [(ROOT, "x.db".to_owned())]
    );
    assert!(run.points(tmp.path()).is_empty(), "no point");
    // Moved out of the tree and back in through the view.
    let outside = tmp.path().join("x.db.moved");
    fs::rename(area.join("x.db"), &outside).unwrap();
    assert!(run.session.lock().unwrap().is_member("x.db"));
    let db = run.open_member("x.db");
    run.write("x.db", db, 0, &fs::read(&outside).unwrap());
    let journal = run.open_member("x.db-journal");
    run.write("x.db-journal", journal, 0, &page(9));
    run.sync("x.db-journal", journal);
    run.write("x.db", db, 0, &page(8));
    run.close("x.db-journal", journal);
    run.unlink("x.db-journal");
    let made = run.points(tmp.path());
    assert_eq!(made.len(), 1, "one point at the journal's unlink");
    assert_eq!(member_at(tmp.path(), &made[0], "x.db").unwrap(), page(8));
    assert!(
        run.recording
            .actor()
            .unwrap()
            .unadopted()
            .unwrap()
            .is_empty()
    );
}

/// A database already in history that `-agentfs` now marks leaves it whole
/// at the next open, its files as they were, after a clean stop and after a
/// kill; it is an ordinary untracked database from there, across opens. A
/// mark on one member alone changes nothing: a group is judged by its main
/// path.
///
/// Mutations: place a member as any tracked file is (its bytes become
/// zeros); judge each member by its own path.
#[test]
fn a_database_marked_never_recorded_leaves_history_with_its_files_as_they_were() {
    for clean in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        volume(tmp.path());
        let info = tmp.path().join("history.git/info/attributes");
        let run = open(tmp.path());
        for (name, n) in [("s.db", 1), ("s.db-wal", 2), ("kept.db", 3)] {
            let file = run.open_member(name);
            run.write(name, file, 0, &page(n));
            run.sync(name, file);
            run.close(name, file);
        }
        drop(run);

        let holds = |run: &Run, at: &str| {
            for (name, n) in [("s.db", 1), ("s.db-wal", 2), ("kept.db", 3)] {
                let held = fs::read(run.area().join(name)).unwrap();
                assert!(held == page(n), "{name} {at}, clean stop: {clean}");
            }
        };
        fs::write(&info, format!("{RULES}s.db-wal -agentfs\n")).unwrap();
        let run = open(tmp.path());
        holds(&run, "with its -wal alone marked");
        assert!(run.session.lock().unwrap().is_member("s.db-wal"));
        drop(run);

        fs::write(&info, format!("{RULES}s.db* -agentfs\n")).unwrap();
        for at in ["left out", "opened again"] {
            if !clean {
                fs::remove_file(tmp.path().join("clean-stop")).ok();
            }
            let run = open(tmp.path());
            holds(&run, at);
            let made = run.points(tmp.path());
            assert_eq!(member_at(tmp.path(), &made[0], "s.db"), None);
            assert_eq!(member_at(tmp.path(), &made[0], "s.db-wal"), None);
            assert_eq!(member_at(tmp.path(), &made[0], "kept.db"), Some(page(3)));
            let guard = run.session.lock().unwrap();
            assert!(!guard.is_member("s.db") && !guard.is_member("s.db-wal"));
            assert!(guard.is_member("kept.db"));
        }
    }
}

/// (15) A database renamed onto a free name adopts that name's group by
/// its record first: with both points failed and the volume killed, the
/// open after recovers it.
#[cfg(feature = "failpoints")]
#[test]
fn a_member_renamed_onto_a_free_name_then_killed_is_recovered() {
    let tmp = tempfile::tempdir().unwrap();
    volume(tmp.path());
    run_killed(tmp.path(), "renamed");
    let run = open(tmp.path());
    let made = run.points(tmp.path());
    let recovered = made
        .iter()
        .find_map(|point| member_at(tmp.path(), point, "r.db"));
    assert_eq!(recovered, Some(page(1)), "a recovery point holds r.db");
    assert!(
        run.recording
            .actor()
            .unwrap()
            .unadopted()
            .unwrap()
            .is_empty()
    );
}

/// (16) A first file's group record is durable before the file is made: a
/// failed fsync makes no file.
#[cfg(feature = "failpoints")]
#[test]
fn an_adoption_is_durable_before_its_first_file() {
    let tmp = tempfile::tempdir().unwrap();
    volume(tmp.path());
    let run = open(tmp.path());
    run.settle();
    let area = run.area();
    let mut call = run.call("s.db");
    let failing = agentfs_failpoints::configure("tree.wal_before_fsync=error@*").unwrap();
    let made = call.create(0o644, owner());
    drop(failing);
    drop(call);
    assert!(made.is_err(), "the record was not durable");
    assert!(!area.join("s.db").exists(), "no file before it");
}

/// (17) The volume's stop waits for a member call held on its worker: the
/// stop's point follows it.
#[test]
fn the_stops_point_follows_every_member_call() {
    let tmp = tempfile::tempdir().unwrap();
    volume(tmp.path());
    let run = open(tmp.path());
    let db = run.open_member("s.db");
    run.write("s.db", db, 0, &page(1));
    run.sync("s.db", db);
    assert_eq!(run.points(tmp.path()).len(), 1);
    let area = run.area();
    let (inside, entered) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    run.session
        .member_then(
            MemberAt::Name("s.db"),
            job(move |call| {
                let mut call = call.unwrap();
                inside.send(()).unwrap();
                released.recv_timeout(HANG).unwrap();
                call.writing(db, 0..PIECE as u64).unwrap();
                OpenOptions::new()
                    .write(true)
                    .open(area.join("s.db"))
                    .unwrap()
                    .write_all_at(&page(2), 0)
                    .unwrap();
                call.wrote(db, false).unwrap();
            }),
        )
        .unwrap();
    entered.recv_timeout(HANG).unwrap();
    // Every handle but the job's let go: the stop runs once it is done.
    drop(run);
    release.send(()).unwrap();
    trees::wait_for_lease(tmp.path());
    assert!(tmp.path().join("clean-stop").exists(), "a clean stop");
    let run = open(tmp.path());
    let made = run.points(tmp.path());
    assert_eq!(made.len(), 2, "the stop's point, no recovery point");
    assert_eq!(member_at(tmp.path(), &made[0], "s.db").unwrap(), page(2));
}

/// (18) A RELEASE after its file's UNLINK reports `closed` of the file it
/// opened: the group's last close, which makes its point.
#[test]
fn a_release_after_its_members_unlink_reports_closed() {
    let tmp = tempfile::tempdir().unwrap();
    volume(tmp.path());
    let run = open(tmp.path());
    let db = run.open_member("s.db");
    run.write("s.db", db, 0, &page(1));
    run.sync("s.db", db);
    run.close("s.db", db);
    let wal = run.open_member("s.db-wal");
    run.write("s.db-wal", wal, 0, &page(2));
    run.unlink("s.db-wal");
    // A new file at the gone name, open beside the first.
    let other = run.open_member("s.db-wal");
    run.write("s.db-wal", other, 0, &page(3));
    run.close("s.db-wal", other);
    assert_eq!(run.points(tmp.path()).len(), 1, "an open is left");
    let (done, finished) = mpsc::channel();
    run.session
        .member_then(
            MemberAt::Name("s.db-wal"),
            job(move |call| {
                done.send(call.and_then(|mut c| c.closed(wal)).is_ok())
                    .unwrap()
            }),
        )
        .unwrap();
    assert!(finished.recv_timeout(HANG).unwrap());
    run.recording.wait_group_worker_ended(ROOT, "s.db");
    let made = run.points(tmp.path());
    assert_eq!(made.len(), 2, "the last close's point");
    assert_eq!(
        member_at(tmp.path(), &made[0], "s.db-wal").unwrap(),
        page(3)
    );
}

/// (19) A fork's group, adopted and never pointed, leaves the fold with
/// the fork's drop: the open after finds no group of a tree it lacks.
#[cfg(feature = "failpoints")]
#[test]
fn a_dropped_forks_groups_leave_the_fold() {
    use agentfs_contracts::ports::ForkStore;
    use agentfs_contracts::trees::{ForkSettings, Landing, Trees};
    let tmp = tempfile::tempdir().unwrap();
    volume(tmp.path());
    let fork = std::cell::Cell::new(None);
    let mut run = open_on(tmp.path(), |forks| {
        let id = forks
            .create(
                ROOT,
                None,
                ForkSettings {
                    landing: Landing::Automatic,
                },
                &cap(),
                &PodContext::default(),
            )
            .unwrap();
        fork.set(Some(id));
        id.into()
    });
    let fork = fork.get().unwrap();
    let db = run.open_member("s.db");
    run.write("s.db", db, 0, &page(1));
    assert!(
        run.store.drop_fork(fork).is_err(),
        "a member write-open holds the fork"
    );
    {
        let _failing = agentfs_failpoints::configure("tree.point_before_step=error@*").unwrap();
        assert!(run.call("s.db").closed(db).is_err(), "the point failed");
    }
    run.store.drop_fork(fork).unwrap();
    drop(run);
    let run = open(tmp.path());
    run.settle();
}

/// (20) A call `member_then` refuses (no group; a group not adoptable)
/// drops its job unrun.
#[test]
fn member_then_refused_drops_its_job_unrun() {
    let tmp = tempfile::tempdir().unwrap();
    volume(tmp.path());
    let run = open(tmp.path());
    fs::write(run.area().join("x.db"), b"untracked").unwrap();
    for at in ["notes.md", "x.db-wal"] {
        let (ran, answer) = mpsc::channel::<()>();
        let refused = run
            .session
            .member_then(MemberAt::Name(at), job(move |_| ran.send(()).unwrap()));
        assert!(
            matches!(refused, Err(agentfs_engine::tree_actor::Error::Invalid)),
            "{at}"
        );
        assert_eq!(
            answer.recv_timeout(HANG),
            Err(mpsc::RecvTimeoutError::Disconnected),
            "{at}: dropped unrun"
        );
    }
}

/// (21) A group's worker stays while a member is write-open and ends with
/// its last close.
#[test]
fn a_groups_worker_ends_with_its_last_open() {
    let tmp = tempfile::tempdir().unwrap();
    volume(tmp.path());
    let run = open(tmp.path());
    let (opened, handle) = mpsc::channel();
    run.session
        .member_then(
            MemberAt::Name("s.db"),
            job(move |call| {
                let (_, h) = call.unwrap().create(0o644, owner()).unwrap();
                opened.send(h).unwrap();
            }),
        )
        .unwrap();
    let h = handle.recv_timeout(HANG).unwrap();
    assert_eq!(
        run.recording.group_workers(),
        [(ROOT, "s.db".to_owned())],
        "its worker stays for the open"
    );
    let (closed, done) = mpsc::channel();
    run.session
        .member_then(
            MemberAt::Name("s.db"),
            job(move |call| closed.send(call.unwrap().closed(h).is_ok()).unwrap()),
        )
        .unwrap();
    assert!(done.recv_timeout(HANG).unwrap());
    run.recording.wait_group_worker_ended(ROOT, "s.db");
    assert!(run.recording.group_workers().is_empty());
}

/// (22) A settle waits for every member call queued before it: a
/// RELEASE's `closed` queued behind another job of its group, still
/// waiting on the worker as the settle begins, is in the settle's answer.
/// So a client that closes, then settles, reads the last close's point.
#[test]
fn a_settle_waits_for_the_member_calls_queued_before_it() {
    let tmp = tempfile::tempdir().unwrap();
    volume(tmp.path());
    let run = open(tmp.path());
    // EXCLUSIVE locking with `journal_mode=persist`: two transactions,
    // each one point at its zeroed header.
    let db = run.open_member("q.db");
    run.write("q.db", db, 0, &page(1));
    run.sync("q.db", db);
    let journal = run.open_member("q.db-journal");
    for seed in [2, 4] {
        run.write("q.db-journal", journal, 0, &page(9));
        run.sync("q.db-journal", journal);
        run.write("q.db", db, 0, &page(seed));
        run.sync("q.db", db);
        run.write("q.db-journal", journal, 0, &[0]);
    }
    run.close("q.db-journal", journal);
    run.unlink("q.db-journal");
    assert_eq!(run.points(tmp.path()).len(), 3);
    let before = run.recording.actor().unwrap().durability().appended();

    // A job holds the group's worker; the database's RELEASE queues
    // behind it.
    let (release, released) = mpsc::channel::<()>();
    run.session
        .member_then(
            MemberAt::Name("q.db"),
            job(move |_| {
                let _ = released.recv_timeout(HANG);
            }),
        )
        .unwrap();
    let (closed, close_answer) = mpsc::channel();
    run.session
        .member_then(
            MemberAt::Name("q.db"),
            job(move |call| {
                closed
                    .send(call.and_then(|mut c| c.closed(db)).is_ok())
                    .unwrap()
            }),
        )
        .unwrap();

    // The settle tells each wait it begins; the first lets the worker go.
    let (waits, waited) = mpsc::channel();
    let waits = std::sync::Mutex::new(waits);
    run.recording.on_settle_wait_with(move |through| {
        let _ = waits.lock().map(|w| w.send(through));
    });
    let settling = {
        let recording = Arc::clone(&run.recording);
        std::thread::spawn(move || recording.settle().map(drop))
    };
    let first = waited.recv_timeout(HANG).expect("the settle waits");
    release.send(()).unwrap();
    settling.join().unwrap().unwrap();
    assert!(close_answer.recv_timeout(HANG).unwrap(), "the close");
    // What the settle waited for the builder to build through.
    let through = std::iter::once(first)
        .chain(waited.try_iter())
        .flatten()
        .last();
    assert!(
        through.is_some_and(|through| through > before),
        "the settle waited for the close's point: built through {through:?}, \
         the third point at {before:?}"
    );
    let made = points(tmp.path());
    assert_eq!(made.len(), 4, "the last close's point");
    assert_eq!(member_at(tmp.path(), &made[0], "q.db").unwrap(), page(4));
    assert_eq!(member_at(tmp.path(), &made[0], "q.db-journal"), None);
}

/// The volume's root head's commit, and fork `fork`'s branch.
fn head_of(dir: &Path, branch: &str) -> String {
    text(dir, &["rev-parse", branch]).trim().to_owned()
}

fn new_fork(run: &Run) -> agentfs_contracts::tree::ForkId {
    fork_on(run.store.clone())
}

/// A new fork of the root, made through `store` (any thread).
fn fork_on(mut store: TreeStore) -> agentfs_contracts::tree::ForkId {
    use agentfs_contracts::ports::ForkStore;
    use agentfs_contracts::trees::{ForkSettings, Landing};
    let name = agentfs_contracts::name::LauncherId::parse("cli").unwrap();
    store
        .create(
            ROOT,
            None,
            ForkSettings {
                landing: Landing::Automatic,
            },
            &name,
            &PodContext::default(),
        )
        .unwrap()
        .value
        .fork
}

/// R16.4: a fork starts from a point taken at its step: the root's member
/// written since its last point, with no journal in use, is a point on the
/// root's head that the fork's branch starts from, and the fork's area
/// holds the same bytes. A journal in use makes none: the fork starts from
/// the last point.
#[test]
fn a_fork_starts_from_a_point_taken_at_its_step() {
    let tmp = tempfile::tempdir().unwrap();
    volume(tmp.path());
    let run = open(tmp.path());
    let db = run.open_member("s.db");
    run.write("s.db", db, 0, &page(1));
    run.sync("s.db", db);
    run.write("s.db", db, 0, &page(2));
    assert_eq!(run.points(tmp.path()).len(), 1);
    let fork = new_fork(&run);
    let points = run.points(tmp.path());
    assert_eq!(points.len(), 2, "the fork's step made a point");
    assert_eq!(
        member_at(tmp.path(), &points[0], "s.db").unwrap(),
        page(2),
        "the point holds the bytes at the fork's step"
    );
    let branch = format!("refs/heads/{}", agentfs_contracts::TreeId::from(fork));
    let fork_head = head_of(tmp.path(), &branch);
    assert_eq!(member_at(tmp.path(), &fork_head, "s.db").unwrap(), page(2));

    // In use: no point; the next fork starts from the last one.
    let journal = run.open_member("s.db-journal");
    run.write("s.db-journal", journal, 0, &page(9));
    run.write("s.db", db, 0, &page(3));
    let second = new_fork(&run);
    assert_eq!(run.points(tmp.path()).len(), 2, "none while in use");
    let branch = format!("refs/heads/{}", agentfs_contracts::TreeId::from(second));
    assert_eq!(
        member_at(tmp.path(), &head_of(tmp.path(), &branch), "s.db").unwrap(),
        page(2)
    );
}

/// A root run with a member `s.db` at a first point, and a writer's run on a
/// new fork of it (whose step makes no point: nothing changed since).
fn root_and_fork(dir: &Path) -> (Run, Run, TreeId) {
    volume(dir);
    let root = open(dir);
    let db = root.open_member("s.db");
    root.write("s.db", db, 0, &[page(1), page(2)].concat());
    root.close("s.db", db);
    root.settle();
    let fork: TreeId = new_fork(&root).into();
    let on_fork = attach(Arc::clone(&root.recording), |_| fork);
    (root, on_fork, fork)
}

/// The bytes of member `name` in `run`'s untracked area.
fn area_bytes(run: &Run, name: &str) -> Vec<u8> {
    fs::read(run.area().join(name)).unwrap()
}

/// R16.2: a fork's point lands whole in an upstream whose group is the one
/// it was written over: the root's head holds the fork's members, a new
/// `-wal` among them, and the root's area is written from its pieces.
#[test]
fn a_forks_point_lands_whole_over_an_unchanged_group() {
    use agentfs_engine::tree_actor::{Took, oracle};
    // The streamed fast-forward of a database group is checked against the
    // judge (tree_landing_oracle).
    let tmp = tempfile::tempdir().unwrap();
    let (root, fork, fork_id) = root_and_fork(tmp.path());
    let db = fork.open_member("s.db");
    fork.write("s.db", db, PIECE as u64, &page(7));
    let wal = fork.open_member("s.db-wal");
    fork.write("s.db-wal", wal, 0, &page(8));
    fork.close("s.db-wal", wal);
    fork.close("s.db", db);
    fork.settle();
    assert_eq!(root.recording.take_next(ROOT).unwrap(), Took::Taken);
    assert_eq!(
        oracle::compared().fast_forwards,
        1,
        "the group's landing was compared"
    );
    root.settle();
    let head = head_of(tmp.path(), "refs/heads/root");
    assert_eq!(
        member_at(tmp.path(), &head, "s.db").unwrap(),
        [page(1), page(7)].concat()
    );
    assert_eq!(member_at(tmp.path(), &head, "s.db-wal").unwrap(), page(8));
    assert_eq!(area_bytes(&root, "s.db"), [page(1), page(7)].concat());
    assert_eq!(area_bytes(&root, "s.db-wal"), page(8));
    assert!(
        text(tmp.path(), &["for-each-ref", "refs/collisions"]).is_empty(),
        "no collision"
    );
    // The landed group is the root's: its next point copies it whole.
    let db = root.open_member("s.db");
    root.write("s.db", db, 0, &page(3));
    root.close("s.db", db);
    let point = &root.points(tmp.path())[0];
    assert_eq!(
        member_at(tmp.path(), point, "s.db").unwrap(),
        [page(3), page(7)].concat()
    );
    assert_eq!(member_at(tmp.path(), point, "s.db-wal").unwrap(), page(8));
    let _ = fork_id;
}

/// R16.2: each change a fork makes to a group over an unchanged one lands
/// as a fast-forward the walk decides, compared with the judge's whole
/// reading by the oracle (armed in every test build): a member edited,
/// removed, renamed into a group of its own, and re-placed by a new file
/// of the same name. The root's head then holds the fork's members.
#[test]
fn a_forks_member_changes_land_as_the_judge_lands_them() {
    use agentfs_engine::tree_actor::{Took, oracle};
    type Change = fn(&Run);
    /// Each member's bytes at the root's head after the landing; `None`
    /// where it holds no member of that name.
    type Wanted = Vec<(&'static str, Option<Vec<u8>>)>;
    let cases: [(&str, Change, Wanted); 4] = [
        (
            "a member edited",
            |fork| {
                let db = fork.open_member("s.db");
                fork.write("s.db", db, PIECE as u64, &page(7));
                fork.close("s.db", db);
            },
            vec![("s.db", Some([page(1), page(7)].concat()))],
        ),
        (
            "a member removed",
            |fork| fork.unlink("s.db"),
            vec![("s.db", None)],
        ),
        (
            "a member renamed",
            |fork| fork.rename("s.db", "t.db"),
            vec![("s.db", None), ("t.db", Some([page(1), page(2)].concat()))],
        ),
        (
            "a member re-placed",
            |fork| {
                fork.unlink("s.db");
                let db = fork.open_member("s.db");
                fork.write("s.db", db, 0, &page(9));
                fork.close("s.db", db);
            },
            vec![("s.db", Some(page(9)))],
        ),
    ];
    for (name, change, wanted) in cases {
        let tmp = tempfile::tempdir().unwrap();
        let (root, fork, _) = root_and_fork(tmp.path());
        let before = oracle::compared();
        change(&fork);
        fork.settle();
        let mut took = 0;
        while root.recording.take_next(ROOT).unwrap() == Took::Taken {
            took += 1;
        }
        let after = oracle::compared();
        assert!(took > 0, "{name}: nothing landed");
        assert_eq!(
            after.fast_forwards - before.fast_forwards,
            took,
            "{name}: every landing a compared fast-forward"
        );
        assert_eq!(after.refusals, before.refusals, "{name}: no refusal");
        root.settle();
        let head = head_of(tmp.path(), "refs/heads/root");
        for (member, bytes) in wanted {
            assert_eq!(
                member_at(tmp.path(), &head, member),
                bytes,
                "{name}: {member}"
            );
        }
    }
}

/// A fork made at a commit whose group the root has changed since starts
/// from that commit's point, by the walk, compared with the whole start.
#[test]
fn a_fork_at_a_commit_with_a_group_starts_from_its_point() {
    use agentfs_contracts::ports::ForkStore;
    use agentfs_contracts::replication::CommitId;
    use agentfs_engine::tree_actor::oracle;
    let tmp = tempfile::tempdir().unwrap();
    volume(tmp.path());
    let root = open(tmp.path());
    let db = root.open_member("s.db");
    root.write("s.db", db, 0, &[page(1), page(2)].concat());
    root.close("s.db", db);
    root.settle();
    let at = head_of(tmp.path(), "refs/heads/root");
    let db = root.open_member("s.db");
    root.write("s.db", db, 0, &page(3));
    root.close("s.db", db);
    root.settle();
    let before = oracle::compared();
    let mut store = root.store.clone();
    let fork = store
        .create_at(
            agentfs_contracts::name::ForkKey::parse("at-a-point").unwrap(),
            at.parse::<CommitId>().unwrap(),
            &agentfs_contracts::name::LauncherId::parse("cli").unwrap(),
            &PodContext::default(),
        )
        .unwrap()
        .value
        .fork;
    root.settle();
    assert_eq!(
        oracle::compared().starts - before.starts,
        1,
        "the start was compared"
    );
    let branch = format!("refs/heads/{}", TreeId::from(fork));
    let fork_head = head_of(tmp.path(), &branch);
    assert_eq!(
        member_at(tmp.path(), &fork_head, "s.db").unwrap(),
        [page(1), page(2)].concat()
    );
}

/// R16.2: both changed the group without seeing each other: the upstream's
/// wins whole, the fork's point stays in history under its collision ref,
/// and the root's area is left as it was.
#[test]
fn both_changed_the_upstreams_group_wins_whole() {
    use agentfs_engine::tree_actor::Took;
    let tmp = tempfile::tempdir().unwrap();
    let (root, fork, _) = root_and_fork(tmp.path());
    let db = fork.open_member("s.db");
    fork.write("s.db", db, 0, &page(7));
    fork.close("s.db", db);
    let db = root.open_member("s.db");
    root.write("s.db", db, 0, &page(5));
    root.close("s.db", db);
    root.settle();
    let before = head_of(tmp.path(), "refs/heads/root");
    assert_eq!(root.recording.take_next(ROOT).unwrap(), Took::Taken);
    root.settle();
    let head = head_of(tmp.path(), "refs/heads/root");
    assert_ne!(head, before, "the landing's commit");
    assert_eq!(
        member_at(tmp.path(), &head, "s.db").unwrap(),
        [page(5), page(2)].concat(),
        "the upstream's version won whole"
    );
    assert_eq!(area_bytes(&root, "s.db"), [page(5), page(2)].concat());
    let message = text(tmp.path(), &["log", "-1", "--format=%B", &head]);
    assert!(message.contains("\"kind\":\"Opaque\""), "{message}");
    let refs = text(
        tmp.path(),
        &["for-each-ref", "--format=%(objectname)", "refs/collisions"],
    );
    let lost = refs.lines().next().expect("a collision ref");
    assert_eq!(
        member_at(tmp.path(), lost, "s.db").unwrap(),
        [page(7), page(2)].concat(),
        "the fork's point stays in history"
    );
}

/// A database group's collision is said and counted as a lines one is: the
/// fork's whole transaction lost, one `tree Collision` line of kind
/// `Opaque`, and one more `agentfs.takes.collided` for the volume and the
/// root.
#[test]
fn a_groups_collision_is_said_and_counted() {
    use agentfs_engine::telemetry;
    use agentfs_engine::tree_actor::CollisionCounts;
    use agentfs_engine::tree_actor::Took;
    use agentfs_test_metrics::MetricReader;
    use opentelemetry::InstrumentationScope;

    let tmp = tempfile::tempdir().unwrap();
    let (root, fork, fork_id) = root_and_fork(tmp.path());
    let metrics = MetricReader::new();
    let collisions = root.recording.actor().unwrap().collisions();
    let counts: Arc<dyn Fn() -> CollisionCounts + Send + Sync> =
        Arc::new(move || collisions.counts());
    telemetry::observe_collisions(
        &metrics.meter(InstrumentationScope::builder("agentfs").build()),
        "test",
        Arc::downgrade(&counts),
    );
    let db = fork.open_member("s.db");
    fork.write("s.db", db, 0, &page(7));
    fork.close("s.db", db);
    let db = root.open_member("s.db");
    root.write("s.db", db, 0, &page(5));
    root.close("s.db", db);
    root.settle();
    let (took, said) = stderr_of(|| root.recording.take_next(ROOT).unwrap());
    assert_eq!(took, Took::Taken);
    root.settle();
    let lost = text(
        tmp.path(),
        &["for-each-ref", "--format=%(objectname)", "refs/collisions"],
    );
    let lost = lost.lines().next().expect("a collision ref");
    let lines: Vec<&str> = said
        .lines()
        .filter(|line| line.starts_with("tree Collision: "))
        .collect();
    assert_eq!(
        lines,
        [format!(
            "tree Collision: tree=root from={fork_id} kept=refs/collisions/root/{lost} kinds=Opaque: \
             the fork's save lost to the upstream's"
        )],
        "{said}"
    );
    assert_eq!(
        metrics.sum(
            "agentfs.takes.collided",
            &[("volume", "test"), ("tree", "root")]
        ),
        Some(1)
    );
}

/// R16.3: a landing writing a member waits while a member of its group is
/// open in the upstream (one lock key for the group: another member's open
/// holds it too), and lands once the last one closes.
#[test]
fn a_landing_of_a_group_waits_for_its_last_member_to_close() {
    use agentfs_engine::tree_actor::Took;
    let tmp = tempfile::tempdir().unwrap();
    let (root, fork, _) = root_and_fork(tmp.path());
    let db = fork.open_member("s.db-wal");
    fork.write("s.db-wal", db, 0, &page(7));
    fork.close("s.db-wal", db);
    fork.settle();
    let open = root.open_member("s.db");
    assert_eq!(root.recording.take_next(ROOT).unwrap(), Took::Waiting);
    root.close("s.db", open);
    assert_eq!(root.recording.take_next(ROOT).unwrap(), Took::Taken);
    root.settle();
    assert_eq!(area_bytes(&root, "s.db-wal"), page(7));
}

/// R16.2 at a sync: the root's later point reaches the fork through a sync
/// that writes the fork's member from its pieces, while the fork's own
/// undecided point keeps its group as the fork holds it.
#[test]
fn a_sync_writes_a_forks_member_from_its_pieces() {
    use agentfs_engine::tree_actor::Took;
    let tmp = tempfile::tempdir().unwrap();
    let (root, fork, fork_id) = root_and_fork(tmp.path());
    let db = root.open_member("s.db");
    root.write("s.db", db, 0, &page(5));
    root.close("s.db", db);
    root.settle();
    assert_eq!(root.recording.take_next(fork_id).unwrap(), Took::Taken);
    fork.settle();
    assert_eq!(area_bytes(&fork, "s.db"), [page(5), page(2)].concat());
    let branch = format!("refs/heads/{fork_id}");
    assert_eq!(
        member_at(tmp.path(), &head_of(tmp.path(), &branch), "s.db").unwrap(),
        [page(5), page(2)].concat()
    );
}

/// A bound a call that must wait is given to show it waits: only a call
/// that should have waited and did not can end within it.
const WAITS: Duration = Duration::from_millis(500);

/// `on`'s next decided take, paused before its groups' gates until the
/// returned sender sends (or drops); the receiver hears the pause. Later
/// takes pass.
fn pause_next_take(on: &Recording) -> (mpsc::Sender<()>, mpsc::Receiver<()>) {
    let (decided, paused) = mpsc::channel();
    let (resume, resumed) = mpsc::channel::<()>();
    let once = Mutex::new(Some((decided, resumed)));
    on.on_take_decided_with(move || {
        let first = once.lock().unwrap().take();
        if let Some((decided, resumed)) = first {
            decided.send(()).unwrap();
            let _ = resumed.recv_timeout(HANG);
        }
    });
    (resume, paused)
}

/// A take of `tree`'s next entry on its own thread, its result sent.
fn take_on_thread(
    recording: &Arc<Recording>,
    tree: TreeId,
) -> mpsc::Receiver<Result<agentfs_engine::tree_actor::Took, agentfs_engine::tree_actor::Error>> {
    let (took, taken) = mpsc::channel();
    let recording = Arc::clone(recording);
    std::thread::spawn(move || took.send(recording.take_next(tree)).unwrap());
    taken
}

/// R16.2, R16.3: a point the upstream makes while a landing of the same
/// group is being decided refuses that decision (the point touches the
/// group's lock key), so the landing is decided again: both changed the
/// group, the upstream's wins whole and nothing it wrote is lost.
#[test]
fn a_point_made_while_a_landing_is_decided_is_not_lost() {
    use agentfs_engine::tree_actor::Took;
    let tmp = tempfile::tempdir().unwrap();
    let (root, fork, _) = root_and_fork(tmp.path());
    let db = fork.open_member("s.db");
    fork.write("s.db", db, PIECE as u64, &page(7));
    fork.close("s.db", db);
    fork.settle();
    // Another group's point moves the root's head: no fast-forward.
    let t = root.open_member("t.db");
    root.write("t.db", t, 0, &page(3));
    root.close("t.db", t);
    root.settle();
    let (resume, paused) = pause_next_take(&root.recording);
    let taken = take_on_thread(&root.recording, ROOT);
    paused.recv_timeout(HANG).expect("the landing was decided");
    let db = root.open_member("s.db");
    root.write("s.db", db, 0, &page(5));
    root.close("s.db", db);
    resume.send(()).unwrap();
    assert_eq!(taken.recv_timeout(HANG).unwrap().unwrap(), Took::Taken);
    root.settle();
    let head = head_of(tmp.path(), "refs/heads/root");
    assert_eq!(
        member_at(tmp.path(), &head, "s.db").unwrap(),
        [page(5), page(2)].concat(),
        "the upstream's point is not overwritten"
    );
    assert_eq!(area_bytes(&root, "s.db"), [page(5), page(2)].concat());
    assert!(
        !text(tmp.path(), &["for-each-ref", "refs/collisions"]).is_empty(),
        "the fork's point stays in history under its collision"
    );
}

/// The sync twin: a point the fork makes while a sync into it is being
/// decided refuses that decision, so the fork's own undecided point keeps
/// its group as the fork wrote it.
#[test]
fn a_point_made_while_a_sync_is_decided_is_not_lost() {
    use agentfs_engine::tree_actor::Took;
    let tmp = tempfile::tempdir().unwrap();
    let (root, fork, fork_id) = root_and_fork(tmp.path());
    // Another group's point moves the fork's head: no fast-forward.
    let t = fork.open_member("t.db");
    fork.write("t.db", t, 0, &page(3));
    fork.close("t.db", t);
    fork.settle();
    let db = root.open_member("s.db");
    root.write("s.db", db, 0, &page(5));
    root.close("s.db", db);
    root.settle();
    let (resume, paused) = pause_next_take(&root.recording);
    let taken = take_on_thread(&root.recording, fork_id);
    paused.recv_timeout(HANG).expect("the sync was decided");
    let db = fork.open_member("s.db");
    fork.write("s.db", db, PIECE as u64, &page(7));
    fork.close("s.db", db);
    resume.send(()).unwrap();
    assert_eq!(taken.recv_timeout(HANG).unwrap().unwrap(), Took::Taken);
    fork.settle();
    assert_eq!(
        area_bytes(&fork, "s.db"),
        [page(1), page(7)].concat(),
        "the fork's point is not overwritten"
    );
    let branch = format!("refs/heads/{fork_id}");
    assert_eq!(
        member_at(tmp.path(), &head_of(tmp.path(), &branch), "s.db").unwrap(),
        [page(1), page(7)].concat()
    );
}

/// R16.3: a take writing a member waits for its group's member call in
/// progress (one with no write-open, so no lock key refuses the take) and
/// for those queued behind it, holding the group's gate before it lands
/// and places the member.
#[test]
fn a_take_waits_for_its_groups_member_calls() {
    use agentfs_engine::tree_actor::Took;
    let tmp = tempfile::tempdir().unwrap();
    let (root, fork, _) = root_and_fork(tmp.path());
    let wal = fork.open_member("s.db-wal");
    fork.write("s.db-wal", wal, 0, &page(7));
    fork.close("s.db-wal", wal);
    fork.settle();
    let (inside, entered) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let (seen, placed) = mpsc::channel();
    let area = root.area();
    root.session
        .member_then(
            MemberAt::Name("s.db"),
            job(move |call| {
                let _call = call.unwrap();
                inside.send(()).unwrap();
                let _ = released.recv_timeout(HANG);
                seen.send(area.join("s.db-wal").exists()).unwrap();
            }),
        )
        .unwrap();
    entered.recv_timeout(HANG).unwrap();
    let (ran, queued) = mpsc::channel();
    root.session
        .member_then(
            MemberAt::Name("s.db-wal"),
            job(move |call| ran.send(call.is_ok()).unwrap()),
        )
        .unwrap();
    let taken = take_on_thread(&root.recording, ROOT);
    assert!(
        taken.recv_timeout(WAITS).is_err(),
        "the take waits for its group's calls"
    );
    assert!(!root.area().join("s.db-wal").exists());
    release.send(()).unwrap();
    assert!(
        !placed.recv_timeout(HANG).unwrap(),
        "no member placed while its group's call runs"
    );
    assert_eq!(taken.recv_timeout(HANG).unwrap().unwrap(), Took::Taken);
    assert!(
        queued.try_recv().unwrap(),
        "the queued call ran before the take"
    );
    root.settle();
    assert_eq!(area_bytes(&root, "s.db-wal"), page(7));
}

/// R16.4: a fork's step holds every group gate of its upstream while its
/// point is copied: a member call writing the upstream's area holds the
/// fork back, and the fork's point holds the bytes after the write, never
/// half of it.
#[test]
fn a_forks_step_waits_for_its_upstreams_member_call() {
    let tmp = tempfile::tempdir().unwrap();
    volume(tmp.path());
    let root = open(tmp.path());
    let db = root.open_member("s.db");
    root.write("s.db", db, 0, &page(1));
    root.close("s.db", db);
    root.settle();
    let db = root.open_member("s.db");
    let (inside, entered) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let path = root.area().join("s.db");
    root.session
        .member_then(
            MemberAt::Name("s.db"),
            job(move |call| {
                let mut call = call.unwrap();
                let bytes = page(2);
                call.writing(db, 0..PIECE as u64).unwrap();
                let file = OpenOptions::new().write(true).open(&path).unwrap();
                file.write_all_at(&bytes[..PIECE / 2], 0).unwrap();
                inside.send(()).unwrap();
                let _ = released.recv_timeout(HANG);
                file.write_all_at(&bytes[PIECE / 2..], (PIECE / 2) as u64)
                    .unwrap();
                call.wrote(db, false).unwrap();
            }),
        )
        .unwrap();
    entered.recv_timeout(HANG).unwrap();
    let (made, forked) = mpsc::channel();
    let store = root.store.clone();
    std::thread::spawn(move || made.send(fork_on(store)).unwrap());
    assert!(
        forked.recv_timeout(WAITS).is_err(),
        "the fork's step waits for the member call"
    );
    release.send(()).unwrap();
    let fork = forked.recv_timeout(HANG).unwrap();
    root.settle();
    let branch = format!("refs/heads/{}", TreeId::from(fork));
    assert_eq!(
        member_at(tmp.path(), &head_of(tmp.path(), &branch), "s.db").unwrap(),
        page(2),
        "the fork's point holds the write whole"
    );
    root.close("s.db", db);
}

/// R16.3: a landing refused because a member was open for writing is
/// taken by the take worker once that member's last write-open closes,
/// though the close changed nothing and appended no record: the close
/// is an event the worker wakes on.
#[test]
fn a_members_last_close_wakes_the_take_worker() {
    use agentfs_engine::tree_actor::Took;
    let tmp = tempfile::tempdir().unwrap();
    let (root, fork, _) = root_and_fork(tmp.path());
    let wal = fork.open_member("s.db-wal");
    fork.write("s.db-wal", wal, 0, &page(7));
    fork.close("s.db-wal", wal);
    fork.settle();
    let open = root.open_member("s.db");
    assert_eq!(root.recording.take_next(ROOT).unwrap(), Took::Waiting);
    root.settle();
    // What the worker read before its take: the epoch it then waits past.
    let seen = root.recording.wait_for_event_or(0, Duration::ZERO);
    root.close("s.db", open);
    let after = root.recording.wait_for_event_or(seen, HANG);
    assert!(after > seen, "the close woke the take worker");
    assert_eq!(root.recording.take_next(ROOT).unwrap(), Took::Taken);
}

/// [`kill_worker`]'s `scenario` in a child process that failpoint `spec`
/// kills; returns once the state area's lease is free.
#[cfg(feature = "failpoints")]
fn run_until_killed(dir: &Path, scenario: &str, spec: &str) {
    use std::os::unix::process::ExitStatusExt;
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test_name!("kill_worker").as_str(), "--nocapture"])
        .env(WORKER, dir)
        .env(SCENARIO, scenario)
        .env(agentfs_failpoints::ENV_VAR, spec)
        .output()
        .unwrap();
    assert_eq!(
        output.status.signal(),
        Some(libc::SIGKILL),
        "{spec} did not kill the worker: {output:?}"
    );
    trees::wait_for_lease(dir);
}

/// A kill after a take's record and before its members are all placed
/// (none placed, or the database placed and its `-wal` not): the next open
/// lays the group out from history, so the area holds the taken group
/// whole, no recovery point records the old or torn bytes as a revert, and
/// no collision is made.
#[cfg(feature = "failpoints")]
#[test]
fn a_take_killed_while_its_members_are_placed_is_laid_out_at_open() {
    for spec in ["tree.take_place=kill@1", "tree.take_place=kill@2"] {
        let tmp = tempfile::tempdir().unwrap();
        volume(tmp.path());
        run_until_killed(tmp.path(), "take", spec);
        let root = open(tmp.path());
        root.settle();
        let head = head_of(tmp.path(), "refs/heads/root");
        assert_eq!(
            member_at(tmp.path(), &head, "s.db").unwrap(),
            [page(1), page(7)].concat(),
            "{spec}: the take is recorded"
        );
        assert_eq!(member_at(tmp.path(), &head, "s.db-wal").unwrap(), page(8));
        assert_eq!(
            area_bytes(&root, "s.db"),
            [page(1), page(7)].concat(),
            "{spec}: the area holds the taken database"
        );
        assert_eq!(area_bytes(&root, "s.db-wal"), page(8), "{spec}");
        assert!(
            text(tmp.path(), &["for-each-ref", "refs/collisions"]).is_empty(),
            "{spec}: no collision"
        );
        assert!(
            !tmp.path().join("untracked/.placing/root.json").exists(),
            "{spec}: the note is gone"
        );
    }
}

/// Writes `tick.txt`, a lines file, in `run`'s tree: a commit that touches
/// no member.
fn tick(run: &Run, n: u32) {
    use agentfs_contracts::meta::{Attrs, Perm};
    let bytes = n.to_string();
    let attrs = Attrs {
        perm: Perm::from_mode(0o644),
        owner: owner(),
    };
    let mut guard = run.session.lock().unwrap();
    let _ = guard
        .replace_file("tick.txt", attrs, &mut bytes.as_bytes(), bytes.len() as u64)
        .unwrap();
}

/// Each commit of `branch` that touches member `name` whose pieces do not
/// read back as `bytes`, and whether they read back as zeros.
fn not_holding(dir: &Path, branch: &str, name: &str, bytes: &[u8]) -> Vec<String> {
    let lines = format!("lines/{}", fanned(name));
    let pieces = format!("pieces/{}", fanned(name));
    text(
        dir,
        &["log", "--format=%H %s", branch, "--", &lines, &pieces],
    )
    .lines()
    .filter_map(|line| {
        let held = member_at(dir, &line[..40], name);
        (held.as_deref() != Some(bytes)).then(|| {
            let zeros = held.is_some_and(|h| h.iter().all(|b| *b == 0));
            format!("{line} zeros={zeros}")
        })
    })
    .collect()
}

/// A fork's database written and fast-forwarded into the root: the root's
/// next commit, of another file, lists the whole tree, and it carries the
/// member's pieces as they are, never rewritten from bytes it no longer
/// holds (once, every piece became 4096 zeros).
#[test]
fn a_database_landed_by_fast_forward_survives_the_roots_next_commit() {
    use agentfs_engine::tree_actor::Took;
    let tmp = tempfile::tempdir().unwrap();
    volume(tmp.path());
    let root = open(tmp.path());
    tick(&root, 1);
    root.settle();
    let fork_id: TreeId = new_fork(&root).into();
    let fork = attach(Arc::clone(&root.recording), |_| fork_id);
    let bytes: Vec<u8> = (0..19).flat_map(|i| page(30 + i)).collect();
    let db = fork.open_member("g.db");
    fork.write("g.db", db, 0, &bytes);
    fork.close("g.db", db);
    assert_eq!(root.recording.take_next(ROOT).unwrap(), Took::Taken);
    tick(&root, 2);
    root.settle();
    let head = head_of(tmp.path(), "refs/heads/root");
    let tick_at = format!("{head}:files/{}", fanned("tick.txt"));
    assert_eq!(text(tmp.path(), &["show", &tick_at]), "2");
    assert_eq!(
        not_holding(tmp.path(), "refs/heads/root", "g.db", &bytes),
        Vec::<String>::new()
    );
    assert_eq!(member_at(tmp.path(), &head, "g.db").unwrap(), bytes);
}

/// A fork made of the root while the root's next commit is to list the
/// whole tree (just after a fast-forward) lists its whole tree too: its
/// first commit carries the database's pieces from the commit it builds on.
#[test]
fn a_fork_of_a_root_just_fast_forwarded_keeps_the_database() {
    use agentfs_engine::tree_actor::Took;
    let tmp = tempfile::tempdir().unwrap();
    volume(tmp.path());
    let root = open(tmp.path());
    tick(&root, 1);
    root.settle();
    let first: TreeId = new_fork(&root).into();
    let fork = attach(Arc::clone(&root.recording), |_| first);
    let bytes: Vec<u8> = (0..5).flat_map(|i| page(60 + i)).collect();
    let db = fork.open_member("g.db");
    fork.write("g.db", db, 0, &bytes);
    fork.close("g.db", db);
    assert_eq!(root.recording.take_next(ROOT).unwrap(), Took::Taken);
    let second: TreeId = new_fork(&root).into();
    let other = attach(Arc::clone(&root.recording), |_| second);
    tick(&other, 3);
    other.settle();
    let branch = format!("refs/heads/{second}");
    assert_eq!(
        not_holding(tmp.path(), &branch, "g.db", &bytes),
        Vec::<String>::new()
    );
    let head = head_of(tmp.path(), &branch);
    assert_eq!(member_at(tmp.path(), &head, "g.db").unwrap(), bytes);
}

/// The git program, `args` in `dir`, with no system or global config.
fn git_in(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap()
}

/// A cache laid out from a home's line (docs/remotes.md, "Homes"): the
/// source volume's refs pushed under its prefix, fetched with full history,
/// laid out in a new state area and opened, its whole history there. The root's files read back, the
/// database's members are in the untracked area as history holds them, and
/// a save continues the home's history past its floors.
#[test]
fn a_cache_laid_out_from_its_homes_tips_serves_the_root() {
    use agentfs_contracts::ports::StateArea as _;
    use agentfs_contracts::replication::{CommitId, Floors, LineSnapshot, Prefix, TipOwner};
    use agentfs_contracts::volume::Cache as _;
    use agentfs_engine::state_area::TreeStateArea;

    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    volume(&src);
    let built = {
        let run = open(&src);
        let db = run.open_member("w.db");
        run.write("w.db", db, 0, &[page(1), page(2)].concat());
        run.close("w.db", db);
        {
            let mut v = run.recording.actor().unwrap();
            let h = v
                .write_open(ROOT, "a.txt", &writer("w"), Some(ATTRS))
                .unwrap();
            v.write(h, 0, b"one\ntwo\n", false).unwrap();
            v.close(h).unwrap();
        }
        run.recording.settle().unwrap().get()
    };
    let prefix = Prefix::of(&identity().name);
    let home = tmp.path().join("home.git");
    fs::create_dir_all(&home).unwrap();
    git_in(&home, &["init", "--quiet", "--bare"]);
    let store = src.join("history.git");
    let refs = prefix.refs();
    git_in(
        &store,
        &[
            "push",
            "--quiet",
            home.to_str().unwrap(),
            &format!("refs/heads/root:{refs}root"),
        ],
    );
    let fetched = tmp.path().join("fetch.git");
    fs::create_dir_all(&fetched).unwrap();
    git_in(&fetched, &["init", "--quiet", "--bare"]);
    git_in(
        &fetched,
        &[
            "fetch",
            "--quiet",
            &format!("file://{}", home.display()),
            &format!("{refs}*:{refs}*"),
        ],
    );
    let listed = git_in(
        &fetched,
        &["for-each-ref", "--format=%(refname) %(objectname)"],
    );
    let carried: Vec<_> = listed
        .lines()
        .map(|line| {
            let (name, oid) = line.split_once(' ').unwrap();
            (
                prefix.under(name).unwrap(),
                oid.parse::<CommitId>().unwrap(),
            )
        })
        .collect();
    let root = carried
        .iter()
        .find(|(name, _)| name.as_str().ends_with("/root"))
        .unwrap()
        .1;
    let tips = LineSnapshot {
        value: root,
        root,
        owner: TipOwner::Volume(identity().id),
        carried,
        floors: Floors {
            events: built,
            ..Floors::default()
        },
    };
    let rules = tmp.path().join("attributes");
    fs::write(&rules, RULES).unwrap();
    let cache = tmp.path().join("cache");
    let mut area = TreeStateArea::at(&cache).with_rules(None, Some(rules));
    assert_eq!(
        area.lay_out(&identity(), &tips, &fetched, &PodContext::default())
            .unwrap()
            .identity,
        identity()
    );
    let history = cache.join("history.git");
    assert_eq!(
        git_in(&history, &["rev-parse", "--is-shallow-repository"]).trim(),
        "false"
    );
    assert!(!history.join("shallow").exists());
    assert_eq!(
        git_in(&history, &["rev-list", "--count", &root.to_string()]),
        git_in(&store, &["rev-list", "--count", "refs/heads/root"]),
        "the whole history"
    );
    git_in(&history, &["fsck", "--connectivity-only", "--no-dangling"]);
    let recording = area.recording().unwrap();
    {
        let v = recording.actor().unwrap();
        assert_eq!(v.read(ROOT, "a.txt").unwrap(), b"one\ntwo\n");
    }
    assert_eq!(
        fs::read(cache.join("untracked/root/w.db")).unwrap(),
        [page(1), page(2)].concat(),
        "the database laid out from history"
    );
    // A save continues the home's history, numbered past its floors.
    {
        let mut v = recording.actor().unwrap();
        let h = v
            .write_open(ROOT, "a.txt", &writer("w"), Some(ATTRS))
            .unwrap();
        v.write(h, 8, b"three\n", false).unwrap();
        v.close(h).unwrap();
    }
    recording.settle().unwrap();
    let head = git_in(
        &cache.join("history.git"),
        &["log", "-1", "--format=%P%n%B", "root"],
    );
    let mut lines = head.lines();
    assert_eq!(
        lines.next().unwrap(),
        root.to_string(),
        "on the home's root"
    );
    let event: u64 = head
        .lines()
        .find_map(|line| line.strip_prefix("Agentfs-Event: "))
        .unwrap()
        .parse()
        .unwrap();
    assert!(event > built, "event {event} past the floor {built}");
    drop(recording);
    drop(area);
    // Opened again, it is the same volume, its database in place.
    let mut again = TreeStateArea::at(&cache);
    assert_eq!(again.open(&PodContext::default()).unwrap(), identity());
    let recording = again.recording().unwrap();
    let v = recording.actor().unwrap();
    assert_eq!(v.read(ROOT, "a.txt").unwrap(), b"one\ntwo\nthree\n");
}

/// A home whose tips carry the row of a fork that is not dropped (its holder
/// was moved off without a stop): the cache is laid out without that row, so
/// the volume starts; forks do not move with their volume.
#[test]
fn a_lay_out_leaves_out_a_fork_row_that_is_not_dropped() {
    use agentfs_contracts::replication::{CommitId, Floors, LineSnapshot, Prefix, TipOwner};
    use agentfs_contracts::trees::{ForkSettings, Landing, Trees};
    use agentfs_contracts::volume::Cache as _;
    use agentfs_engine::state_area::TreeStateArea;

    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    volume(&src);
    let built = {
        let run = open_on(&src, |forks| {
            forks
                .create(
                    ROOT,
                    None,
                    ForkSettings {
                        landing: Landing::Automatic,
                    },
                    &cap(),
                    &PodContext::default(),
                )
                .unwrap()
                .into()
        });
        run.recording.settle().unwrap().get()
    };
    let prefix = Prefix::of(&identity().name);
    let home = tmp.path().join("home.git");
    fs::create_dir_all(&home).unwrap();
    git_in(&home, &["init", "--quiet", "--bare"]);
    let refs = prefix.refs();
    git_in(
        &src.join("history.git"),
        &[
            "push",
            "--quiet",
            home.to_str().unwrap(),
            &format!("refs/heads/root:{refs}root"),
            &format!("refs/agentfs/*:{refs}rows/*"),
        ],
    );
    let fetched = tmp.path().join("fetch.git");
    fs::create_dir_all(&fetched).unwrap();
    git_in(&fetched, &["init", "--quiet", "--bare"]);
    git_in(
        &fetched,
        &[
            "fetch",
            "--quiet",
            &format!("file://{}", home.display()),
            &format!("{refs}*:{refs}*"),
        ],
    );
    let listed = git_in(
        &fetched,
        &["for-each-ref", "--format=%(refname) %(objectname)"],
    );
    let carried: Vec<_> = listed
        .lines()
        .map(|line| {
            let (name, oid) = line.split_once(' ').unwrap();
            (
                prefix.under(name).unwrap(),
                oid.parse::<CommitId>().unwrap(),
            )
        })
        .collect();
    assert!(
        carried
            .iter()
            .any(|(name, _)| name.as_str().contains("/rows/trees/fork/")),
        "the fork's row is on the home: {listed}"
    );
    let root = carried
        .iter()
        .find(|(name, _)| name.as_str().ends_with("/root"))
        .unwrap()
        .1;
    let tips = LineSnapshot {
        value: root,
        root,
        owner: TipOwner::Volume(identity().id),
        carried,
        floors: Floors {
            events: built,
            forks: 1,
            ..Floors::default()
        },
    };
    let cache = tmp.path().join("cache");
    let mut area = TreeStateArea::at(&cache);
    assert_eq!(
        area.lay_out(&identity(), &tips, &fetched, &PodContext::default())
            .unwrap()
            .identity,
        identity()
    );
    let local = git_in(
        &cache.join("history.git"),
        &["for-each-ref", "--format=%(refname)", "refs/agentfs/trees/"],
    );
    assert!(local.trim().is_empty(), "no fork row laid out: {local}");
    // Its Trees restore with no fork, and a new fork takes a number past
    // the one the home keeps.
    let recording = area.recording().unwrap();
    let mut forks =
        TreesService::restore(TreeStore::new(Arc::clone(&recording)), Events::default()).unwrap();
    let fork = forks
        .create(
            ROOT,
            None,
            ForkSettings {
                landing: Landing::Automatic,
            },
            &cap(),
            &PodContext::default(),
        )
        .unwrap();
    assert_ne!(TreeId::from(fork).to_string(), "fork/1");
}

/// A volume with `w.db` and its log in history, laid out as a new node's
/// cache under `attributes` and `exclude`: the cache, and what serves it.
fn laid_out_by(
    tmp: &Path,
    attributes: &str,
    exclude: &str,
) -> (
    PathBuf,
    Arc<Recording>,
    agentfs_engine::state_area::TreeStateArea,
) {
    use agentfs_contracts::replication::{CommitId, Floors, LineSnapshot, Prefix, TipOwner};
    use agentfs_contracts::volume::Cache as _;
    use agentfs_engine::state_area::TreeStateArea;
    let src = tmp.join("src");
    volume(&src);
    let built = {
        let run = open(&src);
        let db = run.open_member("w.db");
        run.write("w.db", db, 0, &[page(1), page(2)].concat());
        let wal = run.open_member("w.db-wal");
        run.write("w.db-wal", wal, 0, &page(3));
        run.sync("w.db-wal", wal);
        run.close("w.db-wal", wal);
        run.close("w.db", db);
        run.recording.settle().unwrap().get()
    };
    let prefix = Prefix::of(&identity().name);
    let refs = prefix.refs();
    let fetched = tmp.join("fetch.git");
    fs::create_dir_all(&fetched).unwrap();
    git_in(&fetched, &["init", "--quiet", "--bare"]);
    git_in(
        &fetched,
        &[
            "fetch",
            "--quiet",
            &format!("file://{}", src.join("history.git").display()),
            &format!("refs/heads/root:{refs}root"),
        ],
    );
    let listed = git_in(
        &fetched,
        &["for-each-ref", "--format=%(refname) %(objectname)"],
    );
    let carried: Vec<_> = listed
        .lines()
        .map(|line| {
            let (name, oid) = line.split_once(' ').unwrap();
            (
                prefix.under(name).unwrap(),
                oid.parse::<CommitId>().unwrap(),
            )
        })
        .collect();
    let root = carried[0].1;
    let line = LineSnapshot {
        value: root,
        root,
        owner: TipOwner::Volume(identity().id),
        carried,
        floors: Floors {
            events: built,
            ..Floors::default()
        },
    };
    let (attributes_file, exclude_file) = (tmp.join("attributes"), tmp.join("exclude"));
    fs::write(&attributes_file, attributes).unwrap();
    fs::write(&exclude_file, exclude).unwrap();
    let cache = tmp.join("cache");
    let mut area = TreeStateArea::at(&cache).with_rules(Some(exclude_file), Some(attributes_file));
    area.lay_out(&identity(), &line, &fetched, &PodContext::default())
        .unwrap();
    let recording = area.recording().unwrap();
    (cache, recording, area)
}

/// A database recorded before a rule left its names out, or before its own
/// line went, is one group on the next node too: a rollback journal made
/// there is its member, and its log is in every point.
#[test]
fn a_recorded_database_stays_one_group_on_a_new_node() {
    for (attributes, exclude) in [
        (RULES.to_owned(), "*.db*\n"),
        (format!("{RULES}w.db-wal -agentfs\n"), ""),
        (String::new(), ""),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let (cache, recording, _area) = laid_out_by(tmp.path(), &attributes, exclude);
        let run = attach(Arc::clone(&recording), |_| ROOT);
        let db = run.open_member("w.db");
        run.write("w.db", db, 0, &page(8));
        run.sync("w.db", db);
        run.recording.settle().unwrap();
        let head = head_of(&cache, "refs/heads/root");
        assert_eq!(
            member_at(&cache, &head, "w.db-wal"),
            Some(page(3)),
            "{attributes:?} {exclude:?}: the database without its log"
        );
        run.unlink("w.db-wal");
        run.recording.settle().unwrap();
        assert!(
            run.session.lock().unwrap().is_member("w.db-journal"),
            "{attributes:?} {exclude:?}"
        );
        let journal = run.open_member("w.db-journal");
        run.write("w.db-journal", journal, 0, &page(1));
        run.sync("w.db-journal", journal);
        // Half of a transaction over both pages: no commit until the
        // journal goes.
        let before = head_of(&cache, "refs/heads/root");
        run.write("w.db", db, 0, &page(9));
        run.sync("w.db", db);
        run.recording.settle().unwrap();
        let head = head_of(&cache, "refs/heads/root");
        if head != before {
            assert_eq!(
                member_at(&cache, &head, "w.db-journal"),
                Some(page(1)),
                "{attributes:?} {exclude:?}: half a transaction without its journal"
            );
        }
        run.close("w.db-journal", journal);
        run.close("w.db", db);
    }
}

/// A fork's database never lands over a file of its name the root keeps
/// untracked, which no history holds: the change waits, said, and lands once
/// the file is moved away.
#[test]
fn a_database_never_lands_over_an_untracked_one() {
    use agentfs_engine::tree_actor::Took;
    let tmp = tempfile::tempdir().unwrap();
    volume(tmp.path());
    let root = open(tmp.path());
    let db = root.open_member("s.db");
    root.write("s.db", db, 0, &[page(1), page(2)].concat());
    root.close("s.db", db);
    root.settle();
    let fork_id: TreeId = new_fork(&root).into();
    root.settle();
    drop(root);
    let info = tmp.path().join("history.git/info/attributes");
    fs::write(&info, format!("{RULES}s.db* -agentfs\n")).unwrap();
    let root = open(tmp.path());
    // The root's program goes on with its untracked database.
    fs::write(root.area().join("s.db"), page(42)).unwrap();
    root.settle();
    for tree in [ROOT, fork_id] {
        while matches!(root.recording.take_next(tree), Ok(Took::Taken)) {}
    }
    drop(root);
    fs::write(&info, RULES).unwrap();
    let root = open(tmp.path());
    let fork = attach(Arc::clone(&root.recording), |_| fork_id);
    fs::remove_file(fork.area().join("s.db")).unwrap();
    let db = fork.open_member("s.db");
    fork.write("s.db", db, 0, &page(7));
    fork.sync("s.db", db);
    fork.close("s.db", db);
    fork.settle();
    let refused = root.recording.take_next(ROOT).unwrap_err().to_string();
    assert!(
        refused.contains("s.db is an untracked file here"),
        "{refused}"
    );
    assert_eq!(area_bytes(&root, "s.db"), page(42));
    fs::rename(root.area().join("s.db"), tmp.path().join("aside")).unwrap();
    while matches!(root.recording.take_next(ROOT).unwrap(), Took::Taken) {}
    root.settle();
    assert_eq!(area_bytes(&root, "s.db"), page(7));
    let head = head_of(tmp.path(), "refs/heads/root");
    assert_eq!(member_at(tmp.path(), &head, "s.db"), Some(page(7)));
}
