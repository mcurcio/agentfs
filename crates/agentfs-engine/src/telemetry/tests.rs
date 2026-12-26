//! The tree engine's instruments, read through the in-memory metric reader.

use std::sync::Arc;

use agentfs_contracts::TreeId;
use agentfs_test_metrics::{MetricReader, Point};
use opentelemetry::InstrumentationScope;

use super::*;

/// The scope of the instruments under test: any, the reader reads them all.
fn scope() -> InstrumentationScope {
    InstrumentationScope::builder("agentfs").build()
}

/// One point per capability with settings not built, their count; none
/// for a capability with nothing configured.
#[test]
fn not_built_settings_are_counted_by_capability() {
    let metrics = MetricReader::new();
    let setting = |key: &str, capability| NotBuilt {
        key: key.to_owned(),
        capability,
    };
    observe_process(
        &metrics.meter(scope()),
        &[
            setting("remote.origin.url", Capability::Alarms),
            setting("remote.backup.url", Capability::Push),
            setting("agentfs.pushinterval", Capability::Push),
            setting("agentfs.patchremote", Capability::Patches),
        ],
    );
    let gauge = |capability| metrics.gauge_u64(names::NOT_BUILT, &[("capability", capability)]);
    assert_eq!(gauge("alarms"), Some(1));
    assert_eq!(gauge("push"), Some(2));
    assert_eq!(gauge("patches"), Some(1));
    assert_eq!(gauge("lfs"), None);
    assert_eq!(gauge("other"), None);
}

/// One point of 1 per dropped mirror, by remote and reason; none when no
/// mirror was dropped.
#[test]
fn each_dropped_remote_is_one_point_by_remote_and_reason() {
    use agentfs_contracts::name::RemoteName;
    let metrics = MetricReader::new();
    let dropped = |remote: &str, kind: &str| {
        DroppedRemote::new(RemoteName::parse(remote).unwrap(), kind).unwrap()
    };
    observe_dropped_remotes(
        &metrics.meter(scope()),
        &[dropped("backup", "missing"), dropped("audit", "unreached")],
    );
    let gauge = |remote, reason| {
        metrics.gauge_u64(
            names::REMOTE_DROPPED,
            &[("remote", remote), ("reason", reason)],
        )
    };
    assert_eq!(gauge("backup", "missing"), Some(1));
    assert_eq!(gauge("audit", "unreached"), Some(1));
    assert_eq!(gauge("backup", "unreached"), None);

    let none = MetricReader::new();
    observe_dropped_remotes(&none.meter(scope()), &[]);
    assert_eq!(
        none.gauge_u64(
            names::REMOTE_DROPPED,
            &[("remote", "backup"), ("reason", "missing")]
        ),
        None
    );
}

