//! The model's home traces replayed on the real service
//! (`agentfs_conformance::home`; crates/agentfs-model/VERIFYING.md, "The home
//! traces replayed on the service"): every regression seed of the model's random runs, and the
//! model's scenarios as traces, made on real hosts against a real home, the
//! real system agreeing with the model after every step.
//!
//! `AGENTFS_MODEL_SEED=<n>` replays one seed.

use agentfs_conformance::home::{HomeReplay, replay_seed, replay_seed_back};
use agentfs_model::home::{self, Action, HomeWorld, NodeId, REGRESSION};

const N0: NodeId = NodeId(0);
const N1: NodeId = NodeId(1);
const N2: NodeId = NodeId(2);

/// Of the regression seeds, those replayed on a home that goes back: in each
/// a writer goes on from an older value one to three times (`w.behind()`).
/// The model runs them all; five here keep the replay short.
const GOING_BACK: &[u64] = &[1, 5, 7, 8, 17];

fn seeds(of: &[u64]) -> Vec<u64> {
    match std::env::var("AGENTFS_MODEL_SEED") {
        Ok(s) => vec![s.parse().expect("AGENTFS_MODEL_SEED is a number")],
        Err(_) => of.to_vec(),
    }
}

/// The first step at which a node of `seed`'s model run serves.
fn first_serving(seed: u64) -> Option<usize> {
    let mut k = 0;
    let mut first = None;
    home::run(seed, &mut |_, w| {
        if first.is_none() && [N0, N1, N2].iter().any(|n| w.phase_name(*n) == "serving") {
            first = Some(k);
        }
        k += 1;
    })
    .expect("the model's run");
    first
}

