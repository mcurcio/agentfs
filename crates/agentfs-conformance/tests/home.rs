//! The model's home traces replayed on the real service
//! (`agentfs_conformance::home`; docs/target-architecture/future/remote-backed-rework.md,
//! "Verification"): every regression seed of the model's random runs, and the
//! model's scenarios as traces, made on real hosts against a real home, the
//! real system agreeing with the model after every step.
//!
//! `AGENTFS_MODEL_SEED=<n>` replays one seed.

use agentfs_conformance::home::{HomeReplay, replay_seed};
use agentfs_model::home::{self, Action, HomeWorld, NodeId, REGRESSION};

const N0: NodeId = NodeId(0);
const N1: NodeId = NodeId(1);
const N2: NodeId = NodeId(2);

fn seeds() -> Vec<u64> {
    match std::env::var("AGENTFS_MODEL_SEED") {
        Ok(s) => vec![s.parse().expect("AGENTFS_MODEL_SEED is a number")],
        Err(_) => REGRESSION.to_vec(),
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
    for seed in seeds() {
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
    let mut b = Both::new();
    b.steps(&[Action::ProducerPush]);
    b.serve(N0);
    b.write(N0);
    b.steps(&[Action::ProducerPush, Action::Unpublish(N0)]);
    b.host(N0);
    b.steps(&[Action::Unpublish(N0)]);
    b.serve(N2);

    // A divergence is saved and forwarded.
    let mut b = Both::new();
    b.serve(N0);
    b.steps(&[Action::OperatorWrite]);
    b.write(N0);
    b.write(N0);
}
