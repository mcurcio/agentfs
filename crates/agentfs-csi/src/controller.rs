//! The CSI Controller service (docs/csi.md), served by every node plugin
//! pod, with csi-provisioner beside it (`--node-deployment`): each node
//! provisions and deletes the volumes on its own disk.
//!
//! - CreateVolume makes `<base>/<pv-name>/state` a tree volume on this node
//!   with `agentfs init` (Volume's ensure), which the request's
//!   accessibility requirements must include (`RESOURCE_EXHAUSTED`
//!   otherwise), installs the profile's rule files, writes `csi.json`, and
//!   answers with this node's topology. Clones go only into fork classes.
//! - CreateVolume of a fork class makes a fork claim: a keyed fork, under
//!   the claim's handle, of its `dataSource` claim's tree, made by Trees on
//!   the source volume's host on this node. It writes only `csi.json`
//!   (`ClaimKind::Fork`). A fork of a fork claim and `landing: approval`
//!   are refused by Trees (`INVALID_ARGUMENT`).
//! - CreateVolume of a remote-backed class (`homeRemote`) makes the volume
//!   on its home (`agentfs init --home`, which adopts a prefix whose root
//!   names the create's own id, `--volume-id`, and refuses another id),
//!   keeps nothing on the node, and answers the
//!   volume's id in the context (`volumeId`) and the plugin's topology
//!   ([`plugin_topology`]): any node running agentfs lays it out. Its CSI volume id is `<pv>.home-<remote>` ([`home_volume_id`]),
//!   so every node knows a remote-backed volume by its id alone. Only
//!   ReadWriteOncePod; an unreachable home, or one that does not advertise
//!   `atomic`, is `FAILED_PRECONDITION`.
//! - A fork class whose source is a remote-backed volume is refused on
//!   every node ([`FORK_OF_REMOTE`]): by its id, else by the source's claim
//!   record.
//! - DeleteVolume refuses a volume in use on this node (any claim's view
//!   on its host, a fork claim's included), drains the volume through its
//!   host (Volume releases it) and keeps the directory, renaming
//!   `csi.json` to `csi.retained.json`: deleting a volume is not built. A
//!   fork claim's DeleteVolume ends its fork by key and removes its
//!   directory. A recording-format volume is never served or deleted:
//!   `FAILED_PRECONDITION`, naming the directory and the moving runbook.
//!   DeleteVolume of a remote-backed volume removes nothing, on any node:
//!   its prefix stays on its home, and it logs `kept volume <id> on
//!   <remote>`. It refuses only while the claim is published on this node.
//! - ControllerPublish and ControllerUnpublish are the attach step
//!   ([`crate::attach`]): Kubernetes attaches a volume to one node at a
//!   time, so a remote-backed volume's new node waits for the old one's
//!   leaving. This plugin refuses a node-homed volume it holds on another
//!   node, and one it does not hold on its own.
//!
//! Calls are serialised, but for a remote-backed create, which writes only
//! its own scratch state area under its handle's start lock and may wait on
//! its home.

use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;

use agentfs_contracts::host::TreeRef;
use agentfs_contracts::name::{ForkKey, RemoteName};
use agentfs_contracts::ports::{Found, StateArea as _};
use agentfs_contracts::volume::VolumeId;
use agentfs_engine::state_area::TreeStateArea;
use tokio::sync::Mutex;
use tonic::{Request, Response, Status};

use crate::attach;
use crate::csi::v1::controller_server::Controller;
use crate::csi::v1::controller_service_capability::rpc;
use crate::csi::v1::validate_volume_capabilities_response::Confirmed;
use crate::csi::v1::volume_capability::access_mode::Mode;
use crate::csi::v1::volume_content_source;
use crate::csi::v1::{
    ControllerGetCapabilitiesRequest, ControllerGetCapabilitiesResponse,
    ControllerPublishVolumeRequest, ControllerPublishVolumeResponse,
    ControllerUnpublishVolumeRequest, ControllerUnpublishVolumeResponse, CreateVolumeRequest,
    CreateVolumeResponse, DeleteVolumeRequest, DeleteVolumeResponse, Topology,
    ValidateVolumeCapabilitiesRequest, ValidateVolumeCapabilitiesResponse, Volume,
};
use crate::error::Error;
use crate::identity::{PLUGIN_TOPOLOGY_KEY, TOPOLOGY_KEY};
use crate::kube::{Kube, KubeError, Made};
use crate::launcher;
use crate::layout::{Layout, validate_handle};
use crate::params::{
    ForkClass, HomeKind, HomeParams, ParamError, VolumeParams, holds_uuid, is_fork_class,
};
use crate::records::{self, ClaimKind, ClaimRecord, RECORD_VERSION};
use crate::server_home::{
    AdminClient, EnsureRequest, EnsureResult, InstallId, Login, REPOSITORY_ANNOTATION,
    ServerConfig, ServerRepository, Unreached, secret_name,
};
use crate::supervisor::Supervisor;
use crate::volume;

#[derive(Clone)]
pub struct ControllerService {
    layout: Arc<Layout>,
    node_id: Arc<str>,
    supervisor: Arc<Supervisor>,
    serial: Arc<Mutex<()>>,
}

