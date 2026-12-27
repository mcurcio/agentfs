//! The Kubernetes objects of a volume's own disk (docs/csi.md), pure: their
//! names, what they are made as, and what a [`HelperSeen`] is read from.
//!
//! For a volume `<id>`, in the disks' namespace:
//!
//! - its **disk claim** `agentfs-disk-<id>`, a ReadWriteOnce claim of the
//!   class's `baseStorageClass`, one for the volume's whole life;
//! - a **helper**, a StatefulSet `disk-<id>-<node>` (the node as eight
//!   hexadecimal digits of its hash) of one pod, for as long as the node has
//!   the disk. A StatefulSet, because its pod is made again after a failure,
//!   never before the old one is gone, and because a drain accepts it.
//!
//! Each carries the volume in a label and, as annotations, the node and the
//! workload's claim: names can be longer than a label's value.

use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::DRIVER_NAME;
use crate::disk::{HelperPhase, HelperSeen, NodeName, NodeSeen, Uid};

/// The label naming the volume.
pub const VOLUME_LABEL: &str = "agentfs.mcurcio.github.io/volume";
/// The label of every helper's pod: the disruption budget's selector.
pub const HELPER_LABEL: &str = "agentfs.mcurcio.github.io/helper";
/// The annotation naming a helper's node.
pub const NODE_ANNOTATION: &str = "agentfs.mcurcio.github.io/node";
/// The annotations naming the workload's claim, on the disk claim.
pub const CLAIM_NAMESPACE_ANNOTATION: &str = "agentfs.mcurcio.github.io/claim-namespace";
pub const CLAIM_NAME_ANNOTATION: &str = "agentfs.mcurcio.github.io/claim-name";
pub const CLAIM_UID_ANNOTATION: &str = "agentfs.mcurcio.github.io/claim-uid";
/// The mark on a disk claim that a volume was made on its disk: a blank
/// disk behind it is a lost volume, never a new one.
pub const MADE_ANNOTATION: &str = "agentfs.mcurcio.github.io/made";
/// The scheduler's own annotation: the node a disk is made for.
pub const SELECTED_NODE_ANNOTATION: &str = "volume.kubernetes.io/selected-node";
/// The hold on a helper's pod.
pub const HOLD: &str = "agentfs.mcurcio.github.io/disk-in-use";
/// Kubernetes' own statement that a node is off.
pub const OUT_OF_SERVICE_TAINT: &str = "node.kubernetes.io/out-of-service";
/// Where a helper's pod mounts the disk.
const MOUNT: &str = "/disk";
/// The volume's name in a helper's pod.
const VOLUME: &str = "disk";
/// How long a helper may wait for its last host.
const GRACE_SECONDS: u32 = 24 * 60 * 60;

/// The workload's claim a volume serves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimRef {
    pub namespace: String,
    pub name: String,
    pub uid: String,
}

/// What a helper's pod runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperImage {
    pub image: String,
    pub pull_policy: String,
    pub pull_secrets: Vec<String>,
}

impl HelperImage {
    /// The image, pull policy and pull secrets of `pod`'s `agentfs-csi`
    /// container: a helper runs what the controller that makes it runs.
    /// None for a pod without that container.
    pub fn of_pod(pod: &Value) -> Option<Self> {
        let spec = &pod["spec"];
        let own = spec["containers"]
            .as_array()?
            .iter()
            .find(|c| c["name"].as_str() == Some("agentfs-csi"))?;
        Some(Self {
            image: own["image"].as_str()?.to_owned(),
            pull_policy: own["imagePullPolicy"]
                .as_str()
                .unwrap_or("IfNotPresent")
                .to_owned(),
            pull_secrets: spec["imagePullSecrets"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|secret| Some(secret["name"].as_str()?.to_owned()))
                .collect(),
        })
    }
}

/// The name of a volume's disk claim.
pub fn claim_name(volume: &str) -> String {
    format!("agentfs-disk-{volume}")
}