/// The latency figures: every kind of hold, gate cause and request op
/// observed, zeros included, and a hold and a wait through a real
/// volume counted.
#[test]
fn the_latency_figures_are_observed_by_attribute() {
    use crate::tree_actor::Recording;
    let metrics = MetricReader::new();
    observe_process(&metrics.meter(scope()), &[]);
    assert!(metrics.sum(names::JOURNAL_CHECKPOINTS, &[]).is_some());
    for cause in ["lag", "overlay"] {
        assert!(
            metrics
                .sum(names::GATE_WAITS, &[("cause", cause)])
                .is_some(),
            "{cause}"
        );
    }
    // The metrics file's stages, by the names it gives them, but for the
    // lock's, the gate's and the requests' (figures of their own).
    let file = serde_json::to_value(Stages::current()).unwrap();
    for (stage, _) in Stages::current().by_stage() {
        assert!(file.get(stage).is_some(), "{stage} is the file's name");
        assert!(
            metrics
                .sum(names::STAGE_RUNS, &[("stage", stage)])
                .is_some(),
            "{stage}"
        );
    }
    assert!(metrics.sum(names::OBJECT_WRITES, &[]).is_some());
    assert!(metrics.sum(names::GIT_CHILDREN, &[]).is_some());
    let resident = metrics.gauge_u64(names::RESIDENT_MEMORY, &[]).unwrap();
    assert!(resident > 1 << 20, "{resident} bytes");
    for op in [
        "lookup", "getattr", "open", "read", "flush", "rename", "fsync", "other",
    ] {
        assert!(
            metrics.sum(names::REQUESTS, &[("op", op)]).is_some(),
            "{op}"
        );
        assert!(
            metrics
                .gauge_f64(names::REQUEST_LONGEST, &[("op", op)])
                .is_some()
        );
    }
    let holds = |kind| metrics.sum(names::LOCK_HOLDS, &[("kind", kind)]);
    let kinds = [
        "compaction",
        "catch_up",
        "drops",
        "close",
        "take",
        "fork_copy",
        "page_image",
        "other",
    ];
    for kind in kinds {
        assert!(holds(kind).is_some(), "{kind} observed");
        assert!(
            metrics
                .gauge_f64(names::LOCK_HOLD_LONGEST, &[("kind", kind)])
                .is_some()
        );
    }
    let (other, waits) = (
        holds("other").unwrap(),
        metrics.sum(names::LOCK_WAITS, &[]).unwrap(),
    );
    let tmp = tempfile::tempdir().unwrap();
    let identity = agentfs_contracts::volume::VolumeIdentity {
        name: agentfs_contracts::name::VolumeName::parse("test").unwrap(),
        id: agentfs_contracts::volume::VolumeId(uuid::Uuid::from_u128(1)),
    };
    let rec = Recording::create(
        &tmp.path().join("state"),
        &identity,
        None,
        &agentfs_contracts::pod::PodContext::default(),
    )
    .unwrap();
    drop(rec.actor().unwrap());
    assert!(holds("other").unwrap() > other);
    assert!(metrics.sum(names::LOCK_WAITS, &[]).unwrap() > waits);
    assert!(
        metrics
            .point(names::LOCK_HOLD, &[("kind", "other")])
            .is_some()
            && metrics.point(names::LOCK_WAIT, &[]).is_some()
    );
}

/// Each request is one point of `agentfs.request.duration` under its op, once
/// its answer is dropped, which can be after its handler returned.
#[test]
fn a_request_is_timed_until_its_answer() {
    use crate::tree_actor::stages;
    let metrics = MetricReader::new();
    observe_process(&metrics.meter(scope()), &[]);
    let answered = |op| metrics.histogram_count(names::REQUEST_DURATION, &[("op", op)]);
    let request = stages::request(Op::Fsync);
    let answer = request.answer();
    drop(request);
    assert_eq!(answered("fsync"), None, "the handler's return is no answer");
    std::thread::spawn(move || drop(answer)).join().unwrap();
    assert_eq!(answered("fsync"), Some(1));
    assert_eq!(answered("write"), None);
}

/// A real volume's Git children are counted by command, the repack's
/// uncounted ones too, with every command observed, and its store's size is
/// read until its state area is gone.
#[test]
fn git_children_and_the_stores_size_are_observed() {
    use crate::tree_actor::test_support::{ATTRS, new_actor, writer};
    let metrics = MetricReader::new();
    observe_process(&metrics.meter(scope()), &[]);
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    let mut actor = new_actor(&state);
    observe_store(&metrics.meter(scope()), actor.store_size());
    // Each settled save is a pack of its own; the repack, which runs beside
    // them, writes its first index once enough wait.
    let written = [("command", "multi-pack-index write")];
    for i in 0.. {
        assert!(i < 200, "no repack in {i} saves");
        let path = format!("f{i}");
        let open = actor
            .write_open(TreeId::Root, &path, &writer("w"), Some(ATTRS))
            .unwrap();
        actor.write(open, 0, path.as_bytes(), false).unwrap();
        actor.close(open).unwrap();
        actor.settle().unwrap();
        if metrics.sum(names::GIT_RUNS, &written).unwrap() > 0 {
            break;
        }
    }
    drop(actor);
    for name in [names::GIT_RUNS, names::GIT_WRITTEN] {
        for command in ["push", "multi-pack-index expire", "other"] {
            assert!(
                metrics.sum(name, &[("command", command)]).is_some(),
                "{name} {command}"
            );
        }
    }
    for command in ["fast-import", "multi-pack-index write"] {
        let with = [("command", command)];
        assert!(
            metrics.sum(names::GIT_RUNS, &with).unwrap() > 0,
            "{command}"
        );
        for name in [names::GIT_TIME, names::GIT_CPU_TIME] {
            let Some(Point::F64(seconds)) = metrics.point(name, &with) else {
                panic!("{name} {command}");
            };
            assert!(seconds > 0.0, "{name} {command}");
        }
    }
    assert!(metrics.sum(names::PROCESS_WRITTEN, &[]).is_some());
    let size = |part| metrics.gauge_u64(names::STORE_SIZE, &[("part", part)]);
    for part in ["packs", "pack_indexes", "multi_pack_index", "journal"] {
        assert!(size(part).unwrap() > 0, "{part}");
    }
    assert!(metrics.gauge_u64(names::STORE_PACKS, &[]).unwrap() > 0);
    let mut stored = 0;
    git2::Repository::open(state.join("history.git"))
        .and_then(|store| {
            store.odb()?.foreach(|_| {
                stored += 1;
                true
            })
        })
        .unwrap();
    let objects = metrics.gauge_u64(names::STORE_OBJECTS, &[]).unwrap();
    assert!(
        objects > 0 && objects <= stored,
        "{objects} named of {stored} stored"
    );
    std::fs::remove_dir_all(&state).unwrap();
    assert_eq!(size("packs"), None);
    assert_eq!(metrics.gauge_u64(names::STORE_PACKS, &[]), None);
}

