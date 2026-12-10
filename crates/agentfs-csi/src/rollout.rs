//! The node's two agentfs pods as the Kubernetes API shows them
//! (docs/target-architecture/future/csi-hosts-pod.md): [`NodeRollout`]
//! watches this node's pods of the namespace, the driver's two DaemonSets
//! and their ControllerRevisions, and sends a
//! [`crate::node_switch::RolloutState`] at its start and at every change;
//! it deletes the node's hosts pod and the plugin's own pod with a uid
//! precondition. Its RBAC is a Role in the driver's namespace, and an
//! admission policy lets the node plugin's account delete only the two
//! agentfs pods on its own node (the node its pod-bound token names).
//!
//! The interface is frozen by the hosts pod's interface commit; slice S4
//! writes the bodies.
#![allow(
    dead_code,
    unused_variables,
    reason = "the hosts pod's interface commit froze the interface; slice S4 writes the bodies"
)]

use serde_json::Value;
use tokio::sync::mpsc;

use crate::kube::Kube;
use crate::node_switch::{NodePod, RolloutState};

/// The DaemonSet of the node plugin, and its pods' `app.kubernetes.io/name`.
pub const PLUGIN_DAEMONSET: &str = "agentfs-csi-node";
/// The DaemonSet of the hosts pod, and its pods' `app.kubernetes.io/name`.
pub const HOSTS_DAEMONSET: &str = "agentfs-csi-hosts";

/// A watch or a delete that did not happen.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RolloutError {
    /// The API not reached: nothing changed; the next state retries.
    #[error("the Kubernetes API: {0}")]
    Unavailable(String),
    /// RBAC or the admission policy refused: logged; the node stays on its
    /// release.
    #[error("the Kubernetes API refused: {0}")]
    Forbidden(String),
}

/// This node's view of the rollout.
#[derive(Debug, Clone)]
pub struct NodeRollout {
    kube: Kube,
    namespace: String,
    node: String,
    plugin_pod: String,
}

impl NodeRollout {
    /// The rollout of `node`, seen by the plugin pod `plugin_pod` in
    /// `namespace`.
    pub fn new(
        kube: Kube,
        namespace: impl Into<String>,
        node: impl Into<String>,
        plugin_pod: impl Into<String>,
    ) -> Self {
        Self {
            kube,
            namespace: namespace.into(),
            node: node.into(),
            plugin_pod: plugin_pod.into(),
        }
    }

    /// Lists, then watches from the lists' resource versions, and sends
    /// one state now and one for every change of either DaemonSet's newest
    /// revision or of the node's two pods; a watch the server ends is
    /// resumed from its resource version, and a version the server no
    /// longer holds is listed again. Returns when `states` is closed.
    ///
    /// # Errors
    ///
    /// [`RolloutError`]; the caller starts it again on a backoff, as the
    /// eviction watch is (`crate::evict`).
    pub async fn watch(&self, states: mpsc::Sender<RolloutState>) -> Result<(), RolloutError> {
        todo!("slice S4")
    }

    /// Deletes `pod` with `preconditions.uid`; a pod gone already, or
    /// already replaced (409), is Ok.
    ///
    /// # Errors
    ///
    /// [`RolloutError`].
    pub async fn delete(&self, pod: &NodePod) -> Result<(), RolloutError> {
        todo!("slice S4")
    }
}

/// Whether `pod` is older than its DaemonSet's newest revision: its
/// `controller-revision-hash` label against the hash label of the
/// ControllerRevision with the highest `revision` among `revisions` that the
/// pod's owner owns (as `kubectl rollout status` reads it). A pod with no
/// such label, or no revision found, is not outdated.
pub fn outdated(pod: &Value, revisions: &[Value]) -> bool {
    todo!("slice S4")
}
