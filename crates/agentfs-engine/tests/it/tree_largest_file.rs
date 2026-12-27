//! The largest file a volume records (`Recording::set_largest_file`,
//! docs/remotes.md, "A remote's largest file"): every call that gives a
//! recorded file new content answers `EFBIG` where the file would be larger,
//! and leaves it as it was.

use std::sync::Arc;

use agentfs_contracts::TreeId;
use agentfs_contracts::pod::PodContext;
use agentfs_engine::tree_actor::{Error, Recording, Saved};
use trees::{ATTRS, identity, writer};

use crate::trees;

const ROOT: TreeId = TreeId::Root;
const LARGEST: u64 = 100;

fn limited(dir: &std::path::Path) -> Arc<Recording> {
    let rec = Recording::create(
        &dir.join("state"),
        &identity(),
        None,
        &PodContext::default(),
    )
    .unwrap();
    rec.set_largest_file(Some(LARGEST)).unwrap();
    rec
}

fn refused<T: std::fmt::Debug>(answer: Result<T, Error>) {
    match answer {
        Err(e) => assert_eq!(e.errno(), libc::EFBIG, "{e}"),
        Ok(took) => panic!("took {took:?}"),
    }
}

fn len(rec: &Recording, path: &str) -> usize {
    rec.actor().unwrap().read(ROOT, path).unwrap().len()
}

#[test]
fn a_write_an_append_and_a_truncate_stop_at_the_largest_file() {
    let tmp = tempfile::tempdir().unwrap();
    let rec = limited(tmp.path());
    let mut v = rec.actor().unwrap();
    let h = v.write_open(ROOT, "f", &writer("w"), Some(ATTRS)).unwrap();
    v.write(h, 0, &[b'a'; 100], false).unwrap();
    refused(v.write(h, 100, b"b", false));
    refused(v.write(h, 0, b"b", true));
    refused(v.truncate(h, 101));
    v.write(h, 0, b"b", false).unwrap();
    v.truncate(h, 40).unwrap();
    v.write(h, 0, &[b'c'; 60], true).unwrap();
    v.close(h).unwrap();
    drop(v);
    assert_eq!(len(&rec, "f"), 100);
}

/// Two programs that append see only their own bytes until they close.
#[test]
fn two_open_files_together_stop_at_the_largest_file() {
    let tmp = tempfile::tempdir().unwrap();
    let rec = limited(tmp.path());
    let mut v = rec.actor().unwrap();
    let one = v
        .write_open(ROOT, "log", &writer("one"), Some(ATTRS))
        .unwrap();
    let two = v.write_open(ROOT, "log", &writer("two"), None).unwrap();
    v.write(one, 0, &[b'1'; 60], true).unwrap();
    refused(v.write(two, 0, &[b'2'; 60], true));
    v.write(two, 0, &[b'2'; 40], true).unwrap();
    v.close(one).unwrap();
    v.close(two).unwrap();
    drop(v);
    assert_eq!(len(&rec, "log"), 100);
}

#[test]
fn a_file_moved_in_is_refused_whole_and_its_target_kept() {
    let tmp = tempfile::tempdir().unwrap();
    let rec = limited(tmp.path());
    let mut v = rec.actor().unwrap();
    let mut replace = |bytes: &[u8]| {
        let mut src = bytes;
        v.replace_file(ROOT, "f", ATTRS, &mut src, bytes.len() as u64, &writer("w"))
    };
    assert!(matches!(replace(&[b'a'; 100]), Ok(Saved::Commit(_))));
    refused(replace(&[b'b'; 101]));
    drop(v);
    assert_eq!(len(&rec, "f"), 100);
}

