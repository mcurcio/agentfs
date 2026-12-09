//! The home protocol of remote-backed volumes, modelled on the real `git`
//! program (docs/target-architecture/future/remote-backed-rework.md,
//! "Verification"): a bare home, nodes with caches and phase records, two
//! mirrors, a producer, and Kubernetes' attach-detach ([`kube`]). Each push
//! is split into Send and Apply so any action can run between them, and Lose
//! drops a reply. After every step [`check`] reads the home's refs and each
//! node's record and judges invariants I1 to I6. It shares no code with the
//! service it is checked against (`agentfs-conformance` replays its traces
//! there).
//!
//! The interface is frozen by slice S1a; slice S9 writes the bodies.
#![allow(
    unused_variables,
    dead_code,
    reason = "slice S1a froze the interface; slice S9 writes the bodies"
)]

pub mod check;
pub mod kube;

use std::io;

/// One node of the world, by its index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeId(pub u8);

/// One step a run may take.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Action {
    /// Kubernetes attached the volume to `node` and the kubelet publishes.
    Publish(NodeId),
    /// The workload on `node` records a change.
    Record(NodeId),
    /// `node`'s journal is built through its last record.
    Build(NodeId),
    /// `node`'s host makes its next home attempt: up to its Send.
    Attempt(NodeId),
    /// `node`'s pending push reaches the home and is applied, or refused.
    Apply(NodeId),
    /// `node`'s pending push's reply is lost.
    Lose(NodeId),
    /// `node` pushes its landed values to mirror `mirror`.
    MirrorAttempt(NodeId, u8),
    /// The kubelet unpublishes on `node`.
    Unpublish(NodeId),
    /// `node`'s CSI plugin restarts; its host keeps running.
    PluginRestart(NodeId),
    /// `node`'s host is killed and restarted.
    Crash(NodeId),
    /// `node` loses power: what was not durable is gone.
    PowerCut(NodeId),
    /// `node` dies and is unhealthy.
    Die(NodeId),
    /// A dead `node` returns with its disk.
    Return(NodeId),
    /// Kubernetes force-detaches the dead `node`.
    ForcedDetach(NodeId),
    /// An operator writes a tip on the home past the line.
    OperatorWrite,
    /// The producer adds a patch to the inbox.
    ProducerPush,
    HomeDown,
    HomeUp,
}

/// The world one run plays in.
pub struct HomeWorld {
    nodes: u8,
}

impl HomeWorld {
    /// A world of `nodes` nodes and two mirrors, the volume created on a
    /// fresh home.
    ///
    /// # Errors
    ///
    /// The repositories could not be made.
    pub fn new(nodes: u8) -> io::Result<Self> {
        todo!("slice S9")
    }

    /// The actions enabled now, in a fixed order a seed picks from.
    pub fn enabled(&self) -> Vec<Action> {
        todo!("slice S9")
    }

    /// `action` taken, then every invariant checked.
    ///
    /// # Errors
    ///
    /// [`check::Violation`]: the first invariant the step broke.
    pub fn step(&mut self, action: &Action) -> Result<(), check::Violation> {
        todo!("slice S9")
    }
}
