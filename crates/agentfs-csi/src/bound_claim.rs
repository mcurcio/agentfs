//! The claim a volume serves, read from its PersistentVolume's `claimRef`:
//! a static PV's and a rebound one's too, which no volume context names.
//! What a remote object gives one claim alone, its files branch
//! ([`crate::remotes::FilesBranch`]), is judged by it at each host start,
//! and each NodePublish reads its annotations: what the volume records from
//! that start on ([`crate::claim`]).

use std::collections::BTreeMap;

use serde_json::Value;

use crate::error::Error;
use crate::kube::{Kube, KubeError, PVS, handle_of, is_object_name};

/// A claim, `<namespace>/<name>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimName {
    namespace: String,
    name: String,
}

impl ClaimName {
    /// `<namespace>/<name>`, spaces around it ignored.
    ///
    /// # Errors
    ///
    /// Why the text names no claim.
    pub fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim();
        match text.split_once('/') {
            Some((namespace, name)) if is_object_name(namespace) && is_object_name(name) => {
                Ok(Self {
                    namespace: namespace.to_owned(),
                    name: name.to_owned(),
                })
            }
            _ => Err(format!("{text:?} names no claim: <namespace>/<claim>")),
        }
    }
}

impl std::fmt::Display for ClaimName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.namespace, self.name)
    }
}

/// The claim the PersistentVolume of `handle` among `pvs` is bound to. One
/// whose claim is gone (`Released`) is another volume's or none's.
fn bound_to(pvs: &[Value], handle: &str) -> Option<ClaimName> {
    pvs.iter()
        .filter(|pv| handle_of(pv) == Some(handle) && pv["status"]["phase"] == "Bound")
        .find_map(|pv| {
            let claim = &pv["spec"]["claimRef"];
            Some(ClaimName {
                namespace: claim["namespace"].as_str()?.to_owned(),
                name: claim["name"].as_str()?.to_owned(),
            })
        })
}

/// What the driver reads of a claim: its uid and annotations.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ClaimObject {
    pub uid: String,
    pub annotations: BTreeMap<String, String>,
}

/// The claim `namespace/name`, `None` when there is none.
///
/// # Errors
///
/// [`KubeError`]: the API did not answer, or refused.
pub async fn read_claim(
    kube: &Kube,
    namespace: &str,
    name: &str,
) -> Result<Option<ClaimObject>, KubeError> {
    let path = format!("/api/v1/namespaces/{namespace}/persistentvolumeclaims/{name}");
    Ok(kube.get(&path).await?.as_ref().map(claim_object))
}

fn claim_object(object: &Value) -> ClaimObject {
    let metadata = &object["metadata"];
    ClaimObject {
        uid: metadata["uid"].as_str().unwrap_or_default().to_owned(),
        annotations: metadata["annotations"]
            .as_object()
            .map(|map| {
                map.iter()
                    .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_owned())))
                    .collect()
            })
            .unwrap_or_default(),
    }
}

/// Where the node plugin asks which claim a volume serves.
#[tonic::async_trait]
pub trait BoundClaims: Send + Sync + std::fmt::Debug {
    /// The claim bound to the volume `handle`; `None` when none is.
    ///
    /// # Errors
    ///
    /// `UNAVAILABLE` when it cannot be read now.
    async fn claim_of(&self, handle: &str) -> Result<Option<ClaimName>, Error>;

    /// The annotations of the claim bound to the volume `handle`, now; none
    /// when no claim is, or when this node plugin runs outside a pod and has
    /// no cluster to ask.
    ///
    /// # Errors
    ///
    /// `UNAVAILABLE` when they cannot be read now.
    async fn annotations_of(&self, handle: &str) -> Result<BTreeMap<String, String>, Error>;
}

/// [`BoundClaims`] through the Kubernetes API.
#[derive(Debug, Clone)]
pub struct LiveBoundClaims {
    pub kube: Kube,
}

