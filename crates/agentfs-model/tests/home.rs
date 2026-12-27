//! The home protocol of remote-backed volumes on the real `git`
//! (`agentfs_model::home`; docs/remotes.md): scenarios for each way a volume
//! moves, then seeded random runs. Every step checks invariants I1 to I6,
//! and each test ends with
//! [`HomeWorld::finish`], liveness under a fair schedule. A failure panics with
//! the check's name (`home_i3: ...`), which the planted corpus counts.
//!
//! The random runs ([`home::run`]) take the regression seeds
//! [`home::REGRESSION`] by default;
//! `AGENTFS_MODEL_SEED=<n>` runs one seed, `AGENTFS_MODEL_SEEDS=<n>` seeds
//! 1..=n, and `AGENTFS_MODEL_SWEEP` seeds 1..=[`SWEEP`].

use agentfs_model::home::{self, Action, HomeWorld, NodeId, REGRESSION};

const N0: NodeId = NodeId(0);
const N1: NodeId = NodeId(1);
const N2: NodeId = NodeId(2);

/// The sweep's last seed.
const SWEEP: u64 = 200;

fn world() -> HomeWorld {
    HomeWorld::new(3).expect("the world's repositories")
}

/// Each action stepped; a violation fails the test by its check's name.
fn steps(w: &mut HomeWorld, actions: &[Action]) {
    for a in actions {
        if let Err(v) = w.step(a) {
            panic!("{v} (at {a:?})");
        }
    }
}

/// `n`'s host runs, its pushes applied at once, until it has nothing to do.
fn host(w: &mut HomeWorld, n: NodeId) {
    for _ in 0..50 {
        let enabled = w.enabled();
        let next = [Action::Apply(n), Action::Attempt(n)]
            .into_iter()
            .find(|a| enabled.contains(a));
        let Some(a) = next else { return };
        steps(w, &[a]);
    }
}

fn finish(w: &mut HomeWorld) {
    if let Err(v) = w.finish() {
        panic!("{v}");
    }
}

/// `n` publishes and serves.
fn serve(w: &mut HomeWorld, n: NodeId) {
    steps(w, &[Action::Publish(n)]);
    host(w, n);
    assert_eq!(w.phase_name(n), "serving", "node {} serves", n.0);
}

/// `n`'s workload records and its journal is built and staged.
fn write(w: &mut HomeWorld, n: NodeId) {
    steps(w, &[Action::Record(n), Action::Build(n)]);
    host(w, n);
}

fn has_ref(w: &HomeWorld, prefix: &str) -> bool {
    w.home_refs().iter().any(|r| r.starts_with(prefix))
}

#[test]
fn a_planned_move_waits_for_the_home() {
    let mut w = world();
    serve(&mut w, N0);
    write(&mut w, N0);
    write(&mut w, N0);
    steps(&mut w, &[Action::Unpublish(N0)]);
    assert_eq!(w.phase_name(N0), "leaving");
    host(&mut w, N0);
    assert_eq!(w.phase_name(N0), "removing");
    steps(&mut w, &[Action::Unpublish(N0)]);
    serve(&mut w, N1);
    write(&mut w, N1);
    finish(&mut w);
}

#[test]
fn a_drain_under_a_live_writer() {
    let mut w = world();
    serve(&mut w, N0);
    // A stage in flight when the drain starts: the unpublish waits for it.
    steps(
        &mut w,
        &[
            Action::Record(N0),
            Action::Build(N0),
            Action::Attempt(N0),
            Action::Record(N0),
            Action::Unpublish(N0),
        ],
    );
    assert_eq!(w.phase_name(N0), "serving");
    steps(&mut w, &[Action::Apply(N0), Action::Attempt(N0)]);
    steps(&mut w, &[Action::Record(N0), Action::Unpublish(N0)]);
    assert_eq!(w.phase_name(N0), "leaving");
    // The journal is built before the release.
    host(&mut w, N0);
    assert_eq!(w.phase_name(N0), "leaving");
    steps(&mut w, &[Action::Build(N0)]);
    host(&mut w, N0);
    steps(&mut w, &[Action::Unpublish(N0)]);
    serve(&mut w, N1);
    finish(&mut w);
}