impl ControllerService {
    pub fn new(layout: Layout, node_id: String, supervisor: Arc<Supervisor>) -> Self {
        Self {
            layout: Arc::new(layout),
            node_id: node_id.into(),
            supervisor,
            serial: Arc::new(Mutex::new(())),
        }
    }
}

/// What a state area holds; a failure to read it is `INTERNAL`.
pub(crate) fn inspect(layout: &Layout, handle: &str) -> Result<Found, Error> {
    TreeStateArea::at(&layout.state(handle))
        .inspect()
        .map_err(|e| Error::Internal(e.to_string()))
}

/// What a recording-format volume is told: it is never served or deleted.
pub(crate) fn recording_format(layout: &Layout, handle: &str) -> Error {
    Error::FailedPrecondition(format!(
        "volume {handle} is a recording-format volume ({}): this driver never serves or deletes \
         it; archive it and remove the directory by hand (docs/runbooks/moving.md)",
        layout.volume_dir(handle).display()
    ))
}

fn required(value: &str, what: &str) -> Result<(), Error> {
    if value.is_empty() {
        Err(Error::InvalidArgument(format!("{what} is required")))
    } else {
        Ok(())
    }
}

/// The capacity to record: required, else the limit, else 0.
fn capacity(req: &CreateVolumeRequest) -> Result<i64, Error> {
    let Some(range) = req.capacity_range else {
        return Ok(0);
    };
    if range.required_bytes < 0 || range.limit_bytes < 0 {
        return Err(Error::InvalidArgument("negative capacity".into()));
    }
    if range.limit_bytes > 0 && range.required_bytes > range.limit_bytes {
        return Err(Error::InvalidArgument(format!(
            "required capacity {} exceeds the limit {}",
            range.required_bytes, range.limit_bytes
        )));
    }
    Ok(if range.required_bytes > 0 {
        range.required_bytes
    } else {
        range.limit_bytes
    })
}

/// This node's topology segment: `{TOPOLOGY_KEY: node_id}`.
pub fn topology(node_id: &str) -> Topology {
    Topology {
        segments: [(TOPOLOGY_KEY.to_owned(), node_id.to_owned())].into(),
    }
}

/// What NodeGetInfo reports: this node's segment and the plugin's
/// (`{TOPOLOGY_KEY: node_id, PLUGIN_TOPOLOGY_KEY: "true"}`).
pub fn node_topology(node_id: &str) -> Topology {
    let mut t = topology(node_id);
    t.segments.extend(plugin_topology().segments);
    t
}

/// A remote-backed volume's topology: any node where the plugin runs
/// (`{PLUGIN_TOPOLOGY_KEY: "true"}`).
pub fn plugin_topology() -> Topology {
    Topology {
        segments: [(PLUGIN_TOPOLOGY_KEY.to_owned(), "true".to_owned())].into(),
    }
}

/// `RESOURCE_EXHAUSTED` when the request's requisite topologies name
/// other nodes only: a volume is made on this node's disk or not at
/// all. A segment without this driver's key does not constrain.
fn check_accessible(req: &CreateVolumeRequest, node_id: &str) -> Result<(), Error> {
    let Some(wanted) = &req.accessibility_requirements else {
        return Ok(());
    };
    let here = |t: &Topology| {
        t.segments
            .get(TOPOLOGY_KEY)
            .is_none_or(|node| node == node_id)
    };
    if wanted.requisite.is_empty() || wanted.requisite.iter().any(here) {
        return Ok(());
    }
    let nodes: Vec<&str> = wanted
        .requisite
        .iter()
        .filter_map(|t| t.segments.get(TOPOLOGY_KEY).map(String::as_str))
        .collect();
    Err(Error::ResourceExhausted(format!(
        "the volume must be on node {}, and this is node {node_id}: each node provisions its own \
         volumes",
        nodes.join(" or ")
    )))
}

/// What a fork claim of a remote-backed source is told: a fork claim pins
/// its pod to its source's node, and a live fork view would hold the
/// source's planned stop.
pub const FORK_OF_REMOTE: &str = "forks of remote-backed volumes are not built";

/// What a remote-backed create whose PV name holds no UUID is told.
pub const NAME_NEEDS_UUID: &str = "a remote-backed volume's PV name must hold a UUID \
    (csi-provisioner names each PV pvc-<claim UID>), so its name on its home is unique; got";

/// What a create on the chart's git server without the install login is
/// told.
pub const NO_INSTALL_LOGIN: &str = "a volume on the chart's git server is made with the install \
    login: the class must name the Secret agentfs-git-server-install \
    (csi.storage.k8s.io/provisioner-secret-name and -namespace), and csi-provisioner hands it \
    over";

/// What CreateVolume does on the chart's git server, as ports: the admin
/// request, the volume's Secret, and `agentfs init --home` with the
/// volume's login ([`create_on_server`]).
#[tonic::async_trait]
pub trait ServerOps: Send + Sync {
    async fn ensure(
        &self,
        install: &Login,
        request: &EnsureRequest,
    ) -> Result<EnsureResult, Unreached>;
    /// The volume's Secret `agentfs-home-<pv>` with `login`, created once
    /// (one that exists holds the same login, by construction).
    async fn store_secret(&self, repo: &ServerRepository, login: &Login) -> Result<(), Error>;
    /// `agentfs init --home` with `login`: the volume made, or adopted, in
    /// its repository.
    async fn init(&self, repo: &ServerRepository, login: &Login) -> Result<VolumeId, Error>;
}