#[test]
fn home_regression_seeds_replay() {
    let mut failures = Vec::new();
    for seed in seeds(REGRESSION) {
        match replay_seed(seed) {
            Ok(r) => {
                let serving = first_serving(seed).expect("every seed serves");
                if r.ended_at.is_some_and(|end| end <= serving) {
                    failures.push(format!(
                        "seed {seed}: the replay ended at step {:?}, before its first serving \
                         step {serving}",
                        r.ended_at
                    ));
                }
            }
            Err(d) => failures.push(d.to_string()),
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The same on a home that goes back: the real host goes on from the older
/// value of its own hold as the model's does. Mutation: judge that value
/// another hold's → red (the real host is fenced).
#[test]
fn home_regression_seeds_replay_on_a_home_that_goes_back() {
    let failures: Vec<String> = seeds(GOING_BACK)
        .into_iter()
        .filter_map(|seed| replay_seed_back(seed).err())
        .map(|d| d.to_string())
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The model's world and the real side, stepped together.
struct Both {
    world: HomeWorld,
    real: HomeReplay,
}

impl Both {
    fn new() -> Self {
        Self {
            world: HomeWorld::new(3).expect("the world"),
            real: HomeReplay::new(3).expect("the replay"),
        }
    }

    /// The same, on a home that can go back.
    fn going_back() -> Self {
        let both = Self::new();
        Self {
            world: both.world.going_back(),
            ..both
        }
    }

    fn steps(&mut self, actions: &[Action]) {
        for a in actions {
            if let Err(v) = self.world.step(a) {
                panic!("the model: {v} (at {a:?})");
            }
            let agreed = self
                .real
                .step(a, &self.world)
                .and_then(|()| self.real.agrees(&self.world));
            if let Err(d) = agreed {
                panic!("{d}");
            }
        }
    }

    /// `n`'s host runs, its pushes applied at once, until it has nothing to
    /// do.
    fn host(&mut self, n: NodeId) {
        for _ in 0..50 {
            let enabled = self.world.enabled();
            let next = [Action::Apply(n), Action::Attempt(n)]
                .into_iter()
                .find(|a| enabled.contains(a));
            let Some(a) = next else { return };
            self.steps(&[a]);
        }
    }

    fn serve(&mut self, n: NodeId) {
        self.steps(&[Action::Publish(n)]);
        self.host(n);
        assert_eq!(self.world.phase_name(n), "serving");
    }

    fn write(&mut self, n: NodeId) {
        self.steps(&[Action::Record(n), Action::Build(n)]);
        self.host(n);
    }

    /// The trace's end: no push held that the model never showed.
    fn end(mut self) {
        if let Err(d) = self.real.finish() {
            panic!("{d}");
        }
    }
}

#[test]
fn the_scenarios_replay() {
    // A planned move waits for the home.
    let mut b = Both::new();
    b.serve(N0);
    b.write(N0);
    b.steps(&[Action::Unpublish(N0)]);
    b.host(N0);
    b.steps(&[Action::Unpublish(N0)]);
    b.serve(N1);
    b.write(N1);

    // A drain under a live writer.
    b.end();
    let mut b = Both::new();
    b.serve(N0);
    b.steps(&[
        Action::Record(N0),
        Action::Build(N0),
        Action::Attempt(N0),
        Action::Record(N0),
        Action::Unpublish(N0),
        Action::Apply(N0),
        Action::Attempt(N0),
        Action::Unpublish(N0),
    ]);
    b.steps(&[Action::Build(N0)]);
    b.host(N0);
    b.steps(&[Action::Unpublish(N0)]);
    b.serve(N1);

    // A forced detach and a return.
    b.end();
    let mut b = Both::new();
    b.serve(N0);
    b.write(N0);
    b.steps(&[
        Action::Record(N0),
        Action::Build(N0),
        Action::Die(N0),
        Action::ForcedDetach(N0),
    ]);
    b.serve(N1);
    b.steps(&[Action::Return(N0), Action::Attempt(N0), Action::Attempt(N0)]);
    b.steps(&[Action::Unpublish(N0)]);
    b.host(N0);
    b.steps(&[Action::Unpublish(N0)]);
    b.write(N1);

    // A lost reply is sent again and lands once.
    b.end();
    let mut b = Both::new();
    b.serve(N0);
    b.steps(&[
        Action::Record(N0),
        Action::Build(N0),
        Action::Attempt(N0),
        Action::Lose(N0),
        Action::Attempt(N0),
        Action::Apply(N0),
        Action::Apply(N0),
        Action::Attempt(N0),
    ]);
    b.host(N0);

    // A producer's patch lands with the stage.
    b.end();
    let mut b = Both::new();
    b.steps(&[Action::ProducerPush]);
    b.serve(N0);
    b.write(N0);
    b.steps(&[Action::ProducerPush, Action::Unpublish(N0)]);
    b.host(N0);
    b.steps(&[Action::Unpublish(N0)]);
    b.serve(N2);

    // A divergence is saved and forwarded.
    b.end();
    let mut b = Both::new();
    b.serve(N0);
    b.steps(&[Action::OperatorWrite]);
    b.write(N0);
    b.write(N0);
    b.end();
}

/// Node 0 serves, then node 1 takes its line while node 0 is away: node 0,
/// back, confirms before the take lands, then records and sends a stage
/// leased at the line it last saw. `git` refuses that push on the
/// advertisement, so it never reaches the front; the model's push is
/// applied and refused.
fn an_overtaken_send(b: &mut Both) {
    b.serve(N0);
    b.steps(&[
        Action::Die(N0),
        Action::ForcedDetach(N0),
        Action::Publish(N1),
        Action::Attempt(N1),
        Action::Return(N0),
        Action::Attempt(N0),
        Action::Apply(N1),
        Action::Record(N0),
        Action::Build(N0),
        Action::Attempt(N0),
    ]);
    assert_eq!(b.world.flights(N0), 1, "the model sent the stage");
}

#[test]
fn a_send_refused_before_the_front_is_the_models_flight() {
    let mut b = Both::new();
    an_overtaken_send(&mut b);
    b.steps(&[Action::Apply(N0), Action::Attempt(N0)]);
    assert_eq!(b.world.phase_name(N0), "fenced");
}

#[test]
fn a_fenced_save_waits_for_the_model_to_save() {
    let mut b = Both::new();
    an_overtaken_send(&mut b);
    b.steps(&[Action::Apply(N0), Action::Attempt(N0)]);
    assert!(!b.world.saved(N0));
    // The host saves as its views close; the model's saves at its next
    // Attempt, which settles the cache.
    b.steps(&[Action::Unpublish(N0)]);
    assert!(!b.world.saved(N0));
    if let Err(d) = b.real.until_save_held(N0) {
        panic!("{d}");
    }
    if let Err(d) = b.real.agrees(&b.world) {
        panic!("{d}");
    }
    b.steps(&[Action::Attempt(N0)]);
    assert_eq!(b.world.phase_name(N0), "removing", "saved, then settled");
    b.end();
}

/// The home loses a writer's stages, with a write under way and with none,
/// and a leaving cache's while its release is: the real host goes on as the
/// model's does, and nothing is fenced.
#[test]
fn a_home_that_goes_back_replays() {
    let mut b = Both::going_back();
    b.serve(N0);
    b.write(N0);
    b.write(N0);
    b.steps(&[Action::HomeBack]);
    b.host(N0);
    b.steps(&[
        Action::Record(N0),
        Action::Build(N0),
        Action::Attempt(N0),
        Action::HomeBack,
    ]);
    b.host(N0);
    assert_eq!(b.world.phase_name(N0), "serving");
    b.steps(&[
        Action::Unpublish(N0),
        Action::Attempt(N0),
        Action::HomeBack,
        Action::Apply(N0),
    ]);
    b.host(N0);
    b.steps(&[Action::Unpublish(N0)]);
    assert!(b.world.behind() >= 3, "{}", b.world.behind());
    b.serve(N1);
    b.end();
}
