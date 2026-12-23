//! The CSI Node service (docs/csi.md): validates the calls, resolves the
//! claim, and hands them to the [`Supervisor`]. There is no stage step:
//! NodePublish opens the pod's view at the kubelet's target on the volume's
//! host. NodeGetInfo reports this node's topology
//! ([`crate::identity::TOPOLOGY_KEY`]) and the plugin's
//! ([`crate::identity::PLUGIN_TOPOLOGY_KEY`]), which the kubelet puts on
//! the node as labels and the PVs' node affinity matches.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tonic::{Request, Response, Status};

use crate::csi::v1::node_server::Node;
use crate::csi::v1::node_service_capability::{self, rpc};
use crate::csi::v1::volume_capability::access_mode::Mode;
use crate::csi::v1::{
    NodeGetCapabilitiesRequest, NodeGetCapabilitiesResponse, NodeGetInfoRequest,
    NodeGetInfoResponse, NodePublishVolumeRequest, NodePublishVolumeResponse,
    NodeServiceCapability, NodeStageVolumeRequest, NodeStageVolumeResponse,
    NodeUnpublishVolumeRequest, NodeUnpublishVolumeResponse, NodeUnstageVolumeRequest,
    NodeUnstageVolumeResponse, VolumeCapability,
};
use agentfs_contracts::host::TreeRef;
use agentfs_contracts::ports::Found;

use agentfs_contracts::name::ForkKey;

use crate::controller::{inspect, recording_format};
use crate::error::Error;
use crate::layout::validate_handle;
use agentfs_contracts::identity::{IDENTITY_KEY, IdentityError, LoginKind};
use agentfs_contracts::volume::VolumeHome;

use crate::params::{ParamError, VolumeContext, VolumeParams, is_ephemeral, pod_context};
use crate::records::{self, CLAIM_RECORD_VERSION, ClaimKind, ClaimRecord, ClaimState};
use crate::server_home::{Login, producer_secret_name, secret_name};
use crate::supervisor::{Supervisor, ViewSpec};
use crate::volume::check_capability;

/// What an inline ephemeral volume is told.
pub const EPHEMERAL_REFUSED: &str = "inline ephemeral volumes are not supported \
    (volumeLifecycleModes: Persistent): use a PersistentVolumeClaim of an agentfs StorageClass";

#[derive(Debug, Clone)]
pub struct NodeService {
    supervisor: Arc<Supervisor>,
}

impl NodeService {
    pub fn new(supervisor: Arc<Supervisor>) -> Self {
        Self { supervisor }
    }
}

fn required(value: &str, what: &str) -> Result<(), Error> {
    if value.is_empty() {
        Err(Error::InvalidArgument(format!("{what} is required")))
    } else {
        Ok(())
    }
}

fn absolute(value: &str, what: &str) -> Result<PathBuf, Error> {
    required(value, what)?;
    let path = Path::new(value);
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Err(Error::InvalidArgument(format!(
            "{what} {value:?} is not an absolute path"
        )))
    }
}

fn capability(cap: Option<&VolumeCapability>) -> Result<Mode, Error> {
    check_capability(
        cap.ok_or_else(|| Error::InvalidArgument("the volume capability is required".into()))?,
    )
}

fn handle(volume_id: &str) -> Result<&str, Error> {
    required(volume_id, "the volume id")?;
    validate_handle(volume_id).map_err(|e| Error::NotFound(e.to_string()))?;
    Ok(volume_id)
}

fn node_capability(t: rpc::Type) -> NodeServiceCapability {
    NodeServiceCapability {
        r#type: Some(node_service_capability::Type::Rpc(
            node_service_capability::Rpc { r#type: t as i32 },
        )),
    }
}

/// What a NodePublish's volume context names.
enum NodeClaim {
    /// The six keys: a claim's volume.
    Claim(Box<VolumeParams>),
    /// A fork claim's context, or one naming no volume at all: the claim
    /// record decides.
    None,
}

impl NodeClaim {
    fn params(&self) -> Option<&VolumeParams> {
        match self {
            Self::Claim(params) => Some(params),
            Self::None => None,
        }
    }
}

