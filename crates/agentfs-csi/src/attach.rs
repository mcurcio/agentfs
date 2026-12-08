//! The attach step (docs/csi.md): ControllerPublish and ControllerUnpublish.
//!
//! The CSIDriver says `attachRequired: true`, so Kubernetes attaches every
//! volume of the driver to its pod's node before the kubelet publishes it,
//! and detaches it only once that node's kubelet reports it unmounted. A
//! ReadWriteOnce or ReadWriteOncePod volume is attached to one node at a
//! time: the attach-detach controller refuses a second node (a
//! `FailedAttachVolume` event) until the first is detached. For a remote-backed
//! volume that is the planned move's order: the old node's NodeUnpublish
//! answers only once the home holds every recorded change, so the new
//! node's NodePublish lays out from a home that has it all.
//!
//! Neither call does any work: the order is Kubernetes'.
//!
//! - A remote-backed volume is attached to any node: a context with
//!   `homeRemote`, or this node's claim record of a remote-backed claim;
//!   in a node plugin's own attach, where there is neither a record nor a
//!   context naming a volume, its id `<pv>.home-<remote>`. The controller
//!   Deployment fails closed: a handle with the mark and a context that
//!   names no volume is `NOT_FOUND`, never attached to any node. A
//!   node-homed volume whose handle holds the mark is node-homed by its
//!   record or context.
//! - A node-homed volume, or a fork claim, is attached only to the node
//!   that holds it. A node plugin knows the volumes on its own disk: it
//!   refuses another node for a volume it holds, and refuses itself for one
//!   it does not (`NOT_FOUND`). The controller Deployment
//!   (`agentfs-csi --controller-only`, beside external-attacher) holds no
//!   volume: it attaches a node-homed volume to the node its PV names,
//!   whose node affinity places the pod, and whose NodePublish answers
//!   `NOT_FOUND` for a volume that is not there.
//! - An id that is neither, with a context that names no agentfs volume,
//!   is `NOT_FOUND`.
//!
//! ControllerUnpublish is always a success: nothing was done at attach.

use std::collections::HashMap;
use std::path::Path;

use tonic::{Request, Response, Status};

use crate::controller::home_of_volume_id;
use crate::csi::v1::controller_server::Controller;
use crate::csi::v1::controller_service_capability::{self, rpc};
use crate::csi::v1::{
    ControllerGetCapabilitiesRequest, ControllerGetCapabilitiesResponse,
    ControllerPublishVolumeRequest, ControllerPublishVolumeResponse, ControllerServiceCapability,
    ControllerUnpublishVolumeRequest, ControllerUnpublishVolumeResponse, CreateVolumeRequest,
    CreateVolumeResponse, DeleteVolumeRequest, DeleteVolumeResponse,
    ValidateVolumeCapabilitiesRequest, ValidateVolumeCapabilitiesResponse,
};
use crate::error::Error;
use crate::layout::{Layout, validate_handle};
use crate::params::{HOME_REMOTE, VolumeParams};
use crate::records::{self, ClaimKind};
use crate::volume;

/// The volumes a node plugin holds: those under its base path.
#[derive(Debug, Clone, Copy)]
pub struct Held<'a> {
    pub layout: &'a Layout,
    pub node_id: &'a str,
}

/// What a PV's volume context says the volume is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Context {
    /// A remote-backed volume: any node.
    Remote,
    /// A node-homed volume or a fork claim: one node.
    OnNode,
    /// No agentfs volume.
    Unknown,
}

fn context(handle: &str, attributes: &HashMap<String, String>) -> Context {
    // A static PV of a remote-backed volume, its handle unmarked, is known
    // by its context alone: NodePublish judges the rest of it.
    if attributes.contains_key(HOME_REMOTE) {
        return Context::Remote;
    }
    // A fork claim's context names its source volume.
    if attributes.contains_key("source") {
        return Context::OnNode;
    }
    match VolumeParams::from_static(handle, attributes) {
        Ok(_) => Context::OnNode,
        Err(_) => Context::Unknown,
    }
}

fn required(value: &str, what: &str) -> Result<(), Error> {
    if value.is_empty() {
        Err(Error::InvalidArgument(format!("{what} is required")))
    } else {
        Ok(())
    }
}