/// CreateVolume on the chart's git server: the admin request with the
/// install login; on `created` or `unborn`, the volume's Secret first, then
/// the init with its login; on `born`, nothing (a born repository's login
/// never crosses the network again). Another volume's repository, a refused
/// install login or a refused request is `FAILED_PRECONDITION`; no answer
/// is `UNAVAILABLE`, and csi-provisioner retries.
///
/// # Errors
///
/// [`Error`] as above.
pub async fn create_on_server(
    ops: &dyn ServerOps,
    install: &Login,
    repo: &ServerRepository,
    id: VolumeId,
) -> Result<(), Error> {
    let request = EnsureRequest {
        install: repo.install().as_str().to_owned(),
        volume: repo.volume().as_str().to_owned(),
        volume_id: id.0.hyphenated().to_string(),
    };
    let answer = ops
        .ensure(install, &request)
        .await
        .map_err(|e| Error::Unavailable(format!("the chart's git server: {e}; retried")))?;
    match answer {
        EnsureResult::Created { login } | EnsureResult::Unborn { login } => {
            if login.username != repo.username() {
                return Err(Error::Internal(format!(
                    "the chart's git server answered a login for {}, not {repo}",
                    login.username
                )));
            }
            ops.store_secret(repo, &login).await?;
            let made = ops.init(repo, &login).await?;
            if made != id {
                return Err(Error::Internal(format!(
                    "agentfs init on {repo} named volume id {}, not {}",
                    made.0.hyphenated(),
                    id.0.hyphenated()
                )));
            }
            Ok(())
        }
        EnsureResult::Born => Ok(()),
        EnsureResult::OtherVolume { held } => Err(Error::FailedPrecondition(format!(
            "the chart's git server holds repository {repo} for volume id {held}, not {}: it is \
             another volume's, and is never adopted",
            id.0.hyphenated()
        ))),
        EnsureResult::Unauthorized => Err(Error::FailedPrecondition(format!(
            "the chart's git server refused the install login {:?}: the Secret \
             agentfs-git-server-install holds a login the server does not know \
             (docs/runbooks/home-server.md)",
            install.username
        ))),
        EnsureResult::Forbidden => Err(Error::FailedPrecondition(format!(
            "the chart's git server refused install {:?} a repository of install {}",
            install.username,
            repo.install()
        ))),
        EnsureResult::BadRequest { why } => Err(Error::FailedPrecondition(format!(
            "the chart's git server refused the request for {repo}: {why}"
        ))),
        EnsureResult::Failed { why } => Err(Error::Unavailable(format!(
            "the chart's git server failed making {repo}: {why}; retried"
        ))),
    }
}

/// [`ServerOps`] on the real server, the Kubernetes API and `agentfs init`.
struct LiveServer<'a> {
    supervisor: &'a Supervisor,
    handle: &'a str,
    params: &'a VolumeParams,
    home: &'a RemoteName,
}

impl LiveServer<'_> {
    fn server(&self) -> Result<&ServerConfig, Error> {
        self.supervisor.config().server.as_ref().ok_or_else(|| {
            Error::FailedPrecondition(
                "homeRemote agentfs-server is the chart's git server, and this node plugin \
                 reaches none: set homeServer.url, or server.enabled (docs/helm.md)"
                    .into(),
            )
        })
    }
}

#[tonic::async_trait]
impl ServerOps for LiveServer<'_> {
    async fn ensure(
        &self,
        install: &Login,
        request: &EnsureRequest,
    ) -> Result<EnsureResult, Unreached> {
        let server = self.server().map_err(|e| Unreached(e.to_string()))?;
        let ca = server.ca_present().map_err(Unreached)?;
        AdminClient {
            server: server.url.clone(),
            ca: ca.to_path_buf(),
        }
        .ensure(install, request)
        .await
    }

    async fn store_secret(&self, repo: &ServerRepository, login: &Login) -> Result<(), Error> {
        let namespace = &self.supervisor.config().plugin.namespace;
        if namespace.is_empty() {
            return Err(Error::FailedPrecondition(
                "the node plugin's namespace is unknown (--namespace, AGENTFS_CSI_NAMESPACE): a \
                 volume's Secret is made there"
                    .into(),
            ));
        }
        let pv = self
            .handle
            .split(HOME_ID_MARK)
            .next()
            .unwrap_or(self.handle);
        let name = secret_name(pv);
        let kube = Kube::in_cluster().map_err(|e| Error::Unavailable(e.to_string()))?;
        let made = kube
            .create_secret(
                namespace,
                &name,
                &BTreeMap::from([
                    ("username".to_owned(), login.username.clone()),
                    ("password".to_owned(), login.password.clone()),
                ]),
                &BTreeMap::from([(REPOSITORY_ANNOTATION.to_owned(), repo.username())]),
                &BTreeMap::from([(
                    "app.kubernetes.io/managed-by".to_owned(),
                    "agentfs-csi".to_owned(),
                )]),
            )
            .await
            .map_err(|e| match e {
                KubeError::Unreached(_) => Error::Unavailable(e.to_string()),
                KubeError::Refused { .. } => Error::FailedPrecondition(e.to_string()),
            })?;
        eprintln!(
            "volume {}: Secret {name} {} for repository {repo}",
            self.handle,
            if made == Made::Created {
                "made"
            } else {
                "found"
            }
        );
        Ok(())
    }

    async fn init(&self, repo: &ServerRepository, login: &Login) -> Result<VolumeId, Error> {
        self.supervisor
            .create_on_home(self.handle, self.params, self.home, Some((repo, login)))
            .await
    }
}