#[test]
fn a_forced_detach_and_a_return() {
    let mut w = world();
    serve(&mut w, N0);
    write(&mut w, N0);
    // A record built and not yet staged when the node dies.
    steps(
        &mut w,
        &[
            Action::Record(N0),
            Action::Build(N0),
            Action::Die(N0),
            Action::ForcedDetach(N0),
        ],
    );
    serve(&mut w, N1);
    assert!(
        has_ref(&w, "refs/v/fenced/pod-1/line"),
        "{:?}",
        w.home_refs()
    );
    // The node returns: overtaken while its view was open, it is fenced and
    // keeps recording until the stale pod's volume is unpublished.
    steps(&mut w, &[Action::Return(N0), Action::Attempt(N0)]);
    assert_eq!(w.phase_name(N0), "fenced");
    steps(&mut w, &[Action::Attempt(N0)]);
    assert_eq!(w.phase_name(N0), "fenced");
    assert!(
        has_ref(&w, "refs/v/fenced/pod-1/root"),
        "{:?}",
        w.home_refs()
    );
    steps(
        &mut w,
        &[
            Action::Record(N0),
            Action::Unpublish(N0),
            Action::Unpublish(N0),
        ],
    );
    assert_eq!(w.phase_name(N0), "fenced");
    steps(&mut w, &[Action::Build(N0), Action::Attempt(N0)]);
    assert_eq!(w.phase_name(N0), "removing");
    steps(&mut w, &[Action::Unpublish(N0)]);
    write(&mut w, N1);
    finish(&mut w);
}

/// A push cut short after its parts went ahead has saved nothing: the home's
/// refs are as they were, a pod elsewhere starts without it, and the node
/// that comes back saves it under its own name.
#[test]
fn parts_sent_ahead_are_no_write_to_the_home() {
    let mut w = world();
    serve(&mut w, N0);
    write(&mut w, N0);
    steps(&mut w, &[Action::Record(N0), Action::Build(N0)]);
    let line = w.line();
    w.send_ahead(N0);
    assert_eq!(w.line(), line);
    assert!(has_ref(&w, "refs/v/steps/pod-1/history"));
    steps(&mut w, &[Action::Die(N0), Action::ForcedDetach(N0)]);
    serve(&mut w, N1);
    steps(&mut w, &[Action::Return(N0), Action::Attempt(N0)]);
    steps(&mut w, &[Action::Attempt(N0)]);
    assert_eq!(w.phase_name(N0), "fenced");
    assert!(
        has_ref(&w, "refs/v/fenced/pod-1/root"),
        "{:?}",
        w.home_refs()
    );
    steps(&mut w, &[Action::Unpublish(N0), Action::Unpublish(N0)]);
    write(&mut w, N1);
    finish(&mut w);
}

/// A fenced cache saves only what the home lacks: nothing while the line
/// reaches its tip, its tip once it records past the line.
#[test]
fn a_fenced_cache_saves_only_what_the_home_lacks() {
    let mut w = world();
    serve(&mut w, N0);
    write(&mut w, N0);
    steps(&mut w, &[Action::Die(N0), Action::ForcedDetach(N0)]);
    serve(&mut w, N1);
    steps(&mut w, &[Action::Return(N0), Action::Attempt(N0)]);
    assert_eq!(w.phase_name(N0), "fenced");
    steps(&mut w, &[Action::Attempt(N0)]);
    assert_eq!(w.phase_name(N0), "fenced");
    assert!(
        !has_ref(&w, "refs/v/fenced/pod-1/root"),
        "the line reaches the cache's tip, yet it was saved: {:?}",
        w.home_refs()
    );
    // A record past the line is what the home lacks: it is saved.
    steps(
        &mut w,
        &[Action::Record(N0), Action::Build(N0), Action::Attempt(N0)],
    );
    assert!(
        has_ref(&w, "refs/v/fenced/pod-1/root"),
        "{:?}",
        w.home_refs()
    );
    // The view closes and the cache saves again before it settles.
    steps(&mut w, &[Action::Unpublish(N0)]);
    host(&mut w, N0);
    assert_eq!(w.phase_name(N0), "removing");
    finish(&mut w);
}