fn exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// ControllerPublishVolume: whether the volume may be attached to the node
/// (module docs). The answer carries no publish context.
pub fn publish(
    held: Option<Held<'_>>,
    req: &ControllerPublishVolumeRequest,
) -> Result<ControllerPublishVolumeResponse, Error> {
    required(&req.volume_id, "the volume id")?;
    required(&req.node_id, "the node id")?;
    let cap = req
        .volume_capability
        .as_ref()
        .ok_or_else(|| Error::InvalidArgument("the volume capability is required".into()))?;
    volume::check_capability(cap)?;
    let handle = req.volume_id.as_str();
    let node = req.node_id.as_str();
    let attached = Ok(ControllerPublishVolumeResponse {
        publish_context: HashMap::new(),
    });
    if validate_handle(handle).is_err() {
        return Err(Error::NotFound(format!("volume {handle} does not exist")));
    }
    let context = context(handle, &req.volume_context);
    // This node's claim record names the volume's kind where it has one; a
    // context that names a volume comes next; the remote-backed mark in
    // the handle decides only where neither does, and only in a node
    // plugin's own attach (`held`), which reads the record. The controller
    // Deployment holds no volume: there the context decides, and a mark
    // with no context is no volume (it fails closed).
    let recorded = match &held {
        Some(held) => records::load_claim(held.layout, handle)?
            .map(|record| matches!(record.claim, ClaimKind::Remote { .. })),
        None => None,
    };
    let remote = match (context, recorded) {
        (Context::Remote, _) => true,
        (_, Some(remote)) => remote,
        (Context::OnNode, None) => false,
        (Context::Unknown, None) => held.is_some() && home_of_volume_id(handle).is_some(),
    };
    if remote {
        // Any node lays a remote-backed volume out from its home.
        return attached;
    }
    if let Some(held) = held {
        let here = exists(&held.layout.volume_dir(handle));
        match (here, node == held.node_id) {
            (true, true) => return attached,
            (true, false) => {
                return Err(Error::NotFound(format!(
                    "volume {handle} is on node {}'s disk, not on node {node}: a node-homed \
                     volume is used on its own node",
                    held.node_id
                )));
            }
            (false, true) => {
                return Err(Error::NotFound(format!(
                    "volume {handle} is not on node {node}"
                )));
            }
            (false, false) => {}
        }
    }
    if context == Context::Unknown {
        return Err(Error::NotFound(format!(
            "volume {handle} does not exist: it is on no disk this plugin sees, and its volume \
             context names no agentfs volume"
        )));
    }
    // Its PV's node affinity names its node, and that node's NodePublish
    // finds it or answers NOT_FOUND.
    attached
}

/// ControllerUnpublishVolume: always done, since attaching did nothing.
pub fn unpublish(req: &ControllerUnpublishVolumeRequest) -> Result<(), Error> {
    required(&req.volume_id, "the volume id")
}

fn capability(t: rpc::Type) -> ControllerServiceCapability {
    ControllerServiceCapability {
        r#type: Some(controller_service_capability::Type::Rpc(
            controller_service_capability::Rpc { r#type: t as i32 },
        )),
    }
}

/// The capabilities a Controller service advertises: `with` and the attach
/// step.
pub fn capabilities(with: &[rpc::Type]) -> ControllerGetCapabilitiesResponse {
    ControllerGetCapabilitiesResponse {
        capabilities: with
            .iter()
            .copied()
            .chain([rpc::Type::PublishUnpublishVolume])
            .map(capability)
            .collect(),
    }
}

/// The Controller service of the controller Deployment
/// (`agentfs-csi --controller-only`), which external-attacher calls: the
/// attach step only, holding no volume. Every other call is
/// `UNIMPLEMENTED`: each node plugin provisions its own node's volumes.
#[derive(Debug, Clone, Default)]
pub struct AttachService;

const NODE_PLUGINS_ONLY: &str = "the controller Deployment serves only ControllerPublish and \
                                 ControllerUnpublish; each node plugin serves the other calls";

#[tonic::async_trait]
impl Controller for AttachService {
    async fn create_volume(
        &self,
        _request: Request<CreateVolumeRequest>,
    ) -> Result<Response<CreateVolumeResponse>, Status> {
        Err(Status::unimplemented(NODE_PLUGINS_ONLY))
    }