/// What a remote-backed volume's CSI id carries between its PV name and its
/// home: `<pv>.home-<remote>`.
pub const HOME_ID_MARK: &str = ".home-";

/// The longest CSI volume id the spec allows, in bytes.
const MAX_VOLUME_ID: usize = 128;

/// A remote-backed volume's CSI id: `<pv>.home-<remote>`. Every node knows
/// such a volume by its id alone ([`home_of_volume_id`]): DeleteVolume and
/// a fork class's source carry only the id.
pub fn home_volume_id(pv: &str, home: &RemoteName) -> String {
    format!("{pv}{HOME_ID_MARK}{}", home.as_str())
}

/// The home a remote-backed volume's CSI id names; none for any other id.
pub fn home_of_volume_id(id: &str) -> Option<RemoteName> {
    let (pv, home) = id.split_once(HOME_ID_MARK)?;
    if pv.is_empty() {
        return None;
    }
    RemoteName::parse(home).ok()
}

/// What a fork class without a `dataSource` is told.
pub const FORK_NEEDS_SOURCE: &str = "a fork class needs a dataSource claim";

/// The fork claim's key: its handle.
fn fork_key(handle: &str) -> Result<ForkKey, Error> {
    ForkKey::parse(handle).map_err(|e| Error::InvalidArgument(e.to_string()))
}

/// What a claim with a recording-format volume of its name is told.
fn recording_format_exists(layout: &Layout, handle: &str) -> Error {
    Error::AlreadyExists(format!(
        "volume {handle}: a recording-format volume is here ({}); move it with \
         docs/runbooks/moving.md",
        layout.volume_dir(handle).display()
    ))
}

impl ControllerService {
    async fn create_volume(
        &self,
        req: &CreateVolumeRequest,
    ) -> Result<CreateVolumeResponse, Error> {
        let layout = self.layout.as_ref();
        let node_id = &*self.node_id;
        required(&req.name, "the volume name")?;
        let handle = req.name.as_str();
        validate_handle(handle).map_err(|e| Error::InvalidArgument(e.to_string()))?;
        // Every node reads a remote-backed volume from its id alone, so no
        // name may hold the mark that id carries.
        if handle.contains(HOME_ID_MARK) {
            return Err(Error::InvalidArgument(format!(
                "the volume name {handle} holds {HOME_ID_MARK}, which marks a remote-backed \
                 volume's id: name the claim's PV without it"
            )));
        }
        volume::check_capabilities(&req.volume_capabilities)?;
        let fork_class = is_fork_class(&req.parameters);
        let source = match req.volume_content_source.as_ref().map(|s| &s.r#type) {
            None => None,
            Some(Some(volume_content_source::Type::Snapshot(_))) => {
                return Err(Error::InvalidArgument("snapshots are not supported".into()));
            }
            Some(Some(volume_content_source::Type::Volume(_))) if !fork_class => {
                return Err(Error::InvalidArgument(
                    "cloning needs a fork class (fork: \"true\")".into(),
                ));
            }
            Some(Some(volume_content_source::Type::Volume(v))) => Some(v.volume_id.as_str()),
            Some(None) => {
                return Err(Error::InvalidArgument(
                    "the volume content source names no volume".into(),
                ));
            }
        };
        if fork_class {
            let source = source.ok_or_else(|| Error::InvalidArgument(FORK_NEEDS_SOURCE.into()))?;
            return self.create_fork(req, source).await;
        }
        let invalid = |e: ParamError| Error::InvalidArgument(e.to_string());
        let params = VolumeParams::from_create(handle, &req.parameters).map_err(invalid)?;
        let capacity_bytes = capacity(req)?;
        if params.home.is_some() {
            return self.create_on_home(req, &params, capacity_bytes).await;
        }
        volume::profile_config(layout, &params.profile)?;
        check_accessible(req, node_id)?;
        let claim = ClaimKind::Volume {
            name: params.name.clone(),
            profile: params.profile.clone(),
        };
        let response = |capacity_bytes| CreateVolumeResponse {
            volume: Some(Volume {
                capacity_bytes,
                volume_id: handle.to_owned(),
                volume_context: params.to_context(),
                content_source: None,
                accessible_topology: vec![topology(node_id)],
            }),
        };
        // The state first: a recording driver's csi.json is no claim record.
        if inspect(layout, handle)? == Found::Other {
            return Err(recording_format_exists(layout, handle));
        }
        if existing(layout, handle, capacity_bytes, &claim)? {
            return Ok(response(capacity_bytes));
        }
        self.supervisor.ensure(handle, &params).await?;
        records::store_claim(
            layout,
            handle,
            &ClaimRecord {
                v: RECORD_VERSION,
                capacity_bytes,
                claim,
            },
        )?;
        eprintln!(
            "created volume {handle} on node {node_id} (agentfs volume {}, profile {})",
            params.name, params.profile
        );
        Ok(response(capacity_bytes))
    }

