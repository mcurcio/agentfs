//! The objects a take gives the files it adds (docs/trees.md, "Takes"): a
//! file new to the receiving tree is on a number that tree's take step
//! mints, never on the number its writer's tree has it on now, so a fork's
//! rename over its own new file lands in a root that lags (agentfs-ei0).

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

use agentfs_contracts::TreeId;
use agentfs_engine::tree_actor::{RenameMode, TakeFailureCounts, Took, TreeActor};
use trees::{ATTRS, new_actor, reopen, reopen_after_kill, rowless_fork, writer};

use crate::trees;

const ROOT: TreeId = TreeId::Root;

/// A create or a whole rewrite of `path` in `tree`, closed.
fn put(v: &mut TreeActor, tree: TreeId, path: &str, bytes: &[u8]) {
    let create = v.read(tree, path).is_err().then_some(ATTRS);
    let h = v.write_open(tree, path, &writer("w"), create).unwrap();
    v.truncate(h, 0).unwrap();
    v.write(h, 0, bytes, false).unwrap();
    v.close(h).unwrap();
}

/// Each named file of `tree`: its path and object.
fn objects(v: &TreeActor, tree: TreeId) -> Vec<(String, u64)> {
    v.files(tree)
        .unwrap()
        .into_iter()
        .map(|(path, object, _)| (path, object))
        .collect()
}

/// Asserts no two files of `tree` share an object.
fn assert_distinct(v: &TreeActor, tree: TreeId) {
    let files = objects(v, tree);
    let distinct: BTreeSet<u64> = files.iter().map(|(_, o)| *o).collect();
    assert_eq!(distinct.len(), files.len(), "{tree}: {files:?}");
}

/// A fork's rename over its own new file, while the root lags: put `a`, put
/// `temp`, rename `temp` over `a`, put `isolation`, nothing taken yet.
fn rename_over_in_a_fork(v: &mut TreeActor) -> TreeId {
    let fork = rowless_fork(v);
    put(v, fork, "a", b"one");
    put(v, fork, "temp", b"replacement");
    v.rename(fork, "temp", "a", RenameMode::Replace, &writer("w"))
        .unwrap();
    put(v, fork, "isolation", b"fork");
    v.settle().unwrap();
    fork
}

/// Takes until no tree takes: a failed take is an error here.
fn drain(v: &mut TreeActor) {
    while v.progress().unwrap() {}
}

#[test]
fn a_fork_rename_over_lands_when_the_root_lags() {
    let tmp = tempfile::tempdir().unwrap();
    let mut v = new_actor(tmp.path());
    let fork = rename_over_in_a_fork(&mut v);
    drain(&mut v);
    assert_eq!(v.read(ROOT, "a").unwrap(), b"replacement");
    assert_eq!(v.read(ROOT, "isolation").unwrap(), b"fork");
    assert!(v.read(ROOT, "temp").is_err());
    assert!(v.queued().is_empty());
    assert_eq!(v.take_failures().counts(), TakeFailureCounts::default());
    assert_distinct(&v, ROOT);
    let theirs = objects(&v, fork);
    for (path, object) in objects(&v, ROOT) {
        assert_eq!(object >> 62, 3, "{path}: a number the take minted");
        assert!(
            theirs.iter().all(|(p, o)| p != &path || *o != object),
            "{path}: not the fork's object"
        );
    }
}