/// A11: both verdicts are observed at every collection, zeros included,
/// read from the counts as they are then.
#[test]
fn unverified_saves_are_observed_by_verdict_zeros_included() {
    let metrics = MetricReader::new();
    let counts = Arc::new(std::sync::Mutex::new(UnverifiedCounts::default()));
    let read = Arc::clone(&counts);
    let gauge: Arc<dyn Fn() -> UnverifiedCounts + Send + Sync> =
        Arc::new(move || *read.lock().unwrap());
    observe_unverified(&metrics.meter(scope()), Arc::downgrade(&gauge));
    let point = |verdict| metrics.gauge_u64(names::HISTORY_UNVERIFIED, &[("verdict", verdict)]);
    assert_eq!(point("unresolved"), Some(0));
    assert_eq!(point("mismatch_confirmed"), Some(0));
    *counts.lock().unwrap() = UnverifiedCounts {
        unresolved: 2,
        mismatch_confirmed: 1,
    };
    assert_eq!(point("unresolved"), Some(2));
    assert_eq!(point("mismatch_confirmed"), Some(1));
}

/// Both take figures are observed at every collection, zeros included, read
/// from the counts as they are then.
#[test]
fn failed_takes_are_observed_zero_included() {
    let metrics = MetricReader::new();
    let counts = Arc::new(std::sync::Mutex::new(TakeFailureCounts::default()));
    let read = Arc::clone(&counts);
    let gauge: Arc<dyn Fn() -> TakeFailureCounts + Send + Sync> =
        Arc::new(move || *read.lock().unwrap());
    observe_takes(&metrics.meter(scope()), Arc::downgrade(&gauge));
    assert_eq!(metrics.gauge_u64(names::TAKES_FAILING, &[]), Some(0));
    assert_eq!(metrics.sum(names::TAKES_FAILED, &[]), Some(0));
    *counts.lock().unwrap() = TakeFailureCounts {
        failing: 1,
        failed: 3,
    };
    assert_eq!(metrics.gauge_u64(names::TAKES_FAILING, &[]), Some(1));
    assert_eq!(metrics.sum(names::TAKES_FAILED, &[]), Some(3));
}