#[test]
fn a_death_while_laying_out_never_resumes_the_take() {
    let mut w = world();
    steps(
        &mut w,
        &[
            Action::Publish(N0),
            Action::Die(N0),
            Action::ForcedDetach(N0),
        ],
    );
    serve(&mut w, N1);
    steps(&mut w, &[Action::Return(N0)]);
    host(&mut w, N0);
    assert_eq!(w.phase_name(N0), "removing");
    write(&mut w, N1);
    finish(&mut w);
}

#[test]
fn a_lost_reply_is_sent_again_and_lands_once() {
    let mut w = world();
    serve(&mut w, N0);
    steps(
        &mut w,
        &[
            Action::Record(N0),
            Action::Build(N0),
            Action::Attempt(N0),
            Action::Lose(N0),
            // A new record while the lost write is unresolved: it waits.
            Action::Record(N0),
            Action::Build(N0),
            Action::Attempt(N0),
            // Both copies reach the home: one lands, the other is refused.
            Action::Apply(N0),
            Action::Apply(N0),
            Action::Attempt(N0),
        ],
    );
    host(&mut w, N0);
    // The lost write, again, with its reply lost after it landed.
    steps(
        &mut w,
        &[
            Action::Record(N0),
            Action::Build(N0),
            Action::Attempt(N0),
            Action::Apply(N0),
            Action::Lose(N0),
        ],
    );
    host(&mut w, N0);
    finish(&mut w);
}

/// A plugin restart ends its hosts (the host is the plugin's child), and the
/// new plugin starts one from each unsettled record: with nothing pending,
/// it reads `line` before it writes, so its first attempt stages nothing.
#[test]
fn a_plugin_restart_restarts_the_host_which_confirms_before_it_stages() {
    let mut w = world();
    serve(&mut w, N0);
    steps(
        &mut w,
        &[
            Action::Record(N0),
            Action::Build(N0),
            Action::PluginRestart(N0),
            Action::Attempt(N0),
        ],
    );
    assert!(
        !w.enabled().contains(&Action::Apply(N0)),
        "the restarted host staged before reading the line: {:?}",
        w.enabled()
    );
    assert_eq!(w.phase_name(N0), "serving");
    // Its next attempt stages the record.
    steps(&mut w, &[Action::Attempt(N0)]);
    assert!(
        w.enabled().contains(&Action::Apply(N0)),
        "{:?}",
        w.enabled()
    );
    host(&mut w, N0);
    finish(&mut w);
}

#[test]
fn a_plugin_restart_and_host_crashes_resume_from_the_record() {
    let mut w = world();
    serve(&mut w, N0);
    steps(
        &mut w,
        &[
            Action::PluginRestart(N0),
            Action::Record(N0),
            Action::Build(N0),
            // The restarted host reads the line, then stages.
            Action::Attempt(N0),
            Action::Attempt(N0),
            // The host dies with its stage in flight; the push lands later.
            Action::Crash(N0),
            Action::Apply(N0),
        ],
    );
    host(&mut w, N0);
    assert_eq!(w.phase_name(N0), "serving");
    steps(
        &mut w,
        &[
            Action::Record(N0),
            Action::PowerCut(N0),
            Action::Record(N0),
            Action::Build(N0),
        ],
    );
    host(&mut w, N0);
    steps(&mut w, &[Action::Unpublish(N0)]);
    host(&mut w, N0);
    steps(&mut w, &[Action::Unpublish(N0)]);
    // A host crash before its take: the record settles and the kubelet's
    // next publish starts again.
    steps(&mut w, &[Action::Publish(N1), Action::Crash(N1)]);
    assert_eq!(w.phase_name(N1), "removing");
    serve(&mut w, N1);
    finish(&mut w);
}