#[test]
fn a_sync_reads_older_upstream_commits_without_the_upstreams_map() {
    let tmp = tempfile::tempdir().unwrap();
    let mut v = new_actor(tmp.path());
    put(&mut v, ROOT, "s", b"s");
    let fork = rowless_fork(&mut v);
    let held = v.write_open(fork, "s", &writer("holder"), None).unwrap();
    put(&mut v, ROOT, "a", b"one");
    put(&mut v, ROOT, "temp", b"replacement");
    put(&mut v, ROOT, "s", b"root");
    v.rename(ROOT, "temp", "a", RenameMode::Replace, &writer("w"))
        .unwrap();
    v.settle().unwrap();
    // The cut stops before the root's save of `s`, which the fork holds: the
    // commits it takes are older than the root's rename over `a`.
    assert_eq!(v.take_next(fork).unwrap(), Took::Taken);
    assert_eq!(v.read(fork, "a").unwrap(), b"one");
    assert_eq!(v.read(fork, "temp").unwrap(), b"replacement");
    assert_eq!(v.read(fork, "s").unwrap(), b"s");
    assert_distinct(&v, fork);
    v.close(held).unwrap();
    drain(&mut v);
    assert_eq!(v.read(fork, "a").unwrap(), b"replacement");
    assert!(v.read(fork, "temp").is_err());
    assert_eq!(v.read(fork, "s").unwrap(), b"root");
    assert_distinct(&v, fork);
}

/// A file the receiving tree holds stays on its object when a take changes
/// it: its inode, and an open of it, are the file's still.
#[test]
fn a_take_keeps_the_object_of_a_file_its_tree_holds() {
    let tmp = tempfile::tempdir().unwrap();
    let mut v = new_actor(tmp.path());
    put(&mut v, ROOT, "a", b"one");
    let object = v.object_at(ROOT, "a").unwrap();
    let fork = rowless_fork(&mut v);
    put(&mut v, fork, "a", b"fork");
    // Not a fast-forward: the root moved past the fork's first parent.
    put(&mut v, ROOT, "b", b"b");
    v.settle().unwrap();
    drain(&mut v);
    assert_eq!(v.read(ROOT, "a").unwrap(), b"fork");
    assert_eq!(v.object_at(ROOT, "a").unwrap(), object);
    assert_eq!(v.read(fork, "b").unwrap(), b"b");
    assert_eq!(
        v.object_at(fork, "a").unwrap(),
        object,
        "the fork's copy of a keeps the object it forked with"
    );
}

/// The objects of the root and the fork, as one line.
fn listing(v: &TreeActor, fork: TreeId) -> String {
    format!("{:?} {:?}", objects(v, ROOT), objects(v, fork))
}

#[test]
fn taken_numbers_survive_restart_crash_and_checkpoint() {
    let tmp = tempfile::tempdir().unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            test_name!("taken_numbers_worker").as_str(),
            "--nocapture",
        ])
        .env("AGENTFS_TAKEN_NUMBERS_TEST", tmp.path())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut listed = None;
    let mut line = String::new();
    loop {
        line.clear();
        assert_ne!(output.read_line(&mut line).unwrap(), 0, "the worker ended");
        match line.trim().strip_prefix("LISTING ") {
            Some(rest) => listed = Some(rest.to_owned()),
            None if line.trim() == "ACK" => break,
            None => {}
        }
    }
    child.kill().unwrap();
    child.wait().unwrap();
    let listed = listed.expect("the worker listed its files");
    let fork = TreeId::Fork(1);
    // Killed: the journal's replay gives each file its record's number.
    let v = reopen_after_kill(tmp.path());
    assert_eq!(listing(&v, fork), listed, "after a kill");
    drop(v);
    // Shut down: the same numbers, read from history as built.
    let v = reopen(tmp.path());
    assert_eq!(listing(&v, fork), listed, "after a restart");
    drop(v);
    // A checkpoint past the takes holds them, and a start reads them there.
    // The fork's later save is queued in the root, not taken: the root's
    // files are the ones the takes left.
    let mut v = trees::reopen_with(tmp.path(), trees::compacting());
    put(&mut v, fork, "later", b"later");
    let through = v.settle().unwrap();
    trees::compacted_through(&v, through);
    drop(v);
    let v = reopen(tmp.path());
    let root = format!("{:?}", objects(&v, ROOT));
    assert!(
        listed.starts_with(&format!("{root} ")),
        "after a checkpoint: {root} {listed}"
    );
}

