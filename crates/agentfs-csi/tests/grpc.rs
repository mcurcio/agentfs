//! The CSI gRPC services over a Unix socket: Identity, Controller and Node
//! validation with the error codes csi-sanity expects, CreateVolume's
//! refusals, a recording-format volume refused by DeleteVolume and
//! NodePublish, ValidateVolumeCapabilities, and the server's stop. The
//! real `agentfs` binary is driven by crates/agentfs-cli/tests/csi_trees.rs.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use hyper_util::rt::TokioIo;
use tokio::net::UnixStream;
use tokio::sync::oneshot;
use tonic::Code;
use tonic::transport::{Channel, Endpoint, Uri};
use tower::service_fn;

use agentfs_contracts::name::VolumeName;
use agentfs_csi::controller::ControllerService;
use agentfs_csi::csi::v1::controller_client::ControllerClient;
use agentfs_csi::csi::v1::identity_client::IdentityClient;
use agentfs_csi::csi::v1::node_client::NodeClient;
use agentfs_csi::csi::v1::volume_capability::access_mode::Mode;
use agentfs_csi::csi::v1::volume_capability::{AccessMode, AccessType, BlockVolume, MountVolume};
use agentfs_csi::csi::v1::*;
use agentfs_csi::identity::{IdentityService, PLUGIN_TOPOLOGY_KEY, TOPOLOGY_KEY};
use agentfs_csi::launcher::AgentfsLauncher;
use agentfs_csi::layout::Layout;
use agentfs_csi::mounter::KernelMounter;
use agentfs_csi::node::NodeService;
use agentfs_csi::records::{self, ClaimKind, ClaimRecord, RECORD_VERSION};
use agentfs_csi::server;
use agentfs_csi::supervisor::{NodeConfig, Supervisor};
use agentfs_csi::volume::MULTI_NODE;

