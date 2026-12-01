//! The storage forms' baseline (`docs/target-architecture/future/storage-forms.md`):
//! one volume's history and journal, as `tree_actor::baseline::text` writes
//! them, after a script that makes every kind of step a tracked lines file
//! takes. The golden, `forms_baseline.txt`, is what today's recording writes;
//! the storage-form slices must leave it byte for byte. It changes only by a
//! hand edit, never by a switch.
#![allow(
    clippy::disallowed_methods,
    reason = "a test is its own composition root: it forks below the store"
)]

use std::path::Path;

use agentfs_contracts::TreeId;
use agentfs_contracts::clients::FileOwner;
use agentfs_contracts::meta::{Attrs, Perm};
use agentfs_contracts::pod::PodContext;
use agentfs_engine::tree_actor::baseline::{Compaction, text};
use agentfs_engine::tree_actor::{Closing, Recording, RenameMode, Took, Upkeep};
use trees::{ATTRS, identity, writer};

use crate::trees;

const ROOT: TreeId = TreeId::Root;

/// The golden text.
const GOLDEN: &str = include_str!("forms_baseline.txt");

/// The root directory's owner. Left unset, it is the euid of the process
/// that creates the volume, and every commit's tree holds it: the golden
/// would then depend on who runs the test (root in a container, 1001 on
/// GitHub Actions).
const ROOT_OWNER: FileOwner = FileOwner { uid: 0, gid: 0 };

/// A chmod's attributes: 0600, the owner [`ATTRS`] gives.
const PRIVATE: Attrs = Attrs {
    perm: Perm::from_mode(0o600),
    owner: ATTRS.owner,
};

/// `bytes` written at `offset` of `tree`'s `path` through a new write-open,
/// which creates it with [`ATTRS`] when it is missing; the open's handle.
/// A create is a step: settled before the write, so each step is built in a
/// batch of its own and the built log's entries are fixed.
fn written(rec: &Recording, tree: TreeId, path: &str, offset: u64, bytes: &[u8]) -> u64 {
    let mut actor = rec.actor().unwrap();
    let create = actor.read(tree, path).is_err().then_some(ATTRS);
    let h = actor.write_open(tree, path, &writer("w"), create).unwrap();
    drop(actor);
    if create.is_some() {
        rec.settle().unwrap();
    }
    rec.actor().unwrap().write(h, offset, bytes, false).unwrap();
    h
}

/// [`written`], closed through `TreeActor::close`, and settled.
fn put(rec: &Recording, tree: TreeId, path: &str, offset: u64, bytes: &[u8]) {
    let h = written(rec, tree, path, offset, bytes);
    rec.actor().unwrap().close(h).unwrap();
    rec.settle().unwrap();
}

/// `tree`'s `path` written whole as `bytes`, closed through `TreeActor::close`.
fn rewrite(rec: &Recording, tree: TreeId, path: &str, bytes: &[u8]) {
    let h = written(rec, tree, path, 0, bytes);
    let mut actor = rec.actor().unwrap();
    actor.truncate(h, bytes.len() as u64).unwrap();
    actor.close(h).unwrap();
    drop(actor);
    rec.settle().unwrap();
}

