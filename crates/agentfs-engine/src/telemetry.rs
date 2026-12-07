//! The tree engine's OpenTelemetry instruments, registered on a [`Meter`]
//! its caller makes (the `agentfs` binary): `agentfs.not_built`, the
//! latency figures of the volume lock, the lag gate, the tree views' FUSE
//! requests and the journal's checkpoints, `agentfs.history.unverified`, and
//! the failed takes (`agentfs.takes.failing`, `agentfs.takes.failed`), and
//! the landings that dropped a fork's save (`agentfs.takes.collided`), and
//! the patch queue (`agentfs.patch.queue_depth`, `.held`, `.blocked`), and
//! a remote-backed volume's unsettled home (`agentfs.home.unsettled_age`).
//! docs/telemetry.md lists them. Telemetry that is off is the API's no-op
//! meter, which drops every callback: no caller branches.

use std::collections::BTreeMap;
use std::sync::Weak;

use agentfs_contracts::patches::QueueCounts;
use opentelemetry::KeyValue;
use opentelemetry::metrics::Meter;

use crate::operator_settings::{Capability, NotBuilt};
use crate::tree_actor::stages::{Stage, Stages};
use crate::tree_actor::{CollisionCounts, TakeFailureCounts, UnverifiedCounts};

/// Metric names.
mod names {
    pub const NOT_BUILT: &str = "agentfs.not_built";
    pub const HISTORY_UNVERIFIED: &str = "agentfs.history.unverified";
    pub const TAKES_FAILING: &str = "agentfs.takes.failing";
    pub const TAKES_FAILED: &str = "agentfs.takes.failed";
    pub const TAKES_COLLIDED: &str = "agentfs.takes.collided";
    pub const PATCH_QUEUE_DEPTH: &str = "agentfs.patch.queue_depth";
    pub const PATCH_HELD: &str = "agentfs.patch.held";
    pub const PATCH_BLOCKED: &str = "agentfs.patch.blocked";
    pub const HOME_UNSETTLED_AGE: &str = "agentfs.home.unsettled_age";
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
    pub const REQUEST_TIME: &str = "agentfs.request.time";
    pub const REQUESTS: &str = "agentfs.requests";
    pub const REQUEST_LONGEST: &str = "agentfs.request.longest";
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
pub fn observe_process(meter: &Meter, not_built: &[NotBuilt]) {
    observe_not_built(meter, not_built);
    observe_latency(meter);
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

/// Registers `agentfs.home.unsettled_age` (gauge, unit `s`) on `meter`: for
/// a remote-backed volume, the seconds since its home stopped holding every
/// change the volume recorded (docs/remotes.md, "Homes"), 0 while it holds
/// them, read from `age` at each collection while it lives, with attribute
/// `remote` (`home`, the home's remote name). Always observed, zero
/// included. Call once per served remote-backed volume.
pub fn observe_home(meter: &Meter, home: &str, age: Weak<dyn Fn() -> f64 + Send + Sync>) {
    let home = home.to_owned();
    meter
        .f64_observable_gauge(names::HOME_UNSETTLED_AGE)
        .with_unit("s")
        .with_description(
            "Seconds since a remote-backed volume's home stopped holding every recorded change",
        )
        .with_callback(move |observer| {
            if let Some(age) = age.upgrade() {
                observer.observe(age(), &[KeyValue::new("remote", home.clone())]);
            }
        })
        .build();
}

#[cfg(test)]
mod tests;
