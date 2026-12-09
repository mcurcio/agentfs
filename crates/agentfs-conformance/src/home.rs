//! The model's home traces replayed on the real service
//! (docs/target-architecture/future/remote-backed-rework.md, "Verification"):
//! the home protocol's world (`agentfs_model::home`) runs a seed and records
//! each action; [`HomeReplay`] makes the same actions on real hosts of a
//! cache (`agentfs_service::HomeHost`, one cache root per node) against a
//! `file://` `agentfs_test_home::TestHome`, an Attempt held in its
//! `pre-receive` until the Apply, a Lose as a client killed after the server
//! applied. After each step the real system must show what the model shows
//! ([`HomeReplay::agrees`]): the home's ref names, the line's kind and hold,
//! and each node's phase (a real `Settled` and no record both stand for the
//! model's settled or absent cache, so a kept cache agrees with a removed
//! one). Actions the replay cannot make in one process ([`scope`]) end the
//! replay of that trace where they occur, counted, never skipped silently.
//!
//! The interface is frozen by milestone 2's interface commit; slice S10
//! writes the bodies.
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

/// Whether `action` is replayed: a power cut is not (the power-loss job's).
pub fn scope(action: &Action) -> Scope {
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

    /// `action` made on the real system, waiting until its effects are done.
    ///
    /// # Errors
    ///
    /// [`Disagreement`]: the real system refused what the model did.
    pub fn step(&mut self, action: &Action) -> Result<(), Disagreement> {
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