#[test]
fn taken_numbers_worker() {
    let Some(root) = std::env::var_os("AGENTFS_TAKEN_NUMBERS_TEST") else {
        return;
    };
    let mut v = new_actor(std::path::Path::new(&root));
    let fork = rename_over_in_a_fork(&mut v);
    assert_eq!(fork, TreeId::Fork(1));
    drain(&mut v);
    assert_eq!(v.read(ROOT, "a").unwrap(), b"replacement");
    v.durability().make_all_durable().unwrap();
    println!("LISTING {}", listing(&v, fork));
    println!("ACK");
    std::io::stdout().flush().unwrap();
    loop {
        std::thread::park();
    }
}

/// The counts after each step of [`a_failed_take_is_counted_named_and_cleared`].
#[cfg(feature = "failpoints")]
fn counts(v: &TreeActor) -> (u64, u64, u64, u64) {
    let counts = v.take_failures().counts();
    let metrics = v.metrics();
    (
        counts.failing,
        counts.failed,
        metrics.failing_takes,
        metrics.failed_takes,
    )
}

/// A take that fails at its decision or at its trial apply is returned, counted
/// at each attempt and marks its tree failing until it lands.
#[cfg(feature = "failpoints")]
#[test]
fn a_failed_take_is_counted_named_and_cleared() {
    use agentfs_engine::tree_actor::Error;
    for (point, at_land) in [("tree.take_decide", false), ("tree.take_apply", true)] {
        let tmp = tempfile::tempdir().unwrap();
        let mut v = new_actor(tmp.path());
        let fork = rowless_fork(&mut v);
        put(&mut v, fork, "x", b"x");
        v.settle().unwrap();
        let guard = agentfs_failpoints::configure(&format!("{point}=error@*")).unwrap();
        let failed = v.take_next(ROOT).unwrap_err();
        assert_eq!(
            matches!(failed, Error::TakeDoesNotApply { .. }),
            at_land,
            "{point}: {failed}"
        );
        assert_eq!(counts(&v), (1, 1, 1, 1), "{point}");
        // Every attempt counts; the tree stays one failing tree.
        assert!(v.progress().is_err(), "{point}");
        assert_eq!(counts(&v), (1, 2, 1, 2), "{point}");
        assert!(v.queued().contains(&ROOT));
        drop(guard);
        drain(&mut v);
        assert_eq!(v.read(ROOT, "x").unwrap(), b"x");
        assert_eq!(counts(&v), (0, 2, 0, 2), "{point}");
    }
}

/// A failing sync's entry stops failing when a later take of it lands only
/// its prefix (cut short by an open file, the entry still queued): the
/// failure is the entry's, and a take of it clears it.
#[cfg(feature = "failpoints")]
#[test]
fn a_failed_sync_is_cleared_by_a_take_cut_short() {
    let tmp = tempfile::tempdir().unwrap();
    let mut v = new_actor(tmp.path());
    put(&mut v, ROOT, "a", b"a0\n");
    put(&mut v, ROOT, "b", b"b0\n");
    let fork = rowless_fork(&mut v);
    let held = v.write_open(fork, "a", &writer("holder"), None).unwrap();
    put(&mut v, ROOT, "b", b"b1\n");
    put(&mut v, ROOT, "a", b"a1\n");
    v.settle().unwrap();
    let guard = agentfs_failpoints::configure("tree.take_decide=error@*").unwrap();
    assert!(v.take_next(fork).is_err());
    assert_eq!(counts(&v), (1, 1, 1, 1));
    drop(guard);
    assert_eq!(v.take_next(fork).unwrap(), Took::Taken);
    assert_eq!(v.read(fork, "b").unwrap(), b"b1\n");
    assert_eq!(v.read(fork, "a").unwrap(), b"a0\n");
    assert!(v.queued().contains(&fork), "cut short: the entry stays");
    assert_eq!(counts(&v), (0, 1, 0, 1));
    v.close(held).unwrap();
    drain(&mut v);
    assert_eq!(v.read(fork, "a").unwrap(), b"a1\n");
    assert_eq!(counts(&v), (0, 1, 0, 1));
}
