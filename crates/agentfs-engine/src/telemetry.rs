//! The tree engine's OpenTelemetry instruments, registered on a [`Meter`]
//! its caller makes (the `agentfs` binary): `agentfs.not_built`, the
//! latency figures of the volume lock, the lag gate, the tree views' FUSE
//! requests and the journal's checkpoints, `agentfs.history.unverified`, and
//! the failed takes (`agentfs.takes.failing`, `agentfs.takes.failed`), and
//! the landings that dropped a fork's save (`agentfs.takes.collided`), and
//! the patch queue (`agentfs.patch.queue_depth`, `.held`, `.blocked`), and
//! the mirrors a host was started without (`agentfs.remote.dropped`), and
//! a remote-backed volume's home (`agentfs.home.unsettled_age`,
//! `.fenced_saves`, `.stops_refused`, `.forks_left`, `.ref_locked`,
//! `.writes_lost`).
//! docs/telemetry.md lists them. Telemetry that is off is the API's no-op
//! meter, which drops every callback: no caller branches.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use agentfs_contracts::host::DroppedRemote;
use agentfs_contracts::patches::QueueCounts;
use agentfs_git::git_child::{self, Runs};
use opentelemetry::KeyValue;
use opentelemetry::metrics::{Histogram, Meter};

use crate::operator_settings::{Capability, NotBuilt};
use crate::tree_actor::stages::{Op, Stage, Stages};
use crate::tree_actor::{CollisionCounts, Lag, StoreSize, TakeFailureCounts, UnverifiedCounts};

/// Metric names.
mod names {
    pub const NOT_BUILT: &str = "agentfs.not_built";
    pub const REMOTE_DROPPED: &str = "agentfs.remote.dropped";
    pub const HISTORY_UNVERIFIED: &str = "agentfs.history.unverified";
    pub const TAKES_FAILING: &str = "agentfs.takes.failing";
    pub const TAKES_FAILED: &str = "agentfs.takes.failed";
    pub const TAKES_COLLIDED: &str = "agentfs.takes.collided";
    pub const PATCH_QUEUE_DEPTH: &str = "agentfs.patch.queue_depth";
    pub const PATCH_HELD: &str = "agentfs.patch.held";
    pub const PATCH_BLOCKED: &str = "agentfs.patch.blocked";
    pub const PATCH_LIVE_WAITING: &str = "agentfs.patch.live_waiting";
    pub const PATCH_LIVE_VERDICTS: &str = "agentfs.patch.live_verdicts";
    pub const HOME_UNSETTLED_AGE: &str = "agentfs.home.unsettled_age";
    pub const HOME_FENCED_SAVES: &str = "agentfs.home.fenced_saves";
    pub const HOME_STOPS_REFUSED: &str = "agentfs.home.stops_refused";
    pub const HOME_FORKS_LEFT: &str = "agentfs.home.forks_left";
    pub const HOME_REF_LOCKED: &str = "agentfs.home.ref_locked";
    pub const HOME_WRITES_LOST: &str = "agentfs.home.writes_lost";
    pub const LOCK_HOLD: &str = "agentfs.lock.hold";
    pub const LOCK_HOLDS: &str = "agentfs.lock.holds";
    pub const LOCK_HOLD_LONGEST: &str = "agentfs.lock.hold.longest";
    pub const LOCK_WAIT: &str = "agentfs.lock.wait";
    pub const LOCK_WAITS: &str = "agentfs.lock.waits";
    pub const LOCK_WAIT_LONGEST: &str = "agentfs.lock.wait.longest";
    pub const GATE_WAIT: &str = "agentfs.gate.wait";
    pub const GATE_WAITS: &str = "agentfs.gate.waits";
    pub const GATE_WAIT_LONGEST: &str = "agentfs.gate.wait.longest";
    pub const JOURNAL_CHECKPOINTS: &str = "agentfs.journal.checkpoints";
    pub const HISTORY_LAG: &str = "agentfs.history.lag";
    pub const HISTORY_UNBUILT: &str = "agentfs.history.unbuilt";
    pub const HISTORY_UNBUILT_AGE: &str = "agentfs.history.unbuilt_age";
    pub const HISTORY_OVERLAY: &str = "agentfs.history.overlay";
    pub const HOST_PHASE_AGE: &str = "agentfs.host.phase_age";
    pub const HOST_STEP_AGE: &str = "agentfs.host.step_age";
    pub const RESIDENT_MEMORY: &str = "agentfs.process.resident_memory";
    pub const STAGE_TIME: &str = "agentfs.stage.time";
    pub const STAGE_RUNS: &str = "agentfs.stage.runs";
    pub const STAGE_LONGEST: &str = "agentfs.stage.longest";
    pub const OBJECT_WRITES: &str = "agentfs.object.writes";
    pub const GIT_CHILDREN: &str = "agentfs.git.children";
    pub const GIT_RUNS: &str = "agentfs.git.runs";
    pub const GIT_TIME: &str = "agentfs.git.time";
    pub const GIT_CPU_TIME: &str = "agentfs.git.cpu_time";
    pub const GIT_WRITTEN: &str = "agentfs.git.written";
    pub const PROCESS_WRITTEN: &str = "agentfs.process.written";
    pub const STORE_SIZE: &str = "agentfs.store.size";
    pub const STORE_PACKS: &str = "agentfs.store.packs";
    pub const STORE_OBJECTS: &str = "agentfs.store.objects";
    pub const REQUEST_DURATION: &str = "agentfs.request.duration";
    pub const REQUEST_TIME: &str = "agentfs.request.time";
    pub const REQUESTS: &str = "agentfs.requests";
    pub const REQUEST_LONGEST: &str = "agentfs.request.longest";
}

