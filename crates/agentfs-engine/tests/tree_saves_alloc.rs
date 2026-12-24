//! A file saved many times costs the memory of its last version, not of
//! every version: a replaced version's line history is let go with its name,
//! and a batch holds no version longer than it takes to build it
//! (docs/trees.md, "History trails the files").
//!
//! In a binary of their own: the counting allocator is process-wide, so the
//! tests take turns.

use std::alloc::{GlobalAlloc, Layout, System};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use agentfs_contracts::TreeId;
use agentfs_engine::tree_actor::{RenameMode, TreeActor};
use trees::{ATTRS, new_actor, writer};

#[path = "support/trees.rs"]
mod trees;

/// The bytes allocated and not yet freed, process-wide, and their peak.
struct Counting;

static LIVE: AtomicU64 = AtomicU64::new(0);
static PEAK: AtomicU64 = AtomicU64::new(0);

fn grew(by: usize) {
    let live = LIVE.fetch_add(by as u64, Ordering::Relaxed) + by as u64;
    PEAK.fetch_max(live, Ordering::Relaxed);
}

fn shrank(by: usize) {
    LIVE.fetch_sub(by as u64, Ordering::Relaxed);
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        grew(layout.size());
        // SAFETY: the caller's layout, passed on.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        shrank(layout.size());
        // SAFETY: the caller's pointer and layout, passed on.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        grew(new_size);
        shrank(layout.size());
        // SAFETY: the caller's pointer, layout and size, passed on.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// Held by the test that measures.
static MEASURING: Mutex<()> = Mutex::new(());

/// How many times each test saves its file.
const SAVES: usize = 600;

/// `path` written with `bytes` at `at`, created when it is not there.
fn save(v: &mut TreeActor, path: &str, at: u64, bytes: &str) {
    let h = v
        .write_open(TreeId::Root, path, &writer("w"), Some(ATTRS))
        .unwrap();
    v.write(h, at, bytes.as_bytes(), false).unwrap();
    v.close(h).unwrap();
}

/// `f` replaced as programs save their state: a new file renamed over it.
fn replace(v: &mut TreeActor, i: usize) {
    save(v, "f.tmp", 0, &format!("state {i}\n"));
    v.rename(
        TreeId::Root,
        "f.tmp",
        "f",
        RenameMode::Replace,
        &writer("w"),
    )
    .unwrap();
}

fn actor(root: &Path) -> TreeActor {
    new_actor(&root.join("state"))
}

#[test]
fn a_replaced_version_lets_its_line_history_go() {
    let _turn = MEASURING.lock().unwrap_or_else(PoisonError::into_inner);
    let tmp = tempfile::tempdir().unwrap();
    let mut v = actor(tmp.path());
    replace(&mut v, 0);
    v.settle().unwrap();
    let before = LIVE.load(Ordering::Relaxed);
    for i in 1..=SAVES {
        replace(&mut v, i);
    }
    v.settle().unwrap();
    let grew = LIVE.load(Ordering::Relaxed).saturating_sub(before);
    let each = grew / SAVES as u64;
    eprintln!("{SAVES} replaces kept {grew} B, {each} B each");
    assert!(each <= 4_096, "each replaced version keeps {each} B");
}

#[test]
fn a_batch_holds_one_version_of_a_file_it_saves_many_times() {
    let _turn = MEASURING.lock().unwrap_or_else(PoisonError::into_inner);
    let tmp = tempfile::tempdir().unwrap();
    let mut v = actor(tmp.path());
    save(&mut v, "log", 0, "line 0000\n");
    v.settle().unwrap();
    let before = LIVE.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    for i in 1..=SAVES {
        save(&mut v, "log", 10 * i as u64, &format!("line {i:04}\n"));
    }
    v.settle().unwrap();
    let peak = PEAK.load(Ordering::Relaxed).saturating_sub(before);
    eprintln!("{SAVES} appends peaked at {peak} B");
    assert!(peak <= 3_000_000, "{SAVES} appends peaked at {peak} B");
}
