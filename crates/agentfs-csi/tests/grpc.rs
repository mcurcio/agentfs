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

use agentfs_contracts::identity::{InstallId, LoginKind, LoginUser, claim_id};
use agentfs_contracts::name::VolumeName;
use agentfs_csi::bound_claim::FixedBoundClaim;
use agentfs_csi::claim::{self, ClaimSettings};
use agentfs_csi::controller::ControllerService;
use agentfs_csi::controller::{ClaimObject, ClaimReader};
use agentfs_csi::csi::v1::controller_client::ControllerClient;
use agentfs_csi::csi::v1::identity_client::IdentityClient;
use agentfs_csi::csi::v1::node_client::NodeClient;
use agentfs_csi::csi::v1::volume_capability::access_mode::Mode;
use agentfs_csi::csi::v1::volume_capability::{AccessMode, AccessType, BlockVolume, MountVolume};
use agentfs_csi::csi::v1::*;
use agentfs_csi::hosts::SpawnedHosts;
use agentfs_csi::identity::{IdentityService, PLUGIN_TOPOLOGY_KEY, TOPOLOGY_KEY};
use agentfs_csi::launcher::AgentfsLauncher;
use agentfs_csi::layout::Layout;
use agentfs_csi::mounter::KernelMounter;
use agentfs_csi::node::NodeService;
use agentfs_csi::params::VolumeParams;
use agentfs_csi::records::{
    self, CLAIM_RECORD_VERSION, ClaimKind, ClaimRecord, PUBLISHED_RECORD_VERSION, VolumeSettings,
};
use agentfs_csi::remotes::FixedRemotes;
use agentfs_csi::server;
use agentfs_csi::supervisor::{NodeConfig, Supervisor};
use agentfs_csi::volume::MULTI_NODE;

struct Driver {
    dir: tempfile::TempDir,
    layout: Layout,
    channel: Channel,
    stop: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
    /// The remote objects its node plugin reads: `server` and `origin`,
    /// each admitting the namespace `apps`.
    remotes: Arc<FixedRemotes>,
    /// The claim each volume is bound to, with its annotations.
    bound: Arc<FixedBoundClaim>,
}

impl Driver {
    async fn start() -> Self {
        Self::start_with(None).await
    }

    /// The driver whose `agentfs` is `script` (a shell script written in
    /// its directory), else `/bin/false`.
    async fn start_with(script: Option<&str>) -> Self {
        Self::start_full(script, None).await
    }

