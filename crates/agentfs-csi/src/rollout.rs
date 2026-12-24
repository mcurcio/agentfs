//! The node's two agentfs pods as the Kubernetes API shows them
//! (docs/csi.md): [`NodeRollout`]
//! watches this node's pods of the namespace, the driver's two DaemonSets
//! (whether the hosts DaemonSet's controller has taken its newest
//! template) and their ControllerRevisions, and sends a
//! [`crate::node_switch::RolloutState`] at its start and at every change;
//! it deletes the node's hosts pod and the plugin's own pod with a uid
//! precondition. Its RBAC is a Role in the driver's namespace, and an
//! admission policy lets the node plugin's account delete only the two
//! agentfs pods on its own node (the node its pod-bound token names).

use std::collections::BTreeMap;

use serde_json::Value;
use tokio::sync::mpsc;
use tokio_stream::StreamExt as _;

use crate::node_switch::{NodePod, PodUid, RolloutState};
use agentfs_kube::{Kube, KubeError, WatchEvent};

/// The DaemonSet of the node plugin, and its pods' `app.kubernetes.io/name`.
pub const PLUGIN_DAEMONSET: &str = "agentfs-csi-node";
/// The DaemonSet of the hosts pod, and its pods' `app.kubernetes.io/name`.
pub const HOSTS_DAEMONSET: &str = "agentfs-csi-hosts";
/// The container of the plugin's pod that runs agentfs-csi; the hosts
/// pod's is named [`HOSTS_DAEMONSET`].
pub const PLUGIN_CONTAINER: &str = "agentfs-csi";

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

    /// This node's pods of the namespace.
    fn pods(&self) -> String {
        format!(
            "/api/v1/namespaces/{}/pods?fieldSelector=spec.nodeName%3D{}",
            self.namespace, self.node
        )
    }

    /// The namespace's DaemonSets.
    fn daemonsets(&self) -> String {
        format!("/apis/apps/v1/namespaces/{}/daemonsets", self.namespace)
    }

    /// The namespace's ControllerRevisions.
    fn revisions(&self) -> String {
        format!(
            "/apis/apps/v1/namespaces/{}/controllerrevisions",
            self.namespace
        )
    }

    /// Lists, then watches from the lists' resource versions, and sends
    /// one state now and one for every change of either DaemonSet's newest
    /// revision, of the hosts DaemonSet's pending template, or of the
    /// node's two pods; a watch the server ends is
    /// resumed from its resource version, and a version the server no
    /// longer holds is listed again. Returns when `states` is closed.
    ///
    /// # Errors
    ///
    /// [`RolloutError`]; the caller starts it again on a backoff, as the
    /// eviction watch is (`crate::evict`).
    pub async fn watch(&self, states: mpsc::Sender<RolloutState>) -> Result<(), RolloutError> {
        let (pods_path, revisions_path, sets_path) =
            (self.pods(), self.revisions(), self.daemonsets());
        let mut sent: Option<RolloutState> = None;
        loop {
            let (pods, mut pods_at) = self.kube.list(&pods_path).await.map_err(error)?;
            let (revisions, mut revisions_at) =
                self.kube.list(&revisions_path).await.map_err(error)?;
            let (sets, mut sets_at) = self.kube.list(&sets_path).await.map_err(error)?;
            let mut pods = by_uid(pods);
            let mut revisions = by_uid(revisions);
            let mut sets = by_uid(sets);
            loop {
                let state = state_of(
                    &pods.values().cloned().collect::<Vec<_>>(),
                    &revisions.values().cloned().collect::<Vec<_>>(),
                    &sets.values().cloned().collect::<Vec<_>>(),
                    &self.plugin_pod,
                );
                if let Some(state) = state
                    && sent.as_ref() != Some(&state)
                {
                    if states.send(state.clone()).await.is_err() {
                        return Ok(());
                    }
                    sent = Some(state);
                }
                let (pod_events, revision_events, set_events) = tokio::join!(
                    self.kube.watch(&pods_path, &pods_at),
                    self.kube.watch(&revisions_path, &revisions_at),
                    self.kube.watch(&sets_path, &sets_at)
                );
                let mut pod_events = Box::pin(pod_events.map_err(error)?);
                let mut revision_events = Box::pin(revision_events.map_err(error)?);
                let mut set_events = Box::pin(set_events.map_err(error)?);
                let mut on = true;
                while let Some(event) = pod_events.next().await {
                    on &= follow(&mut pods, &mut pods_at, event);
                }
                while let Some(event) = revision_events.next().await {
                    on &= follow(&mut revisions, &mut revisions_at, event);
                }
                while let Some(event) = set_events.next().await {
                    on &= follow(&mut sets, &mut sets_at, event);
                }
                if !on {
                    break;
                }
            }
        }
    }

    /// Deletes `pod` with `preconditions.uid`; a pod gone already, or
    /// already replaced (409), is Ok.
    ///
    /// # Errors
    ///
    /// [`RolloutError`].
    pub async fn delete(&self, pod: &NodePod) -> Result<(), RolloutError> {
        let path = format!("/api/v1/namespaces/{}/pods/{}", self.namespace, pod.name);
        self.kube
            .delete(&path, &pod.uid.0)
            .await
            .map(|_| ())
            .map_err(error)
    }
}

