//! Tests only: a Kubernetes cluster in memory, as far as volumes' own disks
//! need one: objects by path, finalizers and graceful deletes, a StatefulSet
//! controller, and each node's kubelet, all of which act at once.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::sync::watch;

use crate::disk_objects::{NODE_ANNOTATION, OUT_OF_SERVICE_TAINT, annotation, without_hold};
use crate::kube::{Api, Deleted, KubeError, Made};

#[derive(Debug, Default)]
struct State {
    /// Objects by path.
    objects: BTreeMap<String, Value>,
    version: u64,
    /// Nodes where a host keeps the disk's helper from ending.
    hosts: BTreeSet<String>,
    silent: BTreeSet<String>,
    unplaced: bool,
}

#[derive(Debug)]
pub struct FakeCluster {
    namespace: String,
    state: Mutex<State>,
    changes: watch::Sender<u64>,
}

fn refused(status: u16) -> KubeError {
    KubeError::Refused {
        what: "the fake cluster".into(),
        status,
        message: String::new(),
    }
}

impl State {
    fn put(&mut self, path: String, mut object: Value) {
        self.version += 1;
        object["metadata"]["resourceVersion"] = json!(self.version.to_string());
        self.objects.insert(path, object);
    }

    /// Removes the object, or marks it as being deleted while something
    /// keeps it.
    fn delete(&mut self, path: &str) {
        let Some(object) = self.objects.get(path).cloned() else {
            return;
        };
        let kept = object["metadata"]["finalizers"]
            .as_array()
            .is_some_and(|f| !f.is_empty());
        let runs = object["spec"]["nodeName"].is_string() && !ended(&object);
        self.version += 1;
        if !kept && !runs {
            self.objects.remove(path);
        } else if !object["metadata"]["deletionTimestamp"].is_string() {
            let mut ending = object;
            ending["metadata"]["deletionTimestamp"] = json!("2030-01-01T00:00:00Z");
            self.put(path.to_owned(), ending);
        }
    }

    /// Runs the cluster's controllers until nothing changes.
    fn settle(&mut self, namespace: &str) {
        loop {
            let before = self.version;
            self.run_sets(namespace);
            self.run_kubelets(namespace);
            if self.version == before {
                return;
            }
        }
    }

    fn run_sets(&mut self, namespace: &str) {
        let sets = format!("/apis/apps/v1/namespaces/{namespace}/statefulsets/");
        let found: Vec<(String, Value)> = self
            .objects
            .range(sets.clone()..)
            .take_while(|(path, _)| path.starts_with(&sets))
            .map(|(path, set)| (path.clone(), set.clone()))
            .collect();
        for (path, set) in found {
            let name = format!("{}-0", path.trim_start_matches(&sets));
            let pod_path = format!("/api/v1/namespaces/{namespace}/pods/{name}");
            let ending = set["metadata"]["deletionTimestamp"].is_string();
            match self.objects.get(&pod_path) {
                None if ending => {
                    self.version += 1;
                    self.objects.remove(&path);
                }
                None => {
                    let mut pod = json!({
                        "metadata": set["spec"]["template"]["metadata"],
                        "spec": set["spec"]["template"]["spec"],
                        "status": {"phase": "Pending"},
                    });
                    pod["metadata"]["name"] = json!(name);
                    pod["metadata"]["uid"] = json!(format!("pod-{}", self.version));
                    self.put(pod_path, pod);
                }
                Some(pod) if ending && !pod["metadata"]["deletionTimestamp"].is_string() => {
                    self.delete(&pod_path);
                }
                Some(_) => {}
            }
        }
    }

