//! The home protocol's invariants, read from the home's refs and each node's
//! phase record after every step (docs/target-architecture/future/remote-backed-rework.md,
//! "Invariants and who enforces each"), and its liveness under a fair
//! schedule.
//!
//! The interface is frozen by slice S1a; slice S9 writes the bodies.
#![allow(
    unused_variables,
    reason = "slice S1a froze the interface; slice S9 writes the bodies"
)]

use super::HomeWorld;

/// One invariant of the design page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Invariant {
    /// One writer on the line.
    I1,
    /// Nothing reaches a follower the home did not take.
    I2,
    /// A planned stop never frees the node before the home holds everything.
    I3,
    /// Recording is never lost silently.
    I4,
    /// A cache writes only to its identity's home, as its volume.
    I5,
    /// Only a granted pod takes.
    I6,
    /// Every start serves and every planned stop settles, nodes and home up.
    Liveness,
}

/// An invariant a step broke, and what was found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    pub invariant: Invariant,
    pub detail: String,
}

/// Every invariant judged on `world` as it stands.
///
/// # Errors
///
/// The first [`Violation`].
pub fn check(world: &HomeWorld) -> Result<(), Violation> {
    todo!("slice S9")
}