    /// [`Self::start_with`], reading claims through `claims` when given.
    async fn start_full(script: Option<&str>, claims: Option<Arc<dyn ClaimReader>>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout {
            base: dir.path().join("base"),
            node_state: dir.path().join("node"),
        };
        let remotes = Arc::new(FixedRemotes::default());
        for remote in ["server", "origin"] {
            let config = format!("[remote \"{remote}\"]\n\turl = https://h.example/{remote}.git\n");
            remotes.set(remote, &[("config", &config), ("claimNamespaces", "apps")]);
        }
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
        let launcher = Arc::new(AgentfsLauncher::new(bin));
        let hosts =
            SpawnedHosts::new(launcher.clone(), layout.clone(), Default::default()).unwrap();
        let mut config = NodeConfig::new("node-1", layout.clone());
        config.remotes = remotes.clone();
        let bound_claim = Arc::new(FixedBoundClaim::new(Ok(None)));
        config.claims = bound_claim.clone();
        let supervisor =
            Supervisor::new(config, launcher, Arc::new(hosts), Arc::new(KernelMounter));
        let bound = server::bind(&socket).unwrap();
        let task = tokio::spawn({
            let mut controller =
                ControllerService::new(layout.clone(), "node-1".into(), supervisor.clone());
            if let Some(claims) = claims {
                controller = controller.with_claims(claims);
            }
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
            remotes,
            bound: bound_claim,
        }
    }

    fn controller(&self) -> ControllerClient<Channel> {
        ControllerClient::new(self.channel.clone())
    }

    fn node(&self) -> NodeClient<Channel> {
        NodeClient::new(self.channel.clone())
    }

    /// The annotations every volume's claim carries from now on.
    fn annotate(&self, annotations: &[(&str, &str)]) {
        self.bound.annotate(Ok(annotations
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()));
    }

    /// A claim record for `handle`, as CreateVolume writes it.
    fn claim(&self, handle: &str) {
        records::store_claim(
            &self.layout,
            handle,
            &ClaimRecord {
                v: CLAIM_RECORD_VERSION,
                capacity_bytes: 1 << 30,
                claim: ClaimKind::Volume {
                    name: VolumeName::parse(handle).unwrap(),
                    settings: settings(),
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

/// A volume's settings with no remote and no claim annotations.
fn settings() -> VolumeSettings {
    VolumeSettings {
        mirrors: Vec::new(),
        patch_remote: None,
        claim: ClaimSettings::default(),
        server_mirror: None,
        live_patches: false,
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

/// The handle and volume context CreateVolume gives the claim `pv` of a
/// class of `parameters` (on the chart's git server, under install
/// `east`).
fn claim_of(pv: &str, parameters: &[(&str, &str)]) -> (String, HashMap<String, String>) {
    let parameters: HashMap<String, String> = parameters
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    let east = InstallId::parse("east").unwrap();
    let params =
        VolumeParams::from_create(pv, &parameters, Some(&east), Default::default()).unwrap();
    (params.handle(), params.to_context())
}

/// A fake `agentfs`: `init` makes the state area's directory and prints
/// what the real one does, with the id it was given (`--volume-id`).
const FAKE_INIT: &str = r#"id=; state=; home=
while [ $# -gt 0 ]; do
  case "$1" in --volume-id) id=$2 ;; --state) state=$2 ;; --home) home=$2 ;; esac
  shift
done
[ -n "$state" ] && mkdir -p "$state"
if [ -n "$home" ]; then echo "home created $id"; else git init -q --bare "$state/history.git" && echo "v $id created"; fi"#;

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
    let (remote, context) = claim_of("pv", &[("homeRemote", "origin")]);
    for node in ["node-1", "node-2"] {
        let mut req = controller_publish_req(&remote, node);
        req.volume_context = context.clone();
        c.controller_publish_volume(req).await.unwrap();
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
            .serve_attach(
                IdentityService::new(),
                agentfs_csi::attach::AttachService::default(),
                async {
                    let _ = stopped.await;
                },
            )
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
    let (v, context) = claim_of("v", &[]);
    let mut req = controller_publish_req(&v, "node-7");
    req.volume_context = context;
    c.controller_publish_volume(req).await.unwrap();
    // No context naming a volume: the controller holds no record, so it
    // fails closed.
    let r = c
        .controller_publish_volume(controller_publish_req(&v, "node-7"))
        .await;
    assert_eq!(code(r), Code::NotFound, "no context names the volume");
    let r = c.create_volume(create_req("v", &[])).await;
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
    let ok = create_req("v", &[]);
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
    let mut r = create_req("v", &[("fork", "true"), ("mirrors", "origin")]);
    r.volume_content_source = clone;
    cases.push((
        "a fork class with mirrors",
        r,
        Some("mirrors is not a fork class's: a fork claim takes its source's"),
    ));
    cases.push((
        "onDelete: delete",
        create_req("v", &[("onDelete", "delete")]),
        Some(
            "onDelete: delete is not built on tree volumes: a deleted claim's volume is kept, \
             because no remote is sure to hold all of its history",
        ),
    ));
    cases.push((
        "startFrom",
        create_req("v", &[("startFrom", "origin:agentfs/x@1")]),
        Some(
            "startFrom is not built on tree volumes: a volume starts empty; moving a node-homed \
             volume between nodes is not built (docs/runbooks/moving.md); a remote-backed class \
             (homeRemote) makes volumes that move with their pod (docs/csi.md, Remote-backed \
             volumes)",
        ),
    ));
    cases.push((
        "workloadMounts",
        create_req("v", &[("workloadMounts", "/workspace")]),
        Some(
            "workloadMounts is not built on tree volumes: tree volumes record nested \
             repositories as written, without the workload's mount points",
        ),
    ));
    cases.push((
        "unknown parameter",
        create_req("v", &[("x", "y")]),
        Some(
            "unknown StorageClass parameter \"x\" (known: volumeName, onDelete, fork, \
             homeRemote, baseStorageClass, mirrors, patchRemote, serverMirror)",
        ),
    ));
    cases.push((
        "a name without {pvName}",
        create_req("v", &[("volumeName", "fixed")]),
        None,
    ));
    cases.push(("a profile", create_req("v", &[("profile", "ci")]), None));
    cases.push((
        "a mirror named twice",
        create_req("v", &[("mirrors", "origin,origin")]),
        None,
    ));
    cases.push(("bad handle", create_req("a/b", &[]), None));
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
         (give its pod affinity to the source's pods), and forks of remote-backed volumes are \
         not built, and forks of volumes on a disk of their own are not built"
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
    // A claim whose volume id is a recording-format volume's directory.
    let (old, _) = claim_of("pvc-old", &[]);
    d.recording_fixture(&old);
    let err = d
        .controller()
        .create_volume(create_req("pvc-old", &[]))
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
    };
    let launcher = Arc::new(AgentfsLauncher::new("/bin/false"));
    let hosts = SpawnedHosts::new(launcher.clone(), layout.clone(), Default::default()).unwrap();
    let supervisor = Supervisor::new(
        NodeConfig::new("node-1", layout.clone()),
        launcher,
        Arc::new(hosts),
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

/// A remote-backed claim's PV name, as csi-provisioner makes it
/// (`pvc-<claim UID>`).
const HOME_PV: &str = "pvc-0b1c2d3e-4f50-6172-8394-a5b6c7d8e9f0";

/// Every volume's handle is `claim_id(<PV name>)`: a node-homed create
/// and a remote-backed one answer it, and the node-homed volume's
/// directory is `<base>/<id>`.
///
/// Mutation: answer the PV name as the handle.
#[tokio::test]
async fn every_handle_is_the_volume_id() {
    let d = Driver::start_with(Some(FAKE_INIT)).await;
    let mut c = d.controller();
    let id = claim_id("pvc-1").0.hyphenated().to_string();
    let made = c
        .create_volume(create_req("pvc-1", &[]))
        .await
        .unwrap()
        .into_inner()
        .volume
        .unwrap();
    assert_eq!(made.volume_id, id);
    assert!(d.layout.csi_json(&id).exists(), "volumes/<id>");
    assert!(d.layout.base.join(&id).join("state").is_dir());
    assert!(!d.layout.volume_dir("pvc-1").exists());
    let parsed = VolumeParams::from_context(&made.volume_id, &made.volume_context).unwrap();
    assert_eq!(parsed.id(), claim_id("pvc-1"));
    let mut r = create_req(HOME_PV, &in_apps(&[("homeRemote", "server")]));
    r.volume_capabilities = vec![mount_cap(Mode::SingleNodeSingleWriter)];
    let remote = c
        .create_volume(r)
        .await
        .unwrap()
        .into_inner()
        .volume
        .unwrap();
    assert_eq!(
        remote.volume_id,
        claim_id(HOME_PV).0.hyphenated().to_string()
    );
    d.stop().await;
}

/// Two CreateVolume calls of one name make one volume: the same id, the
/// same identity, and the home's create given that id both times (so the
/// second adopts what the first made).
///
/// Mutation: derive the id from a random value.
#[tokio::test]
async fn a_retried_create_keeps_its_id() {
    let d = Driver::start_with(Some(FAKE_INIT)).await;
    let mut c = d.controller();
    let mut made = Vec::new();
    for _ in 0..2 {
        let mut r = create_req(HOME_PV, &in_apps(&[("homeRemote", "server")]));
        r.volume_capabilities = vec![mount_cap(Mode::SingleNodeSingleWriter)];
        let volume = c
            .create_volume(r)
            .await
            .unwrap()
            .into_inner()
            .volume
            .unwrap();
        made.push((volume.volume_id, volume.volume_context));
    }
    assert_eq!(made[0], made[1]);
    assert_eq!(made[0].0, claim_id(HOME_PV).0.hyphenated().to_string());
    d.stop().await;
}

/// CreateVolume of a remote-backed class: any access mode but
/// ReadWriteOncePod is FAILED_PRECONDITION and starts nothing; an RWOP
/// claim answers its identity in its context and the plugin's topology
/// (any node running agentfs can lay it out from its home), leaving
/// nothing on the node.
#[tokio::test]
async fn a_remote_backed_create_is_rwop_only_and_names_no_node() {
    let d = Driver::start_with(Some(FAKE_INIT)).await;
    let mut c = d.controller();
    let params = in_apps(&[("homeRemote", "server")]);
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
        (volume.volume_id.clone(), volume.volume_context.clone()),
        claim_of(HOME_PV, &params)
    );
    assert!(
        !d.layout.volume_dir(&volume.volume_id).exists(),
        "nothing is left on the node"
    );
    d.stop().await;
}

/// A remote-backed create whose `agentfs init --home` never ends (a home
/// that never answers) holds no other controller call up: a DeleteVolume
/// answers meanwhile.
#[tokio::test]
async fn a_remote_backed_create_that_hangs_holds_no_other_call() {
    let d = Driver::start_with(Some("exec sleep 600")).await;
    let mut r = create_req(HOME_PV, &in_apps(&[("homeRemote", "server")]));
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

/// A remote object whose config sets `agentfsRootBranch` (every volume of
/// every class naming it would push that one published branch), one that
/// sets another section, one that names a file by path, one with an
/// unknown data key, a missing object and one the node plugin may not
/// read: CreateVolume refuses each, FAILED_PRECONDITION naming its kind
/// (retried once the owner fixes it), and runs no init and writes no
/// copy. A claim from a namespace the object does not admit is
/// PERMISSION_DENIED naming the allowed ones, and one whose namespace is
/// unknown (no `--extra-create-metadata`) is refused too.
///
/// Mutation: skip the namespace check → the claim from `other` is made.
#[tokio::test]
async fn a_class_naming_a_bad_or_undefined_remote_is_refused() {
    let d = Driver::start_with(Some(FAKE_INIT)).await;
    let mut c = d.controller();
    let home = |namespace: Option<&'static str>| {
        let mut params = vec![("homeRemote", "server")];
        if let Some(ns) = namespace {
            params.push((agentfs_csi::params::PVC_NAMESPACE, ns));
        }
        let mut r = create_req(HOME_PV, &params);
        r.volume_capabilities = vec![mount_cap(Mode::SingleNodeSingleWriter)];
        r
    };
    let refused = |e: tonic::Status, code: Code, why: &str| {
        assert_eq!(e.code(), code, "{why}: {e:?}");
        assert!(e.message().contains(why), "{why}: {e:?}");
        assert!(
            !d.layout.node_state.join("creating").exists(),
            "no init ran"
        );
        assert!(!d.layout.remote_copy("server").exists(), "no copy");
    };
    for (data, why) in [
        (
            vec![(
                "config",
                "[remote \"server\"]\n\turl = /srv/git/r.git\n\tagentfsRootBranch = main\n",
            )],
            "agentfsRootBranch",
        ),
        (
            vec![(
                "config",
                "[remote \"server\"]\n\turl = /srv/git/r.git\n[agentfs]\n\toverlayLimit = 1g\n",
            )],
            "agentfs.overlaylimit",
        ),
        (
            vec![(
                "config",
                "[remote \"server\"]\n\turl = https://h/r.git\n\tagentfsCredentials = /etc/c\n",
            )],
            "path-in-config",
        ),
        (
            vec![
                ("config", "[remote \"server\"]\n\turl = https://h/r.git\n"),
                ("token", "t"),
            ],
            "unknown-data-key",
        ),
    ] {
        let mut data = data;
        data.push(("claimNamespaces", "*"));
        d.remotes.set("server", &data);
        refused(
            c.create_volume(home(Some("apps"))).await.unwrap_err(),
            Code::FailedPrecondition,
            why,
        );
    }
    d.remotes.set(
        "server",
        &[
            ("config", "[remote \"server\"]\n\turl = https://h/r.git\n"),
            ("claimNamespaces", "apps"),
        ],
    );
    refused(
        c.create_volume(home(Some("other"))).await.unwrap_err(),
        Code::PermissionDenied,
        "claimNamespaces are apps",
    );
    refused(
        c.create_volume(home(None)).await.unwrap_err(),
        Code::FailedPrecondition,
        "claim-namespace-unknown",
    );
    d.remotes.fail(
        "server",
        agentfs_csi::remotes::SourceError::NotGranted("forbidden".into()),
    );
    refused(
        c.create_volume(home(Some("apps"))).await.unwrap_err(),
        Code::FailedPrecondition,
        "not-granted",
    );
    let err = c
        .create_volume(create_req("v", &in_apps(&[("mirrors", "nowhere")])))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition, "{err:?}");
    assert!(
        err.message().contains("agentfs-remote-nowhere") && err.message().contains("missing"),
        "{err:?}"
    );
    d.stop().await;
}

/// One class for every namespace (`mirrors` and `patchRemote` of
/// `{pvcNamespace}`): a claim of `apps` mirrors the remote `apps` and its
/// context names it; a claim of `team-b`, which has no remote, is refused
/// `no-namespace-remote`, telling its author to install the namespace's
/// remote, never served by `apps`'s remote, even one that admits any
/// namespace. The source answers as a cluster does, a 403 for a remote
/// never installed (neither object nor grant), and a 404 once the grant
/// alone is there; once `team-b`'s object exists but admits only `apps`,
/// its claim is still refused (`claimNamespaces`). A claim of the
/// namespace `none` is refused as a reserved name.
///
/// Mutation: resolve `{pvcNamespace}` to any existing remote → `team-b`'s
/// claim is made. Mutation: drop the namespace mark → `not-granted`.
#[tokio::test]
async fn a_class_of_the_claims_namespace_reaches_only_its_remote() {
    let d = Driver::start_with(Some(FAKE_INIT)).await;
    let mut c = d.controller();
    let shared = |pv: &str, namespace: &'static str| {
        create_req(
            pv,
            &[
                ("mirrors", "{pvcNamespace}"),
                ("patchRemote", "{pvcNamespace}"),
                (agentfs_csi::params::PVC_NAMESPACE, namespace),
            ],
        )
    };
    let config =
        |remote: &str| format!("[remote \"{remote}\"]\n\turl = https://h.example/{remote}.git\n");
    d.remotes.set(
        "apps",
        &[("config", &config("apps")), ("claimNamespaces", "*")],
    );
    let made = c
        .create_volume(shared("pvc-a", "apps"))
        .await
        .unwrap()
        .into_inner();
    let ctx = made.volume.unwrap().volume_context;
    assert_eq!(ctx["mirrors"], "apps");
    assert_eq!(ctx["patchRemote"], "apps");
    let no_remote = |err: &tonic::Status, why: &str| {
        assert_eq!(err.code(), Code::FailedPrecondition, "{err:?}");
        let m = err.message();
        assert!(
            m.contains("claim namespace team-b has no remote of its own")
                && m.contains("agentfs-remote-team-b")
                && m.contains(why)
                && m.contains("install charts/agentfs-remote with name: team-b")
                && m.contains("(no-namespace-remote, docs/runbooks/remote-objects.md)"),
            "{err:?}"
        );
    };
    // Its grant alone, the object not written yet: a 404.
    let err = c
        .create_volume(shared("pvc-b", "team-b"))
        .await
        .unwrap_err();
    no_remote(&err, "no such Secret");
    // Never installed, neither object nor grant: a 403.
    d.remotes.grant_only_held();
    let err = c
        .create_volume(shared("pvc-b", "team-b"))
        .await
        .unwrap_err();
    no_remote(&err, "no grant names it");
    let err = c.create_volume(shared("pvc-n", "none")).await.unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument, "{err:?}");
    assert!(err.message().contains("reserved name"), "{err:?}");
    d.remotes.set(
        "team-b",
        &[("config", &config("team-b")), ("claimNamespaces", "apps")],
    );
    let err = c
        .create_volume(shared("pvc-b", "team-b"))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied, "{err:?}");
    assert!(err.message().contains("claim-namespace"), "{err:?}");
    d.stop().await;
}

/// `params` and the claim's namespace, `apps`, as the provisioner passes
/// it (`--extra-create-metadata`): the namespace every remote object of
/// the tests' driver admits.
fn in_apps(params: &[(&'static str, &'static str)]) -> Vec<(&'static str, &'static str)> {
    let mut params = params.to_vec();
    params.push((agentfs_csi::params::PVC_NAMESPACE, "apps"));
    params
}

/// CreateVolume of a class homed on the chart's git server
/// (`homeRemote: agentfs-server`) takes the server's path: with no install
/// login handed over it is FAILED_PRECONDITION naming the install Secret,
/// and no init runs (a plain remote's path would run one).
#[tokio::test]
async fn a_create_on_the_chart_server_needs_the_install_login() {
    let d = Driver::start_with(Some(FAKE_INIT)).await;
    let mut c = d.controller();
    let mut r = create_req(HOME_PV, &[("homeRemote", "agentfs-server")]);
    r.volume_capabilities = vec![mount_cap(Mode::SingleNodeSingleWriter)];
    let err = c.create_volume(r).await.unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition, "{err:?}");
    assert_eq!(err.message(), agentfs_csi::controller::NO_INSTALL_LOGIN);
    assert!(
        !d.layout.node_state.join("creating").exists(),
        "no init ran"
    );
    d.stop().await;
}

/// A fork class whose source no claim record on this node names (a
/// remote-backed volume, whose id alone does not say so, or a node-homed
/// one elsewhere) is refused naming both causes, and nothing made.
#[tokio::test]
async fn a_fork_of_a_volume_not_on_this_node_is_refused() {
    let d = Driver::start().await;
    let (source, _) = claim_of(HOME_PV, &[("homeRemote", "server")]);
    let err = d
        .controller()
        .create_volume(fork_req("f", &source))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition, "{err:?}");
    assert!(
        err.message()
            .contains(agentfs_csi::controller::FORK_OF_REMOTE),
        "{err:?}"
    );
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
            v: PUBLISHED_RECORD_VERSION,
            handle: handle.into(),
            volume: handle.into(),
            tree: TreeRef::Root,
            target: layout.node_state.join("target"),
            read_only: false,
            pod: PodContext::default(),
            label: ClientLabel::parse("csi-0123456789abcdef").unwrap(),
        },
    )
    .unwrap();
}

