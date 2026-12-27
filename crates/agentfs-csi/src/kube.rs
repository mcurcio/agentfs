//! The few Kubernetes API calls the driver makes itself (docs/csi.md
//! "Security"): a volume's login Secret probed (a dry-run create of it
//! without its data) and
//! created by CreateVolume on the chart's git server, which never reads
//! one, the server's setup reading and publishing its own install's
//! login and publishing its CA, and the node plugin's eviction watch
//! listing and watching PersistentVolumes (`crate::evict`), and its hosts'
//! starts listing them for the claim a files branch is given to
//! (`crate::bound_claim`), and the node's
//! switch to a new release watching its two agentfs pods and their
//! DaemonSets' revisions, and deleting those pods (`crate::rollout`), and
//! CreateVolume reading the claim it provisions once, for its uid and
//! annotations (`crate::controller::LiveClaims`), and the node plugin
//! reading the remote objects its classes name, each by its name, and
//! watching those its hosts use (`crate::remotes::LiveRemotes`), and the
//! controller and the node plugin on a volume's own disk (`crate::disk_holding`,
//! `crate::node_disk`), through the port [`Api`]. REST over
//! HTTPS with the pod's projected token and
//! the cluster's CA, both read at each call (a projected token rotates).
//! Every other call is csi-provisioner's. A watch is one request the API
//! server ends after [`WATCH_SECONDS`], its events read once it has.

use std::collections::BTreeMap;
use std::path::PathBuf;

use base64::Engine as _;
use serde_json::{Value, json};

use crate::DRIVER_NAME;
use crate::server_home::{INSTALL_SECRET, Unreached, https_first_line, https_request};

/// Where an in-cluster pod finds its token and the cluster's CA.
pub const SERVICE_ACCOUNT_DIR: &str = "/var/run/secrets/kubernetes.io/serviceaccount";

/// The PersistentVolumes, cluster-wide.
pub const PVS: &str = "/api/v1/persistentvolumes";

/// The handle of a PersistentVolume of this driver; none for another's.
pub fn handle_of(pv: &Value) -> Option<&str> {
    let csi = &pv["spec"]["csi"];
    (csi["driver"].as_str() == Some(DRIVER_NAME))
        .then(|| csi["volumeHandle"].as_str())
        .flatten()
}

/// A DNS subdomain (RFC 1123), as Kubernetes names a Secret: dot-separated
/// labels of lowercase letters, digits and '-', each starting and ending
/// with a letter or digit; at most 253 characters.
pub fn is_object_name(name: &str) -> bool {
    name.len() <= 253
        && name.split('.').all(|label| {
            let bytes = label.as_bytes();
            !bytes.is_empty()
                && bytes
                    .iter()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
                && bytes[0] != b'-'
                && bytes[bytes.len() - 1] != b'-'
        })
}

/// How long the API server keeps one watch open (`timeoutSeconds`): under
/// a request's own limit (`server_home::REQUEST_TIMEOUT`), so the server
/// ends it with every event it saw.
pub const WATCH_SECONDS: u64 = 20;

/// One event of a watch.
#[derive(Debug, Clone, PartialEq)]
pub enum WatchEvent {
    Added(Value),
    Modified(Value),
    Deleted(Value),
    /// The resource version watched from is gone (410): list again.
    Gone,
}

/// A call's failure.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum KubeError {
    /// No answer, or a refused certificate.
    #[error("the Kubernetes API: {0}")]
    Unreached(String),
    /// An answer other than the call's success.
    #[error("the Kubernetes API answered {status} to {what}: {message}")]
    Refused {
        what: String,
        status: u16,
        message: String,
    },
}

impl From<Unreached> for KubeError {
    fn from(e: Unreached) -> Self {
        Self::Unreached(e.0)
    }
}

/// What a create found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Made {
    Created,
    /// The object was there already: it is left as it is.
    AlreadyExists,
}

/// What a delete found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Deleted {
    Deleted,
    /// The object was gone already, or is another object of that name now
    /// (its uid differs from the precondition's).
    Gone,
}