struct Driver {
    dir: tempfile::TempDir,
    layout: Layout,
    channel: Channel,
    stop: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Driver {
    async fn start() -> Self {
        Self::start_with(None).await
    }

    /// The driver whose `agentfs` is `script` (a shell script written in
    /// its directory), else `/bin/false`.
    async fn start_with(script: Option<&str>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout {
            base: dir.path().join("base"),
            node_state: dir.path().join("node"),
            profiles: dir.path().join("profiles"),
        };
        fs::create_dir_all(&layout.profiles).unwrap();
        fs::write(layout.profiles.join("p.config"), "").unwrap();
        let socket = dir.path().join("csi.sock");
        let (stop, stopped) = oneshot::channel::<()>();
        // Most tests never get as far as a child that must succeed.
        let bin = match script {
            Some(script) => {
                let bin = dir.path().join("agentfs");
                fs::write(&bin, format!("#!/bin/sh\n{script}\n")).unwrap();
                fs::set_permissions(&bin, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                    .unwrap();
                bin
            }
            None => "/bin/false".into(),
        };
        let launcher = Arc::new(AgentfsLauncher { bin });
        let supervisor = Supervisor::new(
            NodeConfig::new("node-1", layout.clone()),
            launcher,
            Arc::new(KernelMounter),
        );
        let bound = server::bind(&socket).unwrap();
        let task = tokio::spawn({
            let controller =
                ControllerService::new(layout.clone(), "node-1".into(), supervisor.clone());
            let node = NodeService::new(supervisor);
            async move {
                bound
                    .serve(IdentityService::new(), controller, node, async {
                        let _ = stopped.await;
                    })
                    .await
                    .unwrap();
            }
        });
        let channel = connect(&socket).await;
        Self {
            dir,
            layout,
            channel,
            stop: Some(stop),
            task: Some(task),
        }
    }

    fn controller(&self) -> ControllerClient<Channel> {
        ControllerClient::new(self.channel.clone())
    }

    fn node(&self) -> NodeClient<Channel> {
        NodeClient::new(self.channel.clone())
    }

    /// A claim record for `handle`, as CreateVolume writes it.
    fn claim(&self, handle: &str) {
        records::store_claim(
            &self.layout,
            handle,
            &ClaimRecord {
                v: RECORD_VERSION,
                capacity_bytes: 1 << 30,
                claim: ClaimKind::Volume {
                    name: VolumeName::parse(handle).unwrap(),
                    profile: "p".into(),
                },
            },
        )
        .unwrap();
    }

    /// The recording driver's volume directory: a state area of another
    /// format (an unrelated non-empty file in it), and its `csi.json`.
    fn recording_fixture(&self, handle: &str) {
        let state = self.layout.state(handle);
        fs::create_dir_all(&state).unwrap();
        fs::write(state.join("journal"), "recording\n").unwrap();
        fs::write(
            self.layout.csi_json(handle),
            r#"{"params":{"profile":"p","volume":"v","on_delete":"retain"},"capacity_bytes":1,"created":1}"#,
        )
        .unwrap();
    }

    async fn stop(mut self) {
        let _ = self.stop.take().unwrap().send(());
        self.task.take().unwrap().await.unwrap();
        assert!(!self.dir.path().join("csi.sock").exists());
    }
}

/// A channel to a socket `server::bind` has returned: it is listening, so
/// the first connect succeeds.
async fn connect(socket: &Path) -> Channel {
    let socket: PathBuf = socket.to_path_buf();
    Endpoint::try_from("http://[::]:50051")
        .unwrap()
        .connect_with_connector(service_fn(move |_: Uri| {
            let socket = socket.clone();
            async move { UnixStream::connect(socket).await.map(TokioIo::new) }
        }))
        .await
        .unwrap()
}

fn mount_cap(mode: Mode) -> VolumeCapability {
    VolumeCapability {
        access_mode: Some(AccessMode { mode: mode as i32 }),
        access_type: Some(AccessType::Mount(MountVolume::default())),
    }
}

fn create_req(name: &str, params: &[(&str, &str)]) -> CreateVolumeRequest {
    CreateVolumeRequest {
        name: name.into(),
        capacity_range: Some(CapacityRange {
            required_bytes: 1 << 30,
            limit_bytes: 0,
        }),
        volume_capabilities: vec![mount_cap(Mode::SingleNodeWriter)],
        parameters: params
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
        ..Default::default()
    }
}

fn delete_req(id: &str) -> DeleteVolumeRequest {
    DeleteVolumeRequest {
        volume_id: id.into(),
        ..Default::default()
    }
}

fn node_publish_req(id: &str, target: &str) -> NodePublishVolumeRequest {
    NodePublishVolumeRequest {
        volume_id: id.into(),
        target_path: target.into(),
        volume_capability: Some(mount_cap(Mode::SingleNodeWriter)),
        ..Default::default()
    }
}

#[track_caller]
fn code<T: std::fmt::Debug>(r: Result<T, tonic::Status>) -> Code {
    r.expect_err("expected an error").code()
}

#[tokio::test]
async fn identity() {
    let d = Driver::start().await;
    let mut id = IdentityClient::new(d.channel.clone());
    let info = id
        .get_plugin_info(GetPluginInfoRequest {})
        .await
        .unwrap()
        .into_inner();
    assert_eq!(info.name, agentfs_csi::DRIVER_NAME);
    assert_eq!(info.vendor_version, env!("CARGO_PKG_VERSION"));
    let caps = id
        .get_plugin_capabilities(GetPluginCapabilitiesRequest {})
        .await
        .unwrap()
        .into_inner();
    let services: Vec<i32> = caps
        .capabilities
        .iter()
        .filter_map(|c| match &c.r#type {
            Some(plugin_capability::Type::Service(s)) => Some(s.r#type),
            _ => None,
        })
        .collect();
    use plugin_capability::service::Type as Service;
    assert_eq!(
        services,
        [
            Service::ControllerService as i32,
            Service::VolumeAccessibilityConstraints as i32
        ]
    );
    let probe = id.probe(ProbeRequest {}).await.unwrap().into_inner();
    assert_eq!(probe.ready, Some(true));

    let caps = d
        .controller()
        .controller_get_capabilities(ControllerGetCapabilitiesRequest {})
        .await
        .unwrap()
        .into_inner();
    use controller_service_capability::rpc::Type as Rpc;
    let rpcs: Vec<i32> = caps
        .capabilities
        .iter()
        .filter_map(|c| match &c.r#type {
            Some(controller_service_capability::Type::Rpc(r)) => Some(r.r#type),
            _ => None,
        })
        .collect();
    assert_eq!(
        rpcs,
        [
            Rpc::CreateDeleteVolume as i32,
            Rpc::SingleNodeMultiWriter as i32,
            Rpc::CloneVolume as i32,
            Rpc::PublishUnpublishVolume as i32
        ],
        "PUBLISH_UNPUBLISH_VOLUME: the attach step orders a volume's nodes"
    );
    // Everything else is UNIMPLEMENTED.
    let r = d
        .controller()
        .list_volumes(ListVolumesRequest::default())
        .await;
    assert_eq!(code(r), Code::Unimplemented);
    d.stop().await;
}

fn controller_publish_req(id: &str, node: &str) -> ControllerPublishVolumeRequest {
    ControllerPublishVolumeRequest {
        volume_id: id.into(),
        node_id: node.into(),
        volume_capability: Some(mount_cap(Mode::SingleNodeSingleWriter)),
        ..Default::default()
    }
}

/// ControllerPublish with the codes csi-sanity expects: a node-homed
/// volume attaches only to the node that holds it; a remote-backed one to
/// any node; ControllerUnpublish is always done.
#[tokio::test]
async fn controller_publish_attaches_a_volume_to_its_nodes() {
    let d = Driver::start().await;
    let mut c = d.controller();
    d.claim("v");
    let ok = c
        .controller_publish_volume(controller_publish_req("v", "node-1"))
        .await
        .unwrap()
        .into_inner();
    assert!(ok.publish_context.is_empty());
    let r = c
        .controller_publish_volume(controller_publish_req("v", "node-2"))
        .await;
    assert_eq!(
        code(r),
        Code::NotFound,
        "another node than the one that holds it"
    );
    let r = c
        .controller_publish_volume(controller_publish_req("fake-vol-id-1", "fake-node"))
        .await;
    assert_eq!(code(r), Code::NotFound, "a volume no context names");
    let r = c
        .controller_publish_volume(controller_publish_req("absent", "node-1"))
        .await;
    assert_eq!(code(r), Code::NotFound, "a volume this node does not hold");
    for node in ["node-1", "node-2"] {
        c.controller_publish_volume(controller_publish_req("pv.home-origin", node))
            .await
            .unwrap();
    }
    for (what, r) in [
        ("no volume id", controller_publish_req("", "node-1")),
        ("no node id", controller_publish_req("v", "")),
        (
            "no capability",
            ControllerPublishVolumeRequest {
                volume_capability: None,
                ..controller_publish_req("v", "node-1")
            },
        ),
    ] {
        let r = c.controller_publish_volume(r).await;
        assert_eq!(code(r), Code::InvalidArgument, "{what}");
    }
    let r = c
        .controller_unpublish_volume(ControllerUnpublishVolumeRequest::default())
        .await;
    assert_eq!(code(r), Code::InvalidArgument);
    c.controller_unpublish_volume(ControllerUnpublishVolumeRequest {
        volume_id: "v".into(),
        node_id: "node-2".into(),
        ..Default::default()
    })
    .await
    .unwrap();
    d.stop().await;
}

/// The controller Deployment's server (`--controller-only`): Identity and
/// the attach step, no Node service, nothing else of the Controller.
#[tokio::test]
async fn the_controller_only_server_serves_the_attach_step() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("csi.sock");
    let (stop, stopped) = oneshot::channel::<()>();
    let bound = server::bind(&socket).unwrap();
    let task = tokio::spawn(async move {
        bound
            .serve_attach(IdentityService::new(), async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
    });
    let channel = connect(&socket).await;
    let info = IdentityClient::new(channel.clone())
        .get_plugin_info(GetPluginInfoRequest {})
        .await
        .unwrap()
        .into_inner();
    assert_eq!(info.name, agentfs_csi::DRIVER_NAME);
    let mut c = ControllerClient::new(channel.clone());
    use controller_service_capability::rpc::Type as Rpc;
    let caps = c
        .controller_get_capabilities(ControllerGetCapabilitiesRequest {})
        .await
        .unwrap()
        .into_inner();
    let rpcs: Vec<i32> = caps
        .capabilities
        .iter()
        .filter_map(|c| match &c.r#type {
            Some(controller_service_capability::Type::Rpc(r)) => Some(r.r#type),
            _ => None,
        })
        .collect();
    assert_eq!(rpcs, [Rpc::PublishUnpublishVolume as i32]);
    // It holds no volume: a node-homed PV's own node decides.
    let mut req = controller_publish_req("v", "node-7");
    req.volume_context = [("profile".to_owned(), "p".to_owned())].into();
    c.controller_publish_volume(req).await.unwrap();
    // The remote-backed mark with no context naming a volume: the
    // controller holds no record, so it fails closed.
    let r = c
        .controller_publish_volume(controller_publish_req("pv.home-origin", "node-7"))
        .await;
    assert_eq!(code(r), Code::NotFound, "the mark alone names no volume");
    let r = c
        .controller_publish_volume(controller_publish_req("v", "node-7"))
        .await;
    assert_eq!(code(r), Code::NotFound, "no context names the volume");
    let r = c.create_volume(create_req("v", &[("profile", "p")])).await;
    assert_eq!(code(r), Code::Unimplemented);
    let r = NodeClient::new(channel)
        .node_get_info(NodeGetInfoRequest {})
        .await;
    assert_eq!(code(r), Code::Unimplemented, "no Node service");
    stop.send(()).unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn create_volume_refuses_what_it_does_not_support() {
    let d = Driver::start().await;
    let mut c = d.controller();
    let ok = create_req("v", &[("profile", "p")]);
    let mut cases: Vec<(&str, CreateVolumeRequest, Option<&str>)> = Vec::new();
    let mut r = ok.clone();
    r.name = String::new();
    cases.push(("no name", r, None));
    let mut r = ok.clone();
    r.volume_capabilities.clear();
    cases.push(("no capabilities", r, None));
    let mut r = ok.clone();
    r.volume_capabilities = vec![mount_cap(Mode::MultiNodeMultiWriter)];
    cases.push(("RWX", r, Some(MULTI_NODE)));
    let mut r = ok.clone();
    r.volume_capabilities[0].access_type = Some(AccessType::Block(BlockVolume {}));
    cases.push(("block", r, None));
    let mut r = ok.clone();
    r.volume_capabilities[0].access_type = Some(AccessType::Mount(MountVolume {
        mount_flags: vec!["noexec".into()],
        ..Default::default()
    }));
    cases.push(("mount flags", r, None));
    let mut r = ok.clone();
    r.volume_content_source = Some(VolumeContentSource::default());
    cases.push(("content source naming nothing", r, None));
    let mut r = ok.clone();
    r.volume_content_source = Some(VolumeContentSource {
        r#type: Some(volume_content_source::Type::Snapshot(
            volume_content_source::SnapshotSource {
                snapshot_id: "s".into(),
            },
        )),
    });
    cases.push(("snapshot", r, Some("snapshots are not supported")));
    let clone = Some(VolumeContentSource {
        r#type: Some(volume_content_source::Type::Volume(
            volume_content_source::VolumeSource {
                volume_id: "src".into(),
            },
        )),
    });
    let mut r = ok.clone();
    r.volume_content_source = clone.clone();
    cases.push((
        "clone into an ordinary class",
        r,
        Some("cloning needs a fork class (fork: \"true\")"),
    ));
    cases.push((
        "a fork class with no dataSource",
        create_req("v", &[("fork", "true")]),
        Some("a fork class needs a dataSource claim"),
    ));
    for (what, extra) in [
        ("an unlinked fork class", ("link", "unlinked")),
        ("a fork class with remotes", ("remotes", "r")),
    ] {
        let mut r = create_req("v", &[("fork", "true"), extra]);
        r.volume_content_source = clone.clone();
        cases.push((what, r, Some("unlinked forks are not built")));
    }
    let mut r = create_req("v", &[("fork", "true"), ("profile", "p")]);
    r.volume_content_source = clone;
    cases.push((
        "a fork class with a profile",
        r,
        Some("profile is not a fork class's: a fork claim takes its source's"),
    ));
    cases.push((
        "onDelete: delete",
        create_req("v", &[("profile", "p"), ("onDelete", "delete")]),
        Some(
            "onDelete: delete is not built on tree volumes: a deleted claim's volume is kept, \
             because no remote is sure to hold all of its history",
        ),
    ));
    cases.push((
        "startFrom",
        create_req(
            "v",
            &[("profile", "p"), ("startFrom", "origin:agentfs/x@1")],
        ),
        Some(
            "startFrom is not built on tree volumes: a volume starts empty; moving a node-homed \
             volume between nodes is not built (docs/runbooks/moving.md); a remote-backed class \
             (homeRemote) makes volumes that move with their pod (docs/csi.md, Remote-backed \
             volumes)",
        ),
    ));
    cases.push((
        "workloadMounts",
        create_req("v", &[("profile", "p"), ("workloadMounts", "/workspace")]),
        Some(
            "workloadMounts is not built on tree volumes: tree volumes record nested \
             repositories as written, without the workload's mount points",
        ),
    ));
    cases.push((
        "unknown parameter",
        create_req("v", &[("profile", "p"), ("x", "y")]),
        Some(
            "unknown StorageClass parameter \"x\" (known: profile, volumeName, onDelete, fork, \
             homeRemote)",
        ),
    ));
    cases.push((
        "a name without {pvName}",
        create_req("v", &[("profile", "p"), ("volumeName", "fixed")]),
        None,
    ));
    cases.push(("no profile", create_req("v", &[]), None));
    cases.push((
        "missing profile",
        create_req("v", &[("profile", "nope")]),
        None,
    ));
    cases.push(("bad handle", create_req("a/b", &[("profile", "p")]), None));
    for (what, req, message) in cases {
        let err = c.create_volume(req).await.unwrap_err();
        assert_eq!(err.code(), Code::InvalidArgument, "{what}: {err:?}");
        if let Some(message) = message {
            assert_eq!(err.message(), message, "{what}");
        }
    }
    assert!(!d.layout.volume_dir("v").exists(), "nothing was made");
    d.stop().await;
}