/// Bucket boundaries of `agentfs.request.duration`, in seconds: from an
/// answer out of memory to one held at the lag gate for minutes.
const REQUEST_DURATION_BOUNDARIES: [f64; 16] = [
    0.0001, 0.0005, 0.001, 0.0025, 0.005, 0.01, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 15.0, 60.0,
    300.0,
];

/// `agentfs.request.duration`, once [`observe_process`] has made it: a
/// histogram has no callback to read it by, so each answer records in it.
static REQUEST_DURATION: OnceLock<Histogram<f64>> = OnceLock::new();

/// Records a request of `op` answered `after` its handler began.
pub(crate) fn answered(op: Op, after: Duration) {
    if let Some(histogram) = REQUEST_DURATION.get() {
        histogram.record(after.as_secs_f64(), &[KeyValue::new("op", op.as_str())]);
    }
}

/// Registers `agentfs.not_built` and the latency figures (lock, gate,
/// requests, checkpoints) on `meter`. Call once per process: the
/// instruments live as long as the meter provider, and registering twice
/// reports every series twice.
///
/// `agentfs.not_built` (unit `{setting}`): one point per capability with
/// configured settings not built, their count, attribute `capability` =
/// [`Capability::as_str`].
///
/// The latency figures are read from the process's [`Stages`] at each
/// collection, each family as seconds, runs and the longest run: the
/// volume lock's holds by `kind` of work (`agentfs.lock.hold`, `.holds`,
/// `.hold.longest`) and the waits to take it (`agentfs.lock.wait`,
/// `.waits`, `.wait.longest`); the lag gate's waits by `cause`
/// (`agentfs.gate.wait`, `.waits`, `.wait.longest`); and the tree views'
/// FUSE requests by `op` (`agentfs.request.time`, `agentfs.requests`,
/// `agentfs.request.longest`); and the journal checkpoints history's
/// compactors published (`agentfs.journal.checkpoints`). Every attribute
/// value is observed, zero included.
///
/// Beside them, what a slow landing is doing: the actor's and history's work
/// by `stage` (`agentfs.stage.time`, `.runs`, `.longest`), a run counted at
/// its end; the objects handed to Git's store (`agentfs.object.writes`), which
/// rise through a landing; the Git children started (`agentfs.git.children`);
/// and the process's resident memory (`agentfs.process.resident_memory`), its
/// Git children not included.
///
/// And what fills the disk and the processors: the bytes the process and its
/// ended children wrote (`agentfs.process.written`), and what the ended Git
/// children cost by `command` ([`git_child::GitCommand`]: `agentfs.git.runs`, `.time`,
/// `.cpu_time`, `.written`), the repack's and the remotes' included.
///
/// `agentfs.request.duration` (histogram, unit `s`, by `op`) is the one
/// figure not read at a collection: each FUSE request, from its handler's
/// start until its reply is sent, a wait for the gate or the disk included.
/// The first call's meter keeps it.
pub fn observe_process(meter: &Meter, not_built: &[NotBuilt]) {
    observe_not_built(meter, not_built);
    observe_latency(meter);
    observe_work(meter);
    observe_git(meter);
    REQUEST_DURATION.get_or_init(|| {
        meter
            .f64_histogram(names::REQUEST_DURATION)
            .with_unit("s")
            .with_description("FUSE requests of the tree views, until each reply is sent")
            .with_boundaries(REQUEST_DURATION_BOUNDARIES.to_vec())
            .build()
    });
}