/// The home's figures (unsettled age, fenced saves, refused stops by
/// reason, forks left) are observed at every collection with its remote,
/// zeros included, read as they are then; none once the volume's reader is
/// gone.
#[test]
fn the_homes_figures_are_observed_zero_included() {
    let metrics = MetricReader::new();
    let home = Arc::new(std::sync::Mutex::new(HomeReadings::default()));
    let read = Arc::clone(&home);
    let gauge: Arc<dyn Fn() -> HomeReadings + Send + Sync> =
        Arc::new(move || *read.lock().unwrap());
    observe_home(&metrics.meter(scope()), "origin", Arc::downgrade(&gauge));
    let at = [("remote", "origin")];
    let forks = [("remote", "origin"), ("reason", "forks_live")];
    let unreachable = [("remote", "origin"), ("reason", "home_unreachable")];
    let refused = [("remote", "origin"), ("reason", "refused")];
    assert_eq!(metrics.gauge_f64(names::HOME_UNSETTLED_AGE, &at), Some(0.0));
    assert_eq!(metrics.sum(names::HOME_FENCED_SAVES, &at), Some(0));
    assert_eq!(metrics.sum(names::HOME_STOPS_REFUSED, &forks), Some(0));
    assert_eq!(
        metrics.sum(names::HOME_STOPS_REFUSED, &unreachable),
        Some(0)
    );
    assert_eq!(metrics.sum(names::HOME_STOPS_REFUSED, &refused), Some(0));
    assert_eq!(metrics.gauge_u64(names::HOME_FORKS_LEFT, &at), Some(0));
    assert_eq!(metrics.sum(names::HOME_REF_LOCKED, &at), Some(0));
    assert_eq!(metrics.sum(names::HOME_WRITES_LOST, &at), Some(0));
    *home.lock().unwrap() = HomeReadings {
        unsettled_age: 42.5,
        fenced_saves: 2,
        stops_refused_forks_live: 3,
        stops_refused_home_unreachable: 1,
        stops_refused_refused: 5,
        forks_left: 4,
        ref_locked: 6,
        writes_lost: 7,
    };
    assert_eq!(
        metrics.gauge_f64(names::HOME_UNSETTLED_AGE, &at),
        Some(42.5)
    );
    assert_eq!(metrics.sum(names::HOME_FENCED_SAVES, &at), Some(2));
    assert_eq!(metrics.sum(names::HOME_STOPS_REFUSED, &forks), Some(3));
    assert_eq!(
        metrics.sum(names::HOME_STOPS_REFUSED, &unreachable),
        Some(1)
    );
    assert_eq!(metrics.sum(names::HOME_STOPS_REFUSED, &refused), Some(5));
    assert_eq!(metrics.gauge_u64(names::HOME_FORKS_LEFT, &at), Some(4));
    assert_eq!(metrics.sum(names::HOME_REF_LOCKED, &at), Some(6));
    assert_eq!(metrics.sum(names::HOME_WRITES_LOST, &at), Some(7));
    drop(gauge);
    assert_eq!(metrics.gauge_f64(names::HOME_UNSETTLED_AGE, &at), None);
    assert_eq!(metrics.sum(names::HOME_FENCED_SAVES, &at), None);
}

/// The three patch gauges are observed at every collection, zeros
/// included, read from the counts as they are then.
#[test]
fn the_patch_queue_is_observed_zero_included() {
    let metrics = MetricReader::new();
    let counts = Arc::new(std::sync::Mutex::new(QueueCounts::default()));
    let read = Arc::clone(&counts);
    let gauge: Arc<dyn Fn() -> QueueCounts + Send + Sync> = Arc::new(move || *read.lock().unwrap());
    observe_patches(&metrics.meter(scope()), Arc::downgrade(&gauge));
    assert_eq!(metrics.gauge_u64(names::PATCH_QUEUE_DEPTH, &[]), Some(0));
    assert_eq!(metrics.gauge_u64(names::PATCH_HELD, &[]), Some(0));
    assert_eq!(metrics.gauge_u64(names::PATCH_BLOCKED, &[]), Some(0));
    *counts.lock().unwrap() = QueueCounts {
        queued: 3,
        held: 1,
        blocked: true,
    };
    assert_eq!(metrics.gauge_u64(names::PATCH_QUEUE_DEPTH, &[]), Some(3));
    assert_eq!(metrics.gauge_u64(names::PATCH_HELD, &[]), Some(1));
    assert_eq!(metrics.gauge_u64(names::PATCH_BLOCKED, &[]), Some(1));
}

/// The live patches' gauge and counter, zero included, as they are then.
#[test]
fn live_patches_are_observed_zero_included() {
    let metrics = MetricReader::new();
    let readings = Arc::new(std::sync::Mutex::new(LivePatchReadings::default()));
    let read = Arc::clone(&readings);
    let gauge: Arc<dyn Fn() -> LivePatchReadings + Send + Sync> =
        Arc::new(move || *read.lock().unwrap());
    observe_live_patches(&metrics.meter(scope()), Arc::downgrade(&gauge));
    assert_eq!(metrics.gauge_u64(names::PATCH_LIVE_WAITING, &[]), Some(0));
    assert_eq!(
        metrics.sum(names::PATCH_LIVE_VERDICTS, &[("verdict", "moved")]),
        Some(0)
    );
    *readings.lock().unwrap() = LivePatchReadings {
        waiting: true,
        verdicts: crate::tree_actor::LiveVerdictCounts {
            landed: 2,
            moved: 1,
            not_fast_forward: 3,
        },
    };
    assert_eq!(metrics.gauge_u64(names::PATCH_LIVE_WAITING, &[]), Some(1));
    assert_eq!(
        metrics.sum(names::PATCH_LIVE_VERDICTS, &[("verdict", "landed")]),
        Some(2)
    );
    assert_eq!(
        metrics.sum(
            names::PATCH_LIVE_VERDICTS,
            &[("verdict", "not_fast_forward")]
        ),
        Some(3)
    );
}

