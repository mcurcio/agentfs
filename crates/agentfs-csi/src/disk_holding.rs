//! The controller's side of a volume's own disk (docs/csi.md): it carries
//! out the steps of [`crate::disk`] on the cluster, until the disk is
//! where an attach or a detach asks, or the call's time is up.
//!
//! It holds nothing between calls. A call that is given up is asked again
//! by the attacher and goes on from what the cluster shows.

use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;

use crate::disk::{NodeName, Step, Uid, Waiting, attach_step, detach_step};
use crate::disk_objects::{
    self as objects, HelperImage, HelperObjects, OUT_OF_SERVICE_TAINT, Paths,
};
use crate::error::Error;
use crate::kube::{Api, KubeError, Made};

/// How long one call works on a disk. The attacher's `--timeout` is longer,
/// so it always reads why a call has not ended.
pub const CALL_LIMIT: Duration = Duration::from_secs(50);

/// The reason of the events on a workload's claim.
pub const WAITING_REASON: &str = "DiskNotFree";

/// Which node has each volume's disk, changed through the cluster's API.
#[derive(Debug, Clone)]
pub struct DiskHolding {
    pub api: Arc<dyn Api>,
    /// Where the helpers and the disk claims are.
    pub paths: Paths,
    pub image: HelperImage,
    /// [`CALL_LIMIT`], shorter in tests.
    pub limit: Duration,
}

/// Which way a call moves the disk.
#[derive(Debug, Clone, Copy)]
enum Goal<'a> {
    To(&'a NodeName),
    OffOf(&'a NodeName),
}

impl Goal<'_> {
    fn step(self, seen: &[crate::disk::HelperSeen], at_start: &[Uid]) -> Step {
        match self {
            Self::To(node) => attach_step(seen, node, at_start),
            Self::OffOf(node) => detach_step(seen, node, at_start),
        }
    }
}

/// A volume's helpers, and where a wait for their change starts.
struct Look {
    helpers: Vec<HelperObjects>,
    seen: Vec<crate::disk::HelperSeen>,
    sets_at: String,
    pods_at: String,
}

fn api(e: KubeError) -> Error {
    Error::Unavailable(format!("the Kubernetes API: {e}"))
}

impl DiskHolding {
    pub fn new(api: Arc<dyn Api>, namespace: String, image: HelperImage) -> Self {
        Self {
            api,
            paths: Paths { namespace },
            image,
            limit: CALL_LIMIT,
        }
    }

    /// Answers once `volume`'s disk is mounted on `node`.
    ///
    /// # Errors
    ///
    /// [`Error::Unavailable`] while another node has the disk or it is not
    /// mounted yet, naming the node and what is waited for;
    /// [`Error::FailedPrecondition`] when the disk's claim is gone.
    pub async fn open(&self, volume: &str, node: &NodeName) -> Result<(), Error> {
        self.reach(volume, Goal::To(node)).await
    }

    /// Answers once `node` no longer has `volume`'s disk. A volume with no
    /// disk of its own is on no node.
    ///
    /// # Errors
    ///
    /// [`Error::Unavailable`] while the node still uses it.
    pub async fn let_go(&self, volume: &str, node: &NodeName) -> Result<(), Error> {
        self.reach(volume, Goal::OffOf(node)).await
    }

