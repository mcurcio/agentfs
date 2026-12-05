//! Files kept whole (docs/library/forms.md): a new file `info/attributes`
//! unsets `merge` for (`-merge`, git's `binary`) is recorded one blob per
//! version, its value opaque, landing, syncing and losing whole; a file made
//! before the rule stays lines.
#![allow(
    clippy::disallowed_methods,
    reason = "a test reads the store History writes"
)]
use std::fs;
use std::path::Path;

use agentfs_contracts::TreeId;
use agentfs_engine::tree_actor::{RenameMode, TreeActor};
use agentfs_engine::tree_git::TreeGit;
use git2::Oid;
use serde_json::Value;

use crate::trees::{self, ATTRS, fanned, new_actor, reopen, rowless_fork, writer};

const ROOT: TreeId = TreeId::Root;
const RULES: &str = "*.bin binary\nx.dat -merge\nx -merge\nx.lock -merge\nr/.GIT/x binary\n";

/// Three lines: a fork and its upstream each change one, so lines would
/// merge them and a whole file cannot.
const BASE: &[u8] = b"one\ntwo\nthree\n";

fn repo(root: &Path) -> TreeGit {
    TreeGit::open(root.join("history.git")).unwrap()
}

/// A volume whose rules are [`RULES`], with `before` made under no rule.
fn ruled(dir: &Path, before: impl FnOnce(&mut TreeActor)) -> TreeActor {
    let mut v = new_actor(dir);
    before(&mut v);
    drop(v);
    let info = dir.join("history.git/info");
    fs::create_dir_all(&info).unwrap();
    fs::write(info.join("attributes"), RULES).unwrap();
    reopen(dir)
}

fn put(v: &mut TreeActor, tree: TreeId, path: &str, bytes: &[u8]) {
    let h = v.write_open(tree, path, &writer("w"), Some(ATTRS)).unwrap();
    v.truncate(h, 0).unwrap();
    v.write(h, 0, bytes, false).unwrap();
    v.close(h).unwrap();
}

fn settle(v: &mut TreeActor) {
    while v.progress().unwrap() {}
}

/// The entry at the slash-separated `path` of `commit`'s tree.
fn entry_at(repo: &TreeGit, commit: Oid, path: &str) -> Option<Oid> {
    let mut at = repo.read_commit(commit).unwrap().tree;
    for part in path.split('/') {
        at = repo
            .list_tree(at)
            .unwrap()
            .into_iter()
            .find(|e| e.name == part.as_bytes())?
            .oid;
    }
    Some(at)
}

/// `path`'s bytes in `files/` at `commit`.
fn file_blob(repo: &TreeGit, commit: Oid, path: &str) -> Vec<u8> {
    let blob = entry_at(repo, commit, &format!("files/{}", fanned(path))).unwrap();
    repo.read_blob(blob).unwrap()
}

/// `path`'s `lines/` leaf at `commit`, as JSON.
fn leaf(repo: &TreeGit, commit: Oid, path: &str) -> Vec<Value> {
    let blob = entry_at(repo, commit, &format!("lines/{}", fanned(path))).unwrap();
    serde_json::from_slice(&repo.read_blob(blob).unwrap()).unwrap()
}

/// Whether `path`'s leaf at `commit` names the whole store: four elements,
/// the fourth `{"whole":{}}`; else it is a lines leaf of three.
fn kept_whole(repo: &TreeGit, commit: Oid, path: &str) -> bool {
    let leaf = leaf(repo, commit, path);
    match leaf.len() {
        4 => {
            assert_eq!(leaf[3], serde_json::json!({"whole": {}}), "{path}");
            true
        }
        3 => false,
        _ => panic!("{path}: {leaf:?}"),
    }
}

/// The opaque version `path`'s leaf at `commit` holds, and the history
/// that says what each version was written over.
fn opaque(repo: &TreeGit, commit: Oid, path: &str) -> (u64, serde_json::Map<String, Value>) {
    let leaf = leaf(repo, commit, path);
    let value = &leaf[1];
    (
        value["version"].as_u64().unwrap(),
        value["history"].as_object().unwrap().clone(),
    )
}