    /// CreateVolume of a remote-backed class (`homeRemote`): only
    /// ReadWriteOncePod (`FAILED_PRECONDITION`, [`crate::params::HOME_NEEDS_RWOP`]);
    /// `agentfs init --home` on this node (the volume made, or adopted, on
    /// its home, whose prefix is the create's record), its state removed;
    /// answered with the volume's id in the context and the plugin's topology. An
    /// unreachable home, or one that does not advertise `atomic`, is
    /// `FAILED_PRECONDITION`.
    async fn create_on_home(
        &self,
        req: &CreateVolumeRequest,
        params: &VolumeParams,
        capacity_bytes: i64,
    ) -> Result<CreateVolumeResponse, Error> {
        for cap in &req.volume_capabilities {
            if volume::check_capability(cap)? != Mode::SingleNodeSingleWriter {
                return Err(Error::FailedPrecondition(
                    crate::params::HOME_NEEDS_RWOP.into(),
                ));
            }
        }
        let Some(home) = &params.home else {
            return Err(Error::Internal(
                "create_on_home of a node-homed class".into(),
            ));
        };
        // The PV name makes the volume's name on its home unique: a name
        // reused by another claim, or another install, would adopt or
        // refuse another volume's history.
        if !holds_uuid(&req.name) {
            return Err(Error::InvalidArgument(format!(
                "{} {:?}",
                NAME_NEEDS_UUID, req.name
            )));
        }
        let volume_id = home_volume_id(&req.name, &home.remote);
        if volume_id.len() > MAX_VOLUME_ID {
            return Err(Error::InvalidArgument(format!(
                "the volume id {volume_id} (the PV name, then {HOME_ID_MARK}<homeRemote>) is \
                 longer than CSI's {MAX_VOLUME_ID} bytes: name the home with a shorter remote"
            )));
        }
        let (id, install) = match home.kind() {
            HomeKind::Remote => (
                self.supervisor
                    .create_on_home(&req.name, params, &home.remote, None)
                    .await?,
                None,
            ),
            HomeKind::Server => {
                let install_login = Login::from_secrets(&req.secrets)
                    .ok_or_else(|| Error::FailedPrecondition(NO_INSTALL_LOGIN.to_owned()))?;
                let install = InstallId::parse(&install_login.username)
                    .map_err(|e| Error::FailedPrecondition(format!("the install login: {e}")))?;
                let repo = ServerRepository::new(install.clone(), params.name.clone())
                    .map_err(|e| Error::InvalidArgument(e.to_string()))?;
                let id = launcher::home_volume_uuid(&req.name);
                let ops = LiveServer {
                    supervisor: &self.supervisor,
                    handle: &req.name,
                    params,
                    home: &home.remote,
                };
                create_on_server(&ops, &install_login, &repo, id).await?;
                (id, Some(install))
            }
        };
        let mut made = params.clone();
        made.home = Some(HomeParams {
            remote: home.remote.clone(),
            id: Some(id),
            install,
        });
        eprintln!(
            "created volume {volume_id} on its home {} (agentfs volume {}, id {}, profile {})",
            home.remote,
            params.name,
            id.0.hyphenated(),
            params.profile
        );
        Ok(CreateVolumeResponse {
            volume: Some(Volume {
                capacity_bytes,
                volume_id,
                volume_context: made.to_context(),
                content_source: None,
                // Any node running the plugin can lay the volume out
                // from its home.
                accessible_topology: vec![plugin_topology()],
            }),
        })
    }

    /// CreateVolume of a fork class with the source claim `source`: a keyed
    /// fork of the source's tree under the claim's handle, made on the
    /// source volume's host.
    async fn create_fork(
        &self,
        req: &CreateVolumeRequest,
        source: &str,
    ) -> Result<CreateVolumeResponse, Error> {
        let layout = self.layout.as_ref();
        let node_id = &*self.node_id;
        let handle = req.name.as_str();
        let invalid = |e: ParamError| Error::InvalidArgument(e.to_string());
        let class = ForkClass::from_create(&req.parameters).map_err(invalid)?;
        let capacity_bytes = capacity(req)?;
        validate_handle(source).map_err(|e| Error::InvalidArgument(e.to_string()))?;
        // A remote-backed source, known by its id on every node: its claim
        // record is only on the node that holds its cache.
        if home_of_volume_id(source).is_some() {
            return Err(Error::InvalidArgument(FORK_OF_REMOTE.into()));
        }
        check_accessible(req, node_id)?;
        if inspect(layout, source)? == Found::Other {
            return Err(recording_format(layout, source));
        }
        let Some(source_record) = records::load_claim(layout, source)? else {
            return Err(Error::FailedPrecondition(format!(
                "source volume {source} is not on node {node_id}: a fork claim is made on its \
                 source's node (give its pod affinity to the source's pods)"
            )));
        };
        // The source's tree: a volume's root, or a fork claim's fork (which
        // Trees refuses: forks of forks are not built).
        let (volume, upstream) = match source_record.claim {
            ClaimKind::Volume { .. } => (source.to_owned(), TreeRef::Root),
            ClaimKind::Fork { source: dir } => (dir, TreeRef::Fork(fork_key(source)?)),
            ClaimKind::Remote { .. } => {
                return Err(Error::InvalidArgument(FORK_OF_REMOTE.into()));
            }
        };
        let key = fork_key(handle)?;
        let claim = ClaimKind::Fork {
            source: volume.clone(),
        };
        let response = || CreateVolumeResponse {
            volume: Some(Volume {
                capacity_bytes,
                volume_id: handle.to_owned(),
                volume_context: [("source".to_owned(), volume.clone())].into(),
                content_source: req.volume_content_source.clone(),
                accessible_topology: vec![topology(node_id)],
            }),
        };
        if inspect(layout, handle)? == Found::Other {
            return Err(recording_format_exists(layout, handle));
        }
        if existing(layout, handle, capacity_bytes, &claim)? {
            return Ok(response());
        }
        let tree = self
            .supervisor
            .create_fork(&volume, upstream, key, class.settings)
            .await?;
        records::store_claim(
            layout,
            handle,
            &ClaimRecord {
                v: RECORD_VERSION,
                capacity_bytes,
                claim,
            },
        )?;
        eprintln!("created fork {tree} of volume {volume} for claim {handle}");
        Ok(response())
    }

