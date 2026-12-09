//! The few Kubernetes API calls the driver makes itself (docs/csi.md
//! "Security"): a volume's login Secret created (or read back) by
//! CreateVolume on the chart's git server, and the server's setup reading
//! and publishing its own install's login and publishing its CA. REST over HTTPS with the pod's projected token and
//! the cluster's CA, both read at each call (a projected token rotates).
//! Every other call is csi-provisioner's.

use std::collections::BTreeMap;
use std::path::PathBuf;

use base64::Engine as _;
use serde_json::{Value, json};

use crate::server_home::{Unreached, https_request};

/// Where an in-cluster pod finds its token and the cluster's CA.
pub const SERVICE_ACCOUNT_DIR: &str = "/var/run/secrets/kubernetes.io/serviceaccount";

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
        let token = std::fs::read_to_string(&self.token).map_err(|e| {
            KubeError::Unreached(format!(
                "the pod's token {}: {e} (is it mounted?)",
                self.token.display()
            ))
        })?;
        let mut headers = vec![("authorization", format!("Bearer {}", token.trim()))];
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
        Ok((
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        ))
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
    /// one that exists is left as it is.
    ///
    /// # Errors
    ///
    /// [`KubeError`].
    pub async fn create(&self, collection: &str, object: &Value) -> Result<Made, KubeError> {
        let (status, body) = self.call("POST", collection, Some(object)).await?;
        match status {
            200..=202 => Ok(Made::Created),
            409 => Ok(Made::AlreadyExists),
            _ => Err(Self::refused(&format!("POST {collection}"), status, &body)),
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

    /// The data of the Secret `name` in `namespace`, decoded; none when it
    /// does not exist.
    ///
    /// # Errors
    ///
    /// [`KubeError`].
    pub async fn secret_data(
        &self,
        namespace: &str,
        name: &str,
    ) -> Result<Option<BTreeMap<String, String>>, KubeError> {
        Ok(self
            .get(&format!("/api/v1/namespaces/{namespace}/secrets/{name}"))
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
    /// Secret is created once.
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
    ) -> Result<Made, KubeError> {
        self.create(
            &format!("/api/v1/namespaces/{namespace}/secrets"),
            &secret(namespace, name, data, annotations, labels),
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
                if self.create(&collection, &made(labels)).await? == Made::AlreadyExists {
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
}
