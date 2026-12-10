//! Pending saves (docs/trees.md, "Recording and durability"): a RELEASE is
//! begun under the lock and answered; its save is decided and landed later
//! by `SaveToDecide::finish`. Meanwhile the file's own client reads its
//! pending content, a delete, a rename onto it, a replace or a path truncate
//! waits for the save, a rename of it goes first, takes hold it, and a
//! file's saves land in the order their closes began, live and after a
//! restart. Each write moves its file's times at its call, never at the
//! landing. Through `Recording` and `Sessions`, with read-write clients of
//! the root.
#![allow(
    clippy::disallowed_methods,
    reason = "a test is its own composition root"
)]

use std::path::Path;
use std::process::Command;
use std::sync::{Arc, mpsc};
use std::time::{SystemTime, UNIX_EPOCH};

use agentfs_contracts::TreeId;
use agentfs_contracts::caps::{ClientCap, Minter};
use agentfs_contracts::clients::{ClientId, Ordinal, SessionId};
use agentfs_contracts::name::{ClientLabel, LauncherId};
use agentfs_contracts::pod::{PodContext, WriterAt};
use agentfs_contracts::ports::{SessionAuthority, SessionBinder};
use agentfs_engine::session::{Sessions, TreeSession};
use agentfs_engine::tree_actor::{
    Closing, Error, PathStep, Recording, RenameMode, SaveToDecide, Saved, SetTime, Times, Took,
};
use trees::{ATTRS, fanned, identity, rowless_fork, writer};

use crate::trees;

const ROOT: TreeId = TreeId::Root;

/// A volume served, with its sessions.
fn serve(dir: &Path) -> (Arc<Recording>, Sessions) {
    let rec = Recording::create(dir, &identity(), None, &PodContext::default()).unwrap();
    let sessions = Sessions::new(Arc::clone(&rec));
    (rec, sessions)
}

/// A session bound to write the root as client `label`.
fn client(sessions: &mut Sessions, label: &str) -> TreeSession {
    bound(sessions, label).1
}

/// [`client`], with its session's id: what an end of the client unbinds.
fn bound(sessions: &mut Sessions, label: &str) -> (SessionId, TreeSession) {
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
    (session, sessions.session(session).unwrap())
}

/// `path` written whole as `bytes` and closed by `session`: one save.
fn save(session: &TreeSession, path: &str, bytes: &[u8]) -> Saved {
    let mut guard = session.lock().unwrap();
    let handle = guard.write_open(path, Some(ATTRS)).unwrap();
    guard.write(handle, 0, bytes, false).unwrap();
    guard.close(handle).unwrap()
}

/// An open of the saved `path` by `session`, `bytes` written over it at
/// `offset` (the length kept), and its close begun: a pending save.
fn pending(session: &TreeSession, path: &str, offset: u64, bytes: &[u8]) -> SaveToDecide {
    let handle = {
        let mut guard = session.lock().unwrap();
        let handle = guard.write_open(path, None).unwrap();
        guard.write(handle, offset, bytes, false).unwrap();
        handle
    };
    match session.start_close(handle).unwrap() {
        Closing::Decide(save) => save,
        Closing::Saved(saved) => panic!("the close saved at its start: {saved:?}"),
    }
}