    fn run_kubelets(&mut self, namespace: &str) {
        let pods = format!("/api/v1/namespaces/{namespace}/pods/");
        let found: Vec<(String, Value)> = self
            .objects
            .range(pods.clone()..)
            .take_while(|(path, _)| path.starts_with(&pods))
            .map(|(path, pod)| (path.clone(), pod.clone()))
            .collect();
        for (path, mut pod) in found {
            let node = annotation(&pod, NODE_ANNOTATION)
                .unwrap_or_default()
                .to_owned();
            let ending = pod["metadata"]["deletionTimestamp"].is_string();
            let lifted = pod["metadata"]["finalizers"]
                .as_array()
                .is_none_or(Vec::is_empty);
            if !pod["spec"]["nodeName"].is_string() {
                if ending && lifted {
                    self.version += 1;
                    self.objects.remove(&path);
                } else if !ending && !self.unplaced {
                    pod["spec"]["nodeName"] = json!(node);
                    self.put(path, pod);
                }
                continue;
            }
            if self.silent.contains(&node) {
                // Kubernetes removes the pods of a node said to be off.
                if ending && lifted {
                    self.version += 1;
                    self.objects.remove(&path);
                }
                continue;
            }
            if ending && ended(&pod) {
                if lifted {
                    self.version += 1;
                    self.objects.remove(&path);
                }
            } else if ending && !self.hosts.contains(&node) {
                pod["status"] = json!({"phase": "Succeeded"});
                self.put(path, pod);
            } else if !ending && pod["status"]["phase"] == "Pending" {
                pod["status"] = json!({
                    "phase": "Running",
                    "conditions": [{"type": "Ready", "status": "True"}],
                });
                self.put(path, pod);
            }
        }
    }
}

fn ended(pod: &Value) -> bool {
    pod["status"]["phase"] == "Succeeded"
}

impl FakeCluster {
    /// A cluster whose disks are in `namespace`.
    pub fn new(namespace: &str) -> Arc<Self> {
        Arc::new(Self {
            namespace: namespace.to_owned(),
            state: Mutex::default(),
            changes: watch::Sender::new(0),
        })
    }

    fn change<T>(&self, act: impl FnOnce(&mut State) -> T) -> T {
        let mut state = self.state.lock().unwrap();
        let answer = act(&mut state);
        state.settle(&self.namespace);
        self.changes.send_replace(state.version);
        answer
    }

    /// Puts `object` in `collection` as it is.
    pub fn put(&self, collection: &str, mut object: Value) {
        let path = format!(
            "{collection}/{}",
            object["metadata"]["name"].as_str().unwrap()
        );
        if !object["metadata"]["uid"].is_string() {
            object["metadata"]["uid"] = json!(format!("uid of {path}"));
        }
        self.change(|state| state.put(path, object));
    }

    pub fn at(&self, path: &str) -> Option<Value> {
        self.state.lock().unwrap().objects.get(path).cloned()
    }

    pub fn all(&self, collection: &str) -> Vec<Value> {
        let within = format!("{collection}/");
        let state = self.state.lock().unwrap();
        state
            .objects
            .iter()
            .filter(|(path, _)| {
                path.strip_prefix(&within)
                    .is_some_and(|name| !name.contains('/'))
            })
            .map(|(_, object)| object.clone())
            .collect()
    }

    pub fn add_node(&self, name: &str) {
        self.set_node(name, "True", json!([]));
    }

    fn set_node(&self, name: &str, ready: &str, taints: Value) {
        self.put(
            "/api/v1/nodes",
            json!({
                "metadata": {"name": name},
                "spec": {"taints": taints},
                "status": {"conditions": [{"type": "Ready", "status": ready}]},
            }),
        );
    }

    /// The node stops answering; `off` also says that it is off.
    pub fn silence(&self, name: &str, off: bool) {
        self.state.lock().unwrap().silent.insert(name.to_owned());
        let taints = if off {
            json!([{"key": OUT_OF_SERVICE_TAINT}])
        } else {
            json!([])
        };
        self.set_node(name, "Unknown", taints);
    }

    /// Whether a host on `node` keeps the helper from ending.
    pub fn keep_host(&self, node: &str, keeps: bool) {
        self.change(|state| {
            if keeps {
                state.hosts.insert(node.to_owned());
            } else {
                state.hosts.remove(node);
            }
        });
    }