#[tonic::async_trait]
impl BoundClaims for LiveBoundClaims {
    async fn claim_of(&self, handle: &str) -> Result<Option<ClaimName>, Error> {
        let (pvs, _) = self
            .kube
            .list(PVS)
            .await
            .map_err(|e| Error::Unavailable(format!("reading the PersistentVolumes: {e}")))?;
        Ok(bound_to(&pvs, handle))
    }

    async fn annotations_of(&self, handle: &str) -> Result<BTreeMap<String, String>, Error> {
        let Some(claim) = self.claim_of(handle).await? else {
            return Ok(BTreeMap::new());
        };
        let object = read_claim(&self.kube, &claim.namespace, &claim.name)
            .await
            .map_err(|e| Error::Unavailable(format!("reading claim {claim}: {e}")))?;
        Ok(object.unwrap_or_default().annotations)
    }
}

/// No source: a node plugin outside a pod.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoBoundClaims;

#[tonic::async_trait]
impl BoundClaims for NoBoundClaims {
    async fn claim_of(&self, _: &str) -> Result<Option<ClaimName>, Error> {
        Err(Error::Unavailable(
            "this node plugin runs outside a pod and reads no PersistentVolume".into(),
        ))
    }

    async fn annotations_of(&self, _: &str) -> Result<BTreeMap<String, String>, Error> {
        Ok(BTreeMap::new())
    }
}

type Annotations = BTreeMap<String, String>;

/// One answer for every volume, for tests.
#[derive(Debug)]
pub struct FixedBoundClaim {
    claim: std::sync::Mutex<Result<Option<ClaimName>, Error>>,
    annotations: std::sync::Mutex<Result<Annotations, Error>>,
}

impl FixedBoundClaim {
    pub fn new(answer: Result<Option<ClaimName>, Error>) -> Self {
        Self {
            claim: std::sync::Mutex::new(answer),
            annotations: std::sync::Mutex::new(Ok(BTreeMap::new())),
        }
    }

    pub fn set(&self, answer: Result<Option<ClaimName>, Error>) {
        *self
            .claim
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = answer;
    }

    pub fn annotate(&self, answer: Result<Annotations, Error>) {
        *self
            .annotations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = answer;
    }
}

#[tonic::async_trait]
impl BoundClaims for FixedBoundClaim {
    async fn claim_of(&self, _: &str) -> Result<Option<ClaimName>, Error> {
        self.claim
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    async fn annotations_of(&self, _: &str) -> Result<BTreeMap<String, String>, Error> {
        self.annotations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::DRIVER_NAME;

    fn pv(driver: &str, handle: &str, phase: &str, claim: &str) -> Value {
        json!({
            "spec": {
                "csi": {"driver": driver, "volumeHandle": handle},
                "claimRef": {"namespace": "apps", "name": claim},
            },
            "status": {"phase": phase},
        })
    }

    #[test]
    fn claim_names() {
        let name = ClaimName::parse(" apps/data.v1 ").unwrap();
        assert_eq!(name.to_string(), "apps/data.v1");
        for bad in [
            "",
            "data",
            "/data",
            "apps/",
            "apps/a/b",
            "Apps/data",
            "*/data",
        ] {
            assert!(ClaimName::parse(bad).is_err(), "{bad:?}");
        }
    }

    /// Another driver's PV of the same handle, another volume's, and a
    /// `Released` one left from before a rebind are not the volume's.
    ///
    /// Mutation: drop the phase → the claim before the rebind answers.
    #[test]
    fn the_bound_pv_of_the_volume_names_its_claim() {
        let pvs = [
            pv("other.example.com", "v1", "Bound", "theirs"),
            pv(DRIVER_NAME, "v2", "Bound", "another"),
            pv(DRIVER_NAME, "v1", "Released", "before"),
            pv(DRIVER_NAME, "v1", "Bound", "data"),
        ];
        assert_eq!(bound_to(&pvs, "v1").unwrap().to_string(), "apps/data");
        assert_eq!(bound_to(&pvs[..3], "v1"), None);
        assert_eq!(bound_to(&[json!({})], "v1"), None);
    }
}