#[test]
fn a_producer_patch_lands_with_the_stage() {
    let mut w = world();
    steps(&mut w, &[Action::ProducerPush]);
    serve(&mut w, N0);
    write(&mut w, N0);
    steps(&mut w, &[Action::ProducerPush, Action::Unpublish(N0)]);
    host(&mut w, N0);
    steps(&mut w, &[Action::Unpublish(N0)]);
    serve(&mut w, N2);
    assert!(has_ref(&w, "refs/v/inbox/2"), "{:?}", w.home_refs());
    finish(&mut w);
}

#[test]
fn a_divergence_is_saved_and_forwarded() {
    let mut w = world();
    serve(&mut w, N0);
    steps(&mut w, &[Action::OperatorWrite]);
    write(&mut w, N0);
    assert!(has_ref(&w, "refs/v/diverged/root/"), "{:?}", w.home_refs());
    write(&mut w, N0);
    assert_eq!(w.phase_name(N0), "serving");
    finish(&mut w);
}

#[test]
fn a_follower_gets_only_landed_values() {
    let mut w = world();
    serve(&mut w, N0);
    write(&mut w, N0);
    steps(&mut w, &[Action::MirrorAttempt(N0, 0)]);
    steps(
        &mut w,
        &[
            Action::Record(N0),
            Action::Build(N0),
            Action::MirrorAttempt(N0, 1),
        ],
    );
    finish(&mut w);
}

/// A leaving cache overtaken after its node died, `staged` saying whether
/// its last record reached the home and `built` whether it was built.
fn overtaken_leaving(staged: bool, built: bool) {
    let mut w = world();
    serve(&mut w, N0);
    write(&mut w, N0);
    steps(&mut w, &[Action::Record(N0), Action::Build(N0)]);
    if staged {
        host(&mut w, N0);
    }
    if !built {
        steps(&mut w, &[Action::Record(N0)]);
    }
    steps(
        &mut w,
        &[
            Action::Unpublish(N0),
            Action::Die(N0),
            Action::ForcedDetach(N0),
        ],
    );
    serve(&mut w, N1);
    steps(&mut w, &[Action::Return(N0), Action::Attempt(N0)]);
    assert_eq!(w.phase_name(N0), "fenced");
    if !built {
        steps(&mut w, &[Action::Build(N0)]);
    }
    host(&mut w, N0);
    assert_eq!(w.phase_name(N0), "removing");
    assert!(
        has_ref(&w, "refs/v/fenced/pod-1/root"),
        "{:?}",
        w.home_refs()
    );
    finish(&mut w);
}

#[test]
fn an_overtaken_leaving_cache_the_line_lacks_is_fenced() {
    overtaken_leaving(false, true);
}

#[test]
fn an_overtaken_leaving_cache_still_building_is_fenced() {
    overtaken_leaving(true, false);
}

/// The home loses the writer's last stage: the writer, its own older value on
/// the line, goes on from it and is never fenced. `noticed` before its next
/// record, or by the write it could not land.
fn the_home_goes_back_under_a_writer(noticed: bool) {
    let mut w = world().going_back();
    serve(&mut w, N0);
    write(&mut w, N0);
    write(&mut w, N0);
    steps(&mut w, &[Action::MirrorAttempt(N0, 0)]);
    if noticed {
        steps(&mut w, &[Action::HomeBack]);
    } else {
        // The next stage is under way, built from the value lost.
        steps(
            &mut w,
            &[
                Action::Record(N0),
                Action::Build(N0),
                Action::Attempt(N0),
                Action::HomeBack,
                Action::HomeBack,
            ],
        );
    }
    host(&mut w, N0);
    assert_eq!(w.phase_name(N0), "serving");
    assert!(
        !has_ref(&w, "refs/v/diverged/") && !has_ref(&w, "refs/v/fenced/"),
        "{:?}",
        w.home_refs()
    );
    steps(&mut w, &[Action::Unpublish(N0)]);
    host(&mut w, N0);
    steps(&mut w, &[Action::Unpublish(N0)]);
    serve(&mut w, N1);
    finish(&mut w);
}

#[test]
fn a_home_that_goes_back_under_an_idle_writer_is_brought_forward() {
    the_home_goes_back_under_a_writer(true);
}