/// History's lag figures are observed at every collection, zeros included,
/// as they are then; none once the volume is gone, whose store they never
/// keep open.
#[test]
fn historys_lag_is_observed_zero_included() {
    use crate::tree_actor::{Health, Lag, TreeLag};
    use std::time::Duration;
    let metrics = MetricReader::new();
    let lag = Arc::new(std::sync::Mutex::new(Some(Lag {
        trees: vec![],
        oldest_unbuilt: None,
        overlay: 0,
        health: Health::Current,
    })));
    let read = Arc::clone(&lag);
    observe_history(&metrics.meter(scope()), move || {
        read.lock().unwrap().clone()
    });
    let figures = || {
        [
            names::HISTORY_LAG,
            names::HISTORY_UNBUILT,
            names::HISTORY_UNBUILT_AGE,
            names::HISTORY_OVERLAY,
        ]
        .map(|name| metrics.gauge_f64(name, &[]))
    };
    assert_eq!(figures(), [Some(0.0); 4]);
    let tree = |tree, seconds, steps| TreeLag {
        tree,
        seconds,
        steps,
    };
    *lag.lock().unwrap() = Some(Lag {
        trees: vec![
            tree(agentfs_contracts::TreeId::Root, 130.5, 3),
            tree(agentfs_contracts::TreeId::Fork(1), 2.0, 4),
        ],
        oldest_unbuilt: Some(Duration::from_secs(9)),
        overlay: 512,
        health: Health::Stalled,
    });
    assert_eq!(figures(), [Some(130.5), Some(7.0), Some(9.0), Some(512.0)]);
    *lag.lock().unwrap() = None;
    assert_eq!(figures(), [None; 4]);
}

/// A host's phase is one point with its reason, each step it waits for
/// another, and none is left behind when the host moves on.
#[test]
fn a_hosts_phase_and_steps_are_one_point_each() {
    let metrics = MetricReader::new();
    let now = Arc::new(std::sync::Mutex::new(None));
    let read = Arc::clone(&now);
    let gauge: Arc<dyn Fn() -> Option<HostPhase> + Send + Sync> =
        Arc::new(move || read.lock().unwrap().clone());
    observe_host_phase(&metrics.meter(scope()), Arc::downgrade(&gauge));
    let leaving = [("phase", "leaving"), ("blocked", "building")];
    let serving = [("phase", "serving"), ("blocked", "none")];
    let closing = [("step", "close_views")];
    assert_eq!(metrics.gauge_f64(names::HOST_PHASE_AGE, &leaving), None);
    *now.lock().unwrap() = Some(HostPhase {
        phase: "leaving",
        blocked: "building",
        age: 5640.0,
        steps: vec![("close_views", 5639.0), ("confirm", 7.0)],
    });
    assert_eq!(
        metrics.gauge_f64(names::HOST_PHASE_AGE, &leaving),
        Some(5640.0)
    );
    assert_eq!(
        metrics.gauge_f64(names::HOST_STEP_AGE, &closing),
        Some(5639.0)
    );
    assert_eq!(
        metrics.gauge_f64(names::HOST_STEP_AGE, &[("step", "confirm")]),
        Some(7.0)
    );
    *now.lock().unwrap() = Some(HostPhase {
        phase: "serving",
        blocked: "none",
        age: 1.0,
        steps: vec![],
    });
    assert_eq!(
        metrics.gauge_f64(names::HOST_PHASE_AGE, &serving),
        Some(1.0)
    );
    assert_eq!(metrics.gauge_f64(names::HOST_PHASE_AGE, &leaving), None);
    assert_eq!(metrics.gauge_f64(names::HOST_STEP_AGE, &closing), None);
}