/// The claim a volume context names. A context with `profile`, or whose
/// keys do not read ([`VolumeContext::parse`]: a missing one, a bad rule,
/// an identity whose volume id is not the handle), is `INVALID_ARGUMENT`.
fn claim(handle: &str, context: &HashMap<String, String>) -> Result<NodeClaim, Error> {
    match VolumeContext::parse(handle, context) {
        Ok(VolumeContext::Claim(params)) => Ok(NodeClaim::Claim(params)),
        Ok(VolumeContext::Fork { .. }) | Err(ParamError::Identity(IdentityError::Missing)) => {
            Ok(NodeClaim::None)
        }
        Err(e) => Err(Error::InvalidArgument(e.to_string())),
    }
}

/// The `<pv>` of the login Secret `agentfs-home-<pv>` that this driver's
/// PersistentVolume of handle `handle`, among `pvs`, names
/// (`nodePublishSecretRef`): the PV's own name for a PV CreateVolume made,
/// the kept PV's for a kept volume bound again. The producer Secret is
/// `agentfs-producer-<pv>` beside it. None when no PV of the handle names
/// such a Secret. Pure: the upgrade's one decision of which Secrets a
/// publish is of.
pub(crate) fn pv_of_handle(pvs: &[serde_json::Value], handle: &str) -> Option<String> {
    pvs.iter().find_map(|pv| {
        let csi = pv.get("spec")?.get("csi")?;
        if csi.get("driver")?.as_str()? != crate::DRIVER_NAME
            || csi.get("volumeHandle")?.as_str()? != handle
        {
            return None;
        }
        let secret = csi.get("nodePublishSecretRef")?.get("name")?.as_str()?;
        let pv = secret.strip_prefix(crate::server_home::SECRET_PREFIX)?;
        (!pv.is_empty() && secret == secret_name(pv)).then(|| pv.to_owned())
    })
}

impl NodeService {
    /// For a volume homed or mirrored on the chart's git server
    /// (`serverMirror`), the volume's writer login as the kubelet
    /// brought it from the Secret the PV names (`nodePublishSecretRef`),
    /// stored before the host starts: `FAILED_PRECONDITION` when it is
    /// missing, or its user is not the writer of this claim's volume id
    /// (another volume's Secret). The producer's login is never written on
    /// a node.
    fn store_server_login(
        &self,
        handle: &str,
        params: &VolumeParams,
        secrets: &HashMap<String, String>,
    ) -> Result<(), Error> {
        if !matches!(params.home(), VolumeHome::Server(_))
            && params.identity.server_mirror.is_none()
        {
            return Ok(());
        }
        let login = Login::from_secrets(secrets).ok_or_else(|| {
            Error::FailedPrecondition(format!(
                "volume {handle} is on the chart's git server, and NodePublish brought no login: \
                 its PV must name its own Secret agentfs-home-<pv> (nodePublishSecretRef, which \
                 the class's csi.storage.k8s.io/node-publish-secret-name sets)"
            ))
        })?;
        match login.user() {
            Ok(user) if user.volume == params.id() && user.kind == LoginKind::Writer => {}
            _ => {
                return Err(Error::FailedPrecondition(format!(
                    "volume {handle}'s login is {:?}, not a writer of volume {handle}: its PV \
                     names another volume's Secret",
                    login.username
                )));
            }
        }
        self.supervisor.store_login(handle, &login)
    }