/// A remote-backed claim record of `handle` on this node.
fn remote_record(layout: &Layout, handle: &str) {
    records::store_claim(
        layout,
        handle,
        &ClaimRecord {
            v: CLAIM_RECORD_VERSION,
            capacity_bytes: 0,
            claim: ClaimKind::Remote {
                name: VolumeName::parse("pvc-1").unwrap(),
                settings: settings(),
                home: agentfs_contracts::name::RemoteName::parse("server").unwrap(),
                id: handle.parse().unwrap_or(claim_id(handle)),
                install: None,
            },
        },
    )
    .unwrap();
}

/// DeleteVolume of a remote-backed volume removes nothing, on any node: on
/// one that never held it, and on one that holds a cache no view uses (left
/// for the plugin's start to settle), it answers OK and leaves the cache.
/// Only a claim published on this node refuses it.
/// ValidateVolumeCapabilities knows it by its context on any node.
#[tokio::test]
async fn deleting_a_remote_backed_volume_keeps_it_on_its_home() {
    let d = Driver::start().await;
    let mut c = d.controller();
    let (handle, _) = claim_of("pvc-1", &[("homeRemote", "server")]);
    c.delete_volume(delete_req(&handle)).await.unwrap();
    // A record still names the claim with its directory gone (its claim
    // forgotten before the record went): the claim is in use here.
    publish_record(&d.layout, &handle);
    let err = c.delete_volume(delete_req(&handle)).await.unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition, "{err:?}");
    records::remove_published(&d.layout, &handle).unwrap();
    remote_record(&d.layout, &handle);
    fs::create_dir_all(d.layout.state(&handle)).unwrap();
    c.delete_volume(delete_req(&handle)).await.unwrap();
    assert!(
        d.layout.csi_json(&handle).exists() && d.layout.state(&handle).exists(),
        "the cache is left as it was"
    );
    publish_record(&d.layout, &handle);
    let err = c.delete_volume(delete_req(&handle)).await.unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition, "{err:?}");
    assert!(err.message().contains("is in use on this node"), "{err:?}");
    let (other, context) = claim_of("pvc-2", &[("homeRemote", "server")]);
    let confirmed = c
        .validate_volume_capabilities(ValidateVolumeCapabilitiesRequest {
            volume_id: other,
            volume_capabilities: vec![mount_cap(Mode::SingleNodeSingleWriter)],
            volume_context: context,
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    assert!(confirmed.confirmed.is_some(), "{confirmed:?}");
    d.stop().await;
}

/// DeleteVolume on a node with no claim record of the volume (a
/// remote-backed volume another node laid out, or a claim already
/// deleted): the `agentfs-csi` binary answers OK, removes and makes
/// nothing, and says so in its log, which an operator reads to find which
/// node took the delete.
///
/// Mutation: answer OK without the log line.
#[tokio::test]
async fn a_delete_without_a_claim_record_says_nothing_was_removed() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("volumes");
    let socket = dir.path().join("csi.sock");
    let log = dir.path().join("plugin.log");
    // The node's host keeper, which the plugin waits for.
    let mut keeper = std::process::Command::new(env!("CARGO_BIN_EXE_agentfs-csi"))
        .arg("--node-id=node-1")
        .arg("--base-path")
        .arg(&base)
        .arg("--node-state")
        .arg(dir.path().join("node"))
        .arg("--agentfs-bin=/bin/false")
        .arg("hosts")
        .env_remove("NODE_NAME")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_agentfs-csi"))
        .arg(format!("--endpoint=unix://{}", socket.display()))
        .arg("--node-id=node-1")
        .arg("--base-path")
        .arg(&base)
        .arg("--node-state")
        .arg(dir.path().join("node"))
        .arg("--agentfs-bin=/bin/false")
        .env_remove("NODE_NAME")
        .env_remove("CSI_ENDPOINT")
        .stdout(std::process::Stdio::null())
        .stderr(fs::File::create(&log).unwrap())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !socket.exists() {
        if let Some(status) = child.try_wait().unwrap() {
            panic!("it exited {status}: {}", fs::read_to_string(&log).unwrap());
        }
        assert!(Instant::now() < deadline, "no socket after 30s");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let (handle, _) = claim_of("pvc-1", &[("homeRemote", "server")]);
    let answered = ControllerClient::new(connect(&socket).await)
        .delete_volume(delete_req(&handle))
        .await;
    child.kill().unwrap();
    child.wait().unwrap();
    keeper.kill().unwrap();
    keeper.wait().unwrap();
    let log = fs::read_to_string(&log).unwrap();
    answered.unwrap_or_else(|e| panic!("{e:?}: {log}"));
    let line = format!(
        "volume {handle}: no claim record on this node; nothing removed (a remote-backed volume \
         stays on its home, under its prefix, and one on a disk of its own on that disk)"
    );
    assert!(log.contains(&line), "{log}");
    assert!(
        !base.join(&handle).exists(),
        "nothing is made for the volume"
    );
}

/// A fork class whose source is a remote-backed claim is refused:
/// INVALID_ARGUMENT, nothing made.
#[tokio::test]
async fn a_fork_of_a_remote_backed_claim_is_refused() {
    let d = Driver::start().await;
    remote_record(&d.layout, "src");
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

/// Secrets of a login of `user`.
fn secrets(user: &str) -> HashMap<String, String> {
    [("username", user), ("password", "pw")]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
}

/// NodePublish of a volume on the chart's git server refuses a Secret
/// whose user is not the writer of the claim's volume id, before anything
/// is written.
///
/// Mutation: skip the user's volume check.
#[tokio::test]
async fn another_volumes_secret_is_refused() {
    let d = Driver::start().await;
    let server = [("homeRemote", "agentfs-server")];
    let (handle, context) = claim_of(HOME_PV, &server);
    let target = d.layout.base.parent().unwrap().join("pods/t/mount");
    let other = LoginUser::first(claim_id("pvc-other"), LoginKind::Writer);
    let producer = LoginUser::first(claim_id(HOME_PV), LoginKind::Producer);
    for (given, why) in [
        (HashMap::new(), "nodePublishSecretRef"),
        (secrets(&other.to_string()), "another volume's Secret"),
        (secrets(&producer.to_string()), "another volume's Secret"),
        (secrets("east/apps.data"), "another volume's Secret"),
    ] {
        let mut req = node_publish_req(&handle, target.to_str().unwrap());
        req.volume_context = context.clone();
        req.secrets = given;
        let err = d.node().node_publish_volume(req).await.unwrap_err();
        assert_eq!(err.code(), Code::FailedPrecondition, "{err:?}");
        assert!(err.message().contains(why), "{err:?}");
        assert!(!d.layout.login(&handle).exists(), "nothing written");
        assert!(records::load_claim(&d.layout, &handle).unwrap().is_none());
    }
    d.stop().await;
}

/// NodePublish of a volume on the chart's git server stores the writer
/// login the kubelet brought under the node state (directory 0700, file
/// 0600), never under the base path.
#[tokio::test]
async fn publish_writes_the_login_under_node_state_0600() {
    use std::os::unix::fs::PermissionsExt as _;
    let d = Driver::start().await;
    let (handle, context) = claim_of(HOME_PV, &[("homeRemote", "agentfs-server")]);
    let target = d.layout.base.parent().unwrap().join("pods/t/mount");
    let login = d.layout.login(&handle);
    let writer = LoginUser::first(claim_id(HOME_PV), LoginKind::Writer).to_string();
    let mut req = node_publish_req(&handle, target.to_str().unwrap());
    req.volume_context = context;
    req.secrets = secrets(&writer);
    req.secrets
        .insert("producerUsername".into(), "never-written".into());
    // The publish goes on to the host (`/bin/false` here); the login is
    // stored first.
    let _ = d.node().node_publish_volume(req).await;
    assert_eq!(
        fs::read_to_string(&login).unwrap(),
        format!("username={writer}\npassword=pw\n")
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

/// NodePublish with a remote-backed context of a handle whose claim
/// record here is node-homed is refused, and the record is left as it was.
#[tokio::test]
async fn a_remote_backed_context_over_a_node_homed_claim_is_refused() {
    let d = Driver::start().await;
    let (handle, context) = claim_of("v", &[("homeRemote", "server")]);
    d.claim(&handle);
    let target = d.layout.base.parent().unwrap().join("pods/t/mount");
    let mut req = node_publish_req(&handle, target.to_str().unwrap());
    req.volume_context = context;
    let err = d.node().node_publish_volume(req).await.unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition, "{err:?}");
    assert!(err.message().contains("remote-backed"), "{err:?}");
    assert!(matches!(
        records::load_claim(&d.layout, &handle)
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
    let (handle, context) = claim_of("v", &[("homeRemote", "server")]);
    let state = d.layout.state(&handle);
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
    let mut req = node_publish_req(&handle, target.to_str().unwrap());
    req.volume_context = context;
    let err = d.node().node_publish_volume(req).await.unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition, "{err:?}");
    assert!(err.message().contains("remote-backed"), "{err:?}");
    assert!(records::load_claim(&d.layout, &handle).unwrap().is_none());
    let after: Vec<_> = fs::read_dir(&state)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(before, after, "the state area is untouched");
    d.stop().await;
}

/// A fake [`ClaimReader`]: the claims it holds by `<namespace>/<name>`, or
/// an unreached API.
#[derive(Default)]
struct FakeClaims {
    claims: std::sync::Mutex<HashMap<String, ClaimObject>>,
    down: std::sync::atomic::AtomicBool,
    reads: std::sync::atomic::AtomicUsize,
}

#[tonic::async_trait]
impl ClaimReader for FakeClaims {
    async fn claim(
        &self,
        namespace: &agentfs_contracts::name::Label,
        name: &agentfs_contracts::name::Label,
    ) -> Result<Option<ClaimObject>, agentfs_csi::Error> {
        self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.down.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(agentfs_csi::Error::Unavailable("the API is down".into()));
        }
        let key = format!("{}/{}", namespace.as_str(), name.as_str());
        Ok(self.claims.lock().unwrap().get(&key).cloned())
    }
}

impl FakeClaims {
    fn with(uid: &str, annotations: &[(&str, &str)]) -> Arc<Self> {
        let claims = Self::default();
        claims.claims.lock().unwrap().insert(
            "apps/data".into(),
            ClaimObject {
                uid: uid.into(),
                annotations: annotations
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                    .collect(),
            },
        );
        Arc::new(claims)
    }
}

const CLAIM_UID: &str = "0b1c2d3e-0000-4000-8000-000000000001";

/// The metadata the provisioner passes (`--extra-create-metadata`).
fn with_claim(extra: &[(&'static str, &'static str)]) -> Vec<(&'static str, &'static str)> {
    let mut params = vec![
        (agentfs_csi::params::PVC_NAME, "data"),
        (agentfs_csi::params::PVC_NAMESPACE, "apps"),
    ];
    params.extend_from_slice(extra);
    params
}

/// CreateVolume reads the claim and writes its annotations into the
/// context; without the metadata it never
/// reads a claim and takes the defaults.
#[tokio::test]
async fn create_volume_writes_the_claims_settings() {
    let claims = FakeClaims::with(
        CLAIM_UID,
        &[
            ("agentfs.mcurcio.github.io/exclude", "*.log\n"),
            ("agentfs.mcurcio.github.io/sqlite", "false"),
            ("example.com/note", "free"),
        ],
    );
    let d = Driver::start_full(Some(FAKE_INIT), Some(claims.clone())).await;
    let mut c = d.controller();
    let pv = format!("pvc-{CLAIM_UID}");
    let req = create_req(&pv, &with_claim(&[("mirrors", "origin")]));
    let made = c.create_volume(req).await.unwrap().into_inner();
    let ctx = made.volume.unwrap().volume_context;
    assert_eq!(ctx["exclude"], "*.log\n");
    assert_eq!(ctx["attributes"], "");
    assert_eq!(ctx["sqlite"], "false");
    assert_eq!(ctx["mirrors"], "origin");
    assert_eq!(ctx["patchRemote"], "none");
    let handle = claim_id(&pv).0.hyphenated().to_string();
    let attributes = fs::read_to_string(d.layout.rules_dir(&handle).join("attributes")).unwrap();
    assert!(attributes.starts_with("*.db -agentfs\n"), "{attributes}");
    let reads = claims.reads.load(std::sync::atomic::Ordering::SeqCst);
    // No metadata: the defaults, and no claim read.
    let plain = c
        .create_volume(create_req("pvc-plain", &[]))
        .await
        .unwrap()
        .into_inner();
    let ctx = plain.volume.unwrap().volume_context;
    assert_eq!(ctx["sqlite"], "true");
    assert_eq!(
        claims.reads.load(std::sync::atomic::Ordering::SeqCst),
        reads
    );
    d.stop().await;
}

/// What CreateVolume refuses of a claim: a bad rule (INVALID_ARGUMENT,
/// naming the annotation and its line), a claim made again or gone
/// (FAILED_PRECONDITION), an unreached API (UNAVAILABLE), an annotated fork
/// claim (INVALID_ARGUMENT), and a context over 4 KiB (INVALID_ARGUMENT).
#[tokio::test]
async fn create_volume_refuses_a_bad_claim() {
    let pv = format!("pvc-{CLAIM_UID}");
    let bad = FakeClaims::with(
        CLAIM_UID,
        &[(
            "agentfs.mcurcio.github.io/attributes",
            "secrets/** -agentfs\nx.bin agentfs.lfs=1\n",
        )],
    );
    let d = Driver::start_full(Some(FAKE_INIT), Some(bad.clone())).await;
    let mut c = d.controller();
    let err = c
        .create_volume(create_req(&pv, &with_claim(&[])))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument, "{err:?}");
    assert!(
        err.message()
            .contains("agentfs.mcurcio.github.io/attributes")
            && err.message().contains("line 2"),
        "{err:?}"
    );
    // The claim made again: its uid is not the PV's.
    let err = c
        .create_volume(create_req("pvc-other", &with_claim(&[])))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition, "{err:?}");
    assert!(err.message().contains("made again"), "{err:?}");
    bad.claims.lock().unwrap().clear();
    let err = c
        .create_volume(create_req(&pv, &with_claim(&[])))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition, "{err:?}");
    bad.down.store(true, std::sync::atomic::Ordering::SeqCst);
    let err = c
        .create_volume(create_req(&pv, &with_claim(&[])))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::Unavailable, "{err:?}");
    d.stop().await;

    let annotated = FakeClaims::with(CLAIM_UID, &[("agentfs.mcurcio.github.io/exclude", "x")]);
    let d = Driver::start_full(Some(FAKE_INIT), Some(annotated)).await;
    let mut c = d.controller();
    let mut fork = create_req(&pv, &with_claim(&[("fork", "true")]));
    fork.volume_content_source = Some(VolumeContentSource {
        r#type: Some(volume_content_source::Type::Volume(
            volume_content_source::VolumeSource {
                volume_id: "src".into(),
            },
        )),
    });
    let err = c.create_volume(fork).await.unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument, "{err:?}");
    assert!(
        err.message()
            .contains("a fork claim records with its source's rules"),
        "{err:?}"
    );
    d.stop().await;

    let big = "x".repeat(4096);
    let huge = FakeClaims::with(
        CLAIM_UID,
        &[("agentfs.mcurcio.github.io/exclude", big.as_str())],
    );
    let d = Driver::start_full(Some(FAKE_INIT), Some(huge)).await;
    let err = d
        .controller()
        .create_volume(create_req(&pv, &with_claim(&[])))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument, "{err:?}");
    assert!(err.message().contains("4096"), "{err:?}");
    d.stop().await;
}