    async fn delete_volume(&self, req: &DeleteVolumeRequest) -> Result<(), Error> {
        let layout = self.layout.as_ref();
        required(&req.volume_id, "the volume id")?;
        let handle = req.volume_id.as_str();
        if validate_handle(handle).is_err() {
            // Not one of ours, so already gone.
            return Ok(());
        }
        // The state first: a recording driver's csi.json is no claim record.
        let found = inspect(layout, handle)?;
        if found == Found::Other {
            return Err(recording_format(layout, handle));
        }
        // The claim record names the volume's kind where there is one: a
        // node-homed volume whose handle holds the remote-backed mark (a
        // static PV over a kept volume) is node-homed. The mark decides only
        // where no record is.
        let Some(record) = records::load_claim(layout, handle)? else {
            if let Some(home) = home_of_volume_id(handle) {
                return self.keep_on_home(handle, &home).await;
            }
            return Ok(());
        };
        match record.claim {
            ClaimKind::Fork { source } => {
                if let Some(published) = self.supervisor.claim_in_use(&source, handle).await {
                    return Err(in_use(handle, &published));
                }
                // A source whose state is gone has taken its forks with it.
                match inspect(layout, &source)? {
                    Found::Volume(_) => {
                        self.supervisor.end_fork(&source, fork_key(handle)?).await?
                    }
                    Found::Nothing => {}
                    Found::Other => return Err(recording_format(layout, &source)),
                }
                let dir = layout.volume_dir(handle);
                match fs::remove_dir_all(&dir) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                        return Err(Error::io(format!("removing {}", dir.display()), e));
                    }
                    _ => {}
                }
                eprintln!("ended fork of claim {handle} in volume {source}");
                Ok(())
            }
            // A static PV's remote-backed volume, its id unmarked.
            ClaimKind::Remote { home, .. } => self.keep_on_home(handle, &home).await,
            ClaimKind::Volume { .. } => {
                if let Some(published) = self.supervisor.in_use(handle).await {
                    return Err(in_use(handle, &published));
                }
                let dir = layout.volume_dir(handle);
                if found == Found::Nothing {
                    keep(layout, handle)?;
                    eprintln!("volume {handle} had no state area");
                    return Ok(());
                }
                self.supervisor.release(handle).await?;
                keep(layout, handle)?;
                eprintln!(
                    "kept volume {handle} at {}: a deleted claim's tree volume is kept (deleting \
                     it is not built); its history is {}/state/history.git",
                    dir.display(),
                    dir.display()
                );
                Ok(())
            }
        }
    }
}

impl ControllerService {
    /// DeleteVolume of a remote-backed volume, on any node: nothing removed,
    /// its prefix kept on its home. Refused while the claim is published on
    /// this node; a cache no record names is left for the plugin's start to
    /// settle.
    async fn keep_on_home(&self, handle: &str, home: &RemoteName) -> Result<(), Error> {
        if let Some(published) = self.supervisor.in_use(handle).await {
            return Err(in_use(handle, &published));
        }
        eprintln!(
            "kept volume {handle} on {home}: a deleted claim's remote-backed volume stays on its \
             home, under its prefix; nothing on this node is removed"
        );
        Ok(())
    }
}

/// What DeleteVolume of a claim in use is told.
fn in_use(handle: &str, published: &records::PublishedRecord) -> Error {
    Error::FailedPrecondition(format!(
        "volume {handle} is in use on this node (published at {}); nothing deleted",
        published.target.display()
    ))
}

/// Whether the claim exists already as asked (CreateVolume is
/// idempotent); `ALREADY_EXISTS` when it exists otherwise.
fn existing(
    layout: &Layout,
    handle: &str,
    capacity_bytes: i64,
    claim: &ClaimKind,
) -> Result<bool, Error> {
    let Some(existing) = records::load_claim(layout, handle)? else {
        return Ok(false);
    };
    if existing.capacity_bytes != capacity_bytes {
        return Err(Error::AlreadyExists(format!(
            "volume {handle} exists with capacity {} bytes, not {capacity_bytes}",
            existing.capacity_bytes
        )));
    }
    if existing.claim != *claim {
        return Err(Error::AlreadyExists(format!(
            "volume {handle} exists with other parameters ({:?})",
            existing.claim
        )));
    }
    Ok(true)
}