#[test]
fn a_home_that_goes_back_under_a_write_is_brought_forward() {
    the_home_goes_back_under_a_writer(false);
}

/// The home loses a leaving cache's last stage while its release is under
/// way: the stop waits for a new release, so the node is freed only once the
/// home holds everything again (R1).
#[test]
fn a_planned_move_waits_for_a_home_that_went_back() {
    let mut w = world().going_back();
    serve(&mut w, N0);
    write(&mut w, N0);
    steps(
        &mut w,
        &[
            Action::Unpublish(N0),
            Action::Attempt(N0),
            Action::HomeBack,
            Action::Apply(N0),
            Action::Attempt(N0),
            Action::Unpublish(N0),
        ],
    );
    assert_eq!(w.phase_name(N0), "leaving");
    host(&mut w, N0);
    assert_eq!(w.phase_name(N0), "removing");
    steps(&mut w, &[Action::Unpublish(N0)]);
    serve(&mut w, N1);
    finish(&mut w);
}

fn set(var: &str) -> bool {
    std::env::var_os(var).is_some_and(|v| !v.is_empty())
}

fn seeds() -> Vec<u64> {
    if let Ok(s) = std::env::var("AGENTFS_MODEL_SEED") {
        return vec![s.parse().expect("AGENTFS_MODEL_SEED is a number")];
    }
    if let Ok(n) = std::env::var("AGENTFS_MODEL_SEEDS") {
        let n: u64 = n.parse().expect("AGENTFS_MODEL_SEEDS is a number");
        return (1..=n).collect();
    }
    if set("AGENTFS_MODEL_SWEEP") {
        return (1..=SWEEP).collect();
    }
    REGRESSION.to_vec()
}

/// The phases a run reached: the tally its floor reads.
#[derive(Default)]
struct Reached {
    fenced: bool,
    leaving: bool,
}

/// One seed's run ([`home::run`]): what it reached, or its violation.
fn random_run(seed: u64) -> Result<Reached, String> {
    let mut reached = Reached::default();
    let mut steps = 0;
    home::run(seed, &mut |_, w| {
        // The random steps only, as before the fair finish.
        steps += 1;
        if steps > home::STEPS {
            return;
        }
        for n in [N0, N1, N2] {
            match w.phase_name(n) {
                "fenced" => reached.fenced = true,
                "leaving" => reached.leaving = true,
                _ => {}
            }
        }
    })
    .map_err(|v| v.to_string())?;
    Ok(reached)
}

#[test]
fn random_home_runs() {
    let mut failures = Vec::new();
    let (mut fenced, mut leaving) = (0, 0);
    for seed in seeds() {
        match random_run(seed) {
            Ok(r) => {
                fenced += usize::from(r.fenced);
                leaving += usize::from(r.leaving);
            }
            Err(e) => failures.push(e),
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    // The floor: the regression seeds reach a planned stop and a fenced
    // cache, or the cover the planted corpus rests on has moved.
    if seeds() == REGRESSION {
        assert!(
            fenced >= 3 && leaving >= 8,
            "the regression seeds reached a fenced cache in {fenced} runs and a leaving one in \
             {leaving}: the generator moved, measure the cover again"
        );
    }
}

/// The same runs on a home that goes back: a writer brings it forward again,
/// with every invariant kept.
#[test]
fn random_runs_on_a_home_that_goes_back() {
    let (mut failures, mut back, mut behind) = (Vec::new(), 0, 0);
    for seed in seeds() {
        let (mut went, mut mended) = (false, false);
        let run = home::run_back(seed, &mut |a, w| {
            went |= *a == Action::HomeBack;
            mended |= went && w.behind() > 0;
        });
        match run {
            Ok(()) => {
                back += usize::from(went);
                behind += usize::from(mended);
            }
            Err(e) => failures.push(e.to_string()),
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    if seeds() == REGRESSION {
        assert!(
            back >= 8 && behind >= 5,
            "the regression seeds went back in {back} runs and a writer went on from an older \
             value in {behind}: the generator moved, measure the cover again"
        );
    }
}