/// A static PV's context from a release with named profiles: one with
/// `profile` is refused naming it; one missing a key names the key.
#[tokio::test]
async fn a_static_pv_of_a_release_with_profiles_is_refused() {
    let d = Driver::start_with(Some(FAKE_INIT)).await;
    let params =
        VolumeParams::from_create("pv-kept", &HashMap::new(), None, Default::default()).unwrap();
    let (handle, context) = (params.handle(), params.to_context());
    let target = d.dir.path().join("pods/a/mount");
    let mut n = d.node();
    let mut old = node_publish_req(&handle, target.to_str().unwrap());
    old.volume_context = HashMap::from([
        ("profile".into(), "ci".into()),
        ("identity".into(), context["identity"].clone()),
    ]);
    let err = n.node_publish_volume(old).await.unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument, "{err:?}");
    assert!(err.message().contains("profile"), "{err:?}");
    let mut missing = node_publish_req(&handle, target.to_str().unwrap());
    missing.volume_context = context.clone();
    missing.volume_context.remove("attributes");
    let err = n.node_publish_volume(missing).await.unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument, "{err:?}");
    assert!(
        err.message().contains("\"attributes\" is missing"),
        "{err:?}"
    );
    d.stop().await;
}

/// DeleteVolume of a claim whose record a release with named profiles
/// wrote: a fork claim's reads as current (its source gone, its directory
/// removed); a volume of its own is kept without a host start (its record
/// retained); a remote-backed one stays on its home, nothing removed.
///
/// Mutation: refuse every version 1 record in DeleteVolume.
#[tokio::test]
async fn deleting_a_claim_of_a_release_with_profiles() {
    let d = Driver::start().await;
    let mut c = d.controller();
    let write = |handle: &str, json: &str| {
        fs::create_dir_all(d.layout.volume_dir(handle)).unwrap();
        fs::write(d.layout.csi_json(handle), json).unwrap();
    };
    write(
        "f",
        r#"{"v":1,"capacity_bytes":0,"claim":{"kind":"fork","source":"gone"}}"#,
    );
    c.delete_volume(delete_req("f")).await.unwrap();
    assert!(!d.layout.volume_dir("f").exists(), "the fork claim is gone");

    write(
        "pv-old",
        r#"{"v":1,"capacity_bytes":0,"claim":{"kind":"volume","name":"pv-old","profile":"ci"}}"#,
    );
    c.delete_volume(delete_req("pv-old")).await.unwrap();
    assert!(!d.layout.csi_json("pv-old").exists());
    assert!(d.layout.retained_json("pv-old").exists(), "kept");

    let id = claim_id("pv-remote").0.hyphenated().to_string();
    write(
        &id,
        &format!(
            r#"{{"v":1,"capacity_bytes":0,"claim":{{"kind":"remote","name":"pv-remote","profile":"ci","home":"server","id":"{id}"}}}}"#
        ),
    );
    c.delete_volume(delete_req(&id)).await.unwrap();
    assert!(
        d.layout.csi_json(&id).exists(),
        "left for the plugin's start"
    );
    d.stop().await;
}