/// Renames `csi.json` to `csi.retained.json`: the claim is gone, the
/// volume stays.
fn keep(layout: &Layout, handle: &str) -> Result<(), Error> {
    let to = layout.retained_json(handle);
    fs::rename(layout.csi_json(handle), &to)
        .map_err(|e| Error::io(format!("writing {}", to.display()), e))
}

pub(crate) fn validate(
    layout: &Layout,
    req: &ValidateVolumeCapabilitiesRequest,
) -> Result<ValidateVolumeCapabilitiesResponse, Error> {
    required(&req.volume_id, "the volume id")?;
    if req.volume_capabilities.is_empty() {
        return Err(Error::InvalidArgument(
            "volume capabilities are required".into(),
        ));
    }
    let handle = req.volume_id.as_str();
    let not_found = || Error::NotFound(format!("volume {handle} does not exist"));
    validate_handle(handle).map_err(|_| not_found())?;
    // A remote-backed volume is on its home, not on a node: the answer for
    // a marked id is optimistic, since no node holds a record of it and
    // the home is not asked (CreateVolume never makes a node-homed id with
    // the mark).
    if home_of_volume_id(handle).is_none() && records::load_claim(layout, handle)?.is_none() {
        return Err(not_found());
    }
    Ok(match volume::check_capabilities(&req.volume_capabilities) {
        Ok(()) => ValidateVolumeCapabilitiesResponse {
            confirmed: Some(Confirmed {
                volume_context: req.volume_context.clone(),
                volume_capabilities: req.volume_capabilities.clone(),
                parameters: req.parameters.clone(),
                mutable_parameters: req.mutable_parameters.clone(),
            }),
            message: String::new(),
        },
        Err(e) => ValidateVolumeCapabilitiesResponse {
            confirmed: None,
            message: e.to_string(),
        },
    })
}

#[tonic::async_trait]
impl Controller for ControllerService {
    async fn create_volume(
        &self,
        request: Request<CreateVolumeRequest>,
    ) -> Result<Response<CreateVolumeResponse>, Status> {
        let req = request.into_inner();
        // A remote-backed create writes only its own scratch state area,
        // under its handle's start lock, and may wait on its home: it never
        // holds the other calls up.
        if !is_fork_class(&req.parameters)
            && req.parameters.contains_key(crate::params::HOME_REMOTE)
        {
            return Ok(Response::new(self.create_volume(&req).await?));
        }
        let _serial = self.serial.lock().await;
        Ok(Response::new(self.create_volume(&req).await?))
    }

    async fn delete_volume(
        &self,
        request: Request<DeleteVolumeRequest>,
    ) -> Result<Response<DeleteVolumeResponse>, Status> {
        let req = request.into_inner();
        let _serial = self.serial.lock().await;
        self.delete_volume(&req).await?;
        Ok(Response::new(DeleteVolumeResponse {}))
    }

    async fn controller_publish_volume(
        &self,
        request: Request<ControllerPublishVolumeRequest>,
    ) -> Result<Response<ControllerPublishVolumeResponse>, Status> {
        let held = attach::Held {
            layout: &self.layout,
            node_id: &self.node_id,
        };
        Ok(Response::new(attach::publish(
            Some(held),
            &request.into_inner(),
        )?))
    }

    async fn controller_unpublish_volume(
        &self,
        request: Request<ControllerUnpublishVolumeRequest>,
    ) -> Result<Response<ControllerUnpublishVolumeResponse>, Status> {
        attach::unpublish(&request.into_inner())?;
        Ok(Response::new(ControllerUnpublishVolumeResponse {}))
    }

    async fn validate_volume_capabilities(
        &self,
        request: Request<ValidateVolumeCapabilitiesRequest>,
    ) -> Result<Response<ValidateVolumeCapabilitiesResponse>, Status> {
        let req = request.into_inner();
        let _serial = self.serial.lock().await;
        Ok(Response::new(validate(&self.layout, &req)?))
    }