    /// For a volume a release before the producer Secret made, whose
    /// `agentfs-home-<pv>` the kubelet brought with the producer login
    /// beside the writer's ([`Login::older_producer`]): the producer
    /// Secret `agentfs-producer-<pv>` created with it, once, as CreateVolume
    /// makes it for a new volume. Its `<pv>`, which the call does not
    /// carry, is the one the PV of the handle names in its login Secret
    /// ([`pv_of_handle`]).
    /// An extra: a failure is logged, the publish goes on, and the next
    /// publish tries again. Nothing for a Secret with no producer login, or
    /// one of another volume or kind.
    async fn give_producer_secret(
        &self,
        handle: &str,
        params: &VolumeParams,
        secrets: &HashMap<String, String>,
    ) {
        let Some(producer) = Login::older_producer(secrets) else {
            return;
        };
        match producer.user() {
            Ok(user) if user.volume == params.id() && user.kind == LoginKind::Producer => {}
            _ => {
                eprintln!(
                    "volume {handle}: its Secret's producerUsername {:?} is not a producer of \
                     volume {handle}; no producer Secret made from it",
                    producer.username
                );
                return;
            }
        }
        let Some(repository) = crate::controller::server_repos(&params.identity)
            .first()
            .map(|repo| repo.path().to_string())
        else {
            return;
        };
        let namespace = self.supervisor.config().plugin.namespace.clone();
        let made = async {
            let kube = crate::kube::Kube::in_cluster().map_err(|e| e.to_string())?;
            let (pvs, _) = kube
                .list("/api/v1/persistentvolumes")
                .await
                .map_err(|e| e.to_string())?;
            let pv = pv_of_handle(&pvs, handle).ok_or_else(|| {
                format!("no PV of this driver names volume {handle} and an agentfs-home Secret")
            })?;
            let name = producer_secret_name(&pv);
            crate::controller::create_login_secret(&namespace, &name, &repository, Some(&producer))
                .await
                .map(|made| (name, made))
                .map_err(|e| e.to_string())
        };
        match made.await {
            Ok((name, crate::kube::Made::Created)) => eprintln!(
                "volume {handle}: Secret {name} made with the producer login its older Secret \
                 held (docs/runbooks/upgrading-the-csi-driver.md)"
            ),
            Ok((_, crate::kube::Made::AlreadyExists)) => {}
            Err(why) => eprintln!(
                "volume {handle}: its Secret holds the producer login of an older release, and \
                 its producer Secret was not made: {why}; the next publish tries again"
            ),
        }
    }