    async fn delete_volume(
        &self,
        _request: Request<DeleteVolumeRequest>,
    ) -> Result<Response<DeleteVolumeResponse>, Status> {
        Err(Status::unimplemented(NODE_PLUGINS_ONLY))
    }

    async fn controller_publish_volume(
        &self,
        request: Request<ControllerPublishVolumeRequest>,
    ) -> Result<Response<ControllerPublishVolumeResponse>, Status> {
        Ok(Response::new(publish(None, &request.into_inner())?))
    }

    async fn controller_unpublish_volume(
        &self,
        request: Request<ControllerUnpublishVolumeRequest>,
    ) -> Result<Response<ControllerUnpublishVolumeResponse>, Status> {
        unpublish(&request.into_inner())?;
        Ok(Response::new(ControllerUnpublishVolumeResponse {}))
    }

    async fn validate_volume_capabilities(
        &self,
        _request: Request<ValidateVolumeCapabilitiesRequest>,
    ) -> Result<Response<ValidateVolumeCapabilitiesResponse>, Status> {
        Err(Status::unimplemented(NODE_PLUGINS_ONLY))
    }

    async fn controller_get_capabilities(
        &self,
        _request: Request<ControllerGetCapabilitiesRequest>,
    ) -> Result<Response<ControllerGetCapabilitiesResponse>, Status> {
        Ok(Response::new(capabilities(&[])))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::csi::v1::VolumeCapability;
    use crate::csi::v1::volume_capability::access_mode::Mode;
    use crate::csi::v1::volume_capability::{AccessMode, AccessType, MountVolume};

    fn layout(base: PathBuf) -> Layout {
        Layout {
            node_state: base.join("node"),
            profiles: base.join("profiles"),
            base,
        }
    }

    fn request(id: &str, node: &str, context: &[(&str, &str)]) -> ControllerPublishVolumeRequest {
        ControllerPublishVolumeRequest {
            volume_id: id.into(),
            node_id: node.into(),
            volume_capability: Some(VolumeCapability {
                access_mode: Some(AccessMode {
                    mode: Mode::SingleNodeSingleWriter as i32,
                }),
                access_type: Some(AccessType::Mount(MountVolume::default())),
            }),
            volume_context: context
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            ..Default::default()
        }
    }

    fn code(r: Result<ControllerPublishVolumeResponse, Error>) -> &'static str {
        match r {
            Ok(_) => "ok",
            Err(Error::NotFound(_)) => "not found",
            Err(Error::InvalidArgument(_)) => "invalid",
            Err(e) => panic!("{e:?}"),
        }
    }

    const NODE_HOMED: &[(&str, &str)] = &[("profile", "p"), ("volume", "v")];

    #[test]
    fn a_remote_backed_volume_attaches_to_any_node() {
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(dir.path().into());
        let held = Held {
            layout: &layout,
            node_id: "a",
        };
        let ctx = [
            ("profile", "p"),
            ("homeRemote", "origin"),
            ("volumeId", "0b1c2d3e-0000-4000-8000-000000000000"),
        ];
        for node in ["a", "b"] {
            assert_eq!(
                code(publish(Some(held), &request("pv.home-origin", node, &[]))),
                "ok"
            );
            assert_eq!(
                code(publish(None, &request("pv.home-origin", node, &ctx))),
                "ok"
            );
            // The controller fails closed: the mark with no context naming
            // a volume is no volume, never attached to any node.
            assert_eq!(
                code(publish(None, &request("pv.home-origin", node, &[]))),
                "not found"
            );
            // A context naming a node-homed volume (a static PV whose
            // handle happens to hold the mark): its PV's node decides.
            assert_eq!(
                code(publish(
                    None,
                    &request("pv.home-origin", node, &[("profile", "p")])
                )),
                "ok"
            );
        }
    }