/// A call's failure, as the switch takes it: refused by RBAC, the
/// admission policy or the request itself is `Forbidden`; anything the
/// server may answer otherwise later is `Unavailable`.
fn error(e: KubeError) -> RolloutError {
    match e {
        KubeError::Refused { status, .. } if status < 500 && status != 429 => {
            RolloutError::Forbidden(e.to_string())
        }
        _ => RolloutError::Unavailable(e.to_string()),
    }
}

/// Objects by their uid.
fn by_uid(items: Vec<Value>) -> BTreeMap<String, Value> {
    items
        .into_iter()
        .filter_map(|item| Some((str_at(&item, &["metadata", "uid"])?.to_owned(), item)))
        .collect()
}

/// One watch event followed: `objects` and the version `at` to watch from,
/// as the event leaves them. False when the watch is to list again.
fn follow(
    objects: &mut BTreeMap<String, Value>,
    at: &mut String,
    event: Result<WatchEvent, KubeError>,
) -> bool {
    let object = match event {
        Ok(WatchEvent::Added(object) | WatchEvent::Modified(object)) => {
            if let Some(uid) = str_at(&object, &["metadata", "uid"]) {
                objects.insert(uid.to_owned(), object.clone());
            }
            object
        }
        Ok(WatchEvent::Deleted(object)) => {
            if let Some(uid) = str_at(&object, &["metadata", "uid"]) {
                objects.remove(uid);
            }
            object
        }
        Ok(WatchEvent::Gone) => return false,
        Err(e) => {
            eprintln!("the watch of this node's agentfs pods: {e}; listing again");
            return false;
        }
    };
    if let Some(version) = str_at(&object, &["metadata", "resourceVersion"]) {
        version.clone_into(at);
    }
    true
}

/// The string at `path` in `value`.
fn str_at<'a>(value: &'a Value, path: &[&str]) -> Option<&'a str> {
    path.iter().try_fold(value, |v, key| v.get(key))?.as_str()
}

/// The uid of the object that controls `object` (its DaemonSet).
fn controller(object: &Value) -> Option<&str> {
    object
        .get("metadata")?
        .get("ownerReferences")?
        .as_array()?
        .iter()
        .find(|owner| owner.get("controller").and_then(Value::as_bool) == Some(true))
        .and_then(|owner| owner.get("uid")?.as_str())
}

/// Whether `object` is being deleted.
fn deleting(object: &Value) -> bool {
    object
        .get("metadata")
        .and_then(|m| m.get("deletionTimestamp"))
        .is_some_and(|t| !t.is_null())
}

/// The node's two agentfs pods among `pods` (this node's), judged against
/// `revisions`: the plugin's own pod by its name `plugin_pod`, and the
/// hosts pod by its `app.kubernetes.io/name`, one not being deleted; and
/// whether the hosts DaemonSet among `daemonsets` has a template pending
/// ([`pending`]). None while the plugin's own pod is not listed.
pub fn state_of(
    pods: &[Value],
    revisions: &[Value],
    daemonsets: &[Value],
    plugin_pod: &str,
) -> Option<RolloutState> {
    let node_pod = |pod: &Value, container: &str| {
        Some(NodePod {
            name: str_at(pod, &["metadata", "name"])?.to_owned(),
            uid: PodUid(str_at(pod, &["metadata", "uid"])?.to_owned()),
            outdated: outdated(pod, revisions),
            image: image_of(pod, container),
        })
    };
    let plugin = pods
        .iter()
        .find(|pod| str_at(pod, &["metadata", "name"]) == Some(plugin_pod))
        .and_then(|pod| node_pod(pod, PLUGIN_CONTAINER))?;
    let hosts = pods
        .iter()
        .filter(|pod| {
            str_at(pod, &["metadata", "labels", "app.kubernetes.io/name"]) == Some(HOSTS_DAEMONSET)
                && !deleting(pod)
        })
        .find_map(|pod| node_pod(pod, HOSTS_DAEMONSET));
    let hosts_pending = daemonsets
        .iter()
        .filter(|set| str_at(set, &["metadata", "name"]) == Some(HOSTS_DAEMONSET))
        .any(pending);
    Some(RolloutState {
        plugin,
        hosts,
        hosts_pending,
    })
}