fn observe_git(meter: &Meter) {
    fn each<T>(read: impl Fn(&Runs) -> T, mut observe: impl FnMut(T, &[KeyValue])) {
        for (command, runs) in git_child::runs() {
            observe(read(&runs), &[KeyValue::new("command", command.as_str())]);
        }
    }
    meter
        .u64_observable_counter(names::GIT_RUNS)
        .with_unit("{process}")
        .with_description("Git children ended, by command")
        .with_callback(|observer| each(|runs| runs.count, |n, with| observer.observe(n, with)))
        .build();
    meter
        .f64_observable_counter(names::GIT_TIME)
        .with_unit("s")
        .with_description("Seconds Git children ran, by command")
        .with_callback(|observer| {
            each(
                |runs| runs.time.as_secs_f64(),
                |n, with| observer.observe(n, with),
            );
        })
        .build();
    meter
        .f64_observable_counter(names::GIT_CPU_TIME)
        .with_unit("s")
        .with_description("Processor seconds Git children used, by command")
        .with_callback(|observer| {
            each(
                |runs| runs.cpu.as_secs_f64(),
                |n, with| observer.observe(n, with),
            );
        })
        .build();
    meter
        .u64_observable_counter(names::GIT_WRITTEN)
        .with_unit("By")
        .with_description("Bytes Git children wrote to disk, by command")
        .with_callback(|observer| each(|runs| runs.written, |n, with| observer.observe(n, with)))
        .build();
}

fn observe_work(meter: &Meter) {
    meter
        .u64_observable_counter(names::OBJECT_WRITES)
        .with_unit("{object}")
        .with_description("Objects handed to Git's store")
        .with_callback(|observer| observer.observe(Stages::current().object_writes, &[]))
        .build();
    meter
        .u64_observable_counter(names::GIT_CHILDREN)
        .with_unit("{process}")
        .with_description("Git children started")
        .with_callback(|observer| observer.observe(Stages::current().git_children, &[]))
        .build();
    meter
        .u64_observable_counter(names::PROCESS_WRITTEN)
        .with_unit("By")
        .with_description("Bytes this process and its ended children wrote to disk")
        .with_callback(|observer| {
            if let Some(bytes) = written() {
                observer.observe(bytes, &[]);
            }
        })
        .build();
    meter
        .u64_observable_gauge(names::RESIDENT_MEMORY)
        .with_unit("By")
        .with_description("This process's resident memory, its children's not included")
        .with_callback(|observer| {
            if let Some(bytes) = resident_memory() {
                observer.observe(bytes, &[]);
            }
        })
        .build();
}

/// The bytes this process and the children it reaped made the kernel write to
/// a disk, `write_bytes` of `/proc/self/io`; none where it cannot be read.
fn written() -> Option<u64> {
    std::fs::read_to_string("/proc/self/io")
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("write_bytes:"))?
        .trim()
        .parse()
        .ok()
}

/// This process's resident memory in bytes, `VmRSS` of `/proc/self/status`;
/// none where it cannot be read.
fn resident_memory() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let kib = status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))?
        .trim()
        .strip_suffix("kB")?
        .trim()
        .parse::<u64>()
        .ok()?;
    Some(kib * 1024)
}