/// The Kubernetes API as the parts that keep volumes' own disks use it: a
/// port, so their rules run in tests against a cluster in memory.
#[tonic::async_trait]
pub trait Api: Send + Sync + std::fmt::Debug {
    /// The object at `path`; none when it does not exist.
    async fn get(&self, path: &str) -> Result<Option<Value>, KubeError>;
    /// The collection's items, and the version a [`Api::changed`] starts at.
    async fn list(&self, path: &str) -> Result<(Vec<Value>, String), KubeError>;
    async fn create(&self, collection: &str, object: &Value) -> Result<Made, KubeError>;
    /// Replaces the object; one changed since it was read is refused.
    async fn replace(&self, path: &str, object: &Value) -> Result<(), KubeError>;
    /// Deletes the object of this uid, gracefully. `after_dependents` keeps
    /// the object until what it owns is gone (foreground propagation).
    async fn delete(
        &self,
        path: &str,
        uid: &str,
        after_dependents: bool,
    ) -> Result<Deleted, KubeError>;
    /// Returns once something in the collection has changed since `from`, or
    /// at the latest after [`WATCH_SECONDS`]. The caller lists again.
    async fn changed(&self, path: &str, from: &str) -> Result<(), KubeError>;
}

#[tonic::async_trait]
impl Api for Kube {
    async fn get(&self, path: &str) -> Result<Option<Value>, KubeError> {
        Kube::get(self, path).await
    }

    async fn list(&self, path: &str) -> Result<(Vec<Value>, String), KubeError> {
        Kube::list(self, path).await
    }

    async fn create(&self, collection: &str, object: &Value) -> Result<Made, KubeError> {
        Kube::create(self, collection, object, false).await
    }

    async fn replace(&self, path: &str, object: &Value) -> Result<(), KubeError> {
        Kube::replace(self, path, object).await
    }

    async fn delete(
        &self,
        path: &str,
        uid: &str,
        after_dependents: bool,
    ) -> Result<Deleted, KubeError> {
        let mut options = delete_options(uid);
        if after_dependents {
            options["propagationPolicy"] = json!("Foreground");
        }
        self.delete_with(path, &options).await
    }

    async fn changed(&self, path: &str, from: &str) -> Result<(), KubeError> {
        let query = watch_path(path, from);
        let (status, line) = https_first_line(
            &self.ca,
            &format!("{}{query}", self.base),
            &[self.authorization()?],
        )
        .await?;
        match status {
            // An event, the watch's end, or an ERROR event (the version is
            // gone): each is answered by a new list.
            200 | 410 => Ok(()),
            _ => {
                let body = serde_json::from_slice(&line).unwrap_or(Value::Null);
                Err(Self::refused(&format!("GET {query}"), status, &body))
            }
        }
    }
}

/// The API server reached from inside the cluster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kube {
    /// `https://host:port`.
    pub base: String,
    pub token: PathBuf,
    pub ca: PathBuf,
}

impl Kube {
    /// The API server of `KUBERNETES_SERVICE_HOST` and `_PORT`, with the
    /// token and CA under [`SERVICE_ACCOUNT_DIR`].
    ///
    /// # Errors
    ///
    /// [`KubeError::Unreached`] outside a pod.
    pub fn in_cluster() -> Result<Self, KubeError> {
        let host = std::env::var("KUBERNETES_SERVICE_HOST").map_err(|_| {
            KubeError::Unreached("KUBERNETES_SERVICE_HOST is not set: not in a pod".into())
        })?;
        let port = std::env::var("KUBERNETES_SERVICE_PORT").unwrap_or_else(|_| "443".into());
        let host = if host.contains(':') {
            format!("[{host}]")
        } else {
            host
        };
        let dir = PathBuf::from(SERVICE_ACCOUNT_DIR);
        Ok(Self {
            base: format!("https://{host}:{port}"),
            token: dir.join("token"),
            ca: dir.join("ca.crt"),
        })
    }

    async fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<(u16, Value), KubeError> {
        let (status, bytes) = self.send(method, path, body).await?;
        Ok((
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        ))
    }

