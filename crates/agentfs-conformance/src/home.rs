//! The model's home traces replayed on the real service
//! (docs/target-architecture/future/remote-backed-rework.md, "Verification"):
//! the home protocol's world (`agentfs_model::home`) runs a seed and records
//! each action; [`HomeReplay`] makes the same actions on real hosts of a
//! cache (`agentfs_service::HomeHost`, one cache root per node) against a
//! `agentfs_test_home::TestHome`, each node's host reaching it through its
//! own `agentfs_test_home::HeldFront`: an Attempt's push held unsent at the
//! front until the Apply, its answer held until the host takes it, a Lose as
//! the client's connection closed. After each step the real system must
//! show what the model shows
//! ([`HomeReplay::agrees`]): the home's ref names, the line's kind and hold,
//! and each node's phase (a real `Settled` and no record both stand for the
//! model's settled or absent cache, so a kept cache agrees with a removed
//! one). Actions the replay cannot make in one process ([`scope`]: a power
//! cut that lost records) end the replay of that trace where they occur,
//! counted, never skipped silently; a power cut that lost nothing is made as
//! a crash.
//!
//! The interface is frozen by milestone 2's interface commit and S10's
//! re-cut; slice S10 writes the bodies.
#![allow(
    dead_code,
    unused_variables,
    reason = "milestone 2's interface commit froze the interface; slice S10 writes the bodies"
)]

use std::io;

use agentfs_model::home::{Action, HomeWorld};

// The bodies' crates, named until slice S10 uses them.
use agentfs_replication as _;
use agentfs_service as _;
use agentfs_test_home as _;
use agentfs_transport as _;

/// Whether the replay makes an action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Replayed,
    /// Not made in one process; the reason, for the count.
    Outside(&'static str),
}

/// Whether `action` is replayed, `after` the model's world after it: a
/// power cut that lost records (`after.lost() > 0`) is not (the power-loss
/// job's); one that lost none is the same step as a crash, and is made as
/// one.
pub fn scope(action: &Action, after: &HomeWorld) -> Scope {
    todo!()
}

/// Where the real system showed something the model did not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Disagreement {
    /// The step's index in the trace.
    pub step: usize,
    pub action: Action,
    pub detail: String,
}

/// The real side of one trace: hosts of `nodes` caches and their home.
pub struct HomeReplay {
    steps: usize,
}

impl HomeReplay {
    /// A fresh home with the volume made on it, and `nodes` empty cache
    /// roots.
    ///
    /// # Errors
    ///
    /// The home or the volume could not be made.
    pub fn new(nodes: u8) -> io::Result<Self> {
        todo!()
    }

    /// `action` made on the real system, waiting on the hosts' wakes and
    /// the fronts' pushes until it shows what `after` (the model's world
    /// after `action`) shows, or a deadline fails the step.
    ///
    /// # Errors
    ///
    /// [`Disagreement`]: the real system refused what the model did, or did
    /// not reach it by the deadline.
    pub fn step(&mut self, action: &Action, after: &HomeWorld) -> Result<(), Disagreement> {
        todo!()
    }

    /// Whether the real system shows what `world` shows now.
    ///
    /// # Errors
    ///
    /// [`Disagreement`] naming the first difference.
    pub fn agrees(&mut self, world: &HomeWorld) -> Result<(), Disagreement> {
        todo!()
    }
}

/// What one seed's replay did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Replayed {
    /// Steps made and agreed.
    pub steps: usize,
    /// The step an out-of-scope action ended the replay at, if any.
    pub ended_at: Option<usize>,
}

/// The model's run of `seed` (`agentfs_model::home::run`), replayed and
/// compared after every step.
///
/// # Errors
///
/// The first [`Disagreement`].
pub fn replay_seed(seed: u64) -> Result<Replayed, Disagreement> {
    todo!()
}