    async fn reach(&self, volume: &str, goal: Goal<'_>) -> Result<(), Error> {
        let until = Instant::now() + self.limit;
        let mut at_start: Option<Vec<Uid>> = None;
        let mut made = false;
        loop {
            let look = self.look(volume).await?;
            let at_start =
                at_start.get_or_insert_with(|| look.seen.iter().map(|h| h.uid.clone()).collect());
            if let (Goal::To(node), true) = (goal, made)
                && let Some(other) = look.helpers.iter().find(|h| h.node != *node)
            {
                // Two calls made one each: neither stands.
                if let Some(own) = look.helpers.iter().find(|h| h.node == *node) {
                    self.end(own).await?;
                }
                return Err(Error::Unavailable(format!(
                    "volume {volume}: node {} was given its disk at the same time; asked again, \
                     one of them gets it",
                    other.node
                )));
            }
            match goal.step(&look.seen, at_start) {
                Step::Done => return Ok(()),
                Step::Make(node) => {
                    self.keep_the_disk(volume).await?;
                    let helper = objects::helper(volume, &node, &self.image);
                    if self
                        .api
                        .create(&self.paths.sets(), &helper)
                        .await
                        .map_err(api)?
                        == Made::Created
                    {
                        made = true;
                    }
                }
                Step::End(uid) => {
                    if let Some(helper) = look.helpers.iter().find(|h| h.uid() == uid) {
                        self.end(helper).await?;
                    }
                }
                Step::LiftHold(uid) => {
                    let pod = look
                        .helpers
                        .iter()
                        .find(|h| h.uid() == uid)
                        .and_then(|h| h.pod.as_ref());
                    if let Some(pod) = pod {
                        lift_hold(&*self.api, &self.paths, pod).await?;
                    }
                }
                Step::Wait { on, why } => {
                    if !why.ends_soon() || Instant::now() >= until {
                        let message = waiting(volume, &on, why);
                        self.tell(volume, &on, why, &message).await;
                        return Err(Error::Unavailable(message));
                    }
                    self.wait_for_change(volume, &look, until).await?;
                }
            }
        }
    }

    async fn look(&self, volume: &str) -> Result<Look, Error> {
        let sets = objects::of_volume(&self.paths.sets(), volume);
        let pods = objects::of_volume(&self.paths.pods(), volume);
        let (sets, sets_at) = self.api.list(&sets).await.map_err(api)?;
        let (pods, pods_at) = self.api.list(&pods).await.map_err(api)?;
        let helpers = HelperObjects::read(sets, pods);
        let mut seen = Vec::with_capacity(helpers.len());
        for helper in &helpers {
            let node = self
                .api
                .get(&format!("/api/v1/nodes/{}", helper.node))
                .await
                .map_err(api)?;
            seen.push(helper.seen(objects::node_seen(node.as_ref())));
        }
        Ok(Look {
            helpers,
            seen,
            sets_at,
            pods_at,
        })
    }

    async fn wait_for_change(
        &self,
        volume: &str,
        look: &Look,
        until: Instant,
    ) -> Result<(), Error> {
        let sets = objects::of_volume(&self.paths.sets(), volume);
        let pods = objects::of_volume(&self.paths.pods(), volume);
        tokio::select! {
            changed = self.api.changed(&sets, &look.sets_at) => changed.map_err(api),
            changed = self.api.changed(&pods, &look.pods_at) => changed.map_err(api),
            () = tokio::time::sleep_until(until) => Ok(()),
        }
    }

    async fn end(&self, helper: &HelperObjects) -> Result<(), Error> {
        let (collection, object) = match (&helper.set, &helper.pod) {
            (Some(set), _) => (self.paths.sets(), set),
            (None, Some(pod)) => (self.paths.pods(), pod),
            (None, None) => return Ok(()),
        };
        let path = format!("{collection}/{}", objects::name_of(object));
        // The set stays listed until its pod is gone, so the node is seen
        // to have the disk for all that time.
        self.api
            .delete(&path, &objects::uid_of(object).0, true)
            .await
            .map_err(api)?;
        Ok(())
    }

    /// Sets the disk's volume to be kept when its claim is deleted, before
    /// anything can be written to it.
    async fn keep_the_disk(&self, volume: &str) -> Result<(), Error> {
        let path = self.paths.claim(volume);
        let claim = self.api.get(&path).await.map_err(api)?.ok_or_else(|| {
            Error::FailedPrecondition(format!(
                "volume {volume}: its disk's claim {} is gone from namespace {}: bind the disk \
                 again (docs/runbooks/disk-volumes.md)",
                objects::claim_name(volume),
                self.paths.namespace
            ))
        })?;
        let Some(name) = claim["spec"]["volumeName"].as_str() else {
            return Err(Error::Unavailable(format!(
                "volume {volume}: its disk's claim {} is not bound yet",
                objects::claim_name(volume)
            )));
        };
        let path = format!("/api/v1/persistentvolumes/{name}");
        let mut disk = self.api.get(&path).await.map_err(api)?.ok_or_else(|| {
            Error::FailedPrecondition(format!(
                "volume {volume}: its disk {name} is gone from the cluster"
            ))
        })?;
        let policy = &mut disk["spec"]["persistentVolumeReclaimPolicy"];
        if policy.as_str() == Some("Retain") {
            return Ok(());
        }
        *policy = serde_json::json!("Retain");
        self.api.replace(&path, &disk).await.map_err(api)
    }