/// The name of a volume's helper for `node`.
pub fn helper_name(volume: &str, node: &NodeName) -> String {
    format!("disk-{volume}-{}", short_hash(&node.0))
}

fn short_hash(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .take(4)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The paths of the objects in the disks' namespace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    pub namespace: String,
}

impl Paths {
    pub fn sets(&self) -> String {
        format!("/apis/apps/v1/namespaces/{}/statefulsets", self.namespace)
    }

    pub fn pods(&self) -> String {
        format!("/api/v1/namespaces/{}/pods", self.namespace)
    }

    pub fn claims(&self) -> String {
        format!(
            "/api/v1/namespaces/{}/persistentvolumeclaims",
            self.namespace
        )
    }

    pub fn claim(&self, volume: &str) -> String {
        format!("{}/{}", self.claims(), claim_name(volume))
    }
}

/// `collection` narrowed to `volume`'s objects.
pub fn of_volume(collection: &str, volume: &str) -> String {
    format!("{collection}?labelSelector={VOLUME_LABEL}%3D{volume}")
}

/// An object's name; empty when it has none.
pub fn name_of(object: &Value) -> &str {
    object["metadata"]["name"].as_str().unwrap_or_default()
}

pub fn uid_of(object: &Value) -> Uid {
    Uid(object["metadata"]["uid"]
        .as_str()
        .unwrap_or_default()
        .to_owned())
}

pub fn annotation<'a>(object: &'a Value, key: &str) -> Option<&'a str> {
    object["metadata"]["annotations"][key].as_str()
}

fn is_ending(object: &Value) -> bool {
    object["metadata"]["deletionTimestamp"].is_string()
}

/// The disk claim of `volume`: `bytes` of `class`, made for `node` the way
/// the scheduler asks for it, so that no pod is needed.
pub fn disk_claim(
    volume: &str,
    class: &str,
    bytes: u64,
    node: &NodeName,
    claim: Option<&ClaimRef>,
) -> Value {
    let mut annotations = json!({SELECTED_NODE_ANNOTATION: node.0});
    if let Some(claim) = claim {
        annotations[CLAIM_NAMESPACE_ANNOTATION] = json!(claim.namespace);
        annotations[CLAIM_NAME_ANNOTATION] = json!(claim.name);
        annotations[CLAIM_UID_ANNOTATION] = json!(claim.uid);
    }
    json!({
        "apiVersion": "v1",
        "kind": "PersistentVolumeClaim",
        "metadata": {
            "name": claim_name(volume),
            "labels": {VOLUME_LABEL: volume},
            "annotations": annotations,
        },
        "spec": {
            "accessModes": ["ReadWriteOnce"],
            "volumeMode": "Filesystem",
            "storageClassName": class,
            "resources": {"requests": {"storage": bytes.to_string()}},
        },
    })
}

/// The workload's claim a disk claim serves.
pub fn claim_served(disk_claim: &Value) -> Option<ClaimRef> {
    Some(ClaimRef {
        namespace: annotation(disk_claim, CLAIM_NAMESPACE_ANNOTATION)?.to_owned(),
        name: annotation(disk_claim, CLAIM_NAME_ANNOTATION)?.to_owned(),
        uid: annotation(disk_claim, CLAIM_UID_ANNOTATION)?.to_owned(),
    })
}

