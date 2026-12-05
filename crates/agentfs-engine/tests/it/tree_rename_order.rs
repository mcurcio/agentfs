//! History builds a rename after its file's earlier saves (docs/trees.md,
//! "Pending saves"): a rename of a file whose save is pending returns at
//! once and the save lands live after it, but history commits each save of
//! the file begun before the rename (for a directory, of every file under
//! it) just ahead of the rename, at its old name, and never moves the
//! branch back when it reaches the save's own record. Through `Recording`
//! and `Sessions`, with read-write clients of the root.
#![allow(
    clippy::disallowed_methods,
    reason = "a test is its own composition root"
)]

use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use agentfs_contracts::TreeId;
use agentfs_contracts::caps::{ClientCap, Minter};
use agentfs_contracts::clients::{ClientId, Ordinal};
use agentfs_contracts::name::{ClientLabel, LauncherId};
use agentfs_contracts::pod::{PodContext, WriterAt};
use agentfs_contracts::ports::{SessionAuthority, SessionBinder};
use agentfs_engine::session::{Sessions, TreeSession};
use agentfs_engine::tree_actor::{Closing, PathStep, Recording, RenameMode, SaveToDecide};
use trees::{ATTRS, fanned, identity};

use crate::trees;

const ROOT: TreeId = TreeId::Root;

fn serve(dir: &Path) -> (Arc<Recording>, Sessions) {
    let rec = Recording::create(dir, &identity(), None, &PodContext::default()).unwrap();
    let sessions = Sessions::new(Arc::clone(&rec));
    (rec, sessions)
}

/// A session bound to write the root as client `label`.
fn client(sessions: &mut Sessions, label: &str) -> TreeSession {
    let id = ClientId {
        launcher: LauncherId::parse("cli").unwrap(),
        tree: ROOT,
        label: ClientLabel::parse(label).unwrap(),
        n: Ordinal(1),
    };
    let writes_as = WriterAt {
        writer: id.writer(),
        at: PodContext::default(),
    };
    let session = sessions.open();
    let cap = ClientCap::mint(&Minter::new(), id, ROOT, writes_as);
    sessions.bind(session, SessionAuthority::Write(cap));
    sessions.session(session).unwrap()
}

/// `path` written whole as `bytes` and closed: one save, landed.
fn save(session: &TreeSession, path: &str, bytes: &[u8]) {
    let mut guard = session.lock().unwrap();
    let handle = guard.write_open(path, Some(ATTRS)).unwrap();
    guard.write(handle, 0, bytes, false).unwrap();
    guard.close(handle).unwrap();
}

/// A write-open of `path` (made when missing), `bytes` written at `offset`
/// (or appended), left open.
fn written(session: &TreeSession, path: &str, offset: u64, bytes: &[u8], append: bool) -> u64 {
    let mut guard = session.lock().unwrap();
    let handle = guard.write_open(path, Some(ATTRS)).unwrap();
    guard.write(handle, offset, bytes, append).unwrap();
    handle
}

/// A write-open of `path` (made when missing) with 40 lines written, each
/// a call of its own, at the end (`append`) or from 0: more pieces than a
/// close saves under the lock, so its save is pending. Returns the handle
/// and the bytes written.
fn lines(session: &TreeSession, path: &str, tag: &str, append: bool) -> (u64, Vec<u8>) {
    let mut guard = session.lock().unwrap();
    let handle = guard.write_open(path, Some(ATTRS)).unwrap();
    let mut all = Vec::new();
    for n in 0..40 {
        let line = format!("{tag} {n:02}\n").into_bytes();
        guard
            .write(handle, all.len() as u64, &line, append)
            .unwrap();
        all.extend_from_slice(&line);
    }
    (handle, all)
}

/// `handle`'s close begun, its save pending.
fn begun(session: &TreeSession, handle: u64) -> SaveToDecide {
    match session.start_close(handle).unwrap() {
        Closing::Decide(save) => save,
        Closing::Saved(saved) => panic!("the close saved at its start: {saved:?}"),
    }
}