/// The `Create` record of `path` in the root, as the journal's segments
/// hold its JSON: from its path up to the next record's time.
fn create_record(dir: &Path, path: &str) -> String {
    let mut text = String::new();
    for segment in trees::segments(dir) {
        text.push_str(&String::from_utf8_lossy(&fs::read(segment).unwrap()));
    }
    let needle = format!(r#""Create":{{"tree":"root","path":"{path}""#);
    let at = text
        .find(&needle)
        .unwrap_or_else(|| panic!("a Create record of {path}"));
    let rest = &text[at + needle.len()..];
    let end = rest.find(r#""at_ns""#).unwrap_or(rest.len());
    rest[..end].to_owned()
}

/// Acceptance 1: under `*.bin binary` and `x.dat -merge`, a new `a.bin` and
/// `x.dat` are recorded kept whole (their `Create` records say so), one blob
/// per save in `files/`, each leaf four elements ending `{"whole":{}}`;
/// `a.txt` stays lines, and `old.bin`, made before the rule, stays lines
/// after a reopen and a save.
#[test]
fn a_file_marked_binary_or_minus_merge_is_kept_whole() {
    let tmp = tempfile::tempdir().unwrap();
    let mut v = ruled(tmp.path(), |v| put(v, ROOT, "old.bin", b"old\n"));
    let repo = repo(tmp.path());
    put(&mut v, ROOT, "a.bin", b"first\n");
    let first = v.head(ROOT).unwrap();
    put(&mut v, ROOT, "a.bin", b"second\n");
    let second = v.head(ROOT).unwrap();
    put(&mut v, ROOT, "x.dat", BASE);
    put(&mut v, ROOT, "a.txt", BASE);
    put(&mut v, ROOT, "old.bin", b"old, saved again\n");
    let head = v.head(ROOT).unwrap();

    for path in ["a.bin", "x.dat"] {
        let record = create_record(tmp.path(), path);
        assert!(
            record.contains(r#""form":{"when":"close","keep":"whole"}"#),
            "{path}: {record}"
        );
        assert!(kept_whole(&repo, head, path), "{path}");
    }
    for path in ["a.txt", "old.bin"] {
        assert!(
            !create_record(tmp.path(), path).contains("\"form\""),
            "{path}"
        );
        assert!(!kept_whole(&repo, head, path), "{path}");
    }
    // One blob per save, each version written over the last.
    assert_eq!(file_blob(&repo, first, "a.bin"), b"first\n");
    assert_eq!(file_blob(&repo, second, "a.bin"), b"second\n");
    let (one, _) = opaque(&repo, first, "a.bin");
    let (two, history) = opaque(&repo, second, "a.bin");
    assert_eq!(history[&two.to_string()], one, "{history:?}");
    assert_eq!(file_blob(&repo, head, "old.bin"), b"old, saved again\n");
}

/// A fork of a root holding `a.bin` at [`BASE`].
fn forked(dir: &Path) -> (TreeActor, TreeId) {
    let mut v = ruled(dir, |_| {});
    put(&mut v, ROOT, "a.bin", BASE);
    let fork = rowless_fork(&mut v);
    settle(&mut v);
    (v, fork)
}

/// Acceptance 2: the fork and the root each change another line of `a.bin`;
/// the landing loses whole: the root's bytes win, never a merge of lines,
/// and the fork's commit is kept under its collision ref.
#[test]
fn a_whole_file_saved_on_both_sides_loses_whole() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut v, fork) = forked(tmp.path());
    // The root holds `a.bin` open, so the fork's landing waits for its save.
    let held = v.write_open(ROOT, "a.bin", &writer("root"), None).unwrap();
    put(&mut v, fork, "a.bin", b"ONE\ntwo\nthree\n");
    let losing = v.head(fork).unwrap();
    settle(&mut v);
    v.truncate(held, 0).unwrap();
    v.write(held, 0, b"one\ntwo\nTHREE\n", false).unwrap();
    v.close(held).unwrap();
    settle(&mut v);
    assert_eq!(v.read(ROOT, "a.bin").unwrap(), b"one\ntwo\nTHREE\n");
    assert_eq!(v.read(fork, "a.bin").unwrap(), b"one\ntwo\nTHREE\n");
    let repo = repo(tmp.path());
    let head = v.head(ROOT).unwrap();
    assert!(repo.is_ancestor(losing, head).unwrap());
    let collisions = repo.list_refs("refs/collisions/root/").unwrap();
    assert!(
        collisions.iter().any(|(_, oid)| *oid == losing),
        "{collisions:?}"
    );
    assert!(kept_whole(&repo, head, "a.bin"));
    assert!(kept_whole(&repo, v.head(fork).unwrap(), "a.bin"));
}

/// Acceptance 2: a fork's save over an unchanged upstream lands whole, and
/// a sync of the root's other change shows the fork's whole file, its
/// landing undecided, as the fork saved it.
#[test]
fn a_whole_file_lands_over_an_unchanged_upstream_and_a_sync_keeps_it() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut v, fork) = forked(tmp.path());
    put(&mut v, fork, "a.bin", b"fork\n");
    settle(&mut v);
    assert_eq!(v.read(ROOT, "a.bin").unwrap(), b"fork\n");
    let repo = repo(tmp.path());
    assert!(kept_whole(&repo, v.head(ROOT).unwrap(), "a.bin"));

    // The root holds `a.bin` open: the fork's next save waits, undecided,
    // while the root's other change syncs into the fork.
    let held = v.write_open(ROOT, "a.bin", &writer("root"), None).unwrap();
    put(&mut v, fork, "a.bin", b"fork again\n");
    put(&mut v, ROOT, "a.txt", b"root\n");
    settle(&mut v);
    assert_eq!(v.read(fork, "a.txt").unwrap(), b"root\n");
    assert_eq!(v.read(fork, "a.bin").unwrap(), b"fork again\n");
    assert_eq!(v.read(ROOT, "a.bin").unwrap(), b"fork\n");
    v.close(held).unwrap();
    settle(&mut v);
    assert_eq!(v.read(ROOT, "a.bin").unwrap(), b"fork again\n");
}