/// The script on a new volume at `dir`, then its text.
fn script(dir: &Path) -> String {
    let w = writer("w");
    let rec = Recording::create_with(
        dir,
        &identity(),
        Some(ROOT_OWNER),
        &PodContext::default(),
        Upkeep::default(),
    )
    .unwrap();
    // A create, an append, the middle line rewritten.
    put(&rec, ROOT, "a", 0, b"one\ntwo\nthree\n");
    {
        let h = written(&rec, ROOT, "a", 0, b"");
        let mut actor = rec.actor().unwrap();
        actor.write(h, 0, b"four\n", true).unwrap();
        actor.close(h).unwrap();
    }
    rec.settle().unwrap();
    put(&rec, ROOT, "a", 4, b"TWO");
    // A fresh file renamed over another.
    put(&rec, ROOT, "b", 0, b"bee\n");
    put(&rec, ROOT, "c", 0, b"sea\nsee\n");
    let step = |f: &dyn Fn(&mut agentfs_engine::tree_actor::TreeActor)| {
        f(&mut rec.actor().unwrap());
        rec.settle().unwrap();
    };
    step(&|v| v.rename(ROOT, "c", "b", RenameMode::Replace, &w).unwrap());
    // A symlink; a directory, a file in it, a chmod.
    step(&|v| {
        v.symlink(ROOT, "l", "a", ATTRS.owner, &w).unwrap();
    });
    step(&|v| {
        v.mkdir(ROOT, "d", ATTRS, &w).unwrap();
    });
    put(&rec, ROOT, "d/f", 0, b"eff\n");
    step(&|v| v.set_meta(ROOT, "d/f", PRIVATE, &w).unwrap());
    // O_TMPFILE: written, then linked (`Change::Link`), then closed.
    let h = {
        let mut actor = rec.actor().unwrap();
        let h = actor.anonymous_open(ROOT, &w, ATTRS).unwrap();
        actor.write(h, 0, b"tmp\n", false).unwrap();
        let object = actor.open_object(h).unwrap();
        actor.first_link(ROOT, object, "t", &w).unwrap();
        h
    };
    rec.settle().unwrap();
    rec.actor().unwrap().close(h).unwrap();
    rec.settle().unwrap();
    // An unlink.
    step(&|v| v.unlink(ROOT, "b", &w).unwrap());
    // A fork; it and the root each change a different line of `a`; the
    // landing take assembles both, then the fork's sync brings `a` and `t`.
    let fork = {
        let fork = rec
            .actor()
            .unwrap()
            .fork_with(ROOT, |_, _| Ok(Vec::new()))
            .unwrap();
        rec.settle().unwrap();
        fork
    };
    put(&rec, fork, "a", 0, b"ONE");
    put(&rec, ROOT, "a", 8, b"THREE");
    // A second file the sync brings: its take lists two.
    put(&rec, ROOT, "t", 0, b"Tmp\n");
    assert_eq!(rec.take_next(ROOT).unwrap(), Took::Taken, "the landing");
    rec.settle().unwrap();
    assert_eq!(rec.take_next(fork).unwrap(), Took::Taken, "the sync");
    rec.settle().unwrap();
    // A whole-file replace.
    {
        let bytes = b"replaced\nwhole\n";
        let mut src = &bytes[..];
        rec.actor()
            .unwrap()
            .replace_file(ROOT, "d/f", ATTRS, &mut src, bytes.len() as u64, &w)
            .unwrap();
    }
    rec.settle().unwrap();
    // Every file rewritten: `t` through `Recording::close_with`, the rest
    // through `TreeActor::close`.
    rewrite(&rec, ROOT, "a", b"alpha\nbeta\n");
    rewrite(&rec, ROOT, "d/f", b"delta\n");
    {
        let h = written(&rec, ROOT, "t", 0, b"TMP\n");
        rec.close_with(h, |_| Ok(())).unwrap();
    }
    rec.settle().unwrap();
    rewrite(&rec, fork, "a", b"forked\n");
    // The volume dropped with a close pending, no stop.
    {
        let h = written(&rec, ROOT, "a", 0, b"ALPHA");
        let Closing::Decide(save) = rec.start_close_with(h, |_| Ok(())).unwrap() else {
            panic!("the close saved at its start");
        };
        rec.durable_all().unwrap();
        drop(save);
    }
    let before = rec.history().built_through();
    drop(rec);
    // Reopened: recovery saves the pending close. One more save, then the
    // checkpoint, at a chmod.
    let compaction = Compaction::new();
    let rec = Recording::open_with(dir, &PodContext::default(), compaction.upkeep()).unwrap();
    let recovered = rec.settle().unwrap();
    assert!(
        recovered > before,
        "recovery recorded the pending close's save"
    );
    put(&rec, ROOT, "t", 0, b"tmP\n");
    compaction
        .compact_at(&rec, |rec| {
            rec.actor()?.set_meta(ROOT, "a", PRIVATE, &w)?;
            Ok(())
        })
        .unwrap();
    let out = text(&rec).unwrap();
    drop(rec);
    out
}

/// The script's text, the same from two fresh volumes, is the golden.
#[test]
fn the_scripts_history_and_journal_are_the_golden() {
    let (one, two) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let first = script(one.path());
    let second = script(two.path());
    let actual = Path::new(env!("CARGO_TARGET_TMPDIR")).join("forms_baseline.actual");
    if first != second || first != GOLDEN {
        std::fs::write(&actual, &first).unwrap();
        std::fs::write(actual.with_extension("second"), &second).unwrap();
    }
    assert!(first == second, "two volumes differ: {}", actual.display());
    assert!(
        first == GOLDEN,
        "the text is not the golden; it is at {}",
        actual.display()
    );
}

/// The golden holds what the slices must not change: every kind of step of
/// the script, a take with two parents, a `Link` change, the checkpoint,
/// the built log and a recovery's records.
#[test]
fn the_golden_holds_every_kind_of_step() {
    let lines: Vec<&str> = GOLDEN.lines().collect();
    let has = |prefix: &str, part: &str| {
        lines
            .iter()
            .any(|line| line.starts_with(prefix) && line.contains(part))
    };
    for change in [
        "\"Create\"",
        "\"Save\"",
        "\"Rename\"",
        "\"Symlink\"",
        "\"Mkdir\"",
        "\"SetMeta\"",
        "\"Link\"",
        "\"Unlink\"",
        "\"Fork\"",
        "\"Take\"",
        "\"Replace\"",
        "\"Switch\"",
        "\"Bytes\"",
        "\"CloseBegun\"",
        "\"AnonymousOpen\"",
    ] {
        assert!(has("entry ", change), "no {change} record");
    }
    assert!(
        lines.iter().any(
            |line| line.starts_with("commit ") && line.contains("parents=") && {
                let parents = line.split("parents=").nth(1).unwrap_or("");
                parents.split(' ').next().unwrap_or("").contains(',')
            }
        ),
        "no commit with two parents"
    );
    assert_eq!(
        lines
            .iter()
            .filter(|l| l.starts_with("checkpoint "))
            .count(),
        1
    );
    assert!(has("built ", "through"), "no built-log entry");
    // The open the drop left with its close pending (`ALPHA` written, the
    // tail's git blob id below) is saved by the recovery at the reopen.
    const ALPHA: &str = "tail=5:cd5927f442dec624faffe02e33339b878ee56784";
    let pending = lines
        .iter()
        .find(|line| line.starts_with("entry ") && line.ends_with(ALPHA))
        .and_then(|line| line.split("\"handle\":").nth(1))
        .and_then(|rest| rest.split('}').next())
        .expect("the pending open's write");
    assert!(
        has(
            "entry ",
            &format!("\"CloseBegun\":{{\"handle\":{pending}}}")
        ),
        "no pending close"
    );
    assert!(
        has("entry ", &format!("\"Save\":{{\"handle\":{pending},")),
        "no recovery save of the pending close"
    );
    assert!(has("leaf ", "lines/"), "no leaf");
}