fn rename(session: &TreeSession, from: &str, to: &str) {
    let step = session
        .lock()
        .unwrap()
        .rename(from, to, RenameMode::Replace)
        .unwrap();
    assert_eq!(step, PathStep::Done(()), "the rename waited");
}

/// The last record appended.
fn appended(rec: &Recording) -> u64 {
    rec.actor().unwrap().metrics().history.appended
}

/// What an open of `path` by `session` reads.
fn opened(session: &TreeSession, path: &str) -> Vec<u8> {
    session
        .lock()
        .unwrap()
        .open_map(path)
        .unwrap()
        .to_vec()
        .unwrap()
}

fn git(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .env("GIT_DIR", dir.join("history.git"))
        .args(args)
        .output()
        .unwrap()
}

/// `path`'s bytes in commit `rev`, or None where it holds no such file.
fn committed(dir: &Path, rev: &str, path: &str) -> Option<Vec<u8>> {
    let output = git(dir, &["show", &format!("{rev}:files/{}", fanned(path))]);
    output.status.success().then_some(output.stdout)
}

/// The subjects of the root's commits, newest first.
fn subjects(dir: &Path) -> Vec<String> {
    let output = git(dir, &["log", "--format=%s", "refs/heads/root"]);
    assert!(output.status.success());
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| line.split(" by ").next().unwrap_or(line).to_owned())
        .collect()
}

/// Every root commit's replay of its save matched its recorded layout: no
/// commit carries `Agentfs-Unverified` (docs/trees.md, "When history cannot
/// check a save").
fn verified(dir: &Path) {
    let output = git(dir, &["log", "--format=%B", "refs/heads/root"]);
    assert!(output.status.success());
    let messages = String::from_utf8(output.stdout).unwrap();
    assert!(
        !messages.contains("Agentfs-Unverified"),
        "a save built ahead was flagged:\n{messages}"
    );
}

