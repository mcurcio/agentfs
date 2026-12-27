//! The CSI Identity service: the driver's name and version,
//! and its capabilities: the Controller service, served by every node
//! plugin, and volume accessibility constraints, since a node-homed
//! volume lives on one node's disk ([`TOPOLOGY_KEY`]).

use std::collections::HashMap;

use tonic::{Request, Response, Status};

use crate::DRIVER_NAME;
use crate::csi::v1::identity_server::Identity;
use crate::csi::v1::plugin_capability::{self, service};
use crate::csi::v1::{
    GetPluginCapabilitiesRequest, GetPluginCapabilitiesResponse, GetPluginInfoRequest,
    GetPluginInfoResponse, PluginCapability, ProbeRequest, ProbeResponse,
};

/// The topology key of every node-homed agentfs volume: the node whose
/// disk holds it. NodeGetInfo reports it (the kubelet labels the node with
/// it), and CreateVolume answers it, so the PV's node affinity keeps a
/// node-homed volume's pods on its node. A remote-backed volume is not
/// tied to a node: its PV names [`PLUGIN_TOPOLOGY_KEY`] instead.
pub const TOPOLOGY_KEY: &str = "topology.agentfs.mcurcio.github.io/node";

/// The topology key every node plugin reports as `"true"` from
/// NodeGetInfo, so the kubelet labels each node once the plugin has
/// registered there (the label stays when the plugin leaves; a plugin of an
/// older release reports no such key, so its node lacks it until its pod is
/// replaced: docs/csi.md). A remote-backed volume's PV selects it: any node lays the
/// volume out from its home, but only a node running agentfs can serve it.
pub const PLUGIN_TOPOLOGY_KEY: &str = "topology.agentfs.mcurcio.github.io/plugin";

/// The topology key a node plugin that can use volumes' own disks
/// reports as `"true"`. The PV of a volume on its own disk selects it: the
/// disk goes to whichever of these nodes the pod does, and never to a node
/// whose plugin does not know such volumes.
pub const DISK_TOPOLOGY_KEY: &str = "topology.agentfs.mcurcio.github.io/disk";

#[derive(Debug, Clone, Default)]
pub struct IdentityService;

impl IdentityService {
    pub fn new() -> Self {
        Self
    }
}

#[tonic::async_trait]
impl Identity for IdentityService {
    async fn get_plugin_info(
        &self,
        _request: Request<GetPluginInfoRequest>,
    ) -> Result<Response<GetPluginInfoResponse>, Status> {
        Ok(Response::new(GetPluginInfoResponse {
            name: DRIVER_NAME.to_owned(),
            vendor_version: env!("CARGO_PKG_VERSION").to_owned(),
            manifest: HashMap::new(),
        }))
    }

    async fn get_plugin_capabilities(
        &self,
        _request: Request<GetPluginCapabilitiesRequest>,
    ) -> Result<Response<GetPluginCapabilitiesResponse>, Status> {
        let capabilities = [
            service::Type::ControllerService,
            service::Type::VolumeAccessibilityConstraints,
        ]
        .into_iter()
        .map(|t| PluginCapability {
            r#type: Some(plugin_capability::Type::Service(
                plugin_capability::Service { r#type: t as i32 },
            )),
        })
        .collect();
        Ok(Response::new(GetPluginCapabilitiesResponse {
            capabilities,
        }))
    }

    async fn probe(
        &self,
        _request: Request<ProbeRequest>,
    ) -> Result<Response<ProbeResponse>, Status> {
        Ok(Response::new(ProbeResponse { ready: Some(true) }))
    }
}
