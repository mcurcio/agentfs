//! The node's switch to a new release (docs/target-architecture/future/csi-hosts-pod.md):
//! one pure judge, [`NodeSwitch`], held by the supervisor in memory and
//! rebuilt at every plugin start from the first [`RolloutState`] and what
//! runs. A node runs one release at a time: its hosts pod is replaced only
//! once no host and no plugin child runs on it, and then both of the node's
//! agentfs pods are deleted, the hosts pod first (the owner, 2026-12-09,
//! "Q3. no", in OWNER-GUIDANCE.md). A plugin pod that alone is outdated
//! deletes itself at once: its hosts keep running and the next plugin
//! reconnects to them. Every step follows an event: a [`RolloutState`] from
//! the API watch (`crate::rollout`), a host started or ended, a delete that
//! failed. Nothing here polls or waits on a timer.
//!
//! The interface is frozen by the hosts pod's interface commit; slice S4
//! writes the bodies.
#![allow(
    dead_code,
    unused_variables,
    reason = "the hosts pod's interface commit froze the interface; slice S4 writes the bodies"
)]

use std::collections::BTreeSet;

/// A pod's `metadata.uid`: the precondition of its delete, so a pod already
/// replaced is never deleted again.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PodUid(pub String);

/// One of the node's two agentfs pods, as the API shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodePod {
    pub name: String,
    pub uid: PodUid,
    /// Its `controller-revision-hash` label differs from its DaemonSet's
    /// newest ControllerRevision's (`crate::rollout::outdated`). Under
    /// `OnDelete` this stays true until the pod is deleted.
    pub outdated: bool,
}

/// The node's two agentfs pods.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RolloutState {
    /// This plugin's own pod.
    pub plugin: NodePod,
    /// The node's hosts pod; none while it is being replaced.
    pub hosts: Option<NodePod>,
}

/// What holds the node on its release: a host, running or starting, or a
/// child of the plugin (`agentfs init`, `agentfs evict`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Holder {
    /// A volume's host, by the volume's handle.
    Host(String),
    /// A plugin child, by its launcher label (`init <handle>`).
    Child(String),
}

/// Where the node's switch stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwitchState {
    /// No state from the API yet, or both pods match their DaemonSets.
    Current,
    /// Only the plugin pod is outdated: it deletes itself at once.
    PluginOutdated,
    /// The hosts pod is outdated and something holds the node: starts are
    /// admitted as usual, and the holders are logged.
    Waiting { holders: BTreeSet<Holder> },
    /// The hosts pod is outdated and nothing holds the node: its deletes
    /// are under way, and no start is admitted.
    Switching,
}

/// An event the judge takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwitchEvent {
    /// The API watch's state of the node's pods.
    Rollout(RolloutState),
    /// A holder admitted (a host's start, a child spawned).
    Held(Holder),
    /// A holder gone (a host's exit, a child's).
    Released(Holder),
    /// A delete the last step asked for failed (the API unreachable, or
    /// refused): starts are admitted again, and the next event judges anew.
    DeleteFailed,
}

/// What the supervisor does after an event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwitchStep {
    /// Delete this plugin's own pod (with its uid as precondition).
    DeletePlugin(NodePod),
    /// Delete the hosts pod, then this plugin's own pod. The keeper's loss
    /// that follows the first delete is expected: the plugin does not exit
    /// on it while switching.
    DeleteBoth { hosts: NodePod, plugin: NodePod },
}

/// Why a start is not admitted.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "node {node} is switching to its new release; the kubelet asks again and the new plugin answers"
)]
pub struct Switching {
    pub node: String,
}

/// The node's one judge of its release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeSwitch {
    state: SwitchState,
}

impl NodeSwitch {
    /// The judge at plugin start, before the first rollout state:
    /// `Current`, holding `holders` (the keeper's running hosts).
    pub fn new(holders: BTreeSet<Holder>) -> Self {
        todo!("slice S4")
    }

    /// Takes one event, and names the step it calls for, if any. A step is
    /// named once per entry into `PluginOutdated` or `Switching`.
    pub fn on(&mut self, event: SwitchEvent) -> Option<SwitchStep> {
        todo!("slice S4")
    }

    pub fn state(&self) -> &SwitchState {
        &self.state
    }

    /// Admits `holder` (recorded as a [`SwitchEvent::Held`]) unless the node
    /// is switching: the check and the record are one step, so no host
    /// starts in a hosts pod being deleted.
    ///
    /// # Errors
    ///
    /// [`Switching`], naming `node`.
    pub fn admit(&mut self, holder: Holder, node: &str) -> Result<(), Switching> {
        todo!("slice S4")
    }
}