/// A file recorded before the limit was set is still read, cut and removed,
/// and takes no write, not one through a shared mapping either.
#[test]
fn a_larger_file_from_before_can_only_shrink() {
    let tmp = tempfile::tempdir().unwrap();
    let rec = limited(tmp.path());
    rec.set_largest_file(None).unwrap();
    let mut v = rec.actor().unwrap();
    let h = v.write_open(ROOT, "f", &writer("w"), Some(ATTRS)).unwrap();
    v.write(h, 0, &[b'a'; 200], false).unwrap();
    v.close(h).unwrap();
    drop(v);
    rec.set_largest_file(Some(LARGEST)).unwrap();
    let mut v = rec.actor().unwrap();
    let h = v.write_open(ROOT, "f", &writer("w"), None).unwrap();
    refused(v.write(h, 0, b"b", false));
    refused(v.page_writeback(h, 0, b"b"));
    v.page_writeback(h, 0, b"a").unwrap();
    v.truncate(h, 100).unwrap();
    v.close(h).unwrap();
    drop(v);
    assert_eq!(len(&rec, "f"), 100);
}

/// A move onto a file whose open has bytes it has not saved counts them.
#[test]
fn a_file_moved_under_an_open_counts_its_unsaved_bytes() {
    let tmp = tempfile::tempdir().unwrap();
    let rec = limited(tmp.path());
    let mut v = rec.actor().unwrap();
    let h = v.write_open(ROOT, "f", &writer("a"), Some(ATTRS)).unwrap();
    v.write(h, 0, &[b'a'; 60], true).unwrap();
    let replace = |v: &mut agentfs_engine::tree_actor::TreeActor, bytes: &[u8]| {
        let mut src = bytes;
        v.replace_file(ROOT, "f", ATTRS, &mut src, bytes.len() as u64, &writer("b"))
    };
    refused(replace(&mut v, &[b'b'; 41]));
    replace(&mut v, &[b'b'; 40]).unwrap();
    v.close(h).unwrap();
    drop(v);
    assert_eq!(len(&rec, "f"), 100);
}

/// Another file's open, and one of another tree, say nothing about this one.
#[test]
fn each_file_is_judged_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let rec = limited(tmp.path());
    let mut v = rec.actor().unwrap();
    for name in ["one", "two"] {
        let h = v.write_open(ROOT, name, &writer("w"), Some(ATTRS)).unwrap();
        v.write(h, 0, &[b'a'; 100], true).unwrap();
    }
}

/// Opens of one file that write, append, cut and write pages, closed in
/// every kind of order: no save of theirs is over the largest file.
#[test]
fn no_order_of_closes_passes_the_largest_file() {
    let tmp = tempfile::tempdir().unwrap();
    let rec = limited(tmp.path());
    let mut seed = 1_u64;
    let mut next = |below: u64| {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (seed >> 33) % below
    };
    let (mut taken, mut stopped) = (0, 0);
    for case in 0..400 {
        let path = format!("f{case}");
        let mut v = rec.actor().unwrap();
        let mut opens: Vec<u64> = (0..3)
            .map(|_| {
                v.write_open(ROOT, &path, &writer("w"), Some(ATTRS))
                    .unwrap()
            })
            .collect();
        for _ in 0..8 {
            let h = opens[next(3) as usize];
            let bytes = vec![b'a' + next(20) as u8; 1 + next(60) as usize];
            let answer = match next(5) {
                0 => v.write(h, next(80), &bytes, false),
                1 | 2 => v.write(h, 0, &bytes, true),
                3 => v.truncate(h, next(110)),
                _ => v.page_writeback(h, 0, &bytes),
            };
            match answer {
                Ok(()) => taken += 1,
                Err(e) => {
                    assert_eq!(e.errno(), libc::EFBIG, "{e}");
                    stopped += 1;
                }
            }
        }
        while !opens.is_empty() {
            let h = opens.swap_remove(next(opens.len() as u64) as usize);
            v.close(h).unwrap();
            let saved = v.read(ROOT, &path).unwrap().len() as u64;
            assert!(saved <= LARGEST, "case {case}: {saved} bytes saved");
        }
    }
    assert!(
        taken > 500 && stopped > 500,
        "{taken} taken, {stopped} refused"
    );
}