    /// Tells the workload's claim. Best effort: the call's answer carries
    /// the same words.
    async fn tell(&self, volume: &str, on: &NodeName, why: Waiting, message: &str) {
        let claim = match self.api.get(&self.paths.claim(volume)).await {
            Ok(claim) => claim.as_ref().and_then(objects::claim_served),
            Err(_) => None,
        };
        let Some(claim) = claim else { return };
        let about = format!("{on} {why:?}");
        if let Err(e) = tell(&*self.api, &claim, WAITING_REASON, &about, message).await {
            eprintln!("volume {volume}: no event on its claim: {e}");
        }
    }
}

/// Takes the hold off `pod`. One changed since it was read is left: the
/// caller looks again.
///
/// # Errors
///
/// [`Error::Unavailable`]: the API refused or was not reached.
pub async fn lift_hold(
    kube: &dyn Api,
    paths: &Paths,
    pod: &serde_json::Value,
) -> Result<(), Error> {
    let path = format!("{}/{}", paths.pods(), objects::name_of(pod));
    match kube.replace(&path, &objects::without_hold(pod)).await {
        Ok(())
        | Err(KubeError::Refused {
            status: 404 | 409, ..
        }) => Ok(()),
        Err(e) => Err(api(e)),
    }
}

/// Writes an event on `claim`, or counts it on the one already there.
///
/// # Errors
///
/// [`KubeError`].
pub async fn tell(
    kube: &dyn Api,
    claim: &objects::ClaimRef,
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

/// What a call that waits says: the node, the step, and what to do when it
/// is a person's turn.
fn waiting(volume: &str, on: &NodeName, why: Waiting) -> String {
    let step = match why {
        Waiting::Mounting => format!("its disk is being mounted on node {on}"),
        Waiting::HostStillWriting => {
            format!("node {on} has its disk, and a host there still has the volume open")
        }
        Waiting::Unmounting => format!("node {on} is unmounting its disk"),
        Waiting::NodeNotAnswering => format!(
            "node {on} has its disk and does not answer. If the node is off, say so: `kubectl \
             taint node {on} {OUT_OF_SERVICE_TAINT}=nodeshutdown:NoExecute`, or delete the node. \
             Only after it is powered off: a node that still runs would go on writing to the disk \
             (docs/runbooks/disk-volumes.md)"
        ),
    };
    format!("volume {volume}: {step}")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::disk_objects::{ClaimRef, disk_claim};
    use crate::fake_cluster::FakeCluster;

    const ID: &str = "0f8fad5b-d9cb-469f-a165-70867728950e";

    fn node(name: &str) -> NodeName {
        NodeName(name.into())
    }

    /// Two ready nodes and a volume's bound disk.
    fn cluster() -> (Arc<FakeCluster>, DiskHolding) {
        let cluster = FakeCluster::new("disks");
        cluster.add_node("a");
        cluster.add_node("b");
        let claim = ClaimRef {
            namespace: "apps".into(),
            name: "data".into(),
            uid: "claim-uid".into(),
        };
        let mut disk = disk_claim(ID, "fast", 1 << 30, &node("a"), Some(&claim));
        disk["spec"]["volumeName"] = json!("pv-1");
        cluster.put("/api/v1/namespaces/disks/persistentvolumeclaims", disk);
        cluster.put(
            "/api/v1/persistentvolumes",
            json!({
                "metadata": {"name": "pv-1"},
                "spec": {"persistentVolumeReclaimPolicy": "Delete"},
            }),
        );
        let holding = DiskHolding {
            api: cluster.clone(),
            paths: Paths {
                namespace: "disks".into(),
            },
            image: HelperImage {
                image: "example/agentfs:1".into(),
                pull_policy: "IfNotPresent".into(),
                pull_secrets: vec![],
            },
            limit: Duration::from_millis(300),
        };
        (cluster, holding)
    }

    fn unavailable(r: Result<(), Error>) -> String {
        match r {
            Err(Error::Unavailable(message)) => message,
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn an_attach_keeps_the_disk_then_opens_it_and_is_repeatable() {
        let (cluster, holding) = cluster();
        holding.open(ID, &node("a")).await.unwrap();
        let pv = cluster.at("/api/v1/persistentvolumes/pv-1").unwrap();
        assert_eq!(pv["spec"]["persistentVolumeReclaimPolicy"], "Retain");
        let first = cluster.helper_pods();
        holding.open(ID, &node("a")).await.unwrap();
        assert_eq!(cluster.helper_pods(), first, "the helper is not made again");
    }

    /// The whole drain: the old node's helper ends, the disk is let go by
    /// its node plugin, and only then does the other node get it.
    #[tokio::test]
    async fn a_disk_moves_only_after_its_node_let_it_go() {
        let (cluster, holding) = cluster();
        holding.open(ID, &node("a")).await.unwrap();
        cluster.keep_host("a", true);
        let message = unavailable(holding.let_go(ID, &node("a")).await);
        assert!(message.contains("still has the volume open"), "{message}");
        let message = unavailable(holding.open(ID, &node("b")).await);
        assert!(message.contains("node a"), "{message}");
        cluster.keep_host("a", false);
        let message = unavailable(holding.let_go(ID, &node("a")).await);
        assert!(message.contains("unmounting"), "{message}");
        assert_eq!(cluster.helper_nodes(), ["a"]);

        // The node plugin answers while the detach waits.
        let detach = tokio::spawn({
            let mut holding = holding.clone();
            holding.limit = Duration::from_secs(20);
            async move { holding.let_go(ID, &node("a")).await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        cluster.lift_holds();
        detach.await.unwrap().unwrap();
        assert_eq!(cluster.helper_nodes(), [""; 0]);
        holding.open(ID, &node("b")).await.unwrap();
        assert_eq!(cluster.helper_nodes(), ["b"]);
    }

    /// A node that is only silent keeps its disk, and the claim says what to
    /// do; one that is said to be off loses it.
    #[tokio::test]
    async fn a_silent_node_keeps_its_disk_until_it_is_said_to_be_off() {
        let (cluster, holding) = cluster();
        holding.open(ID, &node("a")).await.unwrap();
        cluster.silence("a", false);
        for told in 1..=2 {
            let started = std::time::Instant::now();
            let message = unavailable(holding.let_go(ID, &node("a")).await);
            assert!(message.contains(OUT_OF_SERVICE_TAINT), "{message}");
            assert!(started.elapsed() < holding.limit, "answered at once");
            let events = cluster.all("/api/v1/namespaces/apps/events");
            assert_eq!(events.len(), 1, "{events:?}");
            assert_eq!(events[0]["count"], told);
            assert_eq!(events[0]["involvedObject"]["uid"], "claim-uid");
        }
        unavailable(holding.open(ID, &node("b")).await);
        assert_eq!(cluster.helper_nodes(), ["a"]);
        cluster.silence("a", true);
        holding.let_go(ID, &node("a")).await.unwrap();
        holding.open(ID, &node("b")).await.unwrap();
        assert_eq!(cluster.helper_nodes(), ["b"]);
    }

    /// A helper the scheduler never placed is let go by the controller.
    #[tokio::test]
    async fn a_helper_that_was_never_placed_does_not_keep_the_disk() {
        let (cluster, holding) = cluster();
        cluster.place_nothing();
        unavailable(holding.open(ID, &node("a")).await);
        holding.let_go(ID, &node("a")).await.unwrap();
        assert_eq!(cluster.helper_nodes(), [""; 0]);
    }

    #[tokio::test]
    async fn two_attaches_at_once_never_both_answer() {
        let (_, holding) = cluster();
        let to = |name: &'static str| {
            let holding = holding.clone();
            async move { holding.open(ID, &node(name)).await }
        };
        let (a, b) = tokio::join!(to("a"), to("b"));
        assert!(a.is_err() || b.is_err(), "{a:?} {b:?}");
    }

    #[tokio::test]
    async fn a_volume_without_a_disk_is_let_go_at_once() {
        let (_, holding) = cluster();
        holding.let_go("another", &node("a")).await.unwrap();
    }

    #[tokio::test]
    async fn a_disk_whose_claim_is_gone_is_not_replaced() {
        let (_, holding) = cluster();
        let e = holding.open("another", &node("a")).await.unwrap_err();
        assert!(matches!(e, Error::FailedPrecondition(_)), "{e:?}");
    }
}