fn fork_req(name: &str, source: &str) -> CreateVolumeRequest {
    let mut r = create_req(name, &[("fork", "true")]);
    r.volume_content_source = Some(VolumeContentSource {
        r#type: Some(volume_content_source::Type::Volume(
            volume_content_source::VolumeSource {
                volume_id: source.into(),
            },
        )),
    });
    r
}

/// A fork claim is made on its source's node, of a tree volume: a source
/// with no claim here, or a recording-format one, is FAILED_PRECONDITION,
/// and nothing is made.
#[tokio::test]
async fn a_fork_claims_source_must_be_a_tree_volume_on_this_node() {
    let d = Driver::start().await;
    let mut c = d.controller();
    let err = c.create_volume(fork_req("f", "src")).await.unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition, "{err:?}");
    assert_eq!(
        err.message(),
        "source volume src is not on node node-1: a fork claim is made on its source's node \
         (give its pod affinity to the source's pods)"
    );
    d.recording_fixture("old");
    let err = c.create_volume(fork_req("f", "old")).await.unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition, "{err:?}");
    assert_eq!(
        err.message(),
        format!(
            "volume old is a recording-format volume ({}): this driver never serves or deletes \
             it; archive it and remove the directory by hand (docs/runbooks/moving.md)",
            d.layout.volume_dir("old").display()
        )
    );
    assert_eq!(
        code(c.create_volume(fork_req("f", "a/b")).await),
        Code::InvalidArgument
    );
    assert!(!d.layout.volume_dir("f").exists(), "nothing was made");
    d.stop().await;
}