    /// The header of the pod's token, read now.
    fn authorization(&self) -> Result<(&'static str, String), KubeError> {
        let token = std::fs::read_to_string(&self.token).map_err(|e| {
            KubeError::Unreached(format!(
                "the pod's token {}: {e} (is it mounted?)",
                self.token.display()
            ))
        })?;
        Ok(("authorization", format!("Bearer {}", token.trim())))
    }

    /// One request with the pod's token: the answer's status and body.
    async fn send(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<(u16, Vec<u8>), KubeError> {
        let mut headers = vec![self.authorization()?];
        if body.is_some() {
            headers.push(("content-type", "application/json".to_owned()));
        }
        let (status, bytes) = https_request(
            &self.ca,
            method,
            &format!("{}{path}", self.base),
            &headers,
            body.map(Value::to_string).unwrap_or_default().into_bytes(),
        )
        .await?;
        Ok((status, bytes))
    }

    fn refused(what: &str, status: u16, body: &Value) -> KubeError {
        KubeError::Refused {
            what: what.to_owned(),
            status,
            message: body
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        }
    }

    /// Creates `object` at `collection` (`/api/v1/namespaces/<ns>/secrets`);
    /// one that exists is left as it is. A dry run (`dryRun=All`) persists
    /// nothing and answers what a create would find: a probe of an
    /// object's existence that needs only the create permission.
    ///
    /// # Errors
    ///
    /// [`KubeError`].
    pub async fn create(
        &self,
        collection: &str,
        object: &Value,
        dry_run: bool,
    ) -> Result<Made, KubeError> {
        let path = create_path(collection, dry_run);
        let (status, body) = self.call("POST", &path, Some(object)).await?;
        match status {
            200..=202 => Ok(Made::Created),
            409 => Ok(Made::AlreadyExists),
            _ => Err(Self::refused(&format!("POST {path}"), status, &body)),
        }
    }

    /// The object at `path`; none when it does not exist.
    ///
    /// # Errors
    ///
    /// [`KubeError`].
    pub async fn get(&self, path: &str) -> Result<Option<Value>, KubeError> {
        let (status, body) = self.call("GET", path, None).await?;
        match status {
            200 => Ok(Some(body)),
            404 => Ok(None),
            _ => Err(Self::refused(&format!("GET {path}"), status, &body)),
        }
    }

    /// The items of the list at `path` (`/api/v1/persistentvolumes`), and
    /// its `resourceVersion`, where a watch of it starts.
    ///
    /// # Errors
    ///
    /// [`KubeError`]: refused (its RBAC, say), or an answer that is no
    /// list.
    pub async fn list(&self, path: &str) -> Result<(Vec<Value>, String), KubeError> {
        let (status, body) = self.call("GET", path, None).await?;
        if status != 200 {
            return Err(Self::refused(&format!("GET {path}"), status, &body));
        }
        list_of(&body).ok_or_else(|| KubeError::Refused {
            what: format!("GET {path}"),
            status,
            message: "the answer is not a list with a resourceVersion".to_owned(),
        })
    }

    /// The events of the collection at `path` from the resource version
    /// `from`, until the API server ends the watch (after
    /// [`WATCH_SECONDS`]): the stream ends with it. A `from` the server no
    /// longer holds is [`WatchEvent::Gone`].
    ///
    /// # Errors
    ///
    /// [`KubeError`]: refused, or not reached.
    pub async fn watch(
        &self,
        path: &str,
        from: &str,
    ) -> Result<impl tokio_stream::Stream<Item = Result<WatchEvent, KubeError>> + use<>, KubeError>
    {
        let query = watch_path(path, from);
        let (status, bytes) = self.send("GET", &query, None).await?;
        let events = match status {
            200 => watch_events(&String::from_utf8_lossy(&bytes)),
            410 => vec![Ok(WatchEvent::Gone)],
            _ => {
                let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                return Err(Self::refused(&format!("GET {query}"), status, &body));
            }
        };
        Ok(tokio_stream::iter(events))
    }

    /// Deletes the object at `path` if its uid is still `uid`
    /// (`preconditions.uid`): an object deleted and made again under its
    /// name is never deleted by a stale request. 404 and 409 are
    /// [`Deleted::Gone`].
    ///
    /// # Errors
    ///
    /// [`KubeError`].
    pub async fn delete(&self, path: &str, uid: &str) -> Result<Deleted, KubeError> {
        self.delete_with(path, &delete_options(uid)).await
    }

    async fn delete_with(&self, path: &str, options: &Value) -> Result<Deleted, KubeError> {
        let (status, body) = self.call("DELETE", path, Some(options)).await?;
        match status {
            200 | 202 => Ok(Deleted::Deleted),
            404 | 409 => Ok(Deleted::Gone),
            _ => Err(Self::refused(&format!("DELETE {path}"), status, &body)),
        }
    }

    /// The data of the install's own login Secret ([`INSTALL_SECRET`]) in
    /// `namespace`, decoded; none when it does not exist. The server's
    /// setup reads it.
    ///
    /// # Errors
    ///
    /// [`KubeError`].
    pub async fn install_secret_data(
        &self,
        namespace: &str,
    ) -> Result<Option<BTreeMap<String, String>>, KubeError> {
        Ok(self
            .get(&format!(
                "/api/v1/namespaces/{namespace}/secrets/{INSTALL_SECRET}"
            ))
            .await?
            .map(|secret| data_of(&secret, true)))
    }

    /// Replaces the object at `path` with `object` (its `resourceVersion`
    /// set, so a change made since the read is refused).
    ///
    /// # Errors
    ///
    /// [`KubeError`].
    pub async fn replace(&self, path: &str, object: &Value) -> Result<(), KubeError> {
        let (status, body) = self.call("PUT", path, Some(object)).await?;
        match status {
            200 | 201 => Ok(()),
            _ => Err(Self::refused(&format!("PUT {path}"), status, &body)),
        }
    }

    /// The Secret `name` in `namespace` made with `data` and
    /// `annotations`, left as it is when it exists: a volume's login
    /// Secret is created once. A dry run makes nothing and answers whether
    /// it exists, without reading it: the probe a volume's create starts
    /// with, sent with no data.
    ///
    /// # Errors
    ///
    /// [`KubeError`].
    pub async fn create_secret(
        &self,
        namespace: &str,
        name: &str,
        data: &BTreeMap<String, String>,
        annotations: &BTreeMap<String, String>,
        labels: &BTreeMap<String, String>,
        dry_run: bool,
    ) -> Result<Made, KubeError> {
        self.create(
            &format!("/api/v1/namespaces/{namespace}/secrets"),
            &secret(namespace, name, data, annotations, labels),
            dry_run,
        )
        .await
    }

    /// The Secret (`kind` `secrets`) or ConfigMap (`configmaps`) `name` in
    /// `namespace` holding exactly `data`: created when missing, replaced
    /// when its data differ. Labels are set on a create only.
    ///
    /// # Errors
    ///
    /// [`KubeError`].
    pub async fn apply(
        &self,
        kind: &str,
        namespace: &str,
        name: &str,
        data: &BTreeMap<String, String>,
        labels: &BTreeMap<String, String>,
    ) -> Result<(), KubeError> {
        let collection = format!("/api/v1/namespaces/{namespace}/{kind}");
        let path = format!("{collection}/{name}");
        let is_secret = kind == "secrets";
        let made = |labels: &BTreeMap<String, String>| {
            if is_secret {
                secret(namespace, name, data, &BTreeMap::new(), labels)
            } else {
                json!({
                    "apiVersion": "v1",
                    "kind": "ConfigMap",
                    "metadata": {"name": name, "namespace": namespace, "labels": labels},
                    "data": data,
                })
            }
        };
        match self.get(&path).await? {
            None => {
                if self.create(&collection, &made(labels), false).await? == Made::AlreadyExists {
                    return Err(KubeError::Refused {
                        what: format!("POST {collection}"),
                        status: 409,
                        message: format!("{name} was made by another writer since it was read"),
                    });
                }
                Ok(())
            }
            Some(found) => {
                if data_of(&found, is_secret) == *data {
                    return Ok(());
                }
                let mut replaced = made(&BTreeMap::new());
                replaced["metadata"] = found["metadata"].clone();
                self.replace(&path, &replaced).await
            }
        }
    }
}

/// The path a create POSTs to: a dry run asks for `dryRun=All`.
fn create_path(collection: &str, dry_run: bool) -> String {
    if dry_run {
        format!("{collection}?dryRun=All")
    } else {
        collection.to_owned()
    }
}

/// The path of a watch of `path` (which may carry a query of its own) from
/// the resource version `from`.
fn watch_path(path: &str, from: &str) -> String {
    let join = if path.contains('?') { '&' } else { '?' };
    format!("{path}{join}watch=true&resourceVersion={from}&timeoutSeconds={WATCH_SECONDS}")
}

/// A delete's body: only an object of uid `uid` is deleted.
fn delete_options(uid: &str) -> Value {
    json!({
        "apiVersion": "v1",
        "kind": "DeleteOptions",
        "preconditions": {"uid": uid},
    })
}

/// A list's items and resource version.
fn list_of(body: &Value) -> Option<(Vec<Value>, String)> {
    let items = body.get("items")?.as_array()?.clone();
    let version = body
        .get("metadata")?
        .get("resourceVersion")?
        .as_str()?
        .to_owned();
    Some((items, version))
}

/// The events of a watch's body, one JSON object a line; an `ERROR` event
/// whose status is 410 is [`WatchEvent::Gone`], any other a refusal.
fn watch_events(body: &str) -> Vec<Result<WatchEvent, KubeError>> {
    body.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let event: Value = serde_json::from_str(line).map_err(|e| KubeError::Refused {
                what: "a watch event".to_owned(),
                status: 200,
                message: format!("not JSON: {e}"),
            })?;
            let object = event.get("object").cloned().unwrap_or(Value::Null);
            match event.get("type").and_then(Value::as_str) {
                Some("ADDED") => Ok(WatchEvent::Added(object)),
                Some("MODIFIED") => Ok(WatchEvent::Modified(object)),
                Some("DELETED") => Ok(WatchEvent::Deleted(object)),
                Some("ERROR") if object.get("code").and_then(Value::as_u64) == Some(410) => {
                    Ok(WatchEvent::Gone)
                }
                other => Err(Kube::refused(
                    &format!("a watch event {}", other.unwrap_or("of no type")),
                    u16::try_from(object.get("code").and_then(Value::as_u64).unwrap_or(0))
                        .unwrap_or(0),
                    &object,
                )),
            }
        })
        .collect()
}

