//! Kubernetes' attach-detach as the home protocol sees it
//! (docs/target-architecture/future/remote-backed-rework.md, "Facts the design
//! rests on", F9): one attachment per volume handle; a detach only after the
//! node's unpublish answered OK, or a forced detach of a node unhealthy at
//! that instant; a publish only on the attached node.
//!
//! The interface is frozen by slice S1a; slice S9 writes the bodies.
#![allow(
    unused_variables,
    dead_code,
    reason = "slice S1a froze the interface; slice S9 writes the bodies"
)]

use super::NodeId;

/// Which node the volume is attached to, and which nodes are healthy.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Kube {
    attached: Option<NodeId>,
}

impl Kube {
    /// The node the volume is attached to.
    pub fn attached(&self) -> Option<NodeId> {
        self.attached
    }

    /// Whether the volume may be attached to `node` now: no attachment.
    pub fn may_attach(&self, node: NodeId) -> bool {
        todo!("slice S9")
    }

    /// The attachment ended after `node`'s unpublish answered OK.
    pub fn detached(&mut self, node: NodeId) {
        todo!("slice S9")
    }

    /// The attachment ended by force: only while `node` is unhealthy.
    pub fn force_detach(&mut self, node: NodeId, healthy: bool) -> bool {
        todo!("slice S9")
    }
}
