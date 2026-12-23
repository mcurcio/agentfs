//! A patch's landing holds, beyond what it leaves resident, memory that does
//! not grow with the patch's files (docs/patches.md, "Landing a patch";
//! docs/trees.md, "Takes" and "The Apply step"; docs/performance.md,
//! "Landing a patch").
//!
//! One test in its own binary: the counting allocator is process-wide, and
//! sees only Rust's heap (not libgit2's C allocations, nor the `git`
//! children a build starts). Each measured phase has one allocating thread,
//! so its figure does not depend on scheduling: the builder is held
//! (`tree.build_before_batch`) while the actor records, and runs alone
//! while the test thread waits in a settle.
//!
//! A phase's figure is its transient: the peak of live bytes during it less
//! the larger of the live bytes before and after it. The values a phase
//! defers to the drop thread drop at its end, and a build's phase ends once
//! the compactor is done with it: no other thread's timing moves a figure.
//! The whole landing's figure is the peak of live bytes from its plan to
//! its last build less the live bytes before it: what the landing holds at
//! its worst, the tree's new state included. What a landing leaves resident
//! (every new file's name, value and map in the actor's and the builder's
//! trees) is the tree's state, not the landing's, and is printed beside it.
//!
//! The bars, for a seed of 1,000 and of 10,000 files into a warm volume and
//! a patch that then edits every one of them:
//! - each phase's transient under [`RECORDS`] times the take step's record
//!   (its JSON head), the largest record of the landing, and under a fixed
//!   slope per file between the two sizes ([`SLOPE`]);
//! - the whole landing under [`WHOLE`] times the take step's record, and
//!   under a fixed slope per file ([`WHOLE_SLOPE`]);
//! - a fixed 100-file re-seed over the 10,000-file tree under 1.75 times
//!   the same re-seed over the 1,000-file tree, which a transient that grows
//!   with the tree (not the change) fails, but for one phase: the build of
//!   the re-seed's new fork, whose first built-log entry moves every object
//!   of its tree and whose checkout lays out every file, both the size of
//!   the tree by their formats (docs/trees.md, "The Apply step"). That
//!   phase has its own bar, a fixed slope per file of the tree
//!   ([`FORK_BUILD_SLOPE`]).
#![cfg(feature = "failpoints")]
#![allow(
    clippy::disallowed_methods,
    reason = "a test is its own composition root"
)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::{Cell, RefCell};
use std::io::Write as _;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use agentfs_contracts::TreeId;
use agentfs_contracts::apply::Source;
use agentfs_contracts::caps::{ClientCap, IntegratorCap, Minter};
use agentfs_contracts::clients::{AttachedLookup, ClientId, ClientSet, Ordinal};
use agentfs_contracts::meta::{Kind, Meta};
use agentfs_contracts::name::{ClientLabel, ForkKey, LauncherId};
use agentfs_contracts::patches::PatchNumber;
use agentfs_contracts::paths::TreeName;
use agentfs_contracts::pod::{PodContext, WriterAt};
use agentfs_contracts::ports::{Event, EventSink, SessionAuthority, SessionBinder};
use agentfs_contracts::replication::Prefix;
use agentfs_contracts::trees::Trees;
use agentfs_engine::inbox::InboxRepo;
use agentfs_engine::layout;
use agentfs_engine::session::{Sessions, TreeSession};
use agentfs_engine::store::TreeStore;
use agentfs_engine::tree_actor::{Applied, PathStep, Progress, Recording};
use agentfs_trees::TreesService;
use trees::{ATTRS, identity};

#[path = "support/trees.rs"]
mod trees;

/// Live bytes, process-wide, and their peak since a phase began.
struct Counting;

static LIVE: AtomicI64 = AtomicI64::new(0);
static PEAK: AtomicI64 = AtomicI64::new(0);
/// The peak of live bytes since a landing began, never reset by a phase.
static WHOLE_PEAK: AtomicI64 = AtomicI64::new(0);

fn size(bytes: usize) -> i64 {
    i64::try_from(bytes).unwrap_or(i64::MAX)
}