    /// The view NodePublish opens: the claim's own volume, or a fork
    /// claim's fork in its source's, from its `csi.json`; a remote-backed
    /// volume's root (its identity names a home), its `csi.json` written so
    /// its host lays the cache out; or a static PV over a kept volume,
    /// adopted (its `csi.json` written) only over a tree volume of the
    /// identity's name and id.
    ///
    /// The claim record agrees with the PV's context: one missing, of an
    /// older release (named profiles), or with other settings is written
    /// again from the context while no host serves the volume (a node-homed
    /// volume ensured first), and `UNAVAILABLE` while one does. That is how
    /// a rebind to a static PV changes a volume's settings.
    async fn resolve(&self, handle: &str, claim: &NodeClaim) -> Result<(String, TreeRef), Error> {
        let params = claim.params();
        let config = self.supervisor.config();
        let layout = &config.layout;
        let found = inspect(layout, handle)?;
        if found == Found::Other {
            return Err(recording_format(layout, handle));
        }
        let remote_context = params.is_some_and(VolumeParams::is_remote);
        let state = records::load_claim_state(layout, handle)?;
        if let ClaimState::Current(record) = &state {
            // The claim record is this node's knowledge of the volume: a
            // context never turns a node-homed volume or a fork claim into
            // a remote-backed one, nor the reverse.
            let remote_record = matches!(record.claim, ClaimKind::Remote { .. });
            if params.is_some() && remote_context != remote_record {
                return Err(Error::FailedPrecondition(format!(
                    "volume {handle} is {} on node {}: its claim record names {}, and the PV's \
                     context {}",
                    if remote_record {
                        "remote-backed"
                    } else {
                        "not remote-backed"
                    },
                    config.node_id,
                    if remote_record {
                        "a home"
                    } else {
                        "a node-homed volume or a fork claim"
                    },
                    if remote_context {
                        "names a home"
                    } else {
                        "names none"
                    },
                )));
            }
            match (&record.claim, params) {
                (ClaimKind::Fork { source }, _) => {
                    let key = ForkKey::parse(handle).map_err(|e| Error::Internal(e.to_string()))?;
                    return Ok((source.clone(), TreeRef::Fork(key)));
                }
                (
                    ClaimKind::Volume { settings, .. } | ClaimKind::Remote { settings, .. },
                    Some(p),
                ) if *settings != p.settings() => {}
                (ClaimKind::Volume { .. } | ClaimKind::Remote { .. }, _) => {
                    return Ok((handle.to_owned(), TreeRef::Root));
                }
            }
        }
        let Some(params) = params else {
            return match (state, &found) {
                (ClaimState::Old(_), _) => Err(records::load_claim(layout, handle)
                    .err()
                    .unwrap_or_else(|| Error::Internal("an old claim record".into()))),
                (_, Found::Volume(_)) => Err(Error::InvalidArgument(format!(
                    "volume {handle}: its volume context has no {IDENTITY_KEY} record, so names \
                     no claim"
                ))),
                _ => Err(Error::NotFound(format!(
                    "no volume {handle} on node {} under {}; the pod waits",
                    config.node_id,
                    layout.base.display()
                ))),
            };
        };
        if params.is_remote() {
            if matches!(found, Found::Volume(_)) {
                // A node-homed volume's state (a kept volume): never served
                // as a remote-backed cache.
                return Err(Error::FailedPrecondition(format!(
                    "volume {handle} is not remote-backed on node {}: a node-homed volume's \
                     state is here, and the PV's context names a home",
                    config.node_id
                )));
            }
            // Under the volume's start lock, so no host starts while its
            // record is rewritten.
            let _start = self.supervisor.hold_start(handle).await;
            if self.supervisor.serves(handle) {
                return Err(Error::Unavailable(format!(
                    "volume {handle} is served on this node: its settings change only while it \
                     is not"
                )));
            }
            let home = params.home().remote().ok_or_else(|| {
                Error::Internal(format!(
                    "volume {handle}: a remote-backed home names no remote"
                ))
            })?;
            // A cache made from one home is never served against another,
            // nor as another volume.
            let capacity_bytes = match records::load_claim_state(layout, handle)? {
                ClaimState::Current(ClaimRecord {
                    capacity_bytes,
                    claim: ClaimKind::Remote { home: held, id, .. },
                    ..
                }) => {
                    if held != home || id != params.id() {
                        return Err(Error::FailedPrecondition(format!(
                            "volume {handle} on node {} is a cache of volume {} on {held}, and \
                             the PV's context names volume {} on {home}",
                            config.node_id,
                            id.0.hyphenated(),
                            params.handle(),
                        )));
                    }
                    capacity_bytes
                }
                _ => 0,
            };
            let install = match params.home() {
                VolumeHome::Server(repo) => Some(repo.install().as_str().to_owned()),
                _ => None,
            };
            // A remote-backed volume: its claim record names its home, and
            // its host lays the cache out (or serves the one left here).
            records::store_claim(
                layout,
                handle,
                &ClaimRecord {
                    v: CLAIM_RECORD_VERSION,
                    capacity_bytes,
                    claim: ClaimKind::Remote {
                        name: params.name().clone(),
                        settings: params.settings(),
                        home,
                        id: params.id(),
                        install,
                    },
                },
            )?;
            return Ok((handle.to_owned(), TreeRef::Root));
        }
        let Found::Volume(identity) = found else {
            return Err(Error::NotFound(format!(
                "no volume {handle} on node {} under {}; the pod waits",
                config.node_id,
                layout.base.display()
            )));
        };
        if identity.name != *params.name() || identity.id != params.id() {
            return Err(Error::AlreadyExists(format!(
                "volume {handle} holds agentfs volume {} ({}), not {} ({})",
                identity.name,
                identity.id.0.hyphenated(),
                params.name(),
                params.handle()
            )));
        }
        let capacity_bytes = match &state {
            ClaimState::Current(record) => record.capacity_bytes,
            _ => 0,
        };
        self.supervisor.ensure(handle, params).await?;
        records::store_claim(
            layout,
            handle,
            &ClaimRecord {
                v: CLAIM_RECORD_VERSION,
                capacity_bytes,
                claim: ClaimKind::Volume {
                    name: params.name().clone(),
                    settings: params.settings(),
                },
            },
        )?;
        eprintln!(
            "adopted volume {handle} (agentfs volume {}) through its PV's context",
            params.name(),
        );
        Ok((handle.to_owned(), TreeRef::Root))
    }
}

#[tonic::async_trait]
impl Node for NodeService {
    async fn node_stage_volume(
        &self,
        _request: Request<NodeStageVolumeRequest>,
    ) -> Result<Response<NodeStageVolumeResponse>, Status> {
        Err(Status::unimplemented(
            "agentfs-csi has no stage step (no STAGE_UNSTAGE_VOLUME): NodePublish opens the view",
        ))
    }

    async fn node_unstage_volume(
        &self,
        _request: Request<NodeUnstageVolumeRequest>,
    ) -> Result<Response<NodeUnstageVolumeResponse>, Status> {
        Err(Status::unimplemented(
            "agentfs-csi has no stage step (no STAGE_UNSTAGE_VOLUME)",
        ))
    }