/// A recording-format volume (a state area of another format) is never
/// served or deleted: DeleteVolume and NodePublish refuse it, naming the
/// moving runbook, and leave its directory; CreateVolume of its name is
/// ALREADY_EXISTS.
#[tokio::test]
async fn a_recording_format_volume_is_refused_and_left() {
    let d = Driver::start().await;
    d.recording_fixture("old");
    let err = d
        .controller()
        .delete_volume(delete_req("old"))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition, "{err:?}");
    assert_eq!(
        err.message(),
        format!(
            "volume old is a recording-format volume ({}): this driver never serves or deletes \
             it; archive it and remove the directory by hand (docs/runbooks/moving.md)",
            d.layout.volume_dir("old").display()
        )
    );
    assert!(d.layout.state("old").join("journal").exists());
    assert!(d.layout.csi_json("old").exists());
    let target = d.dir.path().join("pods/x/mount");
    let err = d
        .node()
        .node_publish_volume(node_publish_req("old", target.to_str().unwrap()))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition, "{err:?}");
    assert!(
        err.message().contains("recording-format"),
        "{}",
        err.message()
    );
    let err = d
        .controller()
        .create_volume(create_req("old", &[("profile", "p")]))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::AlreadyExists, "{err:?}");
    assert!(
        err.message().contains("recording-format"),
        "{}",
        err.message()
    );
    // Nothing of ours, nothing to delete.
    d.controller()
        .delete_volume(delete_req("gone"))
        .await
        .unwrap();
    d.controller()
        .delete_volume(delete_req("a/b"))
        .await
        .unwrap();
    assert_eq!(
        code(d.controller().delete_volume(delete_req("")).await),
        Code::InvalidArgument
    );
    d.stop().await;
}

#[tokio::test]
async fn validate_volume_capabilities() {
    let d = Driver::start().await;
    let mut c = d.controller();
    d.claim("v");
    let req = |id: &str, caps: Vec<VolumeCapability>| ValidateVolumeCapabilitiesRequest {
        volume_id: id.into(),
        volume_capabilities: caps,
        ..Default::default()
    };
    let ok = c
        .validate_volume_capabilities(req("v", vec![mount_cap(Mode::SingleNodeMultiWriter)]))
        .await
        .unwrap()
        .into_inner();
    assert!(ok.confirmed.is_some());
    for mode in [
        Mode::MultiNodeReaderOnly,
        Mode::MultiNodeSingleWriter,
        Mode::MultiNodeMultiWriter,
    ] {
        let no = c
            .validate_volume_capabilities(req("v", vec![mount_cap(mode)]))
            .await
            .unwrap()
            .into_inner();
        assert!(no.confirmed.is_none(), "{mode:?}");
        assert_eq!(no.message, MULTI_NODE, "{mode:?}");
    }
    let r = c
        .validate_volume_capabilities(req("nope", vec![mount_cap(Mode::SingleNodeWriter)]))
        .await;
    assert_eq!(code(r), Code::NotFound);
    let r = c.validate_volume_capabilities(req("v", vec![])).await;
    assert_eq!(code(r), Code::InvalidArgument);
    let r = c
        .validate_volume_capabilities(req("", vec![mount_cap(Mode::SingleNodeWriter)]))
        .await;
    assert_eq!(code(r), Code::InvalidArgument);
    d.stop().await;
}

#[tokio::test]
async fn node_calls_are_validated() {
    let d = Driver::start().await;
    let mut n = d.node();
    let info = n
        .node_get_info(NodeGetInfoRequest {})
        .await
        .unwrap()
        .into_inner();
    assert_eq!(info.node_id, "node-1");
    // This node's segment, and the plugin's, which a remote-backed PV
    // selects.
    let segments = info.accessible_topology.unwrap().segments;
    assert_eq!(
        segments.get(TOPOLOGY_KEY).map(String::as_str),
        Some("node-1")
    );
    assert_eq!(
        segments.get(PLUGIN_TOPOLOGY_KEY).map(String::as_str),
        Some("true")
    );
    assert_eq!(segments.len(), 2, "{segments:?}");
    let caps = n
        .node_get_capabilities(NodeGetCapabilitiesRequest {})
        .await
        .unwrap()
        .into_inner();
    use node_service_capability::rpc::Type as Rpc;
    let rpcs: Vec<i32> = caps
        .capabilities
        .iter()
        .filter_map(|c| match &c.r#type {
            Some(node_service_capability::Type::Rpc(r)) => Some(r.r#type),
            _ => None,
        })
        .collect();
    assert_eq!(
        rpcs,
        [Rpc::SingleNodeMultiWriter as i32],
        "no STAGE_UNSTAGE_VOLUME"
    );
    let r = n.node_stage_volume(NodeStageVolumeRequest::default()).await;
    assert_eq!(code(r), Code::Unimplemented);
    let r = n
        .node_unstage_volume(NodeUnstageVolumeRequest::default())
        .await;
    assert_eq!(code(r), Code::Unimplemented);

    let ephemeral = HashMap::from([("csi.storage.k8s.io/ephemeral".to_owned(), "true".to_owned())]);
    let mut publish_cases = vec![
        ("no id", node_publish_req("", "/t")),
        ("no target", node_publish_req("v", "")),
        ("relative target", node_publish_req("v", "t")),
    ];
    let mut r = node_publish_req("v", "/t");
    r.volume_capability = None;
    publish_cases.push(("no capability", r));
    let mut r = node_publish_req("v", "/t");
    r.volume_capability = Some(mount_cap(Mode::MultiNodeMultiWriter));
    publish_cases.push(("RWX", r));
    let mut r = node_publish_req("v", "/t");
    r.volume_capability.as_mut().unwrap().access_type = Some(AccessType::Block(BlockVolume {}));
    publish_cases.push(("block", r));
    let mut r = node_publish_req("v", "/t");
    r.volume_context = ephemeral;
    publish_cases.push(("ephemeral", r));
    for (what, req) in publish_cases {
        let err = n.node_publish_volume(req).await.unwrap_err();
        assert_eq!(err.code(), Code::InvalidArgument, "{what}: {err:?}");
        if what == "ephemeral" {
            assert!(err.message().contains("ephemeral"), "{}", err.message());
        }
        if what == "RWX" {
            assert_eq!(err.message(), MULTI_NODE);
        }
    }
    // No volume on this node: NOT_FOUND, naming the node (the pod waits).
    let err = n
        .node_publish_volume(node_publish_req("missing", "/t"))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::NotFound);
    assert!(
        err.message().contains("no volume missing on node node-1"),
        "{}",
        err.message()
    );

    let unpublish = |id: &str, target: &str| NodeUnpublishVolumeRequest {
        volume_id: id.into(),
        target_path: target.into(),
    };
    assert_eq!(
        code(n.node_unpublish_volume(unpublish("", "/t")).await),
        Code::InvalidArgument
    );
    assert_eq!(
        code(n.node_unpublish_volume(unpublish("v", "")).await),
        Code::InvalidArgument
    );
    // Nothing published there: done already.
    let target = d.dir.path().join("pods/x/mount");
    fs::create_dir_all(&target).unwrap();
    n.node_unpublish_volume(unpublish("v", target.to_str().unwrap()))
        .await
        .unwrap();
    assert!(!target.exists(), "the target directory is removed");
    n.node_unpublish_volume(unpublish("v", target.to_str().unwrap()))
        .await
        .unwrap();
    d.stop().await;
}