/// A static PV naming another home than the remote-backed cache on this
/// node was made from is refused, and the cache's claim record is left.
///
/// Mutation: drop the home and id check in NodePublish's resolve.
#[tokio::test]
async fn a_remote_backed_cache_is_never_rehomed_by_a_pv() {
    let d = Driver::start().await;
    let (handle, context) = claim_of("pvc-1", &[("homeRemote", "origin")]);
    remote_record(&d.layout, &handle);
    let target = d.dir.path().join("pods/a/mount");
    let mut req = node_publish_req(&handle, target.to_str().unwrap());
    req.volume_context = context;
    let err = d.node().node_publish_volume(req).await.unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition, "{err:?}");
    assert!(err.message().contains("on server"), "{err:?}");
    let held = records::load_claim(&d.layout, &handle).unwrap().unwrap();
    assert!(
        matches!(&held.claim, ClaimKind::Remote { home, .. } if home.as_str() == "server"),
        "{held:?}"
    );
    d.stop().await;
}

/// The rule files `handle`'s next host is given, as its claim record says.
fn rules_of(d: &Driver, handle: &str) -> ClaimSettings {
    let record = records::load_claim(&d.layout, handle).unwrap().unwrap();
    record.claim.settings().unwrap().claim.clone()
}

/// A claim's edited rules are the volume's from its pod's next start, on
/// a node that served it before and on one that never did: an annotation
/// wins over the PV's value, and one the claim does not carry leaves it.
///
/// Mutation: publish by the PV's context alone.
#[tokio::test]
async fn a_claims_edited_rules_hold_from_the_next_publish() {
    let d = Driver::start().await;
    let (handle, mut context) = claim_of("v", &[("homeRemote", "server")]);
    context.insert("exclude".into(), "*.log\n".into());
    context.insert("attributes".into(), "a -agentfs\n".into());
    let target = d.layout.base.parent().unwrap().join("pods/t/mount");
    let publish = || {
        let mut req = node_publish_req(&handle, target.to_str().unwrap());
        req.volume_context = context.clone();
        let mut node = d.node();
        async move { node.node_publish_volume(req).await.unwrap_err() }
    };
    // Each publish goes on to a host (`/bin/false` here) that never serves:
    // its claim record is written first.
    publish().await;
    let made = rules_of(&d, &handle);
    assert_eq!((&*made.exclude, made.sqlite), ("*.log\n", true));

    d.annotate(&[
        (claim::EXCLUDE_ANNOTATION, "*.tmp\n"),
        ("example.com/x", "y"),
    ]);
    publish().await;
    let edited = rules_of(&d, &handle);
    assert_eq!(edited.exclude, "*.tmp\n");
    assert_eq!(
        edited.attributes, "a -agentfs\n",
        "not in the claim: the PV's"
    );
    let exclude = d.layout.rules_dir(&handle).join("exclude");
    assert_eq!(fs::read_to_string(exclude).unwrap(), "*.tmp\n");

    // An empty text is an answer, not an absence.
    d.annotate(&[
        (claim::EXCLUDE_ANNOTATION, ""),
        (claim::SQLITE_ANNOTATION, "false"),
    ]);
    publish().await;
    let emptied = rules_of(&d, &handle);
    assert_eq!((&*emptied.exclude, emptied.sqlite), ("", false));
    d.stop().await;
}

