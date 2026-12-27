//! What both sides of a volume's own disk do through the cluster's API: the
//! controller's ([`crate::disk_holding`]) and the node plugin's
//! ([`crate::node_disk`]).

use serde_json::Value;

use crate::disk_objects::{self as objects, ClaimRef, Paths};
use crate::error::Error;
use crate::kube::{Api, KubeError, Made};

/// The API's failure, for a call that is asked again.
pub fn api(e: KubeError) -> Error {
    Error::Unavailable(format!("the Kubernetes API: {e}"))
}

/// Takes the hold off `pod`. One changed since it was read is left: the
/// caller looks again.
///
/// # Errors
///
/// [`Error::Unavailable`]: the API refused or was not reached.
pub async fn lift_hold(kube: &dyn Api, paths: &Paths, pod: &Value) -> Result<(), Error> {
    let path = format!("{}/{}", paths.pods(), objects::name_of(pod));
    match kube.replace(&path, &objects::without_hold(pod)).await {
        Ok(())
        | Err(KubeError::Refused {
            status: 404 | 409, ..
        }) => Ok(()),
        Err(e) => Err(api(e)),
    }
}

/// Tells the workload's claim that `volume` serves: an event of `reason`,
/// one for each `about`, counted when it is told again. Best effort: a
/// failure is logged. Nothing for a volume on no disk of its own.
pub async fn tell(
    kube: &dyn Api,
    paths: &Paths,
    volume: &str,
    reason: &str,
    about: &str,
    message: &str,
) {
    let claim = match kube.get(&paths.claim(volume)).await {
        Ok(claim) => claim.as_ref().and_then(objects::claim_served),
        Err(_) => None,
    };
    let Some(claim) = claim else { return };
    if let Err(e) = write_event(kube, &claim, reason, about, message).await {
        eprintln!("volume {volume}: no event on its claim: {e}");
    }
}

async fn write_event(
    kube: &dyn Api,
    claim: &ClaimRef,
    reason: &str,
    about: &str,
    message: &str,
) -> Result<(), KubeError> {
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let event = objects::event(claim, reason, about, message, &now);
    let collection = format!("/api/v1/namespaces/{}/events", claim.namespace);
    if kube.create(&collection, &event).await? == Made::Created {
        return Ok(());
    }
    let path = format!("{collection}/{}", objects::name_of(&event));
    match kube.get(&path).await? {
        Some(found) => {
            kube.replace(&path, &objects::event_again(&found, message, &now))
                .await
        }
        None => Ok(()),
    }
}