/// The `Agentfs-Event` of commit `rev`.
fn event(dir: &Path, rev: &str) -> u64 {
    let output = git(
        dir,
        &[
            "log",
            "-1",
            "--format=%(trailers:key=Agentfs-Event,valueonly)",
            rev,
        ],
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

/// Each commit's changed paths under `files/`, as `git log --name-status`
/// gives them with renames found: `A a.tmp`, `R a.tmp a`, newest first, for
/// the root's last `n` commits.
fn name_status(dir: &Path, n: usize) -> Vec<Vec<String>> {
    let output = git(
        dir,
        &[
            "log",
            "-M",
            "--name-status",
            "--format=%x00",
            &format!("-{n}"),
            "refs/heads/root",
            "--",
            "files",
        ],
    );
    assert!(output.status.success());
    let short = |path: &str| path.rsplit('/').next().unwrap_or(path).to_owned();
    String::from_utf8(output.stdout)
        .unwrap()
        .split('\0')
        .skip(1)
        .map(|commit| {
            commit
                .lines()
                .filter(|line| !line.is_empty())
                .map(|line| {
                    let mut fields = line.split('\t');
                    let status = fields.next().unwrap_or_default();
                    let paths: Vec<String> = fields.map(short).collect();
                    format!("{} {}", &status[..1], paths.join(" "))
                })
                .collect()
        })
        .collect()
}

/// Acceptance 1: `a.tmp`'s close begun, `a.tmp` renamed to `a`, then the
/// save landed: the commit before the rename's holds `a.tmp` with the saved
/// bytes, at the save's own event; the head holds `a` with them.
#[test]
fn a_renamed_files_earlier_save_is_committed_before_the_rename() {
    let tmp = tempfile::tempdir().unwrap();
    let (rec, mut sessions) = serve(tmp.path());
    let a = client(&mut sessions, "a");
    let (handle, bytes) = lines(&a, "a.tmp", "saved", false);
    let save = begun(&a, handle);
    rename(&a, "a.tmp", "a");
    let renamed = appended(&rec);
    save.finish().unwrap();
    rec.settle().unwrap();
    let dir = tmp.path();
    assert_eq!(subjects(dir)[..3], ["Rename", "Direct", "Create"]);
    assert_eq!(committed(dir, "root~1", "a.tmp").unwrap(), bytes);
    assert_eq!(committed(dir, "root~1", "a"), None);
    assert_eq!(committed(dir, "root", "a").unwrap(), bytes);
    assert_eq!(committed(dir, "root", "a.tmp"), None);
    assert!(
        event(dir, "root~1") > renamed,
        "the save keeps its own event"
    );
    assert_eq!(
        name_status(dir, 3),
        [vec!["R a.tmp a"], vec!["M a.tmp"], vec!["A a.tmp"]]
    );
    verified(dir);
}

/// Acceptance 1, as git commits its index: a lock file written, its close
/// begun and renamed over the file it replaces.
#[test]
fn a_lock_files_save_is_committed_before_it_replaces_its_target() {
    let tmp = tempfile::tempdir().unwrap();
    let (rec, mut sessions) = serve(tmp.path());
    let a = client(&mut sessions, "a");
    save(&a, "index", b"old index\n");
    let (handle, bytes) = lines(&a, "index.lock", "new index", false);
    let save = begun(&a, handle);
    rename(&a, "index.lock", "index");
    save.finish().unwrap();
    rec.settle().unwrap();
    let dir = tmp.path();
    assert_eq!(subjects(dir)[..3], ["Rename", "Direct", "Create"]);
    assert_eq!(committed(dir, "root~1", "index.lock").unwrap(), bytes);
    assert_eq!(committed(dir, "root~1", "index").unwrap(), b"old index\n");
    assert_eq!(committed(dir, "root", "index").unwrap(), bytes);
    assert_eq!(committed(dir, "root", "index.lock"), None);
}

/// Acceptance 2: `d/f`'s save begun, `d` renamed to `e`: `d/f`'s content is
/// committed before the rename.
#[test]
fn a_directory_rename_comes_after_the_saves_beneath_it() {
    let tmp = tempfile::tempdir().unwrap();
    let (rec, mut sessions) = serve(tmp.path());
    let a = client(&mut sessions, "a");
    a.lock().unwrap().mkdir("d", ATTRS).unwrap();
    save(&a, "d/f", b"old!");
    let handle = written(&a, "d/f", 0, b"new!", false);
    let save = begun(&a, handle);
    rename(&a, "d", "e");
    save.finish().unwrap();
    rec.settle().unwrap();
    let dir = tmp.path();
    assert_eq!(subjects(dir)[..2], ["Rename", "Direct"]);
    assert_eq!(committed(dir, "root~1", "d/f").unwrap(), b"new!");
    assert_eq!(committed(dir, "root~2", "d/f").unwrap(), b"old!");
    assert_eq!(committed(dir, "root", "e/f").unwrap(), b"new!");
}

/// Acceptance 3: two saves of one file begun before its rename are built
/// in close order, both ahead of it.
#[test]
fn two_saves_begun_before_a_rename_are_built_ahead_in_close_order() {
    let tmp = tempfile::tempdir().unwrap();
    let (rec, mut sessions) = serve(tmp.path());
    let a = client(&mut sessions, "a");
    save(&a, "a.tmp", b"SEED");
    let first = written(&a, "a.tmp", 0, b"AAAA", false);
    let second = written(&a, "a.tmp", 0, b"BB", false);
    let first = begun(&a, first);
    let second = begun(&a, second);
    rename(&a, "a.tmp", "a");
    let later = std::thread::spawn(move || second.finish());
    first.finish().unwrap();
    later.join().unwrap().unwrap();
    rec.settle().unwrap();
    let dir = tmp.path();
    assert_eq!(subjects(dir)[..3], ["Rename", "Direct", "Direct"]);
    assert_eq!(committed(dir, "root~2", "a.tmp").unwrap(), b"AAAA");
    assert_eq!(committed(dir, "root~1", "a.tmp").unwrap(), b"BBAA");
    assert_eq!(committed(dir, "root", "a").unwrap(), b"BBAA");
    assert!(event(dir, "root~2") < event(dir, "root~1"));
    verified(dir);
}

/// A page write of the file recorded after its rename and before its save
/// step: the save built ahead takes it as the save did live, so its replay
/// matches its recorded layout and the commit is not flagged.
#[test]
fn a_page_write_between_the_rename_and_the_save_is_built_with_it() {
    let tmp = tempfile::tempdir().unwrap();
    let (rec, mut sessions) = serve(tmp.path());
    let a = client(&mut sessions, "a");
    save(&a, "f", b"abcdefgh");
    let (mapped, other) = {
        let mut guard = a.lock().unwrap();
        let mapped = guard.write_open("f", None).unwrap();
        let other = guard.write_open("f", None).unwrap();
        let object = guard.object_at("f").unwrap();
        assert_eq!(guard.page_fill(object, 0, 8).unwrap(), b"abcdefgh");
        guard.page_writeback(mapped, 0, b"WXYZefgh").unwrap();
        (mapped, other)
    };
    let save = begun(&a, mapped);
    rename(&a, "f", "g");
    a.lock()
        .unwrap()
        .page_writeback(other, 0, b"WXYZ1234")
        .unwrap();
    save.finish().unwrap();
    rec.settle().unwrap();
    let dir = tmp.path();
    assert_eq!(subjects(dir)[..2], ["Rename", "Direct"]);
    let live = rec.actor().unwrap().read(ROOT, "g").unwrap();
    assert_eq!(committed(dir, "root~1", "f").unwrap(), live);
    assert_eq!(committed(dir, "root", "g").unwrap(), live);
    verified(dir);
    a.close(other).unwrap();
    rec.settle().unwrap();
    verified(dir);
}

/// Acceptance 4: while the save is pending and history is built up to the
/// rename, another client reads the old bytes and the file's own client
/// reads its append once; after the save lands, every reader reads it
/// once, never twice.
#[test]
fn a_pending_save_ahead_of_a_built_rename_is_read_once() {
    let tmp = tempfile::tempdir().unwrap();
    let (rec, mut sessions) = serve(tmp.path());
    let a = client(&mut sessions, "a");
    let b = client(&mut sessions, "b");
    save(&a, "f", b"base\n");
    let (handle, appended_bytes) = lines(&a, "f", "+appended", true);
    let mut after = b"base\n".to_vec();
    after.extend_from_slice(&appended_bytes);
    let save = begun(&a, handle);
    // The record before the rename's, the last history can build.
    let before = rec.actor().unwrap().durability().appended();
    rename(&a, "f", "g");
    rec.history().wait_built(before).unwrap();
    assert_eq!(opened(&b, "g"), b"base\n");
    assert_eq!(opened(&a, "g"), after);
    save.finish().unwrap();
    rec.settle().unwrap();
    // Another step past the save's record: the actor moves onto a built
    // point after it.
    save_and_settle(&rec, &a, "other", b"x");
    assert_eq!(opened(&a, "g"), after);
    assert_eq!(opened(&b, "g"), after);
    let next = written(&a, "g", 0, b"+more\n", true);
    a.lock().unwrap().close(next).unwrap();
    rec.settle().unwrap();
    after.extend_from_slice(b"+more\n");
    assert_eq!(opened(&b, "g"), after);
    assert_eq!(committed(tmp.path(), "root", "g").unwrap(), after);
    verified(tmp.path());
}

fn save_and_settle(rec: &Recording, session: &TreeSession, path: &str, bytes: &[u8]) {
    save(session, path, bytes);
    rec.settle().unwrap();
}

/// Acceptance 5: the actor dropped with the rename on record and the save
/// never appended (a kill): history stops short of the rename; the reopen's
/// recovery appends the save, and history holds it before the rename.
#[test]
fn a_restart_builds_a_recovered_save_before_the_rename() {
    let tmp = tempfile::tempdir().unwrap();
    let bytes = {
        let (rec, mut sessions) = serve(tmp.path());
        let a = client(&mut sessions, "a");
        let (handle, bytes) = lines(&a, "a.tmp", "saved at restart", false);
        let save = begun(&a, handle);
        rename(&a, "a.tmp", "a");
        rec.durable_all().unwrap();
        // A kill: the save worker never reaches it.
        drop(save);
        drop((a, sessions, rec));
        bytes
    };
    assert_eq!(
        subjects(tmp.path())[0],
        "Create",
        "history stopped short of the rename"
    );
    let rec = Recording::open(tmp.path(), &PodContext::default()).unwrap();
    rec.settle().unwrap();
    let dir = tmp.path();
    assert_eq!(subjects(dir)[..3], ["Rename", "Direct", "Create"]);
    assert_eq!(committed(dir, "root~1", "a.tmp").unwrap(), bytes);
    assert_eq!(committed(dir, "root", "a").unwrap(), bytes);
}

/// Acceptance 6: the branch never moves back: once the save's own record
/// is built, and after a later step, the head descends from the rename's
/// commit, which descends from the save's.
#[test]
fn the_branch_never_moves_back_to_a_save_built_ahead() {
    let tmp = tempfile::tempdir().unwrap();
    let (rec, mut sessions) = serve(tmp.path());
    let a = client(&mut sessions, "a");
    let (handle, bytes) = lines(&a, "a.tmp", "bytes", false);
    let save = begun(&a, handle);
    rename(&a, "a.tmp", "a");
    save.finish().unwrap();
    rec.settle().unwrap();
    let dir = tmp.path();
    assert_eq!(subjects(dir)[0], "Rename");
    a.lock().unwrap().mkdir("later", ATTRS).unwrap();
    rec.settle().unwrap();
    assert_eq!(subjects(dir)[..4], ["Mkdir", "Rename", "Direct", "Create"]);
    assert!(
        git(dir, &["merge-base", "--is-ancestor", "root~1", "root"])
            .status
            .success()
    );
    assert_eq!(committed(dir, "root", "a").unwrap(), bytes);
}

/// No built point between a rename and a save built ahead of it. Two
/// renames, each of a file whose save is begun; the first file's save is
/// appended after the second rename, the second's never (a kill). The batch
/// builds the first save ahead of its rename, then stops short at the second
/// rename; ending there would leave a built point between the first rename
/// and its save's record. A restart's builder starts at the built point with
/// nothing built ahead, so it would build that save a second time from its own
/// record: one save's `Agentfs-Event` twice on the branch. The batch is built
/// again ending before the first rename instead.
#[cfg(feature = "failpoints")]
#[test]
fn a_restart_never_builds_a_save_built_ahead_twice() {
    let tmp = tempfile::tempdir().unwrap();
    {
        // The builder fails every batch until every record is on hand, so its
        // first batch sees them all.
        let held = agentfs_failpoints::configure("tree.build_before_batch=error@*").unwrap();
        let (rec, mut sessions) = serve(tmp.path());
        let a = client(&mut sessions, "a");
        let (first, _) = lines(&a, "a.tmp", "first", false);
        let first = begun(&a, first);
        let (second, _) = lines(&a, "b.tmp", "second", false);
        let second = begun(&a, second);
        let before = rec.actor().unwrap().durability().appended();
        rename(&a, "a.tmp", "a");
        rename(&a, "b.tmp", "b");
        first.finish().unwrap();
        rec.durable_all().unwrap();
        drop(held);
        rec.history().wait_built(before).unwrap();
        // A kill: the second save is never appended.
        drop(second);
        drop((a, sessions, rec));
    }
    let rec = Recording::open(tmp.path(), &PodContext::default()).unwrap();
    rec.settle().unwrap();
    let events = git(
        tmp.path(),
        &[
            "log",
            "--format=%(trailers:key=Agentfs-Event,valueonly)",
            "root",
        ],
    );
    let events: Vec<String> = String::from_utf8(events.stdout)
        .unwrap()
        .lines()
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect();
    let unique: std::collections::BTreeSet<&String> = events.iter().collect();
    assert_eq!(
        unique.len(),
        events.len(),
        "an event built twice: {events:?}"
    );
    assert_eq!(
        subjects(tmp.path())[..4],
        ["Rename", "Direct", "Rename", "Direct"]
    );
    verified(tmp.path());
}