/// A start never records by rules other than its claim's: a claim that
/// cannot be read is `UNAVAILABLE` and one with a bad rule
/// `INVALID_ARGUMENT` naming it, each leaving the claim record as it was.
///
/// Mutations: take the PV's context when the claim is not read; take the
/// record's rules when the claim's are bad.
#[tokio::test]
async fn a_start_waits_for_rules_it_can_read() {
    let d = Driver::start().await;
    let (handle, context) = claim_of("v", &[("homeRemote", "server")]);
    let target = d.layout.base.parent().unwrap().join("pods/t/mount");
    let publish = || {
        let mut req = node_publish_req(&handle, target.to_str().unwrap());
        req.volume_context = context.clone();
        let mut node = d.node();
        async move { node.node_publish_volume(req).await.unwrap_err() }
    };
    d.bound.annotate(Err(agentfs_csi::Error::Unavailable(
        "the API is down".into(),
    )));
    let err = publish().await;
    assert_eq!(err.code(), Code::Unavailable, "{err:?}");
    assert!(err.message().contains("the API is down"), "{err:?}");
    assert!(records::load_claim(&d.layout, &handle).unwrap().is_none());

    d.annotate(&[]);
    publish().await;
    let long = "x".repeat(claim::CONTEXT_LIMIT);
    for (key, value, why) in [
        (
            claim::ATTRIBUTES_ANNOTATION,
            "a -agentfs\nb agentfs.lfs=1\n",
            "line 2",
        ),
        (
            claim::SQLITE_ANNOTATION,
            "no",
            "expected \"true\" or \"false\"",
        ),
        (
            "agentfs.mcurcio.github.io/remote",
            "x",
            "unknown claim annotation",
        ),
        (claim::EXCLUDE_ANNOTATION, &long, "4096"),
    ] {
        d.annotate(&[(key, value)]);
        let err = publish().await;
        assert_eq!(err.code(), Code::InvalidArgument, "{key}: {err:?}");
        assert!(err.message().contains(why), "{key}: {err:?}");
        assert_eq!(rules_of(&d, &handle), ClaimSettings::default(), "{key}");
    }
    d.stop().await;
}