/// A new whole file crosses whole: one the root makes syncs into a fork,
/// one a fork makes lands in the root, each kept whole on its new side and
/// saved there whole again.
#[test]
fn a_new_whole_file_syncs_and_lands_kept_whole() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut v, fork) = forked(tmp.path());
    put(&mut v, ROOT, "r.bin", b"from the root\n");
    put(&mut v, fork, "f.bin", b"from the fork\n");
    settle(&mut v);
    assert_eq!(v.read(fork, "r.bin").unwrap(), b"from the root\n");
    assert_eq!(v.read(ROOT, "f.bin").unwrap(), b"from the fork\n");
    let repo = repo(tmp.path());
    for (tree, path) in [(fork, "r.bin"), (ROOT, "f.bin")] {
        put(&mut v, tree, path, b"saved again\n");
        settle(&mut v);
        assert!(kept_whole(&repo, v.head(tree).unwrap(), path), "{path}");
    }
    assert_eq!(v.read(ROOT, "r.bin").unwrap(), b"saved again\n");
    assert_eq!(v.read(fork, "f.bin").unwrap(), b"saved again\n");
    drop(v);
    let v = reopen(tmp.path());
    assert_eq!(v.read(ROOT, "f.bin").unwrap(), b"saved again\n");
}

/// Acceptance 3: a rename of one whole file onto another (`x.lock` onto
/// `x`) in a fork lands as one opaque value written over the replaced one.
#[test]
fn a_whole_rename_over_a_whole_file_lands_written_over_it() {
    let tmp = tempfile::tempdir().unwrap();
    let mut v = ruled(tmp.path(), |_| {});
    put(&mut v, ROOT, "x", b"old\n");
    let fork = rowless_fork(&mut v);
    settle(&mut v);
    let repo = repo(tmp.path());
    let (replaced, _) = opaque(&repo, v.head(ROOT).unwrap(), "x");
    put(&mut v, fork, "x.lock", b"new\n");
    v.rename(fork, "x.lock", "x", RenameMode::Replace, &writer("w"))
        .unwrap();
    settle(&mut v);
    assert_eq!(v.read(ROOT, "x").unwrap(), b"new\n");
    let head = v.head(ROOT).unwrap();
    assert!(kept_whole(&repo, head, "x"));
    let (version, history) = opaque(&repo, head, "x");
    assert_ne!(version, replaced);
    assert_eq!(history[&version.to_string()], replaced, "{history:?}");
    let collisions = repo.list_refs("refs/collisions/root/").unwrap();
    assert!(collisions.is_empty(), "{collisions:?}");
}

/// Acceptance 4: a reopen from the checkpoint, the journal compacted, and
/// the private checkout read a whole file back, a keyed one (`r/.GIT/x`, a
/// path git refuses) too.
#[test]
fn a_whole_file_reads_back_after_a_reopen_named_or_keyed() {
    let tmp = tempfile::tempdir().unwrap();
    drop(ruled(tmp.path(), |_| {}));
    let mut v = trees::reopen_with(tmp.path(), trees::compacting());
    v.mkdir(ROOT, "r", ATTRS, &writer("w")).unwrap();
    v.mkdir(ROOT, "r/.GIT", ATTRS, &writer("w")).unwrap();
    put(&mut v, ROOT, "a.bin", b"\x00named\xff");
    put(&mut v, ROOT, "r/.GIT/x", b"\x00keyed\xff");
    let head = v.head(ROOT).unwrap();
    let settled = v.settle().unwrap();
    trees::compacted_through(&v, settled);
    drop(v);
    let v = reopen(tmp.path());
    assert_eq!(v.read(ROOT, "a.bin").unwrap(), b"\x00named\xff");
    assert_eq!(v.read(ROOT, "r/.GIT/x").unwrap(), b"\x00keyed\xff");
    assert_eq!(
        fs::read(trees::checkout(tmp.path(), "root", "a.bin")).unwrap(),
        b"\x00named\xff"
    );
    let repo = repo(tmp.path());
    let key = Oid::hash_object(git2::ObjectType::Blob, b"r/.GIT/x")
        .unwrap()
        .to_string();
    let keyed = format!("{}/{}/{key}", &key[..2], &key[2..4]);
    assert_eq!(
        fs::read(tmp.path().join("trees/root/keyed-files").join(&keyed)).unwrap(),
        b"\x00keyed\xff"
    );
    let leaf = entry_at(&repo, head, &format!("keyed-lines/{keyed}")).unwrap();
    let leaf: Value = serde_json::from_slice(&repo.read_blob(leaf).unwrap()).unwrap();
    assert_eq!(leaf["path"], "r/.GIT/x");
    assert_eq!(leaf["leaf"][3], serde_json::json!({"whole": {}}), "{leaf}");
}
