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
//! For those neither call does any work: the order is Kubernetes'. A volume
//! on a disk of its own is another matter: the controller Deployment opens
//! the disk on the pod's node and lets it go again ([`DiskHolding`]).
//!
//! - A remote-backed volume is attached to any node: a context whose
//!   identity record names a home, or this node's claim record of a
//!   remote-backed claim. The context is read by the one reader of every
//!   context a release wrote (`VolumeContext::parse`): an identity record
//!   that does not parse, or whose volume id is not the handle, names no
//!   volume; a context of a release before identity records is node-homed. The controller
//!   Deployment fails closed: a context that names no volume is
//!   `NOT_FOUND`, never attached to any node.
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
//! ControllerUnpublish answers once the node has no disk of the volume's,
//! which is at once for a volume that has none.

use std::collections::HashMap;
use std::path::Path;

use agentfs_contracts::volume::VolumeId;
use tonic::{Request, Response, Status};

use crate::csi::v1::controller_server::Controller;
use crate::csi::v1::controller_service_capability::{self, rpc};
use crate::csi::v1::{
    ControllerGetCapabilitiesRequest, ControllerGetCapabilitiesResponse,
    ControllerPublishVolumeRequest, ControllerPublishVolumeResponse, ControllerServiceCapability,
    ControllerUnpublishVolumeRequest, ControllerUnpublishVolumeResponse, CreateVolumeRequest,
    CreateVolumeResponse, DeleteVolumeRequest, DeleteVolumeResponse,
    ValidateVolumeCapabilitiesRequest, ValidateVolumeCapabilitiesResponse,
};
use crate::disk::NodeName;
use crate::disk_holding::DiskHolding;
use crate::error::Error;
use crate::layout::{Layout, validate_handle};
use crate::params::{ParamError, VolumeContext};
use crate::records::{self, ClaimKind, ClaimState};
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
    /// A volume on a disk of its own: any node, once the disk is there.
    Disk,
    /// A node-homed volume or a fork claim: one node.
    OnNode,
    /// No agentfs volume.
    Unknown,
}