    /// The scheduler places no pod.
    pub fn place_nothing(&self) {
        self.change(|state| state.unplaced = true);
    }

    pub fn helper_pods(&self) -> Vec<Value> {
        self.all(&format!("/api/v1/namespaces/{}/pods", self.namespace))
    }

    /// The nodes that have a helper.
    pub fn helper_nodes(&self) -> Vec<String> {
        self.helper_pods()
            .iter()
            .filter_map(|pod| annotation(pod, NODE_ANNOTATION).map(str::to_owned))
            .collect()
    }

    /// What each node plugin does once the kernel lets a disk go.
    pub fn lift_holds(&self) {
        for pod in self.helper_pods() {
            if ended(&pod) {
                self.put(
                    &format!("/api/v1/namespaces/{}/pods", self.namespace),
                    without_hold(&pod),
                );
            }
        }
    }
}

/// A path and its query's selectors.
fn parts(path: &str) -> (&str, Vec<(String, String)>) {
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    let selectors = query
        .split('&')
        .filter_map(|part| part.split_once('='))
        .filter_map(|(_, selector)| selector.split_once("%3D"))
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect();
    (path, selectors)
}

/// Every call lets the other tasks run first, as one over a network does.
#[tonic::async_trait]
impl Api for FakeCluster {
    async fn get(&self, path: &str) -> Result<Option<Value>, KubeError> {
        tokio::task::yield_now().await;
        Ok(self.at(path))
    }

    async fn list(&self, path: &str) -> Result<(Vec<Value>, String), KubeError> {
        tokio::task::yield_now().await;
        let (collection, selectors) = parts(path);
        let version = *self.changes.borrow();
        let items = self
            .all(collection)
            .into_iter()
            .filter(|object| {
                selectors.iter().all(|(key, value)| match key.as_str() {
                    "spec.nodeName" => object["spec"]["nodeName"] == json!(value),
                    label => object["metadata"]["labels"][label] == json!(value),
                })
            })
            .collect();
        Ok((items, version.to_string()))
    }

    async fn create(&self, collection: &str, object: &Value) -> Result<Made, KubeError> {
        tokio::task::yield_now().await;
        let path = format!(
            "{collection}/{}",
            object["metadata"]["name"].as_str().unwrap()
        );
        if self.at(&path).is_some() {
            return Ok(Made::AlreadyExists);
        }
        let mut object = object.clone();
        self.change(|state| {
            object["metadata"]["uid"] = json!(format!("uid-{}", state.version));
            state.put(path, object);
        });
        Ok(Made::Created)
    }

    async fn replace(&self, path: &str, object: &Value) -> Result<(), KubeError> {
        self.change(|state| {
            let found = state.objects.get(path).ok_or_else(|| refused(404))?;
            if found["metadata"]["resourceVersion"] != object["metadata"]["resourceVersion"] {
                return Err(refused(409));
            }
            state.put(path.to_owned(), object.clone());
            Ok(())
        })
    }

    async fn delete(
        &self,
        path: &str,
        uid: &str,
        after_dependents: bool,
    ) -> Result<Deleted, KubeError> {
        Ok(self.change(|state| {
            let Some(found) = state.objects.get(path).cloned() else {
                return Deleted::Gone;
            };
            if found["metadata"]["uid"] != json!(uid) {
                return Deleted::Gone;
            }
            if after_dependents && path.contains("/statefulsets/") {
                let mut ending = found;
                ending["metadata"]["deletionTimestamp"] = json!("2030-01-01T00:00:00Z");
                state.put(path.to_owned(), ending);
            } else {
                state.delete(path);
            }
            Deleted::Deleted
        }))
    }

    async fn changed(&self, _path: &str, from: &str) -> Result<(), KubeError> {
        let from: u64 = from.parse().map_err(|_| refused(400))?;
        let mut changes = self.changes.subscribe();
        // The sender lives as long as `self`.
        let _ = changes.wait_for(|now| *now > from).await;
        Ok(())
    }
}