/// Registers how far a tree volume's history trails its journal on `meter`
/// (docs/trees.md, "History trails the files"), read from `lag` at each
/// collection until it answers none, zeros included: `agentfs.history.lag` (gauge,
/// unit `s`), the worst tree's estimated build time, which the lag gate
/// compares with its limit; `agentfs.history.unbuilt` (gauge, unit `{step}`),
/// the steps not built, of every tree; `agentfs.history.unbuilt_age` (gauge,
/// unit `s`), how long ago the oldest of them was recorded, which keeps
/// growing while the builder hangs; and `agentfs.history.overlay` (gauge, unit
/// `By`), the largest overlay of a tree, which the gate compares with
/// `agentfs.overlayLimit`. Call once per volume, before its patch queue runs,
/// so a landing shows.
pub fn observe_history(meter: &Meter, lag: impl Fn() -> Option<Lag> + Send + Sync + 'static) {
    let lag = Arc::new(lag);
    type Read = fn(&Lag) -> f64;
    let gauges: [(&'static str, &'static str, &'static str, Read); 4] = [
        (
            names::HISTORY_LAG,
            "s",
            "The worst tree's estimated time to build its steps into history",
            |lag| lag.trees.first().map_or(0.0, |worst| worst.seconds),
        ),
        (
            names::HISTORY_UNBUILT,
            "{step}",
            "Steps recorded and not built into history",
            |lag| lag.trees.iter().map(|tree| tree.steps).sum::<u64>() as f64,
        ),
        (
            names::HISTORY_UNBUILT_AGE,
            "s",
            "Seconds since the oldest step not built into history was recorded",
            |lag| lag.oldest_unbuilt.map_or(0.0, |age| age.as_secs_f64()),
        ),
        (
            names::HISTORY_OVERLAY,
            "By",
            "The largest overlay of a tree, in estimated bytes",
            |lag| lag.overlay as f64,
        ),
    ];
    for (name, unit, what, read) in gauges {
        let lag = Arc::clone(&lag);
        meter
            .f64_observable_gauge(name)
            .with_unit(unit)
            .with_description(what)
            .with_callback(move |observer| {
                if let Some(lag) = lag() {
                    observer.observe(read(&lag), &[]);
                }
            })
            .build();
    }
}

/// Registers the lengths of the files a tree volume's history and journal
/// have now on `meter`, read from `size` at each collection until it answers none:
/// `agentfs.store.size` (gauge, unit `By`) by `part` (`packs`,
/// `pack_indexes`, `multi_pack_index`, `journal`), `agentfs.store.packs`
/// (gauge, unit `{pack}`) and `agentfs.store.objects` (gauge, unit
/// `{object}`), the objects the multi-pack index names, no point with no
/// index. Each read lists two directories. Call once per volume.
pub fn observe_store(meter: &Meter, size: impl Fn() -> Option<StoreSize> + Send + Sync + 'static) {
    let size = Arc::new(size);
    let (packs, objects) = (Arc::clone(&size), Arc::clone(&size));
    meter
        .u64_observable_gauge(names::STORE_SIZE)
        .with_unit("By")
        .with_description(
            "Length of the files a tree volume's history and journal have now, by part",
        )
        .with_callback(move |observer| {
            if let Some(size) = size() {
                for (part, bytes) in [
                    ("packs", size.packs),
                    ("pack_indexes", size.pack_indexes),
                    ("multi_pack_index", size.multi_pack_index),
                    ("journal", size.journal),
                ] {
                    observer.observe(bytes, &[KeyValue::new("part", part)]);
                }
            }
        })
        .build();
    meter
        .u64_observable_gauge(names::STORE_PACKS)
        .with_unit("{pack}")
        .with_description("Packs a tree volume's history is kept in")
        .with_callback(move |observer| {
            if let Some(size) = packs() {
                observer.observe(size.pack_count, &[]);
            }
        })
        .build();
    meter
        .u64_observable_gauge(names::STORE_OBJECTS)
        .with_unit("{object}")
        .with_description("Objects the multi-pack index of a tree volume's history names")
        .with_callback(move |observer| {
            if let Some(objects) = objects().and_then(|size| size.objects) {
                observer.observe(objects, &[]);
            }
        })
        .build();
}

/// Where a remote-backed volume's host stands, for [`observe_host_phase`].
#[derive(Debug, Clone, PartialEq)]
pub struct HostPhase {
    /// The phase of its cache, and why a leaving one waits (`none` for
    /// nothing).
    pub phase: &'static str,
    pub blocked: &'static str,
    /// Seconds in that phase, for that reason.
    pub age: f64,
    /// What it waits for, each step with the seconds since it began.
    pub steps: Vec<(&'static str, f64)>,
}

/// Registers where a remote-backed volume's host stands on `meter`, read from
/// `read` at each collection while it lives: `agentfs.host.phase_age` (gauge,
/// unit `s`), one point, the seconds in its phase, attributes `phase` and
/// `blocked`; `agentfs.host.step_age` (gauge, unit `s`), one point per step it
/// waits for, attribute `step`. No point with no cache on the node. A step's age that keeps growing is a hung host. Call once per
/// host.
pub fn observe_host_phase(meter: &Meter, read: Weak<dyn Fn() -> Option<HostPhase> + Send + Sync>) {
    let steps = read.clone();
    meter
        .f64_observable_gauge(names::HOST_PHASE_AGE)
        .with_unit("s")
        .with_description("Seconds a remote-backed volume's host has been in its phase")
        .with_callback(move |observer| {
            if let Some(now) = read.upgrade().and_then(|read| read()) {
                observer.observe(
                    now.age,
                    &[
                        KeyValue::new("phase", now.phase),
                        KeyValue::new("blocked", now.blocked),
                    ],
                );
            }
        })
        .build();
    meter
        .f64_observable_gauge(names::HOST_STEP_AGE)
        .with_unit("s")
        .with_description("Seconds a remote-backed volume's host has waited for each step")
        .with_callback(move |observer| {
            if let Some(now) = steps.upgrade().and_then(|read| read()) {
                for (step, age) in now.steps {
                    observer.observe(age, &[KeyValue::new("step", step)]);
                }
            }
        })
        .build();
}

fn observe_not_built(meter: &Meter, not_built: &[NotBuilt]) {
    let mut counts = BTreeMap::<Capability, u64>::new();
    for setting in not_built {
        *counts.entry(setting.capability).or_default() += 1;
    }
    meter
        .u64_observable_gauge(names::NOT_BUILT)
        .with_unit("{setting}")
        .with_description(
            "Configured operator settings whose capability this volume does not build yet",
        )
        .with_callback(move |observer| {
            for (capability, count) in &counts {
                observer.observe(*count, &[KeyValue::new("capability", capability.as_str())]);
            }
        })
        .build();
}

/// Registers `agentfs.remote.dropped` (gauge, unit `{remote}`) on
/// `meter`: 1 for each mirror the host's starter left out of its start
/// (`agentfs host --dropped-remote`), attributes `remote` and `reason`
/// (the refusal's kind); no point when none was. The volume is the
/// resource's `agentfs.volume`. Call once per process. A host picks a
/// mirror up again only at its next start, so the point stands for the
/// host's life.
pub fn observe_dropped_remotes(meter: &Meter, dropped: &[DroppedRemote]) {
    let points: Vec<[KeyValue; 2]> = dropped
        .iter()
        .map(|d| {
            [
                KeyValue::new("remote", d.remote.as_str().to_owned()),
                KeyValue::new("reason", d.kind.clone()),
            ]
        })
        .collect();
    meter
        .u64_observable_gauge(names::REMOTE_DROPPED)
        .with_unit("{remote}")
        .with_description("Mirrors this host was started without: its remote could not be read")
        .with_callback(move |observer| {
            for attributes in &points {
                observer.observe(1, attributes);
            }
        })
        .build();
}

fn observe_latency(meter: &Meter) {
    let seconds = |nanos: u64| nanos as f64 / 1e9;
    meter
        .u64_observable_counter(names::JOURNAL_CHECKPOINTS)
        .with_unit("{checkpoint}")
        .with_description("Journal checkpoints history's compactors published")
        .with_callback(|observer| observer.observe(Stages::current().checkpoints, &[]))
        .build();
    type Read = fn(&Stages) -> Vec<(Option<KeyValue>, Stage)>;
    let holds: Read = |stages| {
        stages
            .lock_hold
            .by_kind()
            .into_iter()
            .map(|(kind, stage)| (Some(KeyValue::new("kind", kind)), stage))
            .collect()
    };
    let waits: Read = |stages| vec![(None, stages.lock_wait)];
    let gate: Read = |stages| {
        stages
            .gate_wait
            .by_cause()
            .into_iter()
            .map(|(cause, stage)| (Some(KeyValue::new("cause", cause)), stage))
            .collect()
    };
    let work: Read = |stages| {
        stages
            .by_stage()
            .into_iter()
            .map(|(name, stage)| (Some(KeyValue::new("stage", name)), stage))
            .collect()
    };
    let requests: Read = |stages| {
        stages
            .requests
            .by_op()
            .into_iter()
            .map(|(op, latency)| (Some(KeyValue::new("op", op)), latency.stage()))
            .collect()
    };
    for (read, time, count, unit, longest, what) in [
        (
            holds,
            names::LOCK_HOLD,
            names::LOCK_HOLDS,
            "{hold}",
            names::LOCK_HOLD_LONGEST,
            "the tree volume's lock held",
        ),
        (
            waits,
            names::LOCK_WAIT,
            names::LOCK_WAITS,
            "{wait}",
            names::LOCK_WAIT_LONGEST,
            "waits to take the tree volume's lock",
        ),
        (
            gate,
            names::GATE_WAIT,
            names::GATE_WAITS,
            "{wait}",
            names::GATE_WAIT_LONGEST,
            "calls held at the lag gate",
        ),
        (
            requests,
            names::REQUEST_TIME,
            names::REQUESTS,
            "{request}",
            names::REQUEST_LONGEST,
            "the tree views' FUSE requests",
        ),
        (
            work,
            names::STAGE_TIME,
            names::STAGE_RUNS,
            "{run}",
            names::STAGE_LONGEST,
            "the actor's and history's work",
        ),
    ] {
        meter
            .f64_observable_counter(time)
            .with_unit("s")
            .with_description(format!("Seconds of {what}"))
            .with_callback(move |observer| {
                for (attr, stage) in read(&Stages::current()) {
                    observer.observe(seconds(stage.nanos), attr.as_slice());
                }
            })
            .build();
        meter
            .u64_observable_counter(count)
            .with_unit(unit)
            .with_description(format!("Runs of {what}"))
            .with_callback(move |observer| {
                for (attr, stage) in read(&Stages::current()) {
                    observer.observe(stage.count, attr.as_slice());
                }
            })
            .build();
        meter
            .f64_observable_gauge(longest)
            .with_unit("s")
            .with_description(format!("The longest run of {what}"))
            .with_callback(move |observer| {
                for (attr, stage) in read(&Stages::current()) {
                    observer.observe(seconds(stage.max_nanos), attr.as_slice());
                }
            })
            .build();
    }
}

/// Registers `agentfs.history.unverified` (unit `{step}`) on `meter`: a
/// tree volume's saves history flagged because the builder could not check
/// them (docs/trees.md, "When history cannot check a save"), read from
/// `counts` at each collection while it lives, one point per `verdict`:
/// `unresolved` (no verdict yet) and `mismatch_confirmed` (checked again
/// and still disagreeing), both always observed, zero included. Call once
/// per served volume.
pub fn observe_unverified(meter: &Meter, counts: Weak<dyn Fn() -> UnverifiedCounts + Send + Sync>) {
    meter
        .u64_observable_gauge(names::HISTORY_UNVERIFIED)
        .with_unit("{step}")
        .with_description("Saves history flagged because the builder could not check them")
        .with_callback(move |observer| {
            if let Some(counts) = counts.upgrade() {
                let counts = counts();
                observer.observe(counts.unresolved, &[KeyValue::new("verdict", "unresolved")]);
                observer.observe(
                    counts.mismatch_confirmed,
                    &[KeyValue::new("verdict", "mismatch_confirmed")],
                );
            }
        })
        .build();
}

/// Registers a tree volume's patch queue on `meter` (docs/patches.md),
/// read from `counts` at each collection while it lives:
/// `agentfs.patch.queue_depth` (gauge, unit `{patch}`), the patches still
/// queued; `agentfs.patch.held` (gauge, unit `{patch}`), the patches held;
/// `agentfs.patch.blocked` (gauge, 0 or 1), whether the last run stopped.
/// Each always observed, zero included. Call once per served volume.
pub fn observe_patches(meter: &Meter, counts: Weak<dyn Fn() -> QueueCounts + Send + Sync>) {
    let held = counts.clone();
    let blocked = counts.clone();
    meter
        .u64_observable_gauge(names::PATCH_QUEUE_DEPTH)
        .with_unit("{patch}")
        .with_description("Patches in the inbox the queue has not decided for their tip")
        .with_callback(move |observer| {
            if let Some(counts) = counts.upgrade() {
                observer.observe(counts().queued, &[]);
            }
        })
        .build();
    meter
        .u64_observable_gauge(names::PATCH_HELD)
        .with_unit("{patch}")
        .with_description("Patches held for the tip the inbox lists")
        .with_callback(move |observer| {
            if let Some(counts) = held.upgrade() {
                observer.observe(counts().held, &[]);
            }
        })
        .build();
    meter
        .u64_observable_gauge(names::PATCH_BLOCKED)
        .with_description("Whether the patch queue's last run stopped (a gap or a failure)")
        .with_callback(move |observer| {
            if let Some(counts) = blocked.upgrade() {
                observer.observe(u64::from(counts().blocked), &[]);
            }
        })
        .build();
}

/// What a served tree volume's live patches read (docs/patches.md, "Live
/// patches"): whether a live patch waits behind an at-start patch, and the
/// live verdicts recorded since the volume opened.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LivePatchReadings {
    pub waiting: bool,
    pub verdicts: crate::tree_actor::LiveVerdictCounts,
}

/// Registers a served tree volume's live patches on `meter` (ledger R19),
/// read from `read` at each collection while it lives:
/// `agentfs.patch.live_waiting` (gauge, 0 or 1), 1 while the last live run
/// stopped at an at-start patch with a live patch behind it, and
/// `agentfs.patch.live_verdicts` (counter, unit `{patch}`), the live
/// verdicts recorded since the volume opened, by `verdict` (`landed`,
/// `moved`, `not_fast_forward`). Zero included. Call once per served volume.
pub fn observe_live_patches(
    meter: &Meter,
    read: Weak<dyn Fn() -> LivePatchReadings + Send + Sync>,
) {
    let verdicts = read.clone();
    meter
        .u64_observable_gauge(names::PATCH_LIVE_WAITING)
        .with_description("Whether a live patch waits behind an at-start patch")
        .with_callback(move |observer| {
            if let Some(read) = read.upgrade() {
                observer.observe(u64::from(read().waiting), &[]);
            }
        })
        .build();
    meter
        .u64_observable_counter(names::PATCH_LIVE_VERDICTS)
        .with_unit("{patch}")
        .with_description("Live patches judged since the volume opened, by verdict")
        .with_callback(move |observer| {
            if let Some(read) = verdicts.upgrade() {
                let counts = read().verdicts;
                observer.observe(counts.landed, &[KeyValue::new("verdict", "landed")]);
                observer.observe(counts.moved, &[KeyValue::new("verdict", "moved")]);
                observer.observe(
                    counts.not_fast_forward,
                    &[KeyValue::new("verdict", "not_fast_forward")],
                );
            }
        })
        .build();
}

/// Registers a tree volume's failed takes on `meter` (docs/trees.md,
/// "Takes"), read from `counts` at each collection while it lives:
/// `agentfs.takes.failing` (gauge, unit `{tree}`), the trees with a queue
/// entry whose last take failed and that is still queued, and
/// `agentfs.takes.failed` (counter, unit `{take}`), the takes failed since the
/// volume opened. Both always observed, zero included. Call once per served
/// volume.
pub fn observe_takes(meter: &Meter, counts: Weak<dyn Fn() -> TakeFailureCounts + Send + Sync>) {
    let failed = counts.clone();
    meter
        .u64_observable_gauge(names::TAKES_FAILING)
        .with_unit("{tree}")
        .with_description("Trees whose queue holds an entry whose last take failed")
        .with_callback(move |observer| {
            if let Some(counts) = counts.upgrade() {
                observer.observe(counts().failing, &[]);
            }
        })
        .build();
    meter
        .u64_observable_counter(names::TAKES_FAILED)
        .with_unit("{take}")
        .with_description("Takes whose decision or land failed since the volume opened")
        .with_callback(move |observer| {
            if let Some(counts) = failed.upgrade() {
                observer.observe(counts().failed, &[]);
            }
        })
        .build();
}

/// Registers `agentfs.takes.collided` (counter, unit `{take}`) on `meter`: a
/// tree volume's landings that dropped a fork's save since it opened
/// (docs/trees.md, "Takes"), read from `counts` at each collection while it
/// lives, one point per tree a landing collided in, with attributes
/// `volume` (`volume`, the volume's name) and `tree`. Call once per served
/// volume.
pub fn observe_collisions(
    meter: &Meter,
    volume: &str,
    counts: Weak<dyn Fn() -> CollisionCounts + Send + Sync>,
) {
    let volume = volume.to_owned();
    meter
        .u64_observable_counter(names::TAKES_COLLIDED)
        .with_unit("{take}")
        .with_description("Landings that dropped a fork's save since the volume opened")
        .with_callback(move |observer| {
            if let Some(counts) = counts.upgrade() {
                for (tree, count) in counts() {
                    observer.observe(
                        count,
                        &[
                            KeyValue::new("volume", volume.clone()),
                            KeyValue::new("tree", tree.to_string()),
                        ],
                    );
                }
            }
        })
        .build();
}

/// A remote-backed volume's home as one host reads it, for
/// [`observe_home`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct HomeReadings {
    /// Seconds since the home stopped holding every recorded change; 0
    /// while it holds them.
    pub unsettled_age: f64,
    /// The fenced saves that landed values under `fenced/`.
    pub fenced_saves: u64,
    /// A leaving cache's waits because forks were not dropped.
    pub stops_refused_forks_live: u64,
    /// A leaving cache's waits because the home could not be reached.
    pub stops_refused_home_unreachable: u64,
    /// A leaving cache's waits because the home refused the write.
    pub stops_refused_refused: u64,
    /// Forks whose rows the cache's lay-out left on the home.
    pub forks_left: u64,
    /// The home's writes a stale ref lock refused.
    pub ref_locked: u64,
    /// How often the home was found to have lost writes it had taken.
    pub writes_lost: u64,
}