/// A Node whose `NodeGetInfo` waits until released: a call in flight, so
/// a graceful stop has something to drain.
struct HeldNode {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[tonic::async_trait]
impl agentfs_csi::csi::v1::node_server::Node for HeldNode {
    async fn node_stage_volume(
        &self,
        _: tonic::Request<NodeStageVolumeRequest>,
    ) -> Result<tonic::Response<NodeStageVolumeResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("held node"))
    }

    async fn node_unstage_volume(
        &self,
        _: tonic::Request<NodeUnstageVolumeRequest>,
    ) -> Result<tonic::Response<NodeUnstageVolumeResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("held node"))
    }

    async fn node_publish_volume(
        &self,
        _: tonic::Request<NodePublishVolumeRequest>,
    ) -> Result<tonic::Response<NodePublishVolumeResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("held node"))
    }

    async fn node_unpublish_volume(
        &self,
        _: tonic::Request<NodeUnpublishVolumeRequest>,
    ) -> Result<tonic::Response<NodeUnpublishVolumeResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("held node"))
    }

    async fn node_get_capabilities(
        &self,
        _: tonic::Request<NodeGetCapabilitiesRequest>,
    ) -> Result<tonic::Response<NodeGetCapabilitiesResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("held node"))
    }

    async fn node_get_info(
        &self,
        _: tonic::Request<NodeGetInfoRequest>,
    ) -> Result<tonic::Response<NodeGetInfoResponse>, tonic::Status> {
        self.entered.notify_one();
        self.release.notified().await;
        Ok(tonic::Response::new(NodeGetInfoResponse::default()))
    }
}

/// Once its shutdown completes, the driver refuses new connects while the
/// calls in flight finish: tonic keeps its incoming stream through the
/// drain, so the listener is stopped at the signal (bead agentfs-4lb.10,
/// fix round).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stopping_driver_refuses_connects_while_calls_finish() {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout {
        base: dir.path().join("base"),
        node_state: dir.path().join("node"),
        profiles: dir.path().join("profiles"),
    };
    let launcher = Arc::new(AgentfsLauncher {
        bin: "/bin/false".into(),
    });
    let supervisor = Supervisor::new(
        NodeConfig::new("node-1", layout.clone()),
        launcher,
        Arc::new(KernelMounter),
    );
    let controller = ControllerService::new(layout.clone(), "node-1".into(), supervisor);
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let node = HeldNode {
        entered: entered.clone(),
        release: release.clone(),
    };
    let socket = dir.path().join("csi.sock");
    let (stop, stopped) = oneshot::channel::<()>();
    let bound = server::bind(&socket).unwrap();
    let task = tokio::spawn(async move {
        bound
            .serve(IdentityService::new(), controller, node, async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
    });
    let channel = connect(&socket).await;
    let call = tokio::spawn(async move {
        NodeClient::new(channel)
            .node_get_info(NodeGetInfoRequest {})
            .await
    });
    entered.notified().await;
    stop.send(()).unwrap();
    // The stop runs on the server's task just after the signal: wait for
    // it, bounded, while the held call keeps the drain going.
    let deadline = Instant::now() + Duration::from_secs(5);
    let refused = loop {
        match UnixStream::connect(&socket).await {
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => break true,
            _ if Instant::now() >= deadline => break false,
            _ => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    };
    assert!(!task.is_finished(), "the drain ended before the check");
    assert!(refused, "a connect during the drain was not refused");
    release.notify_one();
    call.await.unwrap().unwrap();
    task.await.unwrap();
    assert!(!socket.exists());
}

/// `server::bind` returning is the readiness a client waits on: the socket
/// is listening, and a connect succeeds with nothing serving it yet (design
/// §2.2).
#[tokio::test]
async fn a_bound_socket_takes_a_connect_before_anything_serves_it() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("csi.sock");
    let _bound = server::bind(&socket).unwrap();
    UnixStream::connect(&socket).await.unwrap();
}

/// The id the fake `agentfs init --home` prints.
const HOME_ID: &str = "0123abcd-0000-4000-8000-000000000001";

/// A remote-backed claim's PV name, as csi-provisioner makes it
/// (`pvc-<claim UID>`).
const HOME_PV: &str = "pvc-0b1c2d3e-4f50-6172-8394-a5b6c7d8e9f0";

/// A remote-backed create whose PV name holds no UUID is refused,
/// INVALID_ARGUMENT, before anything runs: the PV name is what keeps the
/// volume's name on its home unique.
#[tokio::test]
async fn a_remote_backed_create_needs_a_uuid_in_its_name() {
    let d = Driver::start_with(Some(&format!("echo 'home created {HOME_ID}'"))).await;
    let mut c = d.controller();
    for home in ["server", "agentfs-server"] {
        let mut r = create_req("h", &[("profile", "p"), ("homeRemote", home)]);
        r.volume_capabilities = vec![mount_cap(Mode::SingleNodeSingleWriter)];
        let err = c.create_volume(r).await.unwrap_err();
        assert_eq!(err.code(), Code::InvalidArgument, "{home}: {err:?}");
        assert!(err.message().contains("UUID"), "{err:?}");
    }
    assert!(
        !d.layout.node_state.join("creating").exists(),
        "no init ran"
    );
    d.stop().await;
}