/// The helper of `volume` for `node`.
///
/// It tolerates every taint and has a node-critical priority, so that
/// nothing but the controller ends it. The scheduler places it, which keeps
/// a node's limit of attached disks. It holds no token and no capability.
pub fn helper(volume: &str, node: &NodeName, image: &HelperImage) -> Value {
    let labels = json!({VOLUME_LABEL: volume, HELPER_LABEL: "true"});
    let annotations = json!({NODE_ANNOTATION: node.0});
    let secrets: Vec<Value> = image
        .pull_secrets
        .iter()
        .map(|name| json!({"name": name}))
        .collect();
    json!({
        "apiVersion": "apps/v1",
        "kind": "StatefulSet",
        "metadata": {
            "name": helper_name(volume, node),
            "labels": labels,
            "annotations": annotations,
        },
        "spec": {
            "replicas": 1,
            "serviceName": "",
            "selector": {"matchLabels": {
                VOLUME_LABEL: volume,
                NODE_LABEL: short_hash(&node.0),
            }},
            // A new release never replaces a running helper.
            "updateStrategy": {"type": "OnDelete"},
            "template": {
                "metadata": {
                    "labels": {
                        VOLUME_LABEL: volume,
                        HELPER_LABEL: "true",
                        NODE_LABEL: short_hash(&node.0),
                    },
                    "annotations": annotations,
                    "finalizers": [HOLD],
                },
                "spec": {
                    "automountServiceAccountToken": false,
                    "enableServiceLinks": false,
                    "priorityClassName": "system-node-critical",
                    "terminationGracePeriodSeconds": GRACE_SECONDS,
                    "tolerations": [{"operator": "Exists"}],
                    "imagePullSecrets": secrets,
                    "affinity": {"nodeAffinity": {
                        "requiredDuringSchedulingIgnoredDuringExecution": {
                            "nodeSelectorTerms": [{"matchFields": [{
                                "key": "metadata.name",
                                "operator": "In",
                                "values": [node.0],
                            }]}],
                        },
                    }},
                    "securityContext": {
                        "seccompProfile": {"type": "RuntimeDefault"},
                    },
                    "containers": [{
                        "name": "helper",
                        "image": image.image,
                        "imagePullPolicy": image.pull_policy,
                        "command": ["/usr/local/bin/agentfs-csi", "helper", MOUNT],
                        "resources": {
                            "requests": {"cpu": "1m", "memory": "16Mi"},
                            "limits": {"memory": "64Mi"},
                        },
                        "securityContext": {
                            "runAsUser": 0,
                            "allowPrivilegeEscalation": false,
                            "readOnlyRootFilesystem": true,
                            "capabilities": {"drop": ["ALL"]},
                        },
                        "volumeMounts": [{"name": VOLUME, "mountPath": MOUNT}],
                    }],
                    "volumes": [{
                        "name": VOLUME,
                        "persistentVolumeClaim": {"claimName": claim_name(volume)},
                    }],
                },
            },
        },
    })
}

/// The label telling one node's helper from another's of the same volume.
const NODE_LABEL: &str = "agentfs.mcurcio.github.io/node-hash";

/// What a node object says of the node; none is a node that is gone.
pub fn node_seen(node: Option<&Value>) -> NodeSeen {
    let Some(node) = node else {
        return NodeSeen::Gone;
    };
    let conditions = node["status"]["conditions"].as_array();
    let ready = conditions.into_iter().flatten().any(|condition| {
        condition["type"].as_str() == Some("Ready") && condition["status"].as_str() == Some("True")
    });
    if ready {
        return NodeSeen::Ready;
    }
    let taints = node["spec"]["taints"].as_array();
    NodeSeen::NotReady {
        out_of_service: taints
            .into_iter()
            .flatten()
            .any(|taint| taint["key"].as_str() == Some(OUT_OF_SERVICE_TAINT)),
    }
}

/// A helper's objects as read: its StatefulSet, its pod, or both.
#[derive(Debug, Clone, PartialEq)]
pub struct HelperObjects {
    pub node: NodeName,
    pub set: Option<Value>,
    pub pod: Option<Value>,
}

impl HelperObjects {
    /// The helpers among a volume's StatefulSets and pods, one a node.
    pub fn read(sets: Vec<Value>, pods: Vec<Value>) -> Vec<Self> {
        let mut helpers: Vec<Self> = Vec::new();
        let mut add = |object: Value, is_set: bool| {
            let Some(node) = annotation(&object, NODE_ANNOTATION) else {
                return;
            };
            let node = NodeName(node.to_owned());
            let at = helpers
                .iter()
                .position(|h| h.node == node)
                .unwrap_or_else(|| {
                    helpers.push(Self {
                        node,
                        set: None,
                        pod: None,
                    });
                    helpers.len() - 1
                });
            if is_set {
                helpers[at].set = Some(object);
            } else {
                helpers[at].pod = Some(object);
            }
        };
        for set in sets {
            add(set, true);
        }
        for pod in pods {
            add(pod, false);
        }
        helpers
    }