fn read(rec: &Recording, tree: TreeId, path: &str) -> Vec<u8> {
    rec.actor().unwrap().read(tree, path).unwrap()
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

fn commit(saved: Saved) -> u64 {
    match saved {
        Saved::Commit(step) => step.get(),
        other => panic!("not a commit: {other:?}"),
    }
}

/// The subjects of the root's commits, newest first.
fn root_subjects(dir: &Path) -> Vec<String> {
    let output = Command::new("git")
        .env("GIT_DIR", dir.join("history.git"))
        .args(["log", "--format=%s", "refs/heads/root"])
        .output()
        .unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// A callback for `when_saved_then` that says when it ran.
fn noted() -> (agentfs_engine::tree_actor::Then, mpsc::Receiver<bool>) {
    let (ran, heard) = mpsc::channel();
    (
        Box::new(move |result| ran.send(result.is_ok()).unwrap()),
        heard,
    )
}

/// The close is begun and answered with its save pending: the saved
/// content is the old one until `finish` lands it, and the metrics count it.
#[test]
fn a_started_close_returns_before_its_decision() {
    let tmp = tempfile::tempdir().unwrap();
    let (rec, mut sessions) = serve(tmp.path());
    let a = client(&mut sessions, "a");
    save(&a, "f", b"old!");
    let save = pending(&a, "f", 0, b"new!");
    assert_eq!(read(&rec, ROOT, "f"), b"old!");
    let metrics = rec.actor().unwrap().metrics();
    assert_eq!(metrics.pending_saves, 1);
    assert!(metrics.oldest_pending_save_ns > 0);
    let saved = save.finish().unwrap();
    assert!(matches!(saved, Saved::Commit(_)), "{saved:?}");
    assert_eq!(read(&rec, ROOT, "f"), b"new!");
    assert_eq!(rec.actor().unwrap().metrics().pending_saves, 0);
}

/// Close-to-open for the file's own client: its open reads the pending
/// content; another client's reads the saved one until the save lands.
#[test]
fn an_open_by_its_client_reads_the_pending_content() {
    let tmp = tempfile::tempdir().unwrap();
    let (_rec, mut sessions) = serve(tmp.path());
    let a = client(&mut sessions, "a");
    let b = client(&mut sessions, "b");
    save(&a, "f", b"old!");
    let save = pending(&a, "f", 0, b"new!");
    assert_eq!(opened(&a, "f"), b"new!");
    assert_eq!(opened(&b, "f"), b"old!");
    save.finish().unwrap();
    assert_eq!(opened(&a, "f"), b"new!");
    assert_eq!(opened(&b, "f"), b"new!");
}

/// A write-open by the file's client while its save is pending starts from
/// the pending content, and its own save lands after the pending one.
#[test]
fn a_write_open_of_a_pending_file_starts_from_its_content_and_saves_after_it() {
    let tmp = tempfile::tempdir().unwrap();
    let (rec, mut sessions) = serve(tmp.path());
    let a = client(&mut sessions, "a");
    save(&a, "f", b"old!");
    let save = pending(&a, "f", 0, b"new!");
    let g = {
        let mut guard = a.lock().unwrap();
        let g = guard.write_open("f", None).unwrap();
        assert_eq!(guard.read_open(g).unwrap().to_vec().unwrap(), b"new!");
        guard.write(g, 0, b"+tail", true).unwrap();
        g
    };
    let first = commit(save.finish().unwrap());
    let second = commit(a.close(g).unwrap());
    assert!(first < second, "{first} then {second}");
    assert_eq!(read(&rec, ROOT, "f"), b"new!+tail");
}

/// The owner, 2026-11-23: a delete waits for the file's pending save, so
/// history holds the save, then the delete.
#[test]
fn an_unlink_of_a_pending_file_waits_for_its_save() {
    let tmp = tempfile::tempdir().unwrap();
    let (rec, mut sessions) = serve(tmp.path());
    let a = client(&mut sessions, "a");
    save(&a, "f", b"old!");
    let save = pending(&a, "f", 0, b"new!");
    let step = a.lock().unwrap().unlink("f").unwrap();
    let PathStep::WaitFor(waiting) = step else {
        panic!("the unlink ran: {step:?}");
    };
    let (then, heard) = noted();
    a.when_saved_then(waiting, then);
    assert!(
        heard.try_recv().is_err(),
        "the callback ran before the save"
    );
    save.finish().unwrap();
    assert_eq!(heard.try_recv(), Ok(true), "the landing ran the callback");
    let retried = a.lock().unwrap().unlink("f").unwrap();
    assert_eq!(retried, PathStep::Done(()));
    rec.settle().unwrap();
    let subjects = root_subjects(tmp.path());
    assert!(subjects[0].starts_with("Unlink by "), "{subjects:?}");
    assert!(subjects[1].starts_with("Direct by "), "{subjects:?}");
}

/// A refused unlink waits only for the saves of its file begun before the
/// refusal: another client that keeps closing the file does not keep it
/// waiting. Its retry, through `lock_retrying`, is refused again only for
/// those saves, so it runs while the later saves are still pending, and
/// history holds the earlier save, then the delete.
#[test]
fn a_refused_unlink_waits_only_for_saves_begun_before_it() {
    let tmp = tempfile::tempdir().unwrap();
    let (rec, mut sessions) = serve(tmp.path());
    let a = client(&mut sessions, "a");
    let b = client(&mut sessions, "b");
    save(&a, "f", b"old!");
    let first = pending(&b, "f", 0, b"one!");
    let step = a.lock().unwrap().unlink("f").unwrap();
    let PathStep::WaitFor(waiting) = step else {
        panic!("the unlink ran: {step:?}");
    };
    let (then, heard) = noted();
    a.when_saved_then(waiting, then);
    // `b` keeps closing the file: a save begun after the refusal, queued
    // behind the first, and still pending when the first lands.
    let later = pending(&b, "f", 0, b"two!");
    assert!(
        heard.try_recv().is_err(),
        "the callback ran before the save"
    );
    commit(first.finish().unwrap());
    assert_eq!(
        heard.try_recv(),
        Ok(true),
        "the earlier save's landing ran the callback, the later one pending"
    );
    let again = a.lock().unwrap().unlink("f").unwrap();
    assert!(
        matches!(again, PathStep::WaitFor(_)),
        "a first call waits for the later save: {again:?}"
    );
    let retried = a.lock_retrying(Some(waiting)).unwrap().unlink("f").unwrap();
    assert_eq!(
        retried,
        PathStep::Done(()),
        "the retry waits for no later save"
    );
    // The later save lands on the unlinked file, after the delete.
    later.finish().unwrap();
    rec.settle().unwrap();
    let subjects = root_subjects(tmp.path());
    assert!(subjects[0].starts_with("Unlink by "), "{subjects:?}");
    assert!(subjects[1].starts_with("Direct by "), "{subjects:?}");
    assert!(rec.actor().unwrap().read(ROOT, "f").is_err(), "f is gone");
}

/// A rename of the pending file goes first and its save lands at the new
/// name; a rename onto a pending file waits.
#[test]
fn a_rename_of_a_pending_file_goes_first_and_onto_it_waits() {
    let tmp = tempfile::tempdir().unwrap();
    let (rec, mut sessions) = serve(tmp.path());
    let a = client(&mut sessions, "a");
    save(&a, "f", b"old!");
    save(&a, "x", b"x");
    let save = pending(&a, "f", 0, b"new!");
    let renamed = a
        .lock()
        .unwrap()
        .rename("f", "g", RenameMode::Replace)
        .unwrap();
    assert_eq!(renamed, PathStep::Done(()));
    commit(save.finish().unwrap());
    assert_eq!(read(&rec, ROOT, "g"), b"new!");
    let onto = pending(&a, "g", 0, b"NEW!");
    let step = a
        .lock()
        .unwrap()
        .rename("x", "g", RenameMode::Replace)
        .unwrap();
    assert!(matches!(step, PathStep::WaitFor(_)), "{step:?}");
    onto.finish().unwrap();
    assert_eq!(read(&rec, ROOT, "x"), b"x");
}

/// A whole-file replace and a path truncate of the pending file wait, with
/// nothing recorded.
#[test]
fn a_replace_or_path_truncate_of_a_pending_file_waits() {
    let tmp = tempfile::tempdir().unwrap();
    let (rec, mut sessions) = serve(tmp.path());
    let a = client(&mut sessions, "a");
    save(&a, "f", b"old!");
    let save = pending(&a, "f", 0, b"new!");
    let appended = rec.actor().unwrap().metrics().history.appended;
    let replaced = a
        .lock()
        .unwrap()
        .replace_file("f", ATTRS, &mut &b"zz"[..], 2)
        .unwrap();
    assert!(matches!(replaced, PathStep::WaitFor(_)), "{replaced:?}");
    let truncated = a.lock().unwrap().truncate_path("f", 0).unwrap();
    assert!(matches!(truncated, PathStep::WaitFor(_)), "{truncated:?}");
    assert_eq!(rec.actor().unwrap().metrics().history.appended, appended);
    save.finish().unwrap();
    assert_eq!(read(&rec, ROOT, "f"), b"new!");
}

/// Two closes of one file land in the order they began: B, begun after A,
/// waits for A's landing and is replayed on A's save, though B's decision
/// is quick and A's is not (it compares the whole file to find its one
/// changed byte, the last).
#[test]
fn two_closes_of_one_file_land_in_close_order() {
    const LEN: usize = 4 << 20;
    let tmp = tempfile::tempdir().unwrap();
    let (rec, mut sessions) = serve(tmp.path());
    let a = client(&mut sessions, "a");
    let b = client(&mut sessions, "b");
    save(&a, "f", &vec![b'0'; LEN]);
    let ha = a.lock().unwrap().write_open("f", None).unwrap();
    let mut written = vec![b'0'; LEN];
    written[LEN - 1] = b'A';
    a.lock().unwrap().write(ha, 0, &written, false).unwrap();
    let hb = b.lock().unwrap().write_open("f", None).unwrap();
    b.lock().unwrap().write(hb, 0, b"BBBB", false).unwrap();
    let Closing::Decide(first) = a.start_close(ha).unwrap() else {
        panic!("A saved at its start");
    };
    let Closing::Decide(second) = b.start_close(hb).unwrap() else {
        panic!("B saved at its start");
    };
    let (started, starting) = mpsc::channel();
    let later = std::thread::spawn(move || {
        started.send(()).unwrap();
        second.finish()
    });
    starting.recv().unwrap();
    let a_step = commit(first.finish().unwrap());
    let b_step = commit(later.join().unwrap().unwrap());
    assert!(a_step < b_step, "A's save at {a_step}, B's at {b_step}");
    let mut expected = written;
    expected[..4].copy_from_slice(b"BBBB");
    assert!(
        read(&rec, ROOT, "f") == expected,
        "f holds A's save, then B's"
    );
}

/// A pending save dropped unfinished (a panicking worker) stays pending as
/// a failed save: counted, its waiters run, its file held, and saved at
/// the tree's next step.
#[test]
fn a_save_dropped_unfinished_stays_pending_and_holds_its_file() {
    let tmp = tempfile::tempdir().unwrap();
    let (rec, mut sessions) = serve(tmp.path());
    let a = client(&mut sessions, "a");
    save(&a, "f", b"old!");
    let save = pending(&a, "f", 0, b"new!");
    let step = a.lock().unwrap().unlink("f").unwrap();
    let PathStep::WaitFor(waiting) = step else {
        panic!("the unlink ran: {step:?}");
    };
    let (then, heard) = noted();
    a.when_saved_then(waiting, then);
    drop(save);
    let metrics = rec.actor().unwrap().metrics();
    assert_eq!((metrics.failed_saves, metrics.pending_saves), (1, 1));
    assert_eq!(heard.try_recv(), Ok(true), "the drop ran the callback");
    assert_eq!(read(&rec, ROOT, "f"), b"old!");
    a.lock().unwrap().mkdir("d", ATTRS).unwrap();
    assert_eq!(read(&rec, ROOT, "f"), b"new!");
    assert_eq!(rec.actor().unwrap().metrics().pending_saves, 0);
}

/// `settle` waits for a pending save before it waits for history.
#[test]
fn settle_waits_for_a_pending_save() {
    const LEN: usize = 4 << 20;
    let tmp = tempfile::tempdir().unwrap();
    let (rec, mut sessions) = serve(tmp.path());
    let a = client(&mut sessions, "a");
    save(&a, "f", &vec![b'0'; LEN]);
    // At rest: a settle that did not wait would answer at once.
    rec.settle().unwrap();
    let save = pending(&a, "f", 0, &vec![b'1'; LEN]);
    let (started, starting) = mpsc::channel();
    let settling = {
        let rec = Arc::clone(&rec);
        std::thread::spawn(move || {
            started.send(()).unwrap();
            let settled = rec.settle();
            (settled, read(&rec, ROOT, "f")[0])
        })
    };
    starting.recv().unwrap();
    let step = commit(save.finish().unwrap());
    let (settled, first) = settling.join().unwrap();
    let settled = settled.unwrap();
    assert_eq!(first, b'1', "settle answered before the save landed");
    assert!(
        settled.get() >= step,
        "settled at {settled:?}, saved at {step}"
    );
}

/// Rule 9: a pending save holds its file for takes. A sync into it waits
/// and lands once the save is built; a sync of another file lands
/// meanwhile.
#[test]
fn a_take_waits_for_a_pending_save_and_lands_at_its_built_event() {
    let tmp = tempfile::tempdir().unwrap();
    let (rec, mut sessions) = serve(tmp.path());
    let a = client(&mut sessions, "a");
    save(&a, "f", b"base\n");
    save(&a, "g", b"base\n");
    let fork = rowless_fork(&mut rec.actor().unwrap());
    let w = writer("w");
    let h = {
        let mut actor = rec.actor().unwrap();
        let h = actor.write_open(fork, "f", &w, None).unwrap();
        actor.write(h, 0, b"BASE\n", false).unwrap();
        h
    };
    let Closing::Decide(save_f) = rec.start_close_with(h, |_| Ok(())).unwrap() else {
        panic!("the fork's close saved at its start");
    };
    let append = |path: &str| {
        let mut guard = a.lock().unwrap();
        let h = guard.write_open(path, None).unwrap();
        guard.write(h, 0, b"more\n", true).unwrap();
        guard.close(h).unwrap();
    };
    append("g");
    assert_eq!(rec.take_next(fork).unwrap(), Took::Taken);
    assert_eq!(read(&rec, fork, "g"), b"base\nmore\n");
    append("f");
    assert_eq!(rec.take_next(fork).unwrap(), Took::Waiting);
    save_f.finish().unwrap();
    assert_eq!(rec.take_next(fork).unwrap(), Took::Taken);
    assert_eq!(read(&rec, fork, "f"), b"BASE\nmore\n");
}

/// Close-to-open with a second live writer (ledger R1.1, R1.4; the case of
/// `ci/trees-pagecache.py`'s `map-fd-overlap`): A is a mapped writer whose
/// save takes page writes, B a descriptor writer of the same client still
/// open. While A's save is pending, a fresh open by that client reads the
/// exact fold of A's save: A's page writes on the saved map, not B's
/// unsaved calls. It reads the same once A's save has landed.
#[test]
fn an_open_of_a_pending_mapped_save_reads_it_without_another_writers_calls() {
    let tmp = tempfile::tempdir().unwrap();
    let (rec, mut sessions) = serve(tmp.path());
    let a = client(&mut sessions, "a");
    save(&a, "f", b"abcdefgh");
    let (mapped, descriptor) = {
        let mut guard = a.lock().unwrap();
        let mapped = guard.write_open("f", None).unwrap();
        let descriptor = guard.write_open("f", None).unwrap();
        let object = guard.object_at("f").unwrap();
        assert_eq!(guard.page_fill(object, 0, 8).unwrap(), b"abcdefgh");
        guard.write(descriptor, 2, b"1234", false).unwrap();
        guard.page_writeback(mapped, 0, b"WXYZefgh").unwrap();
        (mapped, descriptor)
    };
    let Closing::Decide(save) = a.start_close(mapped).unwrap() else {
        panic!("a close with page writes saved at its start");
    };
    assert_eq!(opened(&a, "f"), b"WXYZefgh");
    let reopened = {
        let mut guard = a.lock().unwrap();
        let g = guard.write_open("f", None).unwrap();
        assert_eq!(guard.read_open(g).unwrap().to_vec().unwrap(), b"WXYZefgh");
        g
    };
    save.finish().unwrap();
    assert_eq!(a.close(reopened).unwrap(), Saved::Unchanged);
    assert_eq!(read(&rec, ROOT, "f"), b"WXYZefgh");
    assert_eq!(opened(&a, "f"), b"WXYZefgh");
    a.close(descriptor).unwrap();
}

/// An open of `path` by `session` with `bytes` written at `offset`, not
/// closed.
fn written(session: &TreeSession, path: &str, offset: u64, bytes: &[u8]) -> u64 {
    let mut guard = session.lock().unwrap();
    let handle = guard.write_open(path, None).unwrap();
    guard.write(handle, offset, bytes, false).unwrap();
    handle
}

/// A client's end saves its open of a file after another client's save of
/// it already in flight, not ahead of it: the later-closed open's bytes win
/// where the two overlap, and history has the in-flight save first.
#[test]
fn a_client_end_saves_its_open_after_a_save_in_flight() {
    let tmp = tempfile::tempdir().unwrap();
    let (rec, mut sessions) = serve(tmp.path());
    let a = client(&mut sessions, "a");
    let (b_id, b) = bound(&mut sessions, "b");
    save(&a, "f", b"0000");
    let first = pending(&a, "f", 0, b"AA");
    written(&b, "f", 0, b"BB");
    drop(b);
    sessions.unbind(b_id);
    assert_eq!(read(&rec, ROOT, "f"), b"0000", "the end waits for the save");
    first.finish().unwrap();
    assert_eq!(read(&rec, ROOT, "f"), b"BB00");
    rec.settle().unwrap();
    let subjects = root_subjects(tmp.path());
    assert!(subjects[0].contains(" by b"), "{subjects:?}");
    assert!(subjects[1].contains(" by a"), "{subjects:?}");
}

/// A RELEASE that reaches a view after its client's end (the kernel sends
/// it late, as at a mount's stop) finds its open already saved by that
/// end: nothing is left to do, so it answers unchanged, never NotFound,
/// and saves nothing twice.
#[test]
fn a_release_after_the_client_end_finds_its_open_saved() {
    let tmp = tempfile::tempdir().unwrap();
    let (rec, mut sessions) = serve(tmp.path());
    let (a_id, a) = bound(&mut sessions, "a");
    save(&a, "f", b"0000");
    save(&a, "g", b"0000");
    let late = written(&a, "f", 0, b"AAAA");
    let synced = written(&a, "g", 0, b"GGGG");
    sessions.unbind(a_id);
    assert_eq!(read(&rec, ROOT, "f"), b"AAAA", "the end saved the open");
    let begun = a.start_close(late).unwrap();
    assert!(
        matches!(begun, Closing::Saved(Saved::Unchanged)),
        "a late release has nothing to save"
    );
    assert_eq!(a.close(synced).unwrap(), Saved::Unchanged);
    rec.settle().unwrap();
    let subjects = root_subjects(tmp.path());
    // The root's commit, each file's create and first save, then the end's
    // save of each: the late releases add none.
    assert_eq!(subjects.len(), 7, "{subjects:?}");
    assert_eq!(read(&rec, ROOT, "g"), b"GGGG");
}

/// A session still bound answers `NotFound` for a handle it does not own,
/// another client's open or one never made, at both halves of a RELEASE:
/// only an unbound session's late release is answered unchanged.
#[test]
fn a_bound_sessions_release_of_a_handle_it_does_not_own_is_not_found() {
    let tmp = tempfile::tempdir().unwrap();
    let (rec, mut sessions) = serve(tmp.path());
    let a = client(&mut sessions, "a");
    let b = client(&mut sessions, "b");
    save(&a, "f", b"0000");
    let others = written(&b, "f", 0, b"BBBB");
    for handle in [others, u64::MAX] {
        assert!(
            matches!(a.start_close(handle), Err(Error::NotFound)),
            "start_close of {handle}"
        );
        assert!(
            matches!(a.close(handle), Err(Error::NotFound)),
            "close of {handle}"
        );
    }
    b.close(others).unwrap();
    assert_eq!(read(&rec, ROOT, "f"), b"BBBB");
}

/// A failed save of a file is never saved ahead of an earlier-begun save
/// of it still in flight: the tree's next step leaves it pending, and a
/// step after that save's landing saves it.
#[test]
fn a_failed_save_waits_for_an_earlier_save_in_flight() {
    let tmp = tempfile::tempdir().unwrap();
    let (rec, mut sessions) = serve(tmp.path());
    let a = client(&mut sessions, "a");
    let b = client(&mut sessions, "b");
    save(&a, "f", b"0000");
    let first = pending(&a, "f", 0, b"AA");
    let second = pending(&b, "f", 0, b"BB");
    drop(second);
    a.lock().unwrap().mkdir("d", ATTRS).unwrap();
    assert_eq!(read(&rec, ROOT, "f"), b"0000", "the failed save waits");
    first.finish().unwrap();
    assert_eq!(read(&rec, ROOT, "f"), b"BB00");
    assert_eq!(rec.actor().unwrap().metrics().pending_saves, 0);
}

/// An open by a client with two pending saves of one file, written apart,
/// reads both: the fold of its saves in close order, not its newest open's
/// view.
#[test]
fn an_open_reads_the_fold_of_its_clients_two_pending_saves() {
    let tmp = tempfile::tempdir().unwrap();
    let (rec, mut sessions) = serve(tmp.path());
    let a = client(&mut sessions, "a");
    save(&a, "f", b"00000000");
    let one = written(&a, "f", 0, b"AA");
    let two = written(&a, "f", 4, b"BB");
    let Closing::Decide(first) = a.start_close(one).unwrap() else {
        panic!("the first close saved at its start");
    };
    let Closing::Decide(second) = a.start_close(two).unwrap() else {
        panic!("the second close saved at its start");
    };
    assert_eq!(opened(&a, "f"), b"AA00BB00");
    first.finish().unwrap();
    second.finish().unwrap();
    assert_eq!(read(&rec, ROOT, "f"), b"AA00BB00");
}

/// An open by a client whose pending save's base moved (another client's
/// save landed between its open and its close) reads that save with its
/// own on it, not its open's stale view.
#[test]
fn an_open_reads_its_pending_save_on_a_moved_base() {
    let tmp = tempfile::tempdir().unwrap();
    let (rec, mut sessions) = serve(tmp.path());
    let a = client(&mut sessions, "a");
    let b = client(&mut sessions, "b");
    save(&a, "f", b"00000000");
    let mine = written(&a, "f", 0, b"AA");
    let theirs = written(&b, "f", 4, b"BB");
    commit(b.close(theirs).unwrap());
    let Closing::Decide(save) = a.start_close(mine).unwrap() else {
        panic!("the close saved at its start");
    };
    assert_eq!(opened(&a, "f"), b"AA00BB00");
    save.finish().unwrap();
    assert_eq!(read(&rec, ROOT, "f"), b"AA00BB00");
}

/// `path` in the root's commit `rev` (`root`, `root~1`, ...) of the
/// volume in `dir`.
fn committed(dir: &Path, rev: &str, path: &str) -> Vec<u8> {
    let output = Command::new("git")
        .env("GIT_DIR", dir.join("history.git"))
        .args(["show", &format!("{rev}:files/{}", fanned(path))])
        .output()
        .unwrap();
    assert!(output.status.success(), "{rev}:{path}");
    output.stdout
}

/// `f` saved as `SEED`; two opens of it by client `a`, `AAAA` written
/// through the first and `BBBB` through the second, both at 0; the second's
/// close begun, then the first's, neither finished: the saves, the
/// second's first. The client reads the first's bytes, as the saves will
/// land.
fn closed_in_reverse(a: &TreeSession) -> (SaveToDecide, SaveToDecide) {
    save(a, "f", b"SEED");
    let h1 = written(a, "f", 0, b"AAAA");
    let h2 = written(a, "f", 0, b"BBBB");
    let Closing::Decide(second) = a.start_close(h2).unwrap() else {
        panic!("the second close saved at its start");
    };
    let Closing::Decide(first) = a.start_close(h1).unwrap() else {
        panic!("the first close saved at its start");
    };
    assert_eq!(opened(a, "f"), b"AAAA");
    (second, first)
}

/// A restart after a kill lands two pending saves of one file in the order
/// their closes began (each close's start is on record in the journal),
/// not in the order the opens were made: as the live volume would have.
#[test]
fn a_restart_lands_two_pending_saves_in_close_order() {
    let tmp = tempfile::tempdir().unwrap();
    {
        let (rec, mut sessions) = serve(tmp.path());
        let a = client(&mut sessions, "a");
        let (second, first) = closed_in_reverse(&a);
        rec.durable_all().unwrap();
        // A kill: the save worker reaches neither, and nothing lands them.
        drop(second);
        drop(first);
        drop((a, sessions, rec));
    }
    let rec = Recording::open(tmp.path(), &PodContext::default()).unwrap();
    assert_eq!(read(&rec, ROOT, "f"), b"AAAA");
    rec.settle().unwrap();
    assert_eq!(committed(tmp.path(), "root", "f"), b"AAAA");
    assert_eq!(committed(tmp.path(), "root~1", "f"), b"BBBB");
}

/// A client's end gives each open it closes its close record before any
/// save: `a`'s open, ended behind `c`'s save in flight, keeps its place
/// before `b`'s close, begun after the end, across a restart.
#[test]
fn a_restart_keeps_a_client_ends_close_order() {
    let tmp = tempfile::tempdir().unwrap();
    {
        let (rec, mut sessions) = serve(tmp.path());
        let (a_id, a) = bound(&mut sessions, "a");
        let b = client(&mut sessions, "b");
        let c = client(&mut sessions, "c");
        save(&a, "f", b"SEED");
        let held = pending(&c, "f", 0, b"CCCC");
        let hb = b.lock().unwrap().write_open("f", None).unwrap();
        written(&a, "f", 0, b"AAAA");
        drop(a);
        sessions.unbind(a_id);
        b.lock().unwrap().write(hb, 0, b"BBBB", false).unwrap();
        let Closing::Decide(later) = b.start_close(hb).unwrap() else {
            panic!("b's close saved at its start");
        };
        assert_eq!(read(&rec, ROOT, "f"), b"SEED", "every save waits for c's");
        rec.durable_all().unwrap();
        drop(held);
        drop(later);
        drop((b, c, sessions, rec));
    }
    let rec = Recording::open(tmp.path(), &PodContext::default()).unwrap();
    assert_eq!(read(&rec, ROOT, "f"), b"BBBB");
}

/// Failed saves are saved at the tree's next step in close order, not in
/// the order they failed.
#[test]
fn failed_saves_land_in_close_order() {
    let tmp = tempfile::tempdir().unwrap();
    let (rec, mut sessions) = serve(tmp.path());
    let a = client(&mut sessions, "a");
    let (second, first) = closed_in_reverse(&a);
    drop(first);
    drop(second);
    assert_eq!(rec.actor().unwrap().metrics().failed_saves, 2);
    a.lock().unwrap().mkdir("d", ATTRS).unwrap();
    assert_eq!(read(&rec, ROOT, "f"), b"AAAA");
    assert_eq!(rec.actor().unwrap().metrics().pending_saves, 0);
}

/// The times of `path` in the root.
fn times(rec: &Recording, path: &str) -> Times {
    rec.actor().unwrap().node(ROOT, path).unwrap().times
}

/// Returns once the clock reads past `ns`, so the next record's time is
/// later than a time read before: the event a strict comparison needs.
fn past(ns: u64) {
    while SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos()
        <= u128::from(ns)
    {
        std::hint::spin_loop();
    }
}

/// `echo 23 > f` over `22\n`: an `O_TRUNC` open, a write, its close begun.
/// The truncate and the write each move `f`'s mtime and ctime before they
/// return, and the close's start moves neither. The times after the
/// write, and the pending save.
fn echo_23(rec: &Recording, a: &TreeSession) -> (Times, SaveToDecide) {
    save(a, "f", b"22\n");
    let before = times(rec, "f");
    past(before.mtime_ns.max(before.ctime_ns));
    let handle = a.lock().unwrap().write_open_truncating("f", None).unwrap();
    let truncated = times(rec, "f");
    assert!(
        truncated.mtime_ns > before.mtime_ns && truncated.ctime_ns > before.ctime_ns,
        "the truncate moved no time: {before:?} then {truncated:?}"
    );
    past(truncated.mtime_ns);
    a.lock().unwrap().write(handle, 0, b"23\n", false).unwrap();
    let written = times(rec, "f");
    assert!(
        written.mtime_ns > truncated.mtime_ns && written.ctime_ns > truncated.ctime_ns,
        "the write moved no time: {truncated:?} then {written:?}"
    );
    let Closing::Decide(save) = a.start_close(handle).unwrap() else {
        panic!("the close saved at its start");
    };
    assert_eq!(times(rec, "f"), written, "the close's start moved a time");
    (written, save)
}

/// The nested git repository's commit loop: each write moves the file's
/// mtime and ctime at its own call, so a stat between the close and the
/// save's landing shows the change to git's stat check; the landing moves
/// neither.
#[test]
fn a_write_moves_the_times_before_its_save_lands() {
    let tmp = tempfile::tempdir().unwrap();
    let (rec, mut sessions) = serve(tmp.path());
    let a = client(&mut sessions, "a");
    let (written, save) = echo_23(&rec, &a);
    commit(save.finish().unwrap());
    assert_eq!(read(&rec, ROOT, "f"), b"23\n");
    assert_eq!(times(&rec, "f"), written, "the landing moved a time");
}

/// A page write (a mapped file's writeback) moves the times at its record,
/// as a write does.
#[test]
fn a_page_write_moves_the_times() {
    let tmp = tempfile::tempdir().unwrap();
    let (rec, mut sessions) = serve(tmp.path());
    let a = client(&mut sessions, "a");
    save(&a, "f", b"old!");
    let before = times(&rec, "f");
    past(before.mtime_ns.max(before.ctime_ns));
    let mut guard = a.lock().unwrap();
    let handle = guard.write_open("f", None).unwrap();
    guard.page_writeback(handle, 0, b"new!").unwrap();
    drop(guard);
    let written = times(&rec, "f");
    assert!(
        written.mtime_ns > before.mtime_ns && written.ctime_ns > before.ctime_ns,
        "the page write moved no time: {before:?} then {written:?}"
    );
    commit(a.close(handle).unwrap());
    assert_eq!(read(&rec, ROOT, "f"), b"new!");
    assert_eq!(times(&rec, "f"), written, "the landing moved a time");
}

/// `cp -p` and `tar`: a write, then the times set on the open file, then
/// the close. The landing keeps the time set.
#[test]
fn a_time_set_on_the_open_after_its_write_survives_the_landing() {
    const T: u64 = 1_000_000_000_000_000_007;
    let tmp = tempfile::tempdir().unwrap();
    let (rec, mut sessions) = serve(tmp.path());
    let a = client(&mut sessions, "a");
    save(&a, "f", b"old!");
    let handle = {
        let mut guard = a.lock().unwrap();
        let handle = guard.write_open("f", None).unwrap();
        guard.write(handle, 0, b"new!", false).unwrap();
        guard
            .set_times("f", Some(SetTime::At(T)), Some(SetTime::At(T)))
            .unwrap();
        handle
    };
    let Closing::Decide(save) = a.start_close(handle).unwrap() else {
        panic!("the close saved at its start");
    };
    commit(save.finish().unwrap());
    let landed = times(&rec, "f");
    assert_eq!(read(&rec, ROOT, "f"), b"new!");
    assert_eq!((landed.atime_ns, landed.mtime_ns), (T, T));
}

/// A restart rebuilds the times each write set, from the journal: with the
/// save still pending at the kill (the replay of its calls), and after it
/// landed and history was built (the built point's locals).
#[test]
fn a_restart_keeps_the_times_each_write_set() {
    for landed in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let written = {
            let (rec, mut sessions) = serve(tmp.path());
            let a = client(&mut sessions, "a");
            let (written, save) = echo_23(&rec, &a);
            if landed {
                commit(save.finish().unwrap());
                rec.settle().unwrap();
            } else {
                rec.durable_all().unwrap();
                // A kill: the save worker never reaches it.
                drop(save);
            }
            drop((a, sessions, rec));
            written
        };
        let rec = Recording::open(tmp.path(), &PodContext::default()).unwrap();
        rec.settle().unwrap();
        assert_eq!(read(&rec, ROOT, "f"), b"23\n", "landed: {landed}");
        assert_eq!(times(&rec, "f"), written, "landed: {landed}");
    }
}

/// With nothing built, a restart replays the truncate and the write over
/// the built trees, and their times are the ones each call set; the build
/// that follows keeps them.
#[cfg(feature = "failpoints")]
#[test]
fn a_restart_replays_the_times_each_write_set() {
    let tmp = tempfile::tempdir().unwrap();
    let held = agentfs_failpoints::configure("tree.build_before_batch=error@*").unwrap();
    let written = {
        let (rec, mut sessions) = serve(tmp.path());
        let a = client(&mut sessions, "a");
        let (written, save) = echo_23(&rec, &a);
        rec.durable_all().unwrap();
        drop(save);
        drop((a, sessions, rec));
        written
    };
    drop(held);
    let rec = Recording::open(tmp.path(), &PodContext::default()).unwrap();
    assert_eq!(times(&rec, "f"), written, "replayed");
    rec.settle().unwrap();
    assert_eq!(read(&rec, ROOT, "f"), b"23\n");
    assert_eq!(times(&rec, "f"), written, "built");
}
