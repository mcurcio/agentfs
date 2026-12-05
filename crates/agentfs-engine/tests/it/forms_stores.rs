//! The stores (docs/library/forms.md): the builder derives every tracked
//! file's value through `Stores`, and a lines file runs the alignments it
//! ran before the stores, no more: bytes a close only appended take new
//! versions with no diff; a rewrite, a whole-file replace and a rename over
//! a fresh file are one histogram diff each; a create, a symlink and a new
//! file's first bytes run none.
#![allow(
    clippy::disallowed_methods,
    reason = "a test is its own composition root: it forks below the store"
)]

use std::path::Path;

use agentfs_contracts::TreeId;
use agentfs_contracts::pod::PodContext;
use agentfs_engine::tree_actor::{Recording, RenameMode, Upkeep, alignments};
use trees::{ATTRS, identity, writer};

use crate::trees;

const ROOT: TreeId = TreeId::Root;

/// `bytes` at `offset` of `path` through a new write-open (created when
/// missing), closed, every step settled: each is built in its own batch.
fn put(rec: &Recording, path: &str, offset: u64, bytes: &[u8], truncate: bool) {
    let mut actor = rec.actor().unwrap();
    let create = actor.read(ROOT, path).is_err().then_some(ATTRS);
    let h = actor.write_open(ROOT, path, &writer("w"), create).unwrap();
    drop(actor);
    rec.settle().unwrap();
    let mut actor = rec.actor().unwrap();
    actor.write(h, offset, bytes, false).unwrap();
    if truncate {
        actor.truncate(h, offset + bytes.len() as u64).unwrap();
    }
    actor.close(h).unwrap();
    drop(actor);
    rec.settle().unwrap();
}

/// The alignments a step of `dir`'s volume ran.
fn ran(dir: &Path, step: impl FnOnce()) -> u64 {
    let before = alignments(dir);
    step();
    alignments(dir) - before
}

#[test]
fn a_lines_file_runs_the_alignments_it_ran_before_the_stores() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let rec = Recording::create_with(
        dir,
        &identity(),
        None,
        &PodContext::default(),
        Upkeep::default(),
    )
    .unwrap();
    // A create and its first bytes; then bytes that only extend it.
    assert_eq!(ran(dir, || put(&rec, "a", 0, b"one\ntwo\n", false)), 0);
    assert_eq!(ran(dir, || put(&rec, "a", 8, b"three\n", false)), 0);
    // The middle line rewritten, then the whole file.
    assert_eq!(ran(dir, || put(&rec, "a", 4, b"TWO", false)), 1);
    assert_eq!(ran(dir, || put(&rec, "a", 0, b"x\n", true)), 1);
    // A whole-file replace of a file there.
    assert_eq!(
        ran(dir, || {
            let bytes = b"x\ny\n";
            rec.actor()
                .unwrap()
                .replace_file(
                    ROOT,
                    "a",
                    ATTRS,
                    &mut &bytes[..],
                    bytes.len() as u64,
                    &writer("w"),
                )
                .unwrap();
            rec.settle().unwrap();
        }),
        1
    );
    // A fresh file renamed over another aligns over the replaced lines.
    put(&rec, "b", 0, b"bee\n", false);
    put(&rec, "c", 0, b"bee\nsee\n", false);
    assert_eq!(
        ran(dir, || {
            rec.actor()
                .unwrap()
                .rename(ROOT, "c", "b", RenameMode::Replace, &writer("w"))
                .unwrap();
            rec.settle().unwrap();
        }),
        1
    );
    // A symlink's target is its one line, with no diff.
    assert_eq!(
        ran(dir, || {
            rec.actor()
                .unwrap()
                .symlink(ROOT, "l", "a", ATTRS.owner, &writer("w"))
                .unwrap();
            rec.settle().unwrap();
        }),
        0
    );
    // The same bytes again: no diff.
    assert_eq!(ran(dir, || put(&rec, "a", 0, b"x\ny\n", true)), 0);
}