    async fn controller_get_capabilities(
        &self,
        _request: Request<ControllerGetCapabilitiesRequest>,
    ) -> Result<Response<ControllerGetCapabilitiesResponse>, Status> {
        Ok(Response::new(attach::capabilities(&[
            rpc::Type::CreateDeleteVolume,
            rpc::Type::SingleNodeMultiWriter,
            rpc::Type::CloneVolume,
        ])))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::csi::v1::TopologyRequirement;
    use crate::csi::v1::VolumeCapability;
    use crate::csi::v1::volume_capability::access_mode::Mode;
    use crate::csi::v1::volume_capability::{AccessMode, AccessType, MountVolume};

    fn request(requisite: &[&str]) -> CreateVolumeRequest {
        CreateVolumeRequest {
            name: "v".into(),
            volume_capabilities: vec![VolumeCapability {
                access_mode: Some(AccessMode {
                    mode: Mode::SingleNodeWriter as i32,
                }),
                access_type: Some(AccessType::Mount(MountVolume::default())),
            }],
            accessibility_requirements: Some(TopologyRequirement {
                requisite: requisite.iter().map(|n| topology(n)).collect(),
                preferred: Vec::new(),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn a_remote_backed_volumes_id_names_its_home() {
        let home = RemoteName::parse("origin").unwrap();
        let id = home_volume_id("pvc-0b1c", &home);
        assert_eq!(id, "pvc-0b1c.home-origin");
        assert!(validate_handle(&id).is_ok(), "a directory name");
        assert_eq!(home_of_volume_id(&id), Some(home));
        for other in ["pvc-0b1c", ".home-origin", "pvc.home-", "pvc.home-a..b"] {
            assert_eq!(home_of_volume_id(other), None, "{other}");
        }
    }

    #[test]
    fn only_this_nodes_volumes_are_provisioned_here() {
        check_accessible(&request(&[]), "node-a").unwrap();
        check_accessible(&request(&["node-a"]), "node-a").unwrap();
        check_accessible(&request(&["node-b", "node-a"]), "node-a").unwrap();
        let err = check_accessible(&request(&["node-b"]), "node-a").unwrap_err();
        let Error::ResourceExhausted(message) = err else {
            panic!("{err:?}");
        };
        assert!(message.contains("node node-b"), "{message}");
        // A segment without this driver's key does not constrain.
        let mut req = request(&[]);
        req.accessibility_requirements
            .as_mut()
            .unwrap()
            .requisite
            .push(Topology {
                segments: [("zone".to_owned(), "z1".to_owned())].into(),
            });
        check_accessible(&req, "node-a").unwrap();
    }

    /// A fake server that answers `answer` and records each port's call
    /// in order.
    struct Fake {
        answer: Result<EnsureResult, Unreached>,
        calls: std::sync::Mutex<Vec<String>>,
    }

    #[tonic::async_trait]
    impl ServerOps for Fake {
        async fn ensure(
            &self,
            _install: &Login,
            request: &EnsureRequest,
        ) -> Result<EnsureResult, Unreached> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("ensure {}/{}", request.install, request.volume));
            self.answer.clone()
        }
        async fn store_secret(&self, repo: &ServerRepository, _: &Login) -> Result<(), Error> {
            self.calls.lock().unwrap().push(format!("secret {repo}"));
            Ok(())
        }
        async fn init(&self, repo: &ServerRepository, _: &Login) -> Result<VolumeId, Error> {
            self.calls.lock().unwrap().push(format!("init {repo}"));
            Ok(VolumeId(uuid::Uuid::from_u128(1)))
        }
    }

    /// Each answer of the server maps to its CSI code: `created` and
    /// `unborn` store the Secret before the init pushes; `born` writes
    /// nothing; another volume's repository is never adopted; no answer is
    /// `UNAVAILABLE`.
    #[tokio::test]
    async fn ensure_results_map_to_csi_codes() {
        let repo = ServerRepository::parse("east", "apps.data.pvc-1").unwrap();
        let install = Login {
            username: "east".into(),
            password: "p".into(),
        };
        let login = Login {
            username: repo.username(),
            password: "v".into(),
        };
        let id = VolumeId(uuid::Uuid::from_u128(1));
        let run = |answer| async {
            let fake = Fake {
                answer,
                calls: std::sync::Mutex::new(Vec::new()),
            };
            let result = create_on_server(&fake, &install, &repo, id).await;
            (result, fake.calls.into_inner().unwrap())
        };
        let made = [
            "ensure east/apps.data.pvc-1".to_owned(),
            "secret east/apps.data.pvc-1".to_owned(),
            "init east/apps.data.pvc-1".to_owned(),
        ];
        for answer in [
            EnsureResult::Created {
                login: login.clone(),
            },
            EnsureResult::Unborn {
                login: login.clone(),
            },
        ] {
            let (result, calls) = run(Ok(answer)).await;
            assert_eq!(result, Ok(()));
            assert_eq!(calls, made, "the Secret before the init's push");
        }
        let (result, calls) = run(Ok(EnsureResult::Born)).await;
        assert_eq!(result, Ok(()));
        assert_eq!(calls, made[..1], "born: adopted, nothing written");
        for answer in [
            EnsureResult::OtherVolume { held: "x".into() },
            EnsureResult::Unauthorized,
            EnsureResult::Forbidden,
            EnsureResult::BadRequest { why: "w".into() },
        ] {
            let (result, calls) = run(Ok(answer.clone())).await;
            assert!(
                matches!(result, Err(Error::FailedPrecondition(_))),
                "{answer:?}: {result:?}"
            );
            assert_eq!(calls, made[..1], "{answer:?}: never adopted or written");
        }
        for answer in [
            Err(Unreached("refused".into())),
            Ok(EnsureResult::Failed { why: "w".into() }),
        ] {
            let (result, calls) = run(answer).await;
            assert!(matches!(result, Err(Error::Unavailable(_))), "{result:?}");
            assert_eq!(calls, made[..1]);
        }
        // A login for another repository is never stored.
        let (result, calls) = run(Ok(EnsureResult::Created {
            login: Login {
                username: "east/other".into(),
                password: "v".into(),
            },
        }))
        .await;
        assert!(matches!(result, Err(Error::Internal(_))), "{result:?}");
        assert_eq!(calls, made[..1]);
    }
}