    #[test]
    fn a_static_remote_backed_pv_attaches_to_any_node() {
        // Its handle unmarked (no `.home-<remote>`), so only its volume
        // context says it is remote-backed.
        let ctx = [
            ("profile", "p"),
            ("homeRemote", "origin"),
            ("volumeId", "0b1c2d3e-0000-4000-8000-000000000000"),
        ];
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(dir.path().into());
        let on_a = Held {
            layout: &layout,
            node_id: "a",
        };
        // The same handle without its context is no agentfs volume.
        assert_eq!(code(publish(None, &request("pv", "b", &[]))), "not found");
        for node in ["a", "b"] {
            // The controller Deployment, and a node plugin with no cache.
            assert_eq!(code(publish(None, &request("pv", node, &ctx))), "ok");
            assert_eq!(code(publish(Some(on_a), &request("pv", node, &ctx))), "ok");
        }
        // A plugin holding its cache does not keep it on its own node: the
        // cache leaves, and the next node lays the volume out from its home.
        std::fs::create_dir_all(layout.volume_dir("pv")).unwrap();
        assert_eq!(code(publish(Some(on_a), &request("pv", "b", &ctx))), "ok");
        // Known by `homeRemote` alone: a context NodePublish will refuse
        // (no `volumeId`) is still attached, so the refusal names its cause.
        let partial = [("profile", "p"), ("homeRemote", "origin")];
        assert_eq!(code(publish(None, &request("pv", "b", &partial))), "ok");
    }

    #[test]
    fn a_node_homed_volume_attaches_only_to_its_node() {
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(dir.path().into());
        std::fs::create_dir_all(layout.volume_dir("pv")).unwrap();
        let on_a = Held {
            layout: &layout,
            node_id: "a",
        };
        // The plugin that holds it: its own node only.
        assert_eq!(
            code(publish(Some(on_a), &request("pv", "a", NODE_HOMED))),
            "ok"
        );
        assert_eq!(
            code(publish(Some(on_a), &request("pv", "c", NODE_HOMED))),
            "not found"
        );
        // A plugin that does not hold it refuses itself.
        let empty = tempfile::tempdir().unwrap();
        let elsewhere = layout_at(empty.path());
        let held_b = Held {
            layout: &elsewhere,
            node_id: "b",
        };
        assert_eq!(
            code(publish(Some(held_b), &request("pv", "b", NODE_HOMED))),
            "not found"
        );
        // ... and defers to the PV's node affinity for another node.
        assert_eq!(
            code(publish(Some(held_b), &request("pv", "a", NODE_HOMED))),
            "ok"
        );
        // The controller Deployment holds nothing: the PV's node decides.
        assert_eq!(code(publish(None, &request("pv", "a", NODE_HOMED))), "ok");
        // A fork claim's context.
        assert_eq!(
            code(publish(None, &request("f", "a", &[("source", "pv")]))),
            "ok"
        );
    }

    fn layout_at(base: &Path) -> Layout {
        layout(base.to_path_buf())
    }

    #[test]
    fn an_unknown_volume_is_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(dir.path().into());
        let held = Held {
            layout: &layout,
            node_id: "a",
        };
        for h in [Some(held), None] {
            assert_eq!(
                code(publish(h, &request("fake-vol", "x", &[]))),
                "not found"
            );
            assert_eq!(
                code(publish(h, &request("../x", "x", NODE_HOMED))),
                "not found"
            );
        }
    }

    #[test]
    fn arguments_are_required() {
        let mut r = request("pv.home-origin", "a", &[]);
        r.volume_id.clear();
        assert_eq!(code(publish(None, &r)), "invalid");
        let mut r = request("pv.home-origin", "a", &[]);
        r.node_id.clear();
        assert_eq!(code(publish(None, &r)), "invalid");
        let mut r = request("pv.home-origin", "a", &[]);
        r.volume_capability = None;
        assert_eq!(code(publish(None, &r)), "invalid");
        let mut r = request("pv.home-origin", "a", &[]);
        r.volume_capability.as_mut().unwrap().access_mode = Some(AccessMode {
            mode: Mode::MultiNodeMultiWriter as i32,
        });
        assert_eq!(code(publish(None, &r)), "invalid");
        assert!(unpublish(&ControllerUnpublishVolumeRequest::default()).is_err());
        unpublish(&ControllerUnpublishVolumeRequest {
            volume_id: "anything".into(),
            ..Default::default()
        })
        .unwrap();
    }
}