    /// Its uid: its StatefulSet's, or its pod's when only that is left.
    pub fn uid(&self) -> Uid {
        self.set
            .as_ref()
            .or(self.pod.as_ref())
            .map_or(Uid(String::new()), uid_of)
    }

    /// Whether its pod still has the hold.
    pub fn is_held(&self) -> bool {
        self.pod.as_ref().is_some_and(has_hold)
    }

    fn phase(&self) -> HelperPhase {
        let live = match (&self.set, &self.pod) {
            (Some(set), _) => !is_ending(set),
            // Nobody will end a pod left without its StatefulSet.
            (None, Some(pod)) => !is_ending(pod),
            (None, None) => false,
        };
        let held = self.is_held();
        match &self.pod {
            Some(pod) if live && !is_ending(pod) && is_ready(pod) => HelperPhase::Open,
            // A pod that is ending beside a live StatefulSet is a fresh
            // mount on its way.
            _ if live => HelperPhase::Opening,
            Some(pod) if has_ended(pod) => HelperPhase::Ended { held },
            Some(_) => HelperPhase::Closing { held },
            None => HelperPhase::Ended { held: false },
        }
    }

    /// What it shows, with what its node is.
    pub fn seen(&self, node_seen: NodeSeen) -> HelperSeen {
        HelperSeen {
            node: self.node.clone(),
            uid: self.uid(),
            phase: self.phase(),
            node_seen,
            placed: self.is_placed(),
        }
    }

    /// Whether its pod is on the node, or may still get there: the
    /// scheduler leaves a pod alone only once it is being deleted.
    fn is_placed(&self) -> bool {
        self.pod
            .as_ref()
            .is_none_or(|pod| pod["spec"]["nodeName"].is_string() || !is_ending(pod))
    }
}

pub fn has_hold(pod: &Value) -> bool {
    finalizers(pod).any(|f| f == HOLD)
}

/// The pod without the hold, every other finalizer kept.
pub fn without_hold(pod: &Value) -> Value {
    let kept: Vec<&str> = finalizers(pod).filter(|f| *f != HOLD).collect();
    let mut lifted = pod.clone();
    lifted["metadata"]["finalizers"] = json!(kept);
    lifted
}