/// CreateVolume of a remote-backed class: any access mode but
/// ReadWriteOncePod is FAILED_PRECONDITION and starts nothing; an RWOP
/// claim answers the volume's id in its context and the plugin's topology
/// (any node running agentfs can lay it out from its home), leaving
/// nothing on the node. Its CSI id
/// is `<pv>.home-<remote>`; one longer than CSI's 128 bytes is refused.
#[tokio::test]
async fn a_remote_backed_create_is_rwop_only_and_names_no_node() {
    let d = Driver::start_with(Some(&format!("echo 'home created {HOME_ID}'"))).await;
    let mut c = d.controller();
    let params = [("profile", "p"), ("homeRemote", "server")];
    for mode in [
        Mode::SingleNodeWriter,
        Mode::SingleNodeMultiWriter,
        Mode::SingleNodeReaderOnly,
        Mode::MultiNodeMultiWriter,
    ] {
        let mut r = create_req("h", &params);
        r.volume_capabilities = vec![mount_cap(mode)];
        let err = c.create_volume(r).await.unwrap_err();
        assert!(
            matches!(err.code(), Code::FailedPrecondition | Code::InvalidArgument),
            "{mode:?}: {err:?}"
        );
        if err.code() == Code::FailedPrecondition {
            assert_eq!(
                err.message(),
                agentfs_csi::params::HOME_NEEDS_RWOP,
                "{mode:?}"
            );
        }
    }
    let mut r = create_req(HOME_PV, &params);
    r.volume_capabilities = vec![mount_cap(Mode::SingleNodeSingleWriter)];
    let made = c.create_volume(r).await.unwrap().into_inner();
    let volume = made.volume.unwrap();
    assert_eq!(volume.volume_id, format!("{HOME_PV}.home-server"));
    // Any node running the plugin, never one node.
    let segments: Vec<_> = volume
        .accessible_topology
        .iter()
        .map(|t| t.segments.clone())
        .collect();
    assert_eq!(
        segments,
        vec![HashMap::from([(
            PLUGIN_TOPOLOGY_KEY.to_owned(),
            "true".to_owned()
        )])],
        "{volume:?}"
    );
    assert_eq!(
        volume.volume_context.get("volumeId").map(String::as_str),
        Some(HOME_ID)
    );
    assert_eq!(
        volume.volume_context.get("homeRemote").map(String::as_str),
        Some("server")
    );
    assert!(
        !d.layout.volume_dir(HOME_PV).exists(),
        "nothing is left on the node"
    );
    let mut r = create_req(&format!("{}{HOME_PV}", "p".repeat(90)), &params);
    r.volume_capabilities = vec![mount_cap(Mode::SingleNodeSingleWriter)];
    let err = c.create_volume(r).await.unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument, "{err:?}");
    assert!(err.message().contains("128 bytes"), "{err:?}");
    d.stop().await;
}

/// A remote-backed create whose `agentfs init --home` never ends (a home
/// that never answers) holds no other controller call up: a DeleteVolume
/// answers meanwhile.
#[tokio::test]
async fn a_remote_backed_create_that_hangs_holds_no_other_call() {
    let d = Driver::start_with(Some("exec sleep 600")).await;
    let mut r = create_req(HOME_PV, &[("profile", "p"), ("homeRemote", "server")]);
    r.volume_capabilities = vec![mount_cap(Mode::SingleNodeSingleWriter)];
    let mut c = d.controller();
    let create = tokio::spawn(async move { c.create_volume(r).await });
    // The create's init is running.
    let started = Instant::now();
    while !d.layout.node_state.exists() && started.elapsed() < Duration::from_secs(10) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!create.is_finished(), "the create's init never ends");
    let deleted = tokio::time::timeout(
        Duration::from_secs(10),
        d.controller().delete_volume(delete_req("gone")),
    )
    .await;
    assert!(
        matches!(deleted, Ok(Ok(_))),
        "a delete waits for the hanging create: {deleted:?}"
    );
    create.abort();
    d.stop().await;
}

/// A remote-backed class whose home remote sets `agentfsRootBranch`: every
/// volume of the class would push that one published branch on the shared
/// home. CreateVolume refuses it, INVALID_ARGUMENT, and runs no init.
#[tokio::test]
async fn a_remote_backed_class_whose_home_publishes_a_branch_is_refused() {
    let d = Driver::start_with(Some(&format!("echo 'home created {HOME_ID}'"))).await;
    fs::write(
        d.layout.profiles.join("p.config"),
        "[remote \"server\"]\n\turl = /srv/git/r.git\n\tagentfsRootBranch = main\n",
    )
    .unwrap();
    let mut c = d.controller();
    let mut r = create_req(HOME_PV, &[("profile", "p"), ("homeRemote", "server")]);
    r.volume_capabilities = vec![mount_cap(Mode::SingleNodeSingleWriter)];
    let err = c.create_volume(r).await.unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument, "{err:?}");
    assert!(err.message().contains("agentfsRootBranch"), "{err:?}");
    assert!(!d.layout.volume_dir(HOME_PV).exists());
    d.stop().await;
}

/// A remote-backed class whose profile names the chart's git server's
/// reserved remote, `agentfs-server`, as a remote of its own or as its
/// patch remote is refused at CreateVolume, INVALID_ARGUMENT, before any
/// init runs: the driver defines that remote for each server-homed volume.
#[tokio::test]
async fn a_profile_naming_the_chart_servers_remote_is_refused_at_create() {
    let d = Driver::start_with(Some(&format!("echo 'home created {HOME_ID}'"))).await;
    let mut c = d.controller();
    for (config, why) in [
        (
            "[remote \"agentfs-server\"]\n\turl = /srv/git/r.git\n",
            "names a remote agentfs-server",
        ),
        (
            "[agentfs]\n\tpatchRemote = agentfs-server\n",
            "its patch remote",
        ),
    ] {
        fs::write(d.layout.profiles.join("p.config"), config).unwrap();
        let mut r = create_req(HOME_PV, &[("profile", "p"), ("homeRemote", "server")]);
        r.volume_capabilities = vec![mount_cap(Mode::SingleNodeSingleWriter)];
        let err = c.create_volume(r).await.unwrap_err();
        assert_eq!(err.code(), Code::InvalidArgument, "{config}: {err:?}");
        assert!(err.message().contains(why), "{err:?}");
        assert!(
            !d.layout.node_state.join("creating").exists(),
            "no init ran"
        );
    }
    d.stop().await;
}

/// CreateVolume of a class homed on the chart's git server
/// (`homeRemote: agentfs-server`) takes the server's path: with no install
/// login handed over it is FAILED_PRECONDITION naming the install Secret,
/// and no init runs (a plain remote's path would run one); a volume name
/// too long for the server's file names is INVALID_ARGUMENT.
#[tokio::test]
async fn a_create_on_the_chart_server_needs_the_install_login() {
    let d = Driver::start_with(Some(&format!("echo 'home created {HOME_ID}'"))).await;
    let mut c = d.controller();
    let mut r = create_req(
        HOME_PV,
        &[("profile", "p"), ("homeRemote", "agentfs-server")],
    );
    r.volume_capabilities = vec![mount_cap(Mode::SingleNodeSingleWriter)];
    let err = c.create_volume(r).await.unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition, "{err:?}");
    assert_eq!(err.message(), agentfs_csi::controller::NO_INSTALL_LOGIN);
    assert!(
        !d.layout.node_state.join("creating").exists(),
        "no init ran"
    );
    // `a.<claim>.<pv>`: five bytes over the server's bound, well under
    // the 253 bytes of any volume name.
    let long =
        "n".repeat(agentfs_csi::server_home::MAX_SERVER_VOLUME + 5 - "a..".len() - HOME_PV.len());
    let mut r = create_req(
        HOME_PV,
        &[
            ("profile", "p"),
            ("homeRemote", "agentfs-server"),
            ("csi.storage.k8s.io/pvc/namespace", "a"),
            ("csi.storage.k8s.io/pvc/name", long.as_str()),
        ],
    );
    r.volume_capabilities = vec![mount_cap(Mode::SingleNodeSingleWriter)];
    r.secrets = [("username", "east"), ("password", "pw")]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    let err = c.create_volume(r).await.unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument, "{err:?}");
    assert!(err.message().contains("bytes"), "{err:?}");
    d.stop().await;
}

