//! Kubernetes' attach-detach as the home protocol sees it
//! (docs/target-architecture/future/remote-backed-rework.md, "Facts the design
//! rests on", F9): one attachment per volume handle; a detach only after the
//! node's unpublish answered OK, or a forced detach of a node unhealthy at
//! that instant; a publish only on the attached node. Each attachment runs a
//! pod of its own, whose uid is the label a take holds the line with.

use super::NodeId;

/// Which node the volume is attached to, and the pod that attachment runs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Kube {
    attached: Option<NodeId>,
    pod: Option<String>,
    pods: u32,
}

impl Kube {
    /// The node the volume is attached to.
    pub fn attached(&self) -> Option<NodeId> {
        self.attached
    }

    /// Whether the volume may be attached to `node` now: no attachment.
    pub fn may_attach(&self, node: NodeId) -> bool {
        let _ = node;
        self.attached.is_none()
    }

    /// The attachment ended after `node`'s unpublish answered OK.
    pub fn detached(&mut self, node: NodeId) {
        if self.attached == Some(node) {
            self.attached = None;
            self.pod = None;
        }
    }

    /// The attachment ended by force: only while `node` is unhealthy.
    pub fn force_detach(&mut self, node: NodeId, healthy: bool) -> bool {
        if healthy || self.attached != Some(node) {
            return false;
        }
        self.attached = None;
        self.pod = None;
        true
    }

    /// The volume attached to `node` for a new pod, whose label is returned.
    pub(super) fn attach(&mut self, node: NodeId) -> String {
        assert!(self.may_attach(node), "one attachment per volume handle");
        self.pods += 1;
        let pod = format!("pod-{}", self.pods);
        self.attached = Some(node);
        self.pod = Some(pod.clone());
        pod
    }

    /// The pod the attachment runs.
    pub(super) fn pod(&self) -> Option<&str> {
        self.pod.as_deref()
    }
}