/// Registers a remote-backed volume's home figures on `meter`, read from
/// `read` at each collection while it lives, each with attribute `remote`
/// (`home`, the home's remote name), always observed, zero included (docs/remotes.md, "Homes"):
///
/// - `agentfs.home.unsettled_age` (gauge, unit `s`): the seconds since its
///   home stopped holding every change the volume recorded;
/// - `agentfs.home.fenced_saves` (counter, unit `{attempt}`): the fenced
///   saves that landed values under `fenced/`, because another host holds
///   the line;
/// - `agentfs.home.stops_refused` (counter, unit `{stop}`), by `reason`
///   (`forks_live`, `home_unreachable`, `refused`): each time a leaving
///   cache could not release its line yet, the cache kept;
/// - `agentfs.home.forks_left` (gauge, unit `{fork}`): the forks whose rows
///   the cache's lay-out left on the home;
/// - `agentfs.home.ref_locked` (counter, unit `{write}`): the home's writes
///   a ref lock left by a killed push refused (docs/runbooks);
/// - `agentfs.home.writes_lost` (counter, unit `{occurrence}`): how often
///   the home's line was found at an older value of this volume's own hold.
///
/// Call once per served remote-backed volume.
pub fn observe_home(meter: &Meter, home: &str, read: Weak<dyn Fn() -> HomeReadings + Send + Sync>) {
    let attrs = [KeyValue::new("remote", home.to_owned())];
    let readings = move || read.upgrade().map(|read| read());
    let (age, fenced, refused, left, locked, lost) = (
        readings.clone(),
        readings.clone(),
        readings.clone(),
        readings.clone(),
        readings.clone(),
        readings,
    );
    let at = attrs.clone();
    meter
        .f64_observable_gauge(names::HOME_UNSETTLED_AGE)
        .with_unit("s")
        .with_description(
            "Seconds since a remote-backed volume's home stopped holding every recorded change",
        )
        .with_callback(move |observer| {
            if let Some(now) = age() {
                observer.observe(now.unsettled_age, &at);
            }
        })
        .build();
    let at = attrs.clone();
    meter
        .u64_observable_counter(names::HOME_FENCED_SAVES)
        .with_unit("{attempt}")
        .with_description("A remote-backed volume's fenced saves that landed values under fenced/")
        .with_callback(move |observer| {
            if let Some(now) = fenced() {
                observer.observe(now.fenced_saves, &at);
            }
        })
        .build();
    let at = attrs.clone();
    meter
        .u64_observable_counter(names::HOME_STOPS_REFUSED)
        .with_unit("{stop}")
        .with_description("A remote-backed volume's leaving waits, the cache kept")
        .with_callback(move |observer| {
            if let Some(now) = refused() {
                for (reason, count) in [
                    ("forks_live", now.stops_refused_forks_live),
                    ("home_unreachable", now.stops_refused_home_unreachable),
                    ("refused", now.stops_refused_refused),
                ] {
                    let mut with = at.to_vec();
                    with.push(KeyValue::new("reason", reason));
                    observer.observe(count, &with);
                }
            }
        })
        .build();
    let at = attrs.clone();
    meter
        .u64_observable_counter(names::HOME_REF_LOCKED)
        .with_unit("{write}")
        .with_description("A remote-backed volume's home writes a stale ref lock refused")
        .with_callback(move |observer| {
            if let Some(now) = locked() {
                observer.observe(now.ref_locked, &at);
            }
        })
        .build();
    let at = attrs.clone();
    meter
        .u64_observable_counter(names::HOME_WRITES_LOST)
        .with_unit("{occurrence}")
        .with_description("How often a remote-backed volume's home was found to have lost writes")
        .with_callback(move |observer| {
            if let Some(now) = lost() {
                observer.observe(now.writes_lost, &at);
            }
        })
        .build();
    meter
        .u64_observable_gauge(names::HOME_FORKS_LEFT)
        .with_unit("{fork}")
        .with_description("Forks whose rows a remote-backed volume's lay-out left on its home")
        .with_callback(move |observer| {
            if let Some(now) = left() {
                observer.observe(now.forks_left, &attrs);
            }
        })
        .build();
}

#[cfg(test)]
mod tests;