/// A name that holds `.home-` would read as a remote-backed id
/// (`<pv>.home-<remote>`) on every node: CreateVolume refuses it on every
/// class, INVALID_ARGUMENT, and creates nothing.
#[tokio::test]
async fn a_name_shaped_like_a_remote_backed_id_is_refused() {
    let d = Driver::start_with(Some(&format!("echo 'home created {HOME_ID}'"))).await;
    let mut c = d.controller();
    for params in [
        &[("profile", "p")][..],
        &[("profile", "p"), ("homeRemote", "server")][..],
    ] {
        let mut r = create_req("x.home-a", params);
        r.volume_capabilities = vec![mount_cap(Mode::SingleNodeSingleWriter)];
        let err = c.create_volume(r).await.unwrap_err();
        assert_eq!(err.code(), Code::InvalidArgument, "{params:?}: {err:?}");
        assert!(err.message().contains(".home-"), "{err:?}");
        assert!(!d.layout.volume_dir("x.home-a").exists());
    }
    d.stop().await;
}

/// A remote-backed volume's id, `<pv>.home-<remote>`.
const HOME_HANDLE: &str = "pvc-1.home-server";

/// A fork class whose source is a remote-backed volume is refused on a node
/// that holds nothing of it (no claim record, no cache): INVALID_ARGUMENT
/// naming forks of remote-backed volumes, never "not on node", and nothing
/// made.
#[tokio::test]
async fn a_fork_of_a_remote_backed_volume_is_refused_on_every_node() {
    let d = Driver::start().await;
    let err = d
        .controller()
        .create_volume(fork_req("f", HOME_HANDLE))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument, "{err:?}");
    assert_eq!(err.message(), agentfs_csi::controller::FORK_OF_REMOTE);
    assert!(!d.layout.volume_dir("f").exists(), "nothing was made");
    d.stop().await;
}

/// The record of a view of `handle` published on this node.
fn publish_record(layout: &Layout, handle: &str) {
    use agentfs_contracts::host::TreeRef;
    use agentfs_contracts::name::ClientLabel;
    use agentfs_contracts::pod::PodContext;
    records::store_published(
        layout,
        &records::PublishedRecord {
            v: RECORD_VERSION,
            handle: handle.into(),
            volume: handle.into(),
            tree: TreeRef::Root,
            target: layout.node_state.join("target"),
            read_only: false,
            pod: PodContext::default(),
            label: ClientLabel::parse("csi-0123456789abcdef").unwrap(),
            leaving: false,
        },
    )
    .unwrap();
}

/// DeleteVolume of a remote-backed volume removes nothing, on any node: on
/// one that never held it, and on one that holds a cache no view uses (left
/// for the plugin's start to settle), it answers OK and leaves the cache.
/// Only a claim published on this node refuses it. ValidateVolumeCapabilities
/// knows it by its id on any node.
#[tokio::test]
async fn deleting_a_remote_backed_volume_keeps_it_on_its_home() {
    let d = Driver::start().await;
    let mut c = d.controller();
    c.delete_volume(delete_req(HOME_HANDLE)).await.unwrap();
    // A record still names the claim with its directory gone (a leaving
    // that removed its cache, then stopped before its record): known by its
    // id alone, the claim is in use here.
    publish_record(&d.layout, HOME_HANDLE);
    let err = c.delete_volume(delete_req(HOME_HANDLE)).await.unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition, "{err:?}");
    records::remove_published(&d.layout, HOME_HANDLE).unwrap();
    records::store_claim(
        &d.layout,
        HOME_HANDLE,
        &ClaimRecord {
            v: RECORD_VERSION,
            capacity_bytes: 0,
            claim: ClaimKind::Remote {
                name: VolumeName::parse("pvc-1").unwrap(),
                profile: "p".into(),
                home: agentfs_contracts::name::RemoteName::parse("server").unwrap(),
                id: HOME_ID.parse().unwrap(),
                install: None,
            },
        },
    )
    .unwrap();
    fs::create_dir_all(d.layout.state(HOME_HANDLE)).unwrap();
    c.delete_volume(delete_req(HOME_HANDLE)).await.unwrap();
    assert!(
        d.layout.csi_json(HOME_HANDLE).exists() && d.layout.state(HOME_HANDLE).exists(),
        "the cache is left as it was"
    );
    publish_record(&d.layout, HOME_HANDLE);
    let err = c.delete_volume(delete_req(HOME_HANDLE)).await.unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition, "{err:?}");
    assert!(err.message().contains("is in use on this node"), "{err:?}");
    let confirmed = c
        .validate_volume_capabilities(ValidateVolumeCapabilitiesRequest {
            volume_id: "pvc-2.home-server".into(),
            volume_capabilities: vec![mount_cap(Mode::SingleNodeSingleWriter)],
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    assert!(confirmed.confirmed.is_some(), "{confirmed:?}");
    d.stop().await;
}

/// A fork class whose source is a remote-backed claim is refused:
/// INVALID_ARGUMENT, nothing made.
#[tokio::test]
async fn a_fork_of_a_remote_backed_claim_is_refused() {
    let d = Driver::start().await;
    records::store_claim(
        &d.layout,
        "src",
        &ClaimRecord {
            v: RECORD_VERSION,
            capacity_bytes: 1 << 30,
            claim: ClaimKind::Remote {
                name: VolumeName::parse("src").unwrap(),
                profile: "p".into(),
                home: agentfs_contracts::name::RemoteName::parse("server").unwrap(),
                id: HOME_ID.parse().unwrap(),
                install: None,
            },
        },
    )
    .unwrap();
    let err = d
        .controller()
        .create_volume(fork_req("f", "src"))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument, "{err:?}");
    assert_eq!(err.message(), agentfs_csi::controller::FORK_OF_REMOTE);
    assert!(!d.layout.volume_dir("f").exists(), "nothing was made");
    d.stop().await;
}