fn secret(
    namespace: &str,
    name: &str,
    data: &BTreeMap<String, String>,
    annotations: &BTreeMap<String, String>,
    labels: &BTreeMap<String, String>,
) -> Value {
    let encoded: BTreeMap<&String, String> = data
        .iter()
        .map(|(k, v)| (k, base64::engine::general_purpose::STANDARD.encode(v)))
        .collect();
    json!({
        "apiVersion": "v1",
        "kind": "Secret",
        "type": "Opaque",
        "metadata": {
            "name": name,
            "namespace": namespace,
            "annotations": annotations,
            "labels": labels,
        },
        "data": encoded,
    })
}

/// A Secret's data, each key's bytes decoded from base64; a key that is
/// not base64 is left out.
pub fn secret_bytes(object: &Value) -> BTreeMap<String, Vec<u8>> {
    object
        .get("data")
        .and_then(Value::as_object)
        .map(|data| {
            data.iter()
                .filter_map(|(k, v)| {
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(v.as_str()?)
                        .ok()?;
                    Some((k.clone(), bytes))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// An object's data as text: a Secret's decoded from base64.
fn data_of(object: &Value, is_secret: bool) -> BTreeMap<String, String> {
    object
        .get("data")
        .and_then(Value::as_object)
        .map(|data| {
            data.iter()
                .filter_map(|(k, v)| {
                    let text = v.as_str()?;
                    let text = if is_secret {
                        String::from_utf8(
                            base64::engine::general_purpose::STANDARD
                                .decode(text)
                                .ok()?,
                        )
                        .ok()?
                    } else {
                        text.to_owned()
                    };
                    Some((k.clone(), text))
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_and_its_watch_events_are_read() {
        let list = json!({
            "kind": "PersistentVolumeList",
            "metadata": {"resourceVersion": "42"},
            "items": [{"metadata": {"name": "pv-1"}}],
        });
        let (items, version) = list_of(&list).unwrap();
        assert_eq!(version, "42");
        assert_eq!(items[0]["metadata"]["name"], "pv-1");
        assert!(list_of(&json!({"items": []})).is_none());
        let body = concat!(
            r#"{"type":"ADDED","object":{"metadata":{"name":"a"}}}"#,
            "\n",
            r#"{"type":"DELETED","object":{"metadata":{"name":"b"}}}"#,
            "\n\n",
            r#"{"type":"ERROR","object":{"kind":"Status","code":410,"message":"too old"}}"#,
            "\n",
            r#"{"type":"ERROR","object":{"kind":"Status","code":500,"message":"no"}}"#,
        );
        let events = watch_events(body);
        assert_eq!(
            events[0],
            Ok(WatchEvent::Added(json!({"metadata": {"name": "a"}})))
        );
        assert_eq!(
            events[1],
            Ok(WatchEvent::Deleted(json!({"metadata": {"name": "b"}})))
        );
        assert_eq!(events[2], Ok(WatchEvent::Gone));
        assert!(matches!(
            &events[3],
            Err(KubeError::Refused { status: 500, .. })
        ));
        assert_eq!(events.len(), 4);
    }

    /// A watch of a path with a query of its own keeps it; a delete names
    /// its uid as its precondition.
    ///
    /// Mutation: always join with `?` → red.
    #[test]
    fn a_watch_keeps_its_query_and_a_delete_its_uid() {
        assert_eq!(
            watch_path("/api/v1/persistentvolumes", "7"),
            format!(
                "/api/v1/persistentvolumes?watch=true&resourceVersion=7&timeoutSeconds={WATCH_SECONDS}"
            )
        );
        assert_eq!(
            watch_path(
                "/api/v1/namespaces/n/pods?fieldSelector=spec.nodeName%3Dk",
                "7"
            ),
            format!(
                "/api/v1/namespaces/n/pods?fieldSelector=spec.nodeName%3Dk&watch=true&\
                 resourceVersion=7&timeoutSeconds={WATCH_SECONDS}"
            )
        );
        assert_eq!(delete_options("u-1")["preconditions"]["uid"], "u-1");
        assert_eq!(delete_options("u-1")["kind"], "DeleteOptions");
    }

    #[test]
    fn a_secret_is_opaque_with_its_data_in_base64() {
        let data = BTreeMap::from([("password".to_owned(), "p w".to_owned())]);
        let annotations = BTreeMap::from([("a".to_owned(), "b".to_owned())]);
        let s = secret(
            "ns",
            "agentfs-home-pvc-1",
            &data,
            &annotations,
            &BTreeMap::new(),
        );
        assert_eq!(s["type"], "Opaque");
        assert_eq!(s["metadata"]["name"], "agentfs-home-pvc-1");
        assert_eq!(s["metadata"]["annotations"]["a"], "b");
        assert_eq!(s["data"]["password"], "cCB3");
        assert_eq!(data_of(&s, true), data);
    }

    /// A dry run asks the API server for `dryRun=All`, which persists
    /// nothing; a create asks for nothing.
    ///
    /// Mutation: drop the query, or send `dryRun=true`.
    #[test]
    fn a_dry_run_create_asks_for_dry_run_all() {
        let collection = "/api/v1/namespaces/ns/secrets";
        assert_eq!(
            create_path(collection, true),
            "/api/v1/namespaces/ns/secrets?dryRun=All"
        );
        assert_eq!(create_path(collection, false), collection);
        // The probe: the Secret's metadata, which admission judges, and no data.
        let annotations = BTreeMap::from([("r".to_owned(), "east/x.git".to_owned())]);
        let probe = secret("ns", "n", &BTreeMap::new(), &annotations, &BTreeMap::new());
        assert_eq!(probe["metadata"]["annotations"]["r"], "east/x.git");
        assert_eq!(probe["data"], json!({}));
    }
}