/// Read by [`VolumeContext::parse`], the one reader of every context: a
/// fork claim's is on one node; one with `profile` (a release with named
/// profiles) names no volume, and the refusal names the key.
fn context(handle: &str, attributes: &HashMap<String, String>) -> (Context, Option<ParamError>) {
    match VolumeContext::parse(handle, attributes) {
        Ok(context) if context.is_remote() => (Context::Remote, None),
        Ok(context) if context.is_disk() => (Context::Disk, None),
        Ok(_) => (Context::OnNode, None),
        Err(e) => (Context::Unknown, Some(e)),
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
    let (context, refused) = context(handle, &req.volume_context);
    if context == Context::Disk {
        // The controller Deployment has opened it there by now.
        return match held {
            None => attached,
            Some(_) => Err(Error::FailedPrecondition(format!(
                "volume {handle} is on a disk of its own: the controller Deployment attaches it"
            ))),
        };
    }
    // A context whose identity names a home decides; else this node's
    // claim record names the volume's kind where it has one (only a node
    // plugin's own attach, `held`, reads it). The controller Deployment
    // holds no volume: there the context decides, and a context that names
    // no volume is no volume (it fails closed).
    let recorded = match &held {
        // A claim record of an older release names nothing: the rebind's
        // NodePublish writes it again.
        Some(held) => match records::load_claim_state(held.layout, handle)? {
            ClaimState::Current(record) => Some(matches!(record.claim, ClaimKind::Remote { .. })),
            ClaimState::Old(_) | ClaimState::None => None,
        },
        None => None,
    };
    let remote = match (context, recorded) {
        (Context::Remote, _) => true,
        (_, Some(remote)) => remote,
        (Context::OnNode | Context::Disk | Context::Unknown, None) => false,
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
        let why = refused.map(|e| format!(" ({e})")).unwrap_or_default();
        return Err(Error::NotFound(format!(
            "volume {handle} does not exist: it is on no disk this plugin sees, and its volume \
             context names no agentfs volume{why}"
        )));
    }
    // Its PV's node affinity names its node, and that node's NodePublish
    // finds it or answers NOT_FOUND.
    attached
}

/// ControllerUnpublishVolume of a node plugin: always done, since attaching
/// did nothing.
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
pub struct AttachService {
    /// Moves volumes' own disks; none outside a cluster, where such a
    /// volume is refused.
    pub disks: Option<DiskHolding>,
}

impl AttachService {
    async fn attach(
        &self,
        req: &ControllerPublishVolumeRequest,
    ) -> Result<ControllerPublishVolumeResponse, Error> {
        let answer = publish(None, req)?;
        if context(&req.volume_id, &req.volume_context).0 == Context::Disk {
            let disks = self.disks.as_ref().ok_or_else(|| {
                Error::FailedPrecondition(format!(
                    "volume {} is on a disk of its own, and this controller was not told where \
                     disks are kept (--disks-namespace)",
                    req.volume_id
                ))
            })?;
            disks
                .open(&req.volume_id, &NodeName(req.node_id.clone()))
                .await?;
        }
        Ok(answer)
    }

    /// The call carries no context, so every volume is asked about; one
    /// whose handle is no volume id never had a disk.
    async fn detach(&self, req: &ControllerUnpublishVolumeRequest) -> Result<(), Error> {
        unpublish(req)?;
        let Some(disks) = &self.disks else {
            return Ok(());
        };
        if req.volume_id.parse::<VolumeId>().is_err() {
            return Ok(());
        }
        required(&req.node_id, "the node id")?;
        disks
            .let_go(&req.volume_id, &NodeName(req.node_id.clone()))
            .await
    }
}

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
        Ok(Response::new(self.attach(&request.into_inner()).await?))
    }

    async fn controller_unpublish_volume(
        &self,
        request: Request<ControllerUnpublishVolumeRequest>,
    ) -> Result<Response<ControllerUnpublishVolumeResponse>, Status> {
        self.detach(&request.into_inner()).await?;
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
    use crate::params::VolumeParams;

    fn layout(base: PathBuf) -> Layout {
        Layout {
            node_state: base.join("node"),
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

    /// A claim of `pv`'s identity: node-homed, or homed on `origin`.
    fn claim(pv: &str, remote: bool) -> (String, Vec<(String, String)>) {
        let mut parameters = HashMap::new();
        if remote {
            parameters.insert("homeRemote".into(), "origin".into());
        }
        let params = VolumeParams::from_create(pv, &parameters, None, Default::default()).unwrap();
        (params.handle(), params.to_context().into_iter().collect())
    }

    fn pairs(context: &[(String, String)]) -> Vec<(&str, &str)> {
        context
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect()
    }

    #[test]
    fn a_remote_backed_volume_attaches_to_any_node() {
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(dir.path().into());
        let on_a = Held {
            layout: &layout,
            node_id: "a",
        };
        let (handle, ctx) = claim("pvc-1", true);
        let ctx = pairs(&ctx);
        for node in ["a", "b"] {
            // The controller Deployment, and a node plugin with no cache.
            assert_eq!(code(publish(None, &request(&handle, node, &ctx))), "ok");
            assert_eq!(
                code(publish(Some(on_a), &request(&handle, node, &ctx))),
                "ok"
            );
            // The controller fails closed: no context naming a volume is no
            // volume, never attached to any node.
            assert_eq!(
                code(publish(None, &request(&handle, node, &[]))),
                "not found"
            );
        }
        // A plugin holding its cache does not keep it on its own node: the
        // cache leaves, and the next node lays the volume out from its home.
        std::fs::create_dir_all(layout.volume_dir(&handle)).unwrap();
        assert_eq!(
            code(publish(Some(on_a), &request(&handle, "b", &ctx))),
            "ok"
        );
        // One parser: a record whose id is not the handle names no volume.
        assert_eq!(code(publish(None, &request("pv", "b", &ctx))), "not found");
    }

    #[test]
    fn a_node_homed_volume_attaches_only_to_its_node() {
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(dir.path().into());
        let (pv, ctx) = claim("pvc-1", false);
        let node_homed = pairs(&ctx);
        let pv = pv.as_str();
        let node_homed = node_homed.as_slice();
        std::fs::create_dir_all(layout.volume_dir(pv)).unwrap();
        let on_a = Held {
            layout: &layout,
            node_id: "a",
        };
        // The plugin that holds it: its own node only.
        assert_eq!(
            code(publish(Some(on_a), &request(pv, "a", node_homed))),
            "ok"
        );
        assert_eq!(
            code(publish(Some(on_a), &request(pv, "c", node_homed))),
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
            code(publish(Some(held_b), &request(pv, "b", node_homed))),
            "not found"
        );
        // ... and defers to the PV's node affinity for another node.
        assert_eq!(
            code(publish(Some(held_b), &request(pv, "a", node_homed))),
            "ok"
        );
        // The controller Deployment holds nothing: the PV's node decides.
        assert_eq!(code(publish(None, &request(pv, "a", node_homed))), "ok");
        // A fork claim's context.
        assert_eq!(
            code(publish(None, &request("f", "a", &[("source", pv)]))),
            "ok"
        );
    }

    /// A volume on a disk is attached by a controller that moves disks, and
    /// by nothing else.
    #[tokio::test]
    async fn a_volume_on_a_disk_is_attached_by_the_controller_alone() {
        let parameters = HashMap::from([("baseStorageClass".to_owned(), "fast".to_owned())]);
        let params =
            VolumeParams::from_create("pvc-1", &parameters, None, Default::default()).unwrap();
        let context: Vec<_> = params.to_context().into_iter().collect();
        let request = request(&params.handle(), "a", &pairs(&context));
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(dir.path().into());
        let plugin = Held {
            layout: &layout,
            node_id: "a",
        };
        assert!(matches!(
            publish(Some(plugin), &request),
            Err(Error::FailedPrecondition(_))
        ));
        assert!(matches!(
            AttachService::default().attach(&request).await,
            Err(Error::FailedPrecondition(_))
        ));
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
                code(publish(h, &request("../x", "x", &[("source", "p")]))),
                "not found"
            );
        }
    }

    #[test]
    fn arguments_are_required() {
        let mut r = request("pv", "a", &[]);
        r.volume_id.clear();
        assert_eq!(code(publish(None, &r)), "invalid");
        let mut r = request("pv", "a", &[]);
        r.node_id.clear();
        assert_eq!(code(publish(None, &r)), "invalid");
        let mut r = request("pv", "a", &[]);
        r.volume_capability = None;
        assert_eq!(code(publish(None, &r)), "invalid");
        let mut r = request("pv", "a", &[]);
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

    #[test]
    fn a_context_with_a_profile_is_refused_naming_it() {
        // CreateVolume of a release with named profiles wrote this.
        let ctx = [("profile", "p"), ("volume", "x-data-pvc-1")];
        match publish(None, &request("pvc-1", "a", &ctx)) {
            Err(Error::NotFound(m)) => {
                assert!(m.contains("`profile` is deleted"), "{m}");
                assert!(m.contains("upgrading-the-csi-driver.md"), "{m}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_static_pv_with_every_key_attaches_over_an_old_record() {
        let (pv, ctx) = claim("pv-kept", false);
        let ctx: Vec<(&str, &str)> = ctx.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        assert_eq!(code(publish(None, &request(&pv, "a", &ctx))), "ok");
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(dir.path().into());
        std::fs::create_dir_all(layout.volume_dir(&pv)).unwrap();
        std::fs::write(
            layout.csi_json(&pv),
            r#"{"v":1,"capacity_bytes":0,"claim":{"kind":"volume","name":"v","profile":"ci"}}"#,
        )
        .unwrap();
        let on_a = Held {
            layout: &layout,
            node_id: "a",
        };
        assert_eq!(code(publish(Some(on_a), &request(&pv, "a", &ctx))), "ok");
        // A static PV missing a key names it.
        let missing: Vec<(&str, &str)> = ctx
            .iter()
            .copied()
            .filter(|(k, _)| *k != "attributes")
            .collect();
        match publish(None, &request(&pv, "a", &missing)) {
            Err(Error::NotFound(m)) => assert!(m.contains("\"attributes\" is missing"), "{m}"),
            other => panic!("{other:?}"),
        }
    }
}