/// The image `pod`'s container `container` names in its spec.
fn image_of(pod: &Value, container: &str) -> Option<String> {
    pod.get("spec")?
        .get("containers")?
        .as_array()?
        .iter()
        .find(|c| c.get("name").and_then(Value::as_str) == Some(container))?
        .get("image")?
        .as_str()
        .map(str::to_owned)
}

/// Whether `daemonset`'s controller has not yet taken its newest template:
/// its `metadata.generation` above its `status.observedGeneration` (none
/// observed yet counts as below). The controller writes the template's
/// ControllerRevision before it records the generation as observed, so a
/// DaemonSet not pending has its newest revision listed.
pub fn pending(daemonset: &Value) -> bool {
    let at = |path: &[&str]| {
        path.iter()
            .try_fold(daemonset, |v, key| v.get(key))
            .and_then(Value::as_i64)
    };
    match at(&["metadata", "generation"]) {
        Some(generation) => {
            at(&["status", "observedGeneration"]).is_none_or(|seen| seen < generation)
        }
        None => false,
    }
}

/// Whether `pod` is older than its DaemonSet's newest revision: its
/// `controller-revision-hash` label against the hash label of the
/// ControllerRevision with the highest `revision` among `revisions` that the
/// pod's owner owns (as `kubectl rollout status` reads it). A pod with no
/// such label, or no revision found, is not outdated.
pub fn outdated(pod: &Value, revisions: &[Value]) -> bool {
    const HASH: &[&str] = &["metadata", "labels", "controller-revision-hash"];
    let (Some(owner), Some(hash)) = (controller(pod), str_at(pod, HASH)) else {
        return false;
    };
    revisions
        .iter()
        .filter(|revision| controller(revision) == Some(owner))
        .max_by_key(|revision| revision.get("revision").and_then(Value::as_i64))
        .and_then(|newest| str_at(newest, HASH))
        .is_some_and(|newest| newest != hash)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn revision(owner: &str, n: i64, hash: &str) -> Value {
        json!({
            "metadata": {
                "name": format!("ds-{hash}"),
                "uid": format!("r-{hash}"),
                "labels": {"controller-revision-hash": hash},
                "ownerReferences": [{"uid": owner, "controller": true}],
            },
            "revision": n,
        })
    }

    fn pod(name: &str, app: &str, owner: &str, hash: &str) -> Value {
        json!({
            "metadata": {
                "name": name,
                "uid": format!("u-{name}"),
                "labels": {"app.kubernetes.io/name": app, "controller-revision-hash": hash},
                "ownerReferences": [{"uid": owner, "controller": true}],
            },
        })
    }

    /// A pod is outdated against its own DaemonSet's highest revision, in
    /// whatever order the revisions are listed.
    ///
    /// Mutation: the first revision taken, not the highest → red.
    #[test]
    fn outdated_reads_the_highest_revision_of_its_owner() {
        let revisions = [
            revision("ds-a", 1, "one"),
            revision("ds-a", 3, "three"),
            revision("ds-a", 2, "two"),
            revision("ds-b", 9, "other"),
        ];
        assert!(outdated(&pod("p", "x", "ds-a", "one"), &revisions));
        assert!(outdated(&pod("p", "x", "ds-a", "two"), &revisions));
        assert!(!outdated(&pod("p", "x", "ds-a", "three"), &revisions));
        assert!(
            !outdated(&pod("p", "x", "ds-c", "one"), &revisions),
            "no revision"
        );
        assert!(!outdated(&json!({"metadata": {}}), &revisions), "no label");
    }

    /// The plugin's pod by its name, the hosts pod by its label, one being
    /// deleted skipped; none until the plugin's own pod is listed.
    #[test]
    fn the_state_names_the_two_pods() {
        let revisions = [revision("ds-n", 2, "n2"), revision("ds-h", 4, "h4")];
        let mut gone = pod("hosts-old", HOSTS_DAEMONSET, "ds-h", "h3");
        gone["metadata"]["deletionTimestamp"] = json!("2026-12-10T00:00:00Z");
        let mut plugin = pod("plugin-x", PLUGIN_DAEMONSET, "ds-n", "n2");
        plugin["spec"] = json!({"containers": [
            {"name": "csi-provisioner", "image": "registry.k8s.io/p:1"},
            {"name": PLUGIN_CONTAINER, "image": "agentfs:2"},
        ]});
        let pods = [plugin, gone, pod("hosts-y", HOSTS_DAEMONSET, "ds-h", "h3")];
        let state = state_of(&pods, &revisions, &[], "plugin-x").unwrap();
        assert_eq!(state.plugin.name, "plugin-x");
        assert_eq!(state.plugin.image.as_deref(), Some("agentfs:2"));
        assert_eq!(state.plugin.uid, PodUid("u-plugin-x".into()));
        assert!(!state.plugin.outdated);
        let hosts = state.hosts.unwrap();
        assert_eq!(hosts.name, "hosts-y");
        assert!(hosts.outdated);
        assert_eq!(hosts.image, None, "no container listed");
        assert!(!state.hosts_pending, "no DaemonSet listed");
        assert_eq!(state_of(&pods, &revisions, &[], "plugin-z"), None);
        assert_eq!(
            state_of(&pods[..1], &revisions, &[], "plugin-x")
                .unwrap()
                .hosts,
            None
        );
    }

    fn daemonset(name: &str, generation: i64, observed: Option<i64>) -> Value {
        let mut set = json!({
            "metadata": {"name": name, "uid": format!("d-{name}"), "generation": generation},
            "status": {},
        });
        if let Some(observed) = observed {
            set["status"]["observedGeneration"] = json!(observed);
        }
        set
    }

    /// The hosts DaemonSet's template is pending while its generation is
    /// above the one its controller observed; the plugin's DaemonSet
    /// pending is not the hosts'.
    ///
    /// Mutation: `pending` always false → red.
    #[test]
    fn the_hosts_template_is_pending_until_its_controller_takes_it() {
        let pods = [pod("plugin-x", PLUGIN_DAEMONSET, "ds-n", "n2")];
        let pending_of = |sets: &[Value]| {
            state_of(&pods, &[], sets, "plugin-x")
                .unwrap()
                .hosts_pending
        };
        assert!(pending_of(&[daemonset(HOSTS_DAEMONSET, 3, Some(2))]));
        assert!(pending_of(&[daemonset(HOSTS_DAEMONSET, 1, None)]));
        assert!(!pending_of(&[daemonset(HOSTS_DAEMONSET, 3, Some(3))]));
        assert!(!pending_of(&[
            daemonset(PLUGIN_DAEMONSET, 5, Some(4)),
            daemonset(HOSTS_DAEMONSET, 2, Some(2)),
        ]));
    }

    /// Events change the objects; a gone version or a failure lists again.
    #[test]
    fn events_follow_the_objects() {
        let mut objects = BTreeMap::new();
        let mut at = "1".to_owned();
        let mut p = pod("a", HOSTS_DAEMONSET, "o", "h");
        p["metadata"]["resourceVersion"] = json!("5");
        assert!(follow(
            &mut objects,
            &mut at,
            Ok(WatchEvent::Added(p.clone()))
        ));
        assert_eq!((objects.len(), at.as_str()), (1, "5"));
        assert!(follow(&mut objects, &mut at, Ok(WatchEvent::Deleted(p))));
        assert!(objects.is_empty());
        assert!(!follow(&mut objects, &mut at, Ok(WatchEvent::Gone)));
        assert!(!follow(
            &mut objects,
            &mut at,
            Err(KubeError::Unreached("down".into()))
        ));
        let forbidden = KubeError::Refused {
            what: "x".into(),
            status: 403,
            message: String::new(),
        };
        assert!(matches!(error(forbidden), RolloutError::Forbidden(_)));
        assert!(matches!(
            error(KubeError::Unreached("x".into())),
            RolloutError::Unavailable(_)
        ));
    }
}