/// A volume in use on the node keeps the rules it is served with, good or
/// bad as its claim's new ones are: a publish of it is not refused for
/// them, and its claim record stays.
///
/// Mutation: drop the in-use branch.
#[tokio::test]
async fn a_volume_in_use_keeps_its_rules() {
    let d = Driver::start().await;
    let (handle, context) = claim_of("v", &[]);
    d.claim(&handle);
    publish_record(&d.layout, &handle);
    for (key, value) in [
        (claim::EXCLUDE_ANNOTATION, "*.tmp\n"),
        (claim::SQLITE_ANNOTATION, "no"),
    ] {
        d.annotate(&[(key, value)]);
        let mut req = node_publish_req(&handle, "/t");
        req.volume_context = context.clone();
        let err = d.node().node_publish_volume(req).await.unwrap_err();
        // Another target: the one refusal left is the second pod's.
        assert!(
            err.message().contains("several pods on one volume"),
            "{err:?}"
        );
        assert_eq!(rules_of(&d, &handle), ClaimSettings::default());
    }
    d.stop().await;
}

/// CreateVolume asked again after its claim's rules were edited answers
/// the volume it made, with the claim's rules of now.
///
/// Mutation: compare the claims whole.
#[tokio::test]
async fn create_volume_again_takes_edited_rules() {
    use agentfs_contracts::ports::StateArea as _;
    let exclude = |text: &'static str| [(claim::EXCLUDE_ANNOTATION, text)];
    let claims = FakeClaims::with(CLAIM_UID, &exclude("*.log\n"));
    let d = Driver::start_full(Some(FAKE_INIT), Some(claims.clone())).await;
    let mut c = d.controller();
    let req = create_req(&format!("pvc-{CLAIM_UID}"), &with_claim(&[]));
    let first = c.create_volume(req.clone()).await.unwrap().into_inner();
    // The volume a real `agentfs init` would have made.
    let id = claim_id(&req.name);
    let state = d.layout.state(&id.0.hyphenated().to_string());
    fs::remove_dir_all(&state).unwrap();
    agentfs_engine::state_area::TreeStateArea::at(&state)
        .create(
            &VolumeName::parse(&format!("apps.data.{}", req.name)).unwrap(),
            Some(id),
            None,
            &agentfs_contracts::pod::PodContext::default(),
        )
        .unwrap();
    claims
        .claims
        .lock()
        .unwrap()
        .get_mut("apps/data")
        .unwrap()
        .annotations
        .insert(claim::EXCLUDE_ANNOTATION.into(), "*.tmp\n".into());
    let again = c.create_volume(req).await.unwrap().into_inner();
    let (first, again) = (first.volume.unwrap(), again.volume.unwrap());
    assert_eq!(first.volume_id, again.volume_id);
    assert_eq!(first.volume_context["exclude"], "*.log\n");
    assert_eq!(again.volume_context["exclude"], "*.tmp\n");
    d.stop().await;
}