fn grew(by: i64) {
    let now = LIVE.fetch_add(by, Ordering::Relaxed) + by;
    PEAK.fetch_max(now, Ordering::Relaxed);
    WHOLE_PEAK.fetch_max(now, Ordering::Relaxed);
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        grew(size(layout.size()));
        // SAFETY: the caller's layout, passed on.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        grew(size(layout.size()));
        // SAFETY: the caller's layout, passed on.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(size(layout.size()), Ordering::Relaxed);
        // SAFETY: the caller's pointer and layout, passed on.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        grew(size(new_size) - size(layout.size()));
        // SAFETY: the caller's pointer, layout and size, passed on.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// One phase's figures: the transient (its peak less the larger of the live
/// bytes before and after it: what it held only while it ran, neither what
/// it let go of nor what it leaves) and what it leaves resident.
#[derive(Clone, Copy, Debug, Default)]
struct Figure {
    transient: i64,
    resident: i64,
}

/// Runs `f` as one phase of `rec`'s volume. The values its work defers to
/// the drop thread are dropped at its end, so the figure does not depend on
/// when that thread runs.
fn phase<R>(rec: &Recording, f: impl FnOnce() -> R) -> (R, Figure) {
    rec.history().hold_drops(true);
    let before = LIVE.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let out = f();
    rec.history().hold_drops(false);
    let after = LIVE.load(Ordering::Relaxed);
    let peak = PEAK.load(Ordering::Relaxed).max(after);
    (
        out,
        Figure {
            transient: peak - before.max(after),
            resident: after - before,
        },
    )
}

thread_local! {
    /// The builder's hold, while it is held: a failpoint guard, which only
    /// the thread that set it may drop.
    static HOLD: RefCell<Option<agentfs_failpoints::Guard>> = const { RefCell::new(None) };
    /// Whether the next decided take holds the builder before it lands.
    static HOLD_ON_DECIDE: Cell<bool> = const { Cell::new(false) };
}

fn hold() {
    let guard = agentfs_failpoints::configure("tree.build_before_batch=error@*").unwrap();
    HOLD.with(|h| *h.borrow_mut() = Some(guard));
}

fn release() {
    HOLD.with(|h| h.borrow_mut().take());
}

/// No client is attached anywhere: the patch run's writer has ended.
struct Nobody;

impl AttachedLookup for Nobody {
    fn attached_any(&self) -> ClientSet {
        ClientSet::new()
    }
}

#[derive(Clone, Default)]
struct Events;

impl EventSink for Events {
    fn publish(&mut self, _: Event) {}
}

/// A served volume: its recording and its sessions.
struct Volume {
    rec: Arc<Recording>,
    sessions: Sessions,
    ordinal: u64,
    dir: tempfile::TempDir,
    patches: u64,
}

const ROOT: TreeId = TreeId::Root;

impl Volume {
    fn create() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let rec = Recording::create(dir.path(), &identity(), None, &PodContext::default()).unwrap();
        let sessions = Sessions::new(Arc::clone(&rec));
        rec.on_take_decided_with(|| {
            if HOLD_ON_DECIDE.with(Cell::take) {
                hold();
            }
        });
        Self {
            rec,
            sessions,
            ordinal: 0,
            dir,
            patches: 0,
        }
    }

    fn client(&mut self, tree: TreeId) -> TreeSession {
        self.ordinal += 1;
        let id = ClientId {
            launcher: LauncherId::parse(IntegratorCap::LAUNCHER).unwrap(),
            tree,
            label: ClientLabel::parse("integrator").unwrap(),
            n: Ordinal(self.ordinal),
        };
        let writes_as = WriterAt {
            writer: id.writer(),
            at: PodContext::default(),
        };
        let session = self.sessions.open();
        let cap = ClientCap::mint(&Minter::new(), id, tree, writes_as);
        self.sessions.bind(session, SessionAuthority::Write(cap));
        self.sessions.session(session).unwrap()
    }

    fn read(&self, path: &str) -> Option<Vec<u8>> {
        let mut sessions = self.sessions.clone();
        let session = sessions.open();
        sessions.bind(session, SessionAuthority::Read(ROOT));
        let session = self.sessions.session(session)?;
        session.lock().unwrap().read(path).ok()
    }

    /// A patch on the root's head queued in the inbox: `files` written (each
    /// path and its bytes), and a directory record for each new directory.
    fn queue(&mut self, dirs: &[String], files: &[(String, Vec<u8>)]) -> u64 {
        self.patches += 1;
        let n = self.patches;
        let base = self.rec.head_commit(ROOT).unwrap();
        let inbox = InboxRepo::ensure(self.dir.path(), &Prefix::of(&identity().name)).unwrap();
        let reference = Prefix::of(&identity().name).inbox(number(n));
        let mut stream = Vec::new();
        let message = format!("patch {n}");
        writeln!(stream, "commit {}", reference.as_str()).unwrap();
        writeln!(
            stream,
            "committer producer <producer@example.invalid> 1700000000 +0000"
        )
        .unwrap();
        writeln!(stream, "data {}\n{message}", message.len()).unwrap();
        writeln!(stream, "from {base}").unwrap();
        let dir_meta = Meta::new(Kind::Dir, ATTRS);
        for dir in dirs {
            let name = TreeName::new(dir).unwrap();
            let record = layout::dir_record(&name, &dir_meta);
            writeln!(
                stream,
                "M 100644 inline {}\ndata {}",
                layout::dir_entry(&name),
                record.len()
            )
            .unwrap();
            stream.extend_from_slice(record.as_bytes());
            stream.push(b'\n');
        }
        let mode = layout::file_mode(&Meta::new(Kind::File, ATTRS));
        for (path, bytes) in files {
            let entry = layout::file_entry(&TreeName::new(path).unwrap()).unwrap();
            writeln!(stream, "M {mode:o} inline {entry}\ndata {}", bytes.len()).unwrap();
            stream.extend_from_slice(bytes);
            stream.push(b'\n');
        }
        stream.extend_from_slice(b"done\n");
        let mut child = Command::new("git")
            .env("GIT_DIR", inbox.path())
            .args(["fast-import", "--quiet", "--done"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(&stream).unwrap();
        assert!(child.wait().unwrap().success(), "git fast-import");
        n
    }

    /// The held builder released and its batch built, the compactor done
    /// with that build (a compaction it made due runs on its own thread) and
    /// the actor caught up at its built event: a build's phase holds all its
    /// work, and the next phase none of it.
    fn build(&self) {
        release();
        let built = self.rec.settle().unwrap();
        self.rec.history().wait_compactor(built).unwrap();
        self.rec.actor().unwrap().on_built();
    }

    /// Patch `n` landed, each phase measured: (plan, fork start and Apply
    /// step with the builder held, its build, the take decided and landed
    /// with the builder held from the decision, its build), and the largest
    /// record of the Apply phase and of the take phase.
    fn land(&mut self, n: u64) -> Landing {
        let rec = Arc::clone(&self.rec);
        let inbox = InboxRepo::open(self.dir.path(), &Prefix::of(&identity().name))
            .unwrap()
            .unwrap();
        let patch = inbox
            .patches()
            .unwrap()
            .into_iter()
            .find(|p| p.number.get() == n)
            .unwrap();
        let base = patch.base.unwrap();
        self.rec.settle().unwrap();
        let _ = self.rec.actor().unwrap().take_largest_head();
        let live_before = LIVE.load(Ordering::Relaxed);
        WHOLE_PEAK.store(live_before, Ordering::Relaxed);
        let (plan, plan_fig) = phase(&rec, || inbox.plan(&patch, &self.rec).unwrap());
        let mut trees =
            TreesService::restore(TreeStore::new(Arc::clone(&self.rec)), Events).unwrap();
        // The fork's start and the Apply step, the builder held.
        hold();
        let key = ForkKey::parse(&format!("patch-{n}-{}", patch.tip)).unwrap();
        let (fork, start_fig) = phase(&rec, || {
            trees
                .create_at(
                    key.clone(),
                    base,
                    &IntegratorCap::mint(&Minter::new()),
                    &PodContext::default(),
                )
                .unwrap()
        });
        let session = self.client(TreeId::from(fork));
        let source = Source::Patch {
            number: number(n),
            tip: patch.tip,
            author: patch.author.clone(),
            live: false,
        };
        let (step, apply_fig) = phase(&rec, || {
            session.lock().unwrap().apply(&plan, &source).unwrap()
        });
        assert!(matches!(step, PathStep::Done(Applied::Recorded { .. })));
        let apply_head = self.rec.actor().unwrap().take_largest_head();
        let (_, apply_build) = phase(&rec, || self.build());
        // The take: decided with the builder free (it has nothing to build),
        // held from the decision while it lands.
        HOLD_ON_DECIDE.with(|h| h.set(true));
        let (progress, take_fig) = phase(&rec, || self.rec.progress().unwrap());
        assert_eq!(progress, Progress::Landed);
        assert!(!HOLD_ON_DECIDE.with(Cell::get), "the take was decided");
        let take_head = self.rec.actor().unwrap().take_largest_head();
        let (_, take_build) = phase(&rec, || self.build());
        // The patch run ends its fork once its landing is in, as the
        // service does; the actor catches up at the built event (the taken
        // files' maps moved onto the checkout the build wrote, which the
        // next step's record or take would do).
        drop(session);
        trees
            .end_keyed(
                &key,
                IntegratorCap::mint(&Minter::new()).launch(),
                &PodContext::default(),
            )
            .unwrap();
        let (_, caught_up) = phase(&rec, || {
            trees.settle(&Nobody).unwrap();
            assert_eq!(self.rec.progress().unwrap(), Progress::Empty);
            self.rec.settle().unwrap();
        });
        drop(trees);
        drop(plan);
        let live_after = LIVE.load(Ordering::Relaxed);
        let whole = Figure {
            transient: WHOLE_PEAK.load(Ordering::Relaxed).max(live_after) - live_before,
            resident: live_after - live_before,
        };
        Landing {
            whole,
            figures: [
                ("plan", plan_fig),
                ("fork start", start_fig),
                ("apply step", apply_fig),
                ("apply build", apply_build),
                ("take", take_fig),
                ("take build", take_build),
                ("caught up", caught_up),
            ],
            apply_head,
            take_head,
        }
    }
}

/// One landing's phases and its records' lengths.
struct Landing {
    /// The whole landing: its peak less the live bytes before it (in
    /// `transient`), and what it left resident.
    whole: Figure,
    figures: [(&'static str, Figure); 7],
    apply_head: u64,
    take_head: u64,
}

impl Landing {
    /// The largest phase transient.
    fn transient(&self) -> i64 {
        self.transient_but(None)
    }

    /// The largest transient of the phases other than `left_out`.
    fn transient_but(&self, left_out: Option<&str>) -> i64 {
        self.figures
            .iter()
            .filter(|(name, _)| Some(*name) != left_out)
            .map(|(_, f)| f.transient)
            .max()
            .unwrap_or(0)
    }

    /// One phase's figure.
    fn phase(&self, name: &str) -> Figure {
        self.figures
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, f)| *f)
            .unwrap_or_default()
    }

    fn print(&self, what: &str) {
        eprintln!(
            "{what}: apply record {} B, take record {} B",
            self.apply_head, self.take_head
        );
        for (name, f) in &self.figures {
            eprintln!(
                "  {name:<12} transient {:>12} B  resident {:>12} B",
                f.transient, f.resident
            );
        }
        eprintln!(
            "  largest phase transient {} B ({:.2} x the take record); whole landing: peak less \
             live before {} B ({:.2} x the take record), left resident {} B",
            self.transient(),
            self.transient() as f64 / self.take_head.max(1) as f64,
            self.whole.transient,
            self.whole.transient as f64 / self.take_head.max(1) as f64,
            self.whole.resident
        );
    }
}

fn number(n: u64) -> PatchNumber {
    PatchNumber::new(n).unwrap()
}

/// `n` files `d<i/100>/f<i>`, each `line <i>\n`, and their directories.
fn seed(n: usize) -> (Vec<String>, Vec<(String, Vec<u8>)>) {
    let dirs = (0..n.div_ceil(100)).map(|d| format!("d{d:03}")).collect();
    let files = (0..n)
        .map(|i| {
            (
                format!("d{:03}/f{i:05}", i / 100),
                format!("line {i}\n").into_bytes(),
            )
        })
        .collect();
    (dirs, files)
}

/// 100 of the seed's files edited, spread over the tree.
fn reseed(n: usize) -> Vec<(String, Vec<u8>)> {
    (0..100)
        .map(|k| {
            let i = k * (n / 100);
            (
                format!("d{:03}/f{i:05}", i / 100),
                format!("edited {i}\n").into_bytes(),
            )
        })
        .collect()
}

/// Every one of the seed's `n` files edited.
fn edit_all(n: usize) -> Vec<(String, Vec<u8>)> {
    (0..n)
        .map(|i| {
            (
                format!("d{:03}/f{i:05}", i / 100),
                format!("all {i}\n").into_bytes(),
            )
        })
        .collect()
}

/// One size's landings: the seed of `n` files, the 100-file re-seed over
/// it, and the patch that edits all `n`.
struct Sized {
    seed: Landing,
    reseed: Landing,
    edit_all: Landing,
}

/// A volume warmed by a small patch landed whole, then a seed of `n` files,
/// a re-seed of 100 of them and a patch that edits all of them.
fn measure(n: usize) -> Sized {
    let mut v = Volume::create();
    let (dirs, files) = seed(10);
    let warm: Vec<(String, Vec<u8>)> = files
        .into_iter()
        .map(|(path, bytes)| (format!("w{path}"), bytes))
        .collect();
    let warm_dirs: Vec<String> = dirs.iter().map(|d| format!("w{d}")).collect();
    let w = v.queue(&warm_dirs, &warm);
    v.land(w);
    let (dirs, files) = seed(n);
    let s = v.queue(&dirs, &files);
    let seed = v.land(s);
    let last = &files[n - 1];
    assert_eq!(v.read(&last.0).as_deref(), Some(last.1.as_slice()));
    let edits = reseed(n);
    let r = v.queue(&[], &edits);
    let reseed = v.land(r);
    assert_eq!(
        v.read(&edits[99].0).as_deref(),
        Some(edits[99].1.as_slice())
    );
    let all = edit_all(n);
    let a = v.queue(&[], &all);
    let edit_all = v.land(a);
    for (path, bytes) in [&all[0], &all[n / 2], &all[n - 1]] {
        assert_eq!(v.read(path).as_deref(), Some(bytes.as_slice()));
    }
    Sized {
        seed,
        reseed,
        edit_all,
    }
}

/// The bytes a landing's largest phase transient may grow per added or
/// edited file.
const SLOPE: f64 = 2048.0;

/// How many take records a phase's transient may reach. A build's phase
/// holds the commit's edits and the pack for every file it adds or edits
/// (about 1.7 KiB a file in all), and the decided take holds its files'
/// paths and values in memory (about twice its record): 5.2 records for a
/// seed of 10,000 files and 5.9 for a patch editing all of them, against
/// 9.2 to 22.8 when a take read whole snapshots.
const RECORDS: i64 = 7;

/// How many take records the whole landing may reach: its phases'
/// transients and what it leaves resident in the actor's and the builder's
/// trees (about 1.6 KiB an added file): 10.6 records for a seed of 10,000
/// files and 11.1 for a patch editing all of them, against 14.6 to 28.1
/// when a take read whole snapshots.
const WHOLE: i64 = 13;

/// The bytes the whole landing may grow per added or edited file: 3,574 a
/// seeded file today (of which about 1.6 KiB is left resident) and 3,009 an
/// edited one, against 4,930 and 7,564 when a take read whole snapshots.
const WHOLE_SLOPE: f64 = 4608.0;

/// The bytes a new fork's build may grow per file of its tree: its first
/// built-log entry and its checkout, 105 a file today, against 1,047 when a
/// fork's start was read from whole snapshots.
const FORK_BUILD_SLOPE: f64 = 160.0;

/// The phase that builds a new fork, whose cost is its tree's.
const FORK_BUILD: &str = "apply build";

#[test]
fn a_patch_landing_holds_no_memory_that_grows_with_its_files() {
    // The oracle's whole readings are memory the landing does not hold.
    agentfs_engine::tree_actor::oracle::disarm();
    assert!(!agentfs_engine::tree_actor::oracle::armed());
    let small = measure(1_000);
    small.seed.print("seed 1,000");
    small.reseed.print("re-seed 100 over 1,000");
    small.edit_all.print("edit all 1,000");
    let large = measure(10_000);
    large.seed.print("seed 10,000");
    large.reseed.print("re-seed 100 over 10,000");
    large.edit_all.print("edit all 10,000");
    let per_file = |a: i64, b: i64| (b - a) as f64 / 9_000.0;
    let slope = per_file(small.seed.transient(), large.seed.transient());
    let edit_slope = per_file(small.edit_all.transient(), large.edit_all.transient());
    let whole_slope = per_file(small.seed.whole.transient, large.seed.whole.transient);
    let edit_whole_slope = per_file(
        small.edit_all.whole.transient,
        large.edit_all.whole.transient,
    );
    let fork_build_slope = per_file(
        small.reseed.phase(FORK_BUILD).transient,
        large.reseed.phase(FORK_BUILD).transient,
    );
    let fork_build = Some(FORK_BUILD);
    let re = large.reseed.transient_but(fork_build) as f64
        / small.reseed.transient_but(fork_build).max(1) as f64;
    eprintln!(
        "phase slope {slope:.0} B a file seeded, {edit_slope:.0} B a file edited (bar {SLOPE}); \
         whole slope {whole_slope:.0} B a file seeded, {edit_whole_slope:.0} B a file edited \
         (bar {WHOLE_SLOPE}); re-seed ratio {re:.2} (bar 1.75): {} B over 10,000 and {} B over \
         1,000, less its new fork's build; the new fork's build {fork_build_slope:.0} B a file of \
         its tree (bar {FORK_BUILD_SLOPE})",
        large.reseed.transient_but(fork_build),
        small.reseed.transient_but(fork_build)
    );
    let mut failed = Vec::new();
    for (what, landing) in [
        ("seed 1,000", &small.seed),
        ("seed 10,000", &large.seed),
        ("edit all 1,000", &small.edit_all),
        ("edit all 10,000", &large.edit_all),
    ] {
        if landing.transient() >= RECORDS * landing.take_head as i64 {
            failed.push(format!(
                "{what}: phase transient {} B not under {RECORDS} times the take record {} B",
                landing.transient(),
                landing.take_head
            ));
        }
        if landing.whole.transient >= WHOLE * landing.take_head as i64 {
            failed.push(format!(
                "{what}: whole landing {} B not under {WHOLE} times the take record {} B",
                landing.whole.transient, landing.take_head
            ));
        }
    }
    for (what, value, bar) in [
        ("phase slope, seeded", slope, SLOPE),
        ("phase slope, edited", edit_slope, SLOPE),
        ("whole slope, seeded", whole_slope, WHOLE_SLOPE),
        ("whole slope, edited", edit_whole_slope, WHOLE_SLOPE),
        ("new fork's build slope", fork_build_slope, FORK_BUILD_SLOPE),
    ] {
        if value >= bar {
            failed.push(format!("{what} {value:.0} B a file, bar {bar}"));
        }
    }
    if re >= 1.75 {
        failed.push(format!("re-seed ratio {re:.2}"));
    }
    assert!(failed.is_empty(), "{failed:#?}");
}