/// A node-homed volume whose handle holds the remote-backed mark (a static
/// PV over a kept volume, or one an older driver made) is node-homed by its
/// claim record, which wins over the mark: ControllerPublish attaches it
/// only to its node, and DeleteVolume keeps it as a node-homed volume
/// (`csi.retained.json`).
#[tokio::test]
async fn a_claim_record_wins_over_the_remote_backed_mark() {
    let d = Driver::start().await;
    let mut c = d.controller();
    let handle = "pv.home-origin";
    d.claim(handle);
    let r = c
        .controller_publish_volume(controller_publish_req(handle, "node-2"))
        .await;
    assert_eq!(code(r), Code::NotFound, "another node than its own");
    c.controller_publish_volume(controller_publish_req(handle, "node-1"))
        .await
        .unwrap();
    c.delete_volume(delete_req(handle)).await.unwrap();
    assert!(
        d.layout.retained_json(handle).exists(),
        "kept as a node-homed volume"
    );
    d.stop().await;
}

/// NodePublish of a volume on the chart's git server stores the login the
/// kubelet brought, from the install in the PV's context, under the node
/// state (directory 0700, file 0600), never under the base path; with no
/// login, or one for another repository, it is refused before anything
/// is written.
#[tokio::test]
async fn publish_writes_the_login_under_node_state_0600() {
    use std::os::unix::fs::PermissionsExt as _;
    let d = Driver::start().await;
    let handle = format!("{HOME_PV}.home-agentfs-server");
    let target = d.layout.base.parent().unwrap().join("pods/t/mount");
    let context: HashMap<String, String> = [
        ("profile", "p"),
        ("volume", "apps.data"),
        ("homeRemote", "agentfs-server"),
        ("volumeId", HOME_ID),
        ("install", "east"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect();
    let secrets = |user: &str| -> HashMap<String, String> {
        [("username", user), ("password", "pw")]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect()
    };
    let login = d.layout.login(&handle);
    for (given, why) in [
        (HashMap::new(), "nodePublishSecretRef"),
        (secrets("west/apps.data"), "another volume's Secret"),
        (secrets("east/other"), "another volume's Secret"),
    ] {
        let mut req = node_publish_req(&handle, target.to_str().unwrap());
        req.volume_context = context.clone();
        req.secrets = given;
        let err = d.node().node_publish_volume(req).await.unwrap_err();
        assert_eq!(err.code(), Code::FailedPrecondition, "{err:?}");
        assert!(err.message().contains(why), "{err:?}");
        assert!(!login.exists(), "nothing written");
    }
    let mut req = node_publish_req(&handle, target.to_str().unwrap());
    req.volume_context = context;
    req.secrets = secrets("east/apps.data");
    // The publish goes on to the host (`/bin/false` here); the login is
    // stored first.
    let _ = d.node().node_publish_volume(req).await;
    assert_eq!(
        fs::read_to_string(&login).unwrap(),
        "username=east/apps.data\npassword=pw\n"
    );
    assert!(login.starts_with(&d.layout.node_state));
    assert_eq!(
        fs::metadata(&login).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(login.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    d.stop().await;
}

/// NodePublish with a remote-backed context (`homeRemote`) of a handle
/// whose claim record here is node-homed is refused, and the record is
/// left as it was.
#[tokio::test]
async fn a_remote_backed_context_over_a_node_homed_claim_is_refused() {
    let d = Driver::start().await;
    let handle = "v";
    d.claim(handle);
    let target = d.layout.base.parent().unwrap().join("pods/t/mount");
    let mut req = node_publish_req(handle, target.to_str().unwrap());
    req.volume_context = [
        ("profile", "p"),
        ("volumeName", "v"),
        ("homeRemote", "server"),
        ("volumeId", HOME_ID),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect();
    let err = d.node().node_publish_volume(req).await.unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition, "{err:?}");
    assert!(err.message().contains("remote-backed"), "{err:?}");
    assert!(matches!(
        records::load_claim(&d.layout, handle)
            .unwrap()
            .unwrap()
            .claim,
        ClaimKind::Volume { .. }
    ));
    d.stop().await;
}

/// NodePublish with a remote-backed context of a handle whose node-homed
/// state area is here with no claim record (a kept volume behind a static
/// PV) is refused, and the state area is left as it was.
#[tokio::test]
async fn a_remote_backed_context_over_a_kept_volume_is_refused() {
    use agentfs_contracts::ports::StateArea as _;
    let d = Driver::start().await;
    let handle = "v";
    let state = d.layout.state(handle);
    fs::create_dir_all(&state).unwrap();
    agentfs_engine::state_area::TreeStateArea::at(&state)
        .create(
            &VolumeName::parse("v").unwrap(),
            None,
            None,
            &agentfs_contracts::pod::PodContext::default(),
        )
        .unwrap();
    let before: Vec<_> = fs::read_dir(&state)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    let target = d.layout.base.parent().unwrap().join("pods/t/mount");
    let mut req = node_publish_req(handle, target.to_str().unwrap());
    req.volume_context = [
        ("profile", "p"),
        ("volumeName", "v"),
        ("homeRemote", "server"),
        ("volumeId", HOME_ID),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect();
    let err = d.node().node_publish_volume(req).await.unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition, "{err:?}");
    assert!(err.message().contains("remote-backed"), "{err:?}");
    assert!(records::load_claim(&d.layout, handle).unwrap().is_none());
    let after: Vec<_> = fs::read_dir(&state)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(before, after, "the state area is untouched");
    d.stop().await;
}

/// Two PVs of one remote-backed volume (the same `volumeId`) on one node:
/// the second's NodePublish is refused, and nothing of it is recorded.
#[tokio::test]
async fn a_second_pv_of_one_remote_backed_volume_is_refused_on_its_node() {
    let d = Driver::start().await;
    records::store_claim(
        &d.layout,
        HOME_HANDLE,
        &ClaimRecord {
            v: RECORD_VERSION,
            capacity_bytes: 0,
            claim: ClaimKind::Remote {
                name: VolumeName::parse("pvc-1").unwrap(),
                profile: "p".into(),
                home: agentfs_contracts::name::RemoteName::parse("server").unwrap(),
                id: HOME_ID.parse().unwrap(),
                install: None,
            },
        },
    )
    .unwrap();
    let handle = "pv-static";
    let target = d.layout.base.parent().unwrap().join("pods/s/mount");
    let mut req = node_publish_req(handle, target.to_str().unwrap());
    req.volume_context = [
        ("profile", "p"),
        ("volumeName", "pvc-1"),
        ("homeRemote", "server"),
        ("volumeId", HOME_ID),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect();
    let err = d.node().node_publish_volume(req).await.unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition, "{err:?}");
    assert!(err.message().contains("one PV"), "{err:?}");
    assert!(records::load_claim(&d.layout, handle).unwrap().is_none());
    d.stop().await;
}