fn finalizers(pod: &Value) -> impl Iterator<Item = &str> {
    pod["metadata"]["finalizers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

pub fn is_ready(pod: &Value) -> bool {
    pod["status"]["conditions"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|c| c["type"].as_str() == Some("Ready") && c["status"].as_str() == Some("True"))
}

/// Whether a pod that is being deleted runs nothing any more: the kubelet
/// says so of each of its containers, or it never reached a node.
pub fn has_ended(pod: &Value) -> bool {
    if !is_ending(pod) {
        return false;
    }
    if !pod["spec"]["nodeName"].is_string() {
        return true;
    }
    if matches!(
        pod["status"]["phase"].as_str(),
        Some("Succeeded" | "Failed")
    ) {
        return true;
    }
    pod["status"]["containerStatuses"]
        .as_array()
        .is_some_and(|all| {
            !all.is_empty() && all.iter().all(|c| c["state"]["terminated"].is_object())
        })
}

/// A warning on the workload's claim. Its name says what it is about, so the
/// same news is one event, counted, not a list of them.
pub fn event(claim: &ClaimRef, reason: &str, about: &str, message: &str, now: &str) -> Value {
    json!({
        "apiVersion": "v1",
        "kind": "Event",
        "metadata": {
            "name": format!("{}.agentfs-{}", claim.name, short_hash(&format!("{reason} {about}"))),
            "namespace": claim.namespace,
        },
        "involvedObject": {
            "apiVersion": "v1",
            "kind": "PersistentVolumeClaim",
            "namespace": claim.namespace,
            "name": claim.name,
            "uid": claim.uid,
        },
        "type": "Warning",
        "reason": reason,
        "message": message,
        "source": {"component": DRIVER_NAME},
        "firstTimestamp": now,
        "lastTimestamp": now,
        "count": 1,
    })
}

/// `found`, the same event told earlier, told again now.
pub fn event_again(found: &Value, message: &str, now: &str) -> Value {
    let mut again = found.clone();
    again["count"] = json!(found["count"].as_u64().unwrap_or(0) + 1);
    again["lastTimestamp"] = json!(now);
    again["message"] = json!(message);
    again
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_helper_runs_the_controllers_own_image() {
        let pod = json!({"spec": {
            "imagePullSecrets": [{"name": "registry"}],
            "containers": [
                {"name": "csi-attacher", "image": "attacher:1"},
                {"name": "agentfs-csi", "image": "agentfs:2", "imagePullPolicy": "Always"},
            ],
        }});
        let image = HelperImage::of_pod(&pod).unwrap();
        assert_eq!(image.image, "agentfs:2");
        assert_eq!(image.pull_policy, "Always");
        assert_eq!(image.pull_secrets, ["registry"]);
        assert!(HelperImage::of_pod(&json!({"spec": {}})).is_none());
    }

    const ID: &str = "0f8fad5b-d9cb-469f-a165-70867728950e";

    fn node(name: &str) -> NodeName {
        NodeName(name.into())
    }

    fn image() -> HelperImage {
        HelperImage {
            image: "example/agentfs:1".into(),
            pull_policy: "IfNotPresent".into(),
            pull_secrets: vec!["registry".into()],
        }
    }

    /// A pod of `set`, as its controller makes it, with `status`.
    fn pod_of(set: &Value, on: Option<&str>, status: Value) -> Value {
        let mut pod = json!({
            "metadata": set["spec"]["template"]["metadata"],
            "spec": set["spec"]["template"]["spec"],
            "status": status,
        });
        pod["metadata"]["uid"] = json!("pod-uid");
        if let Some(on) = on {
            pod["spec"]["nodeName"] = json!(on);
        }
        pod
    }

    fn ready() -> Value {
        json!({"phase": "Running", "conditions": [{"type": "Ready", "status": "True"}]})
    }

    fn ending(mut object: Value) -> Value {
        object["metadata"]["deletionTimestamp"] = json!("2030-01-01T00:00:00Z");
        object
    }

    fn set() -> Value {
        let mut set = helper(ID, &node("a"), &image());
        set["metadata"]["uid"] = json!("set-uid");
        set
    }

    fn seen(set: Option<Value>, pod: Option<Value>) -> HelperSeen {
        let read = HelperObjects::read(set.into_iter().collect(), pod.into_iter().collect());
        assert_eq!(read.len(), 1);
        read[0].seen(NodeSeen::Ready)
    }

    /// A StatefulSet's pods carry its name and a revision in a label.
    #[test]
    fn a_helpers_name_fits_its_labels() {
        let longest = "n".repeat(253);
        let name = helper_name(ID, &node(&longest));
        assert!(name.len() + 11 <= 63, "{name}");
        assert_ne!(helper_name(ID, &node("a")), helper_name(ID, &node("b")));
    }

    #[test]
    fn a_helpers_phase_follows_its_set_and_its_pod() {
        let set = set();
        let running = pod_of(&set, Some("a"), ready());
        let starting = pod_of(&set, Some("a"), json!({"phase": "Pending"}));
        let done = pod_of(
            &set,
            Some("a"),
            json!({"phase": "Running", "containerStatuses": [{"state": {"terminated": {}}}]}),
        );
        let phase =
            |set: Option<&Value>, pod: Option<&Value>| seen(set.cloned(), pod.cloned()).phase;
        let going = ending(set.clone());
        assert_eq!(phase(Some(&set), None), HelperPhase::Opening);
        assert_eq!(phase(Some(&set), Some(&starting)), HelperPhase::Opening);
        assert_eq!(phase(Some(&set), Some(&running)), HelperPhase::Open);
        // A fresh mount: the pod goes, its set stays.
        assert_eq!(
            phase(Some(&set), Some(&ending(running.clone()))),
            HelperPhase::Opening
        );
        // The set is told first; its pod may still say it is ready.
        for pod in [running.clone(), ending(running.clone())] {
            assert_eq!(
                phase(Some(&going), Some(&pod)),
                HelperPhase::Closing { held: true }
            );
        }
        assert_eq!(
            phase(Some(&going), Some(&ending(done.clone()))),
            HelperPhase::Ended { held: true }
        );
        assert_eq!(
            phase(Some(&going), Some(&without_hold(&ending(done)))),
            HelperPhase::Ended { held: false }
        );
        assert_eq!(
            phase(Some(&going), None),
            HelperPhase::Ended { held: false }
        );
        // Nobody else ends a pod its set left behind.
        assert_eq!(phase(None, Some(&running)), HelperPhase::Open);
        assert_eq!(seen(None, Some(running)).uid, Uid("pod-uid".into()));
    }

    #[test]
    fn only_a_deleted_pod_without_a_node_never_reached_one() {
        let set = ending(set());
        let waiting = pod_of(&set, None, json!({"phase": "Pending"}));
        assert!(seen(Some(set.clone()), Some(waiting.clone())).placed);
        let left = seen(Some(set.clone()), Some(ending(waiting)));
        assert!(!left.placed);
        assert_eq!(left.phase, HelperPhase::Ended { held: true });
        assert!(seen(Some(set), None).placed);
    }

    #[test]
    fn the_hold_is_lifted_alone() {
        let mut pod = pod_of(&set(), Some("a"), ready());
        assert!(has_hold(&pod));
        pod["metadata"]["finalizers"] = json!(["example/other", HOLD]);
        let lifted = without_hold(&pod);
        assert!(!has_hold(&lifted));
        assert_eq!(lifted["metadata"]["finalizers"], json!(["example/other"]));
    }

    #[test]
    fn a_node_is_what_its_object_says() {
        let of = |status: &str, taint: &str| {
            node_seen(Some(&json!({
                "spec": {"taints": [{"key": taint, "effect": "NoExecute"}]},
                "status": {"conditions": [
                    {"type": "DiskPressure", "status": "True"},
                    {"type": "Ready", "status": status},
                ]},
            })))
        };
        assert_eq!(node_seen(None), NodeSeen::Gone);
        assert_eq!(of("True", OUT_OF_SERVICE_TAINT), NodeSeen::Ready);
        for status in ["False", "Unknown"] {
            assert_eq!(
                of(status, OUT_OF_SERVICE_TAINT),
                NodeSeen::NotReady {
                    out_of_service: true
                }
            );
            assert_eq!(
                of(status, "node.kubernetes.io/unreachable"),
                NodeSeen::NotReady {
                    out_of_service: false
                }
            );
        }
    }

    #[test]
    fn a_disk_claim_names_the_claim_it_serves() {
        let claim = ClaimRef {
            namespace: "apps".into(),
            name: "data".into(),
            uid: "u".into(),
        };
        let made = disk_claim(ID, "fast", 1 << 30, &node("a"), Some(&claim));
        assert_eq!(claim_served(&made), Some(claim));
        assert_eq!(annotation(&made, SELECTED_NODE_ANNOTATION), Some("a"));
        assert_eq!(annotation(&made, MADE_ANNOTATION), None);
        let unnamed = disk_claim(ID, "fast", 1, &node("a"), None);
        assert_eq!(claim_served(&unnamed), None);
    }
}
