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
use crate::params::{HOME_REMOTE, HomeKind, HomeParams, VolumeParams, is_ephemeral, pod_context};
use crate::records::{self, ClaimKind, ClaimRecord, RECORD_VERSION};
use crate::server_home::{Login, ServerRepository, secret_name};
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

impl NodeService {
    /// On the chart's git server, the volume's login as the kubelet brought
    /// it from the Secret the PV names (`nodePublishSecretRef`), stored
    /// before the host starts: `FAILED_PRECONDITION` when it is missing or
    /// names another repository.
    fn store_server_login(
        &self,
        handle: &str,
        volume_context: &HashMap<String, String>,
        secrets: &HashMap<String, String>,
    ) -> Result<(), Error> {
        if !volume_context.contains_key(HOME_REMOTE) {
            return Ok(());
        }
        let params = VolumeParams::from_static(handle, volume_context)
            .map_err(|e| Error::InvalidArgument(e.to_string()))?;
        let Some(home) = params
            .home
            .as_ref()
            .filter(|h| h.kind() == HomeKind::Server)
        else {
            return Ok(());
        };
        let Some(install) = &home.install else {
            return Err(Error::InvalidArgument(
                "a volume on the chart's git server names its install".into(),
            ));
        };
        let repo = ServerRepository::new(install.clone(), params.name.clone())
            .map_err(|e| Error::InvalidArgument(e.to_string()))?;
        let login = Login::from_secrets(secrets).ok_or_else(|| {
            Error::FailedPrecondition(format!(
                "volume {handle} is on the chart's git server, and NodePublish brought no login: \
                 its PV must name the Secret {} (nodePublishSecretRef, which the class's \
                 csi.storage.k8s.io/node-publish-secret-name sets)",
                secret_name(
                    handle
                        .split(crate::controller::HOME_ID_MARK)
                        .next()
                        .unwrap_or(handle)
                )
            ))
        })?;
        if login.username != repo.username() {
            return Err(Error::FailedPrecondition(format!(
                "volume {handle}'s login is for {}, not its repository {repo}: its PV names \
                 another volume's Secret",
                login.username
            )));
        }
        self.supervisor.store_login(handle, &login)
    }

    /// The view NodePublish opens: the claim's own volume, or a fork
    /// claim's fork in its source's, from its `csi.json`; a remote-backed
    /// volume's root (its `homeRemote` and `volumeId` in the context), its
    /// `csi.json` written so its host lays the cache out; or a static PV
    /// over a kept volume, adopted (its `csi.json` written) only over a tree
    /// volume of the asked name.
    async fn resolve(
        &self,
        handle: &str,
        volume_context: &HashMap<String, String>,
    ) -> Result<(String, TreeRef), Error> {
        let config = self.supervisor.config();
        let layout = &config.layout;
        let found = inspect(layout, handle)?;
        if found == Found::Other {
            return Err(recording_format(layout, handle));
        }
        let remote_context = volume_context.contains_key(HOME_REMOTE);
        if let Some(record) = records::load_claim(layout, handle)? {
            // The claim record is this node's knowledge of the volume: a
            // context that says remote-backed never turns a node-homed
            // volume or a fork claim into one.
            if remote_context && !matches!(record.claim, ClaimKind::Remote { .. }) {
                return Err(Error::FailedPrecondition(format!(
                    "volume {handle} is not remote-backed on node {}: its claim record names \
                     a node-homed volume or a fork claim, and the PV's context names a home",
                    config.node_id
                )));
            }
            return match record.claim {
                ClaimKind::Volume { .. } => Ok((handle.to_owned(), TreeRef::Root)),
                // A remote-backed volume's cache, served or laid out by its host.
                ClaimKind::Remote { .. } => Ok((handle.to_owned(), TreeRef::Root)),
                // A fork claim's view: its fork, on its source volume's host.
                ClaimKind::Fork { source } => {
                    let key = ForkKey::parse(handle).map_err(|e| Error::Internal(e.to_string()))?;
                    Ok((source, TreeRef::Fork(key)))
                }
            };
        }
        let params = || {
            VolumeParams::from_static(handle, volume_context)
                .map_err(|e| Error::InvalidArgument(e.to_string()))
        };
        if remote_context && matches!(found, Found::Volume(_)) {
            // A node-homed volume's state with no claim record (a kept
            // volume): never served as a remote-backed cache.
            return Err(Error::FailedPrecondition(format!(
                "volume {handle} is not remote-backed on node {}: a node-homed volume's state \
                 is here, and the PV's context names a home",
                config.node_id
            )));
        }
        if remote_context
            && let params = params()?
            && let Some(HomeParams {
                remote,
                id: Some(id),
                install,
            }) = &params.home
        {
            // One PV per remote-backed volume: another PV of the same
            // volume on this node would run it twice. (Kubernetes orders
            // attaches per PV, so one on another node is not seen here.)
            if let Some(other) = records::remote_handles_of(layout, *id)
                .into_iter()
                .find(|other| other != handle)
            {
                return Err(Error::FailedPrecondition(format!(
                    "remote-backed volume {} is the volume of PV handle {other} on node {} \
                     already: give each remote-backed volume one PV",
                    id.0.hyphenated(),
                    config.node_id
                )));
            }
            // A remote-backed volume: its claim record names its home, and
            // its host lays the cache out (or serves the one left here).
            crate::volume::profile_config(layout, &params.profile)?;
            records::store_claim(
                layout,
                handle,
                &ClaimRecord {
                    v: RECORD_VERSION,
                    capacity_bytes: 0,
                    claim: ClaimKind::Remote {
                        name: params.name.clone(),
                        profile: params.profile.clone(),
                        home: remote.clone(),
                        id: *id,
                        install: install.as_ref().map(|i| i.as_str().to_owned()),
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
        let params = params()?;
        if identity.name != params.name {
            return Err(Error::AlreadyExists(format!(
                "volume {handle} holds agentfs volume {}, not {}",
                identity.name, params.name
            )));
        }
        self.supervisor.ensure(handle, &params).await?;
        records::store_claim(
            layout,
            handle,
            &ClaimRecord {
                v: RECORD_VERSION,
                capacity_bytes: 0,
                claim: ClaimKind::Volume {
                    name: params.name.clone(),
                    profile: params.profile.clone(),
                },
            },
        )?;
        eprintln!(
            "adopted volume {handle} (agentfs volume {}, profile {}) through a static PV",
            params.name, params.profile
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
        self.store_server_login(&handle, &req.volume_context, &req.secrets)?;
        let (volume, tree) = self.resolve(&handle, &req.volume_context).await?;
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