    async fn node_publish_volume(
        &self,
        request: Request<NodePublishVolumeRequest>,
    ) -> Result<Response<NodePublishVolumeResponse>, Status> {
        let req = request.into_inner();
        required(&req.volume_id, "the volume id")?;
        let target = absolute(&req.target_path, "the target path")?;
        let mode = capability(req.volume_capability.as_ref())?;
        if is_ephemeral(&req.volume_context) {
            return Err(Error::InvalidArgument(EPHEMERAL_REFUSED.into()).into());
        }
        let handle = handle(&req.volume_id)?.to_owned();
        let pod = pod_context(&req.volume_context, &self.supervisor.config().node_id)
            .map_err(|e| Error::InvalidArgument(e.to_string()))?;
        let claim = claim(&handle, &req.volume_context)?;
        if let Some(params) = claim.params() {
            self.store_server_login(&handle, params, &req.secrets)?;
            self.give_producer_secret(&handle, params, &req.secrets)
                .await;
        }
        let (volume, tree) = self.resolve(&handle, &claim).await?;
        self.supervisor
            .publish(ViewSpec {
                handle,
                volume,
                tree,
                target,
                read_only: req.readonly || mode == Mode::SingleNodeReaderOnly,
                pod,
            })
            .await?;
        Ok(Response::new(NodePublishVolumeResponse {}))
    }

    async fn node_unpublish_volume(
        &self,
        request: Request<NodeUnpublishVolumeRequest>,
    ) -> Result<Response<NodeUnpublishVolumeResponse>, Status> {
        let req = request.into_inner();
        required(&req.volume_id, "the volume id")?;
        let target = absolute(&req.target_path, "the target path")?;
        if validate_handle(&req.volume_id).is_ok() {
            self.supervisor.unpublish(&req.volume_id, &target).await?;
        }
        Ok(Response::new(NodeUnpublishVolumeResponse {}))
    }

    async fn node_get_capabilities(
        &self,
        _request: Request<NodeGetCapabilitiesRequest>,
    ) -> Result<Response<NodeGetCapabilitiesResponse>, Status> {
        Ok(Response::new(NodeGetCapabilitiesResponse {
            capabilities: [rpc::Type::SingleNodeMultiWriter]
                .into_iter()
                .map(node_capability)
                .collect(),
        }))
    }

    async fn node_get_info(
        &self,
        _request: Request<NodeGetInfoRequest>,
    ) -> Result<Response<NodeGetInfoResponse>, Status> {
        let node_id = self.supervisor.config().node_id.clone();
        Ok(Response::new(NodeGetInfoResponse {
            accessible_topology: Some(crate::controller::node_topology(&node_id)),
            node_id,
            max_volumes_per_node: 0,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::pv_of_handle;
    use serde_json::json;

    fn pv(name: &str, driver: &str, handle: &str, secret: Option<&str>) -> serde_json::Value {
        let mut csi = json!({"driver": driver, "volumeHandle": handle});
        if let Some(secret) = secret {
            csi["nodePublishSecretRef"] = json!({"name": secret, "namespace": "agentfs-csi"});
        }
        json!({"metadata": {"name": name}, "spec": {"csi": csi}})
    }

    /// The upgrade names a volume's producer Secret after the login Secret
    /// the PV of its handle names, of this driver only.
    ///
    /// Mutation: take another driver's PV, or the PV's own name over its
    /// Secret's → red.
    #[test]
    fn a_publish_is_of_the_secret_its_handles_pv_names() {
        let driver = crate::DRIVER_NAME;
        let pvs = [
            pv(
                "pvc-other",
                "other.example",
                "h",
                Some("agentfs-home-pvc-other"),
            ),
            pv("pvc-none", driver, "h", None),
            pv("pvc-odd", driver, "h", Some("somebody-else")),
            pv("pvc-1", driver, "h", Some("agentfs-home-pvc-1")),
            pv("pvc-1-again", driver, "g", Some("agentfs-home-pvc-0")),
        ];
        assert_eq!(pv_of_handle(&pvs, "h").as_deref(), Some("pvc-1"));
        assert_eq!(
            pv_of_handle(&pvs, "g").as_deref(),
            Some("pvc-0"),
            "a kept volume bound again keeps its Secrets' name"
        );
        assert_eq!(pv_of_handle(&pvs, "f"), None);
        assert_eq!(pv_of_handle(&pvs[..3], "h"), None);
    }
}
