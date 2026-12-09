//! The CSI Controller service (docs/csi.md), served by every node plugin
//! pod, with csi-provisioner beside it (`--node-deployment`): each node
//! provisions and deletes the volumes on its own disk.
//!
//! - Every volume's CSI handle is its volume id, `claim_id(<PV name>)`
//!   ([`agentfs_contracts::identity::claim_id`]), and its volume context is
//!   `profile` and its identity record, `identity`
//!   ([`VolumeParams::to_context`]): a retried create names the same
//!   volume, and a claim made again a new one.
//! - CreateVolume makes `<base>/<id>/state` a tree volume on this node
//!   with `agentfs init --volume-id <id>` (Volume's ensure), which the
//!   request's accessibility requirements must include (`RESOURCE_EXHAUSTED`
//!   otherwise), installs the profile's rule files, writes `csi.json`, and
//!   answers with this node's topology. Clones go only into fork classes.
//! - CreateVolume of a fork class makes a fork claim: a keyed fork, under
//!   the claim's handle (its PV name), of its `dataSource` claim's tree,
//!   made by Trees on the source volume's host on this node. It writes only
//!   `csi.json` (`ClaimKind::Fork`). A fork of a fork claim and `landing:
//!   approval` are refused by Trees (`INVALID_ARGUMENT`).
//! - CreateVolume of a remote-backed class (`homeRemote`) makes the volume
//!   on its home (`agentfs init --home`, which adopts a prefix whose root
//!   names the create's own id and refuses another id), keeps nothing on
//!   the node, and answers the plugin's topology ([`plugin_topology`]): any
//!   node running agentfs lays it out. Only ReadWriteOncePod; an
//!   unreachable home, or one that does not advertise `atomic`, is
//!   `FAILED_PRECONDITION`.
//! - On the chart's git server ([`create_on_server`]) the volume's two
//!   logins are random: its Secret `agentfs-home-<pv>` is written first (a
//!   retry reads back the one stored), then the server's admin is given
//!   their hashes (`ensure`), then the volume is made with the writer's.
//! - A fork class whose source is a remote-backed volume is refused
//!   ([`FORK_OF_REMOTE`]): by the source's claim record on this node; a
//!   source no record on this node names is refused naming both causes.
//! - DeleteVolume refuses a volume in use on this node (any claim's view
//!   on its host, a fork claim's included), drains the volume through its
//!   host (Volume releases it) and keeps the directory, renaming
//!   `csi.json` to `csi.retained.json`: deleting a volume is not built. A
//!   fork claim's DeleteVolume ends its fork by key and removes its
//!   directory. A recording-format volume is never served or deleted:
//!   `FAILED_PRECONDITION`, naming the directory and the moving runbook.
//!   DeleteVolume of a remote-backed volume removes nothing, on any node:
//!   its prefix stays on its home. It refuses only while the claim is
//!   published on this node. With the install login (a class on the
//!   chart's git server), DeleteVolume revokes the volume's logins there,
//!   `<install>/<id>.git` named by the handle alone (DeleteVolume carries
//!   no volume context), and the repository is kept.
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
use agentfs_contracts::identity::{ClaimIdentity, InstallId, ServerPath, ServerRepo};
use agentfs_contracts::name::ForkKey;
use agentfs_contracts::ports::{Found, StateArea as _};
use agentfs_contracts::volume::{VolumeHome, VolumeId};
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
use crate::layout::{Layout, validate_handle};
use crate::params::{ForkClass, ParamError, VolumeParams, is_fork_class, is_server_class};
use crate::records::{self, ClaimKind, ClaimRecord, RECORD_VERSION};
use crate::server_home::{
    AdminClient, EnsureRequest, EnsureResult, Login, REPOSITORY_ANNOTATION, RevokeRequest,
    RevokeResult, ServerConfig, Unreached, VolumeLogins, secret_name,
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

/// What a create or delete on the chart's git server without the install
/// login is told.
pub const NO_INSTALL_LOGIN: &str = "a volume on the chart's git server is made with the install \
    login: the class must name the Secret agentfs-git-server-install \
    (csi.storage.k8s.io/provisioner-secret-name and -namespace), and csi-provisioner hands it \
    over";

/// What CreateVolume and DeleteVolume do on the chart's git server, as
/// ports: the admin's two requests, the volume's Secret, and `agentfs init
/// --home` with the volume's writer login ([`create_on_server`]).
#[tonic::async_trait]
pub trait ServerOps: Send + Sync {
    async fn ensure(
        &self,
        install: &Login,
        request: &EnsureRequest,
    ) -> Result<EnsureResult, Unreached>;
    async fn revoke(
        &self,
        install: &Login,
        request: &RevokeRequest,
    ) -> Result<RevokeResult, Unreached>;
    /// The Secret `agentfs-home-<pv>` created with `logins`; on AlreadyExists, read back and checked to name `volume`.
    async fn secret(
        &self,
        pv: &str,
        volume: VolumeId,
        logins: &VolumeLogins,
    ) -> Result<VolumeLogins, Error>;
    async fn init(&self, identity: &ClaimIdentity, writer: &Login) -> Result<VolumeId, Error>;
}

/// The repositories a claim has on the chart's git server: its home's
/// there, and its server mirror.
fn server_repos(identity: &ClaimIdentity) -> Vec<&ServerRepo> {
    let home = match &identity.home {
        VolumeHome::Server(repo) => Some(repo),
        VolumeHome::Node | VolumeHome::Remote(_) => None,
    };
    home.into_iter()
        .chain(identity.server_mirror.as_ref())
        .collect()
}

/// CreateVolume on the chart's git server, for a claim homed or mirrored
/// there: the volume's logins generated, then its Secret `agentfs-home-<pv>`
/// (one that exists is read back and its logins used, so a retry sends the
/// hashes the server holds), then `ensure` of each of its repositories with
/// each login's hash, then, for a server-homed claim, the volume made on
/// its home with the writer login. Another volume's repository, another
/// hash held for a login (`LoginMismatch`), a refused install login or a
/// refused request is `FAILED_PRECONDITION`; no answer is `UNAVAILABLE`,
/// and csi-provisioner retries.
///
/// # Errors
///
/// [`Error`] as above.
pub async fn create_on_server(
    ops: &dyn ServerOps,
    install: &Login,
    identity: &ClaimIdentity,
    pv: &str,
) -> Result<(), Error> {
    let id = identity.volume.id;
    let repos = server_repos(identity);
    if repos.is_empty() {
        return Err(Error::Internal(format!(
            "volume {} has no repository on the chart's git server",
            id.0.hyphenated()
        )));
    }
    let made = VolumeLogins::generate(id).map_err(Error::Internal)?;
    let logins = ops.secret(pv, id, &made).await?;
    let hashes = logins
        .hashes()
        .map_err(|e| Error::FailedPrecondition(format!("the Secret {}: {e}", secret_name(pv))))?;
    for repo in repos {
        let path = repo.path();
        let request = EnsureRequest {
            install: repo.install().as_str().to_owned(),
            path: path.to_string(),
            role: repo.role().as_str().to_owned(),
            volume: identity.volume.name.as_str().to_owned(),
            volume_id: id.0.hyphenated().to_string(),
            logins: hashes.clone(),
        };
        let answer = ops
            .ensure(install, &request)
            .await
            .map_err(|e| Error::Unavailable(format!("the chart's git server: {e}; retried")))?;
        match answer {
            EnsureResult::Created | EnsureResult::Exists => {}
            EnsureResult::OtherVolume { held } => {
                return Err(Error::FailedPrecondition(format!(
                    "the chart's git server holds repository {path} for volume id {held}, not \
                     {}: it is another volume's, and is never adopted",
                    id.0.hyphenated()
                )));
            }
            EnsureResult::LoginMismatch { user } => {
                return Err(Error::FailedPrecondition(format!(
                    "the chart's git server holds another login for {user} of repository {path} \
                     than the Secret {} does: the Secret is not the one its create made \
                     (docs/runbooks/home-server.md)",
                    secret_name(pv)
                )));
            }
            EnsureResult::Unauthorized => {
                return Err(Error::FailedPrecondition(format!(
                    "the chart's git server refused the install login {:?}: the Secret \
                     agentfs-git-server-install holds a login the server does not know \
                     (docs/runbooks/home-server.md)",
                    install.username
                )));
            }
            EnsureResult::Forbidden => {
                return Err(Error::FailedPrecondition(format!(
                    "the chart's git server refused install {:?} a repository of install {}",
                    install.username,
                    repo.install()
                )));
            }
            EnsureResult::BadRequest { why } => {
                return Err(Error::FailedPrecondition(format!(
                    "the chart's git server refused the request for {path}: {why}"
                )));
            }
            EnsureResult::Failed { why } => {
                return Err(Error::Unavailable(format!(
                    "the chart's git server failed making {path}: {why}; retried"
                )));
            }
        }
    }
    if matches!(identity.home, VolumeHome::Server(_)) {
        let made = ops.init(identity, &logins.writer).await?;
        if made != id {
            return Err(Error::Internal(format!(
                "agentfs init on the chart's git server named volume id {}, not {}",
                made.0.hyphenated(),
                id.0.hyphenated()
            )));
        }
    }
    Ok(())
}

/// DeleteVolume on the chart's git server: the volume's logins revoked,
/// its repository `<install>/<id>.git` kept. A repository the server does
/// not have is done; a refusal is `FAILED_PRECONDITION`; no answer is
/// `UNAVAILABLE`, and csi-provisioner retries.
///
/// # Errors
///
/// [`Error`] as above.
pub async fn revoke_on_server(
    ops: &dyn ServerOps,
    install: &Login,
    path: &ServerPath,
) -> Result<RevokeResult, Error> {
    let request = RevokeRequest {
        install: path.install().as_str().to_owned(),
        path: path.to_string(),
    };
    let answer = ops
        .revoke(install, &request)
        .await
        .map_err(|e| Error::Unavailable(format!("the chart's git server: {e}; retried")))?;
    match answer {
        RevokeResult::Revoked | RevokeResult::Absent => Ok(answer),
        RevokeResult::Unauthorized | RevokeResult::Forbidden => {
            Err(Error::FailedPrecondition(format!(
                "the chart's git server refused the install login {:?} the revoke of {path}",
                install.username
            )))
        }
        RevokeResult::BadRequest { why } => Err(Error::FailedPrecondition(format!(
            "the chart's git server refused the revoke of {path}: {why}"
        ))),
        RevokeResult::Failed { why } => Err(Error::Unavailable(format!(
            "the chart's git server failed revoking {path}: {why}; retried"
        ))),
    }
}

/// [`ServerOps`] on the real server, the Kubernetes API and `agentfs init`.
struct LiveServer<'a> {
    supervisor: &'a Supervisor,
    /// The volume's handle, its id.
    handle: &'a str,
    /// The claim being created; none for a delete.
    params: Option<&'a VolumeParams>,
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

    fn admin(&self) -> Result<AdminClient, Unreached> {
        let server = self.server().map_err(|e| Unreached(e.to_string()))?;
        let ca = server.ca_present().map_err(Unreached)?;
        Ok(AdminClient {
            server: server.url.clone(),
            ca: ca.to_path_buf(),
        })
    }

    fn params(&self) -> Result<&VolumeParams, Error> {
        self.params
            .ok_or_else(|| Error::Internal("a create's port called without its claim".into()))
    }
}

fn kube_error(e: KubeError) -> Error {
    match e {
        KubeError::Unreached(_) => Error::Unavailable(e.to_string()),
        KubeError::Refused { .. } => Error::FailedPrecondition(e.to_string()),
    }
}

#[tonic::async_trait]
impl ServerOps for LiveServer<'_> {
    async fn ensure(
        &self,
        install: &Login,
        request: &EnsureRequest,
    ) -> Result<EnsureResult, Unreached> {
        self.admin()?.ensure(install, request).await
    }

    async fn revoke(
        &self,
        install: &Login,
        request: &RevokeRequest,
    ) -> Result<RevokeResult, Unreached> {
        self.admin()?.revoke(install, request).await
    }

    async fn secret(
        &self,
        pv: &str,
        volume: VolumeId,
        logins: &VolumeLogins,
    ) -> Result<VolumeLogins, Error> {
        let namespace = &self.supervisor.config().plugin.namespace;
        if namespace.is_empty() {
            return Err(Error::FailedPrecondition(
                "the node plugin's namespace is unknown (--namespace, AGENTFS_CSI_NAMESPACE): a \
                 volume's Secret is made there"
                    .into(),
            ));
        }
        let repository = server_repos(&self.params()?.identity)
            .first()
            .map(|repo| repo.path().to_string())
            .unwrap_or_default();
        let name = secret_name(pv);
        let kube = Kube::in_cluster().map_err(|e| Error::Unavailable(e.to_string()))?;
        let made = kube
            .create_secret(
                namespace,
                &name,
                &logins.to_secret().into_iter().collect(),
                &BTreeMap::from([(REPOSITORY_ANNOTATION.to_owned(), repository.clone())]),
                &BTreeMap::from([(
                    "app.kubernetes.io/managed-by".to_owned(),
                    "agentfs-csi".to_owned(),
                )]),
            )
            .await
            .map_err(kube_error)?;
        let stored = if made == Made::Created {
            logins.clone()
        } else {
            let data = kube
                .secret_data(namespace, &name)
                .await
                .map_err(kube_error)?
                .ok_or_else(|| {
                    Error::Unavailable(format!("the Secret {name} was deleted since it was made"))
                })?;
            VolumeLogins::from_secret(&data.into_iter().collect()).ok_or_else(|| {
                Error::FailedPrecondition(format!(
                    "the Secret {name} exists without a volume's logins (username, password, \
                     producerUsername, producerPassword)"
                ))
            })?
        };
        match stored.volume() {
            Ok(of) if of == volume => {}
            _ => {
                return Err(Error::FailedPrecondition(format!(
                    "the Secret {name} holds the logins {:?} and {:?}, not volume {}'s: it is \
                     another volume's",
                    stored.writer.username,
                    stored.producer.username,
                    volume.0.hyphenated()
                )));
            }
        }
        eprintln!(
            "volume {}: Secret {name} {} for repository {repository}",
            self.handle,
            if made == Made::Created {
                "made"
            } else {
                "found"
            }
        );
        Ok(stored)
    }

    async fn init(&self, identity: &ClaimIdentity, writer: &Login) -> Result<VolumeId, Error> {
        let params = self.params()?;
        let (VolumeHome::Server(repo), Some(home)) = (&identity.home, identity.home.remote())
        else {
            return Err(Error::Internal(
                "an init on the chart's git server of a volume homed elsewhere".into(),
            ));
        };
        self.supervisor
            .create_on_home(self.handle, params, &home, Some((repo.path(), writer)))
            .await
    }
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

/// The install login csi-provisioner hands a class on the chart's git
/// server (`req.secrets`), and its install.
fn install_login(
    secrets: &std::collections::HashMap<String, String>,
) -> Result<Option<(Login, InstallId)>, Error> {
    let Some(login) = Login::from_secrets(secrets) else {
        return Ok(None);
    };
    let install = InstallId::parse(&login.username)
        .map_err(|e| Error::FailedPrecondition(format!("the install login: {e}")))?;
    Ok(Some((login, install)))
}

impl ControllerService {
    async fn create_volume(
        &self,
        req: &CreateVolumeRequest,
    ) -> Result<CreateVolumeResponse, Error> {
        let layout = self.layout.as_ref();
        let node_id = &*self.node_id;
        required(&req.name, "the volume name")?;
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
        let install = if is_server_class(&req.parameters) {
            Some(
                install_login(&req.secrets)?
                    .ok_or_else(|| Error::FailedPrecondition(NO_INSTALL_LOGIN.to_owned()))?,
            )
        } else {
            None
        };
        let invalid = |e: ParamError| Error::InvalidArgument(e.to_string());
        let params =
            VolumeParams::from_create(&req.name, &req.parameters, install.as_ref().map(|i| &i.1))
                .map_err(invalid)?;
        let handle = params.handle();
        let handle = handle.as_str();
        let capacity_bytes = capacity(req)?;
        if params.is_remote() {
            return self
                .create_on_home(req, &params, capacity_bytes, install.map(|i| i.0))
                .await;
        }
        volume::profile_config(layout, &params.profile)?;
        check_accessible(req, node_id)?;
        let claim = ClaimKind::Volume {
            name: params.name().clone(),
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
        self.mirror_on_server(req, &params, install.map(|i| i.0))
            .await?;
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
            "created volume {handle} for claim {} on node {node_id} (agentfs volume {}, profile {})",
            req.name,
            params.name(),
            params.profile
        );
        Ok(response(capacity_bytes))
    }

    /// A claim's server mirror (`serverMirror: "true"`), beside a node or
    /// remote home: its plain repository and logins on the chart's git
    /// server, through [`create_on_server`] with the install login. A claim
    /// without one does nothing.
    async fn mirror_on_server(
        &self,
        req: &CreateVolumeRequest,
        params: &VolumeParams,
        install: Option<Login>,
    ) -> Result<(), Error> {
        if params.identity.server_mirror.is_none() {
            return Ok(());
        }
        let install =
            install.ok_or_else(|| Error::FailedPrecondition(NO_INSTALL_LOGIN.to_owned()))?;
        let handle = params.handle();
        let ops = LiveServer {
            supervisor: &self.supervisor,
            handle: &handle,
            params: Some(params),
        };
        create_on_server(&ops, &install, &params.identity, &req.name).await
    }

    /// CreateVolume of a remote-backed class (`homeRemote`): only
    /// ReadWriteOncePod (`FAILED_PRECONDITION`, [`crate::params::HOME_NEEDS_RWOP`]);
    /// `agentfs init --home` on this node (the volume made, or adopted, on
    /// its home, whose prefix is the create's record), its state removed;
    /// on the chart's git server, through [`create_on_server`] with the
    /// install login. Answered with the plugin's topology. An unreachable
    /// home, or one that does not advertise `atomic`, is
    /// `FAILED_PRECONDITION`.
    async fn create_on_home(
        &self,
        req: &CreateVolumeRequest,
        params: &VolumeParams,
        capacity_bytes: i64,
        install: Option<Login>,
    ) -> Result<CreateVolumeResponse, Error> {
        for cap in &req.volume_capabilities {
            if volume::check_capability(cap)? != Mode::SingleNodeSingleWriter {
                return Err(Error::FailedPrecondition(
                    crate::params::HOME_NEEDS_RWOP.into(),
                ));
            }
        }
        let handle = params.handle();
        match params.home() {
            VolumeHome::Node => {
                return Err(Error::Internal(
                    "create_on_home of a node-homed class".into(),
                ));
            }
            VolumeHome::Remote(remote) => {
                let made = self
                    .supervisor
                    .create_on_home(&handle, params, remote, None)
                    .await?;
                if made != params.id() {
                    return Err(Error::Internal(format!(
                        "agentfs init on {remote} named volume id {}, not {handle}",
                        made.0.hyphenated()
                    )));
                }
                self.mirror_on_server(req, params, install).await?;
            }
            VolumeHome::Server(_) => {
                let install = install
                    .ok_or_else(|| Error::FailedPrecondition(NO_INSTALL_LOGIN.to_owned()))?;
                let ops = LiveServer {
                    supervisor: &self.supervisor,
                    handle: &handle,
                    params: Some(params),
                };
                create_on_server(&ops, &install, &params.identity, &req.name).await?;
            }
        }
        let home = params
            .home()
            .remote()
            .map(|r| r.as_str().to_owned())
            .unwrap_or_default();
        eprintln!(
            "created volume {handle} for claim {} on its home {home} (agentfs volume {}, profile \
             {})",
            req.name,
            params.name(),
            params.profile
        );
        Ok(CreateVolumeResponse {
            volume: Some(Volume {
                capacity_bytes,
                volume_id: handle,
                volume_context: params.to_context(),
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
        validate_handle(handle).map_err(|e| Error::InvalidArgument(e.to_string()))?;
        let invalid = |e: ParamError| Error::InvalidArgument(e.to_string());
        let class = ForkClass::from_create(&req.parameters).map_err(invalid)?;
        let capacity_bytes = capacity(req)?;
        validate_handle(source).map_err(|e| Error::InvalidArgument(e.to_string()))?;
        check_accessible(req, node_id)?;
        if inspect(layout, source)? == Found::Other {
            return Err(recording_format(layout, source));
        }
        // A remote-backed source's claim record is only on the node that
        // holds its cache, and its id alone does not say it is remote-backed.
        let Some(source_record) = records::load_claim(layout, source)? else {
            return Err(Error::FailedPrecondition(format!(
                "source volume {source} is not on node {node_id}: a fork claim is made on its \
                 source's node (give its pod affinity to the source's pods), and {FORK_OF_REMOTE}"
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
        required(&req.volume_id, "the volume id")?;
        let handle = req.volume_id.as_str();
        if validate_handle(handle).is_err() {
            // Not one of ours, so already gone.
            return Ok(());
        }
        self.delete_here(handle).await?;
        self.revoke(handle, &req.secrets).await
    }

    /// With the install login (a class on the chart's git server), the
    /// volume's logins revoked there: its repository is `<install>/<id>.git`,
    /// the handle being the id, so no volume context is needed. A handle
    /// that is no volume id (a fork claim's) has no repository.
    async fn revoke(
        &self,
        handle: &str,
        secrets: &std::collections::HashMap<String, String>,
    ) -> Result<(), Error> {
        let Some((install, install_id)) = install_login(secrets)? else {
            return Ok(());
        };
        let Ok(path) = ServerPath::parse(&format!("{install_id}/{handle}.git")) else {
            return Ok(());
        };
        let ops = LiveServer {
            supervisor: &self.supervisor,
            handle,
            params: None,
        };
        let answer = revoke_on_server(&ops, &install, &path).await?;
        eprintln!(
            "volume {handle}: its logins on the chart's git server {}; repository {path} kept",
            match answer {
                RevokeResult::Absent => "were none (no repository)",
                _ => "revoked",
            }
        );
        Ok(())
    }

    /// DeleteVolume's work on this node (the module's docs).
    async fn delete_here(&self, handle: &str) -> Result<(), Error> {
        let layout = self.layout.as_ref();
        // The state first: a recording driver's csi.json is no claim record.
        let found = inspect(layout, handle)?;
        if found == Found::Other {
            return Err(recording_format(layout, handle));
        }
        // The claim record names the volume's kind where there is one; with
        // none, a remote-backed volume has nothing on this node, unless a
        // view of it is still published here (its record forgotten first).
        let Some(record) = records::load_claim(layout, handle)? else {
            if let Some(published) = self.supervisor.in_use(handle).await {
                return Err(in_use(handle, &published));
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
    async fn keep_on_home(
        &self,
        handle: &str,
        home: &agentfs_contracts::name::RemoteName,
    ) -> Result<(), Error> {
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
    // a context naming one is optimistic, since no node holds a record of
    // it and the home is not asked.
    let remote = VolumeParams::from_context(handle, &req.volume_context)
        .is_ok_and(|params| params.is_remote());
    if !remote && records::load_claim(layout, handle)?.is_none() {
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

    /// A fake server that answers `answer` to every ensure, holds
    /// `stored` as the volume's Secret when one exists, and records each
    /// port's call in order.
    struct Fake {
        answer: Result<EnsureResult, Unreached>,
        stored: Option<VolumeLogins>,
        calls: std::sync::Mutex<Vec<String>>,
        hashes: std::sync::Mutex<Vec<crate::server_home::EnsureLogin>>,
    }

    impl Fake {
        fn new(answer: Result<EnsureResult, Unreached>, stored: Option<VolumeLogins>) -> Self {
            Self {
                answer,
                stored,
                calls: std::sync::Mutex::new(Vec::new()),
                hashes: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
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
                .push(format!("ensure {} {}", request.path, request.role));
            *self.hashes.lock().unwrap() = request.logins.clone();
            self.answer.clone()
        }
        async fn revoke(
            &self,
            _install: &Login,
            request: &RevokeRequest,
        ) -> Result<RevokeResult, Unreached> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("revoke {}", request.path));
            Ok(RevokeResult::Revoked)
        }
        async fn secret(
            &self,
            pv: &str,
            _volume: VolumeId,
            logins: &VolumeLogins,
        ) -> Result<VolumeLogins, Error> {
            self.calls.lock().unwrap().push(format!("secret {pv}"));
            Ok(self.stored.clone().unwrap_or_else(|| logins.clone()))
        }
        async fn init(&self, identity: &ClaimIdentity, writer: &Login) -> Result<VolumeId, Error> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("init {}", writer.username));
            Ok(identity.volume.id)
        }
    }

    fn install() -> Login {
        Login {
            username: "east".into(),
            password: "p".into(),
        }
    }

    /// The identity a server-homed create of `pv` makes.
    /// The claim `apps/data` on the server-homed class, provisioned as PV
    /// `pv` (its volume `apps.data.<pv>`).
    fn server_claim(pv: &str) -> ClaimIdentity {
        let parameters = std::collections::HashMap::from([
            ("profile".to_owned(), "p".to_owned()),
            ("homeRemote".to_owned(), "agentfs-server".to_owned()),
            (crate::params::PVC_NAME.to_owned(), "data".to_owned()),
            (crate::params::PVC_NAMESPACE.to_owned(), "apps".to_owned()),
        ]);
        VolumeParams::from_create(pv, &parameters, Some(&InstallId::parse("east").unwrap()))
            .unwrap()
            .identity
    }

    /// A server mirror (`serverMirror: "true"`) beside a node home is a
    /// plain follower: its Secret, then one plain repository, and no init,
    /// so its home stays where the class put it.
    #[tokio::test]
    async fn a_server_mirror_is_a_plain_follower() {
        let parameters = std::collections::HashMap::from([
            ("profile".to_owned(), "p".to_owned()),
            (crate::params::SERVER_MIRROR.to_owned(), "true".to_owned()),
        ]);
        let identity = VolumeParams::from_create(
            "pvc-1",
            &parameters,
            Some(&InstallId::parse("east").unwrap()),
        )
        .unwrap()
        .identity;
        let id = identity.volume.id.0.hyphenated().to_string();
        let fake = Fake::new(Ok(EnsureResult::Created), None);
        assert_eq!(
            create_on_server(&fake, &install(), &identity, "pvc-1").await,
            Ok(())
        );
        assert_eq!(
            fake.calls(),
            [
                "secret pvc-1".to_owned(),
                format!("ensure east/{id}.git plain")
            ]
        );
    }

    /// Each answer of the server maps to its CSI code: `created` and
    /// `exists` make the volume with the writer after the Secret; another
    /// volume's repository, another hash held, or a refusal is never
    /// adopted; no answer is `UNAVAILABLE`.
    #[tokio::test]
    async fn ensure_results_map_to_csi_codes() {
        let identity = server_claim("pvc-1");
        let id = identity.volume.id.0.hyphenated().to_string();
        let ensure = format!("ensure east/{id}.git home");
        let made = [
            "secret pvc-1".to_owned(),
            ensure.clone(),
            format!("init {id}-writer.1"),
        ];
        for answer in [EnsureResult::Created, EnsureResult::Exists] {
            let fake = Fake::new(Ok(answer), None);
            assert_eq!(
                create_on_server(&fake, &install(), &identity, "pvc-1").await,
                Ok(())
            );
            assert_eq!(
                fake.calls(),
                made,
                "the Secret first, then ensure, then the init"
            );
        }
        for answer in [
            EnsureResult::OtherVolume { held: "x".into() },
            EnsureResult::LoginMismatch { user: "u".into() },
            EnsureResult::Unauthorized,
            EnsureResult::Forbidden,
            EnsureResult::BadRequest { why: "w".into() },
        ] {
            let fake = Fake::new(Ok(answer.clone()), None);
            let result = create_on_server(&fake, &install(), &identity, "pvc-1").await;
            assert!(
                matches!(result, Err(Error::FailedPrecondition(_))),
                "{answer:?}: {result:?}"
            );
            assert_eq!(fake.calls(), made[..2], "{answer:?}: never made");
        }
        for answer in [
            Err(Unreached("refused".into())),
            Ok(EnsureResult::Failed { why: "w".into() }),
        ] {
            let fake = Fake::new(answer, None);
            let result = create_on_server(&fake, &install(), &identity, "pvc-1").await;
            assert!(matches!(result, Err(Error::Unavailable(_))), "{result:?}");
            assert_eq!(fake.calls(), made[..2]);
        }
    }

    /// The claim `apps/data` made, deleted and made again: two PVs, two
    /// ids, two repositories, each named by its id.
    ///
    /// Mutation: name the path by the volume name.
    #[tokio::test]
    async fn a_recreated_claim_gets_a_new_repository() {
        let mut paths = Vec::new();
        for pv in ["pvc-1", "pvc-2"] {
            let fake = Fake::new(Ok(EnsureResult::Created), None);
            create_on_server(&fake, &install(), &server_claim(pv), pv)
                .await
                .unwrap();
            paths.push(fake.calls()[1].clone());
        }
        assert_ne!(paths[0], paths[1], "{paths:?}");
        assert!(
            paths[0].contains(&server_claim("pvc-1").volume.id.0.hyphenated().to_string()),
            "{paths:?}"
        );
    }

    /// Mutation: generate new logins on AlreadyExists.
    #[tokio::test]
    async fn a_secret_that_exists_is_read_back() {
        let identity = server_claim("pvc-1");
        let stored = VolumeLogins::generate(identity.volume.id).unwrap();
        let fake = Fake::new(Ok(EnsureResult::Exists), Some(stored.clone()));
        create_on_server(&fake, &install(), &identity, "pvc-1")
            .await
            .unwrap();
        assert_eq!(
            *fake.hashes.lock().unwrap(),
            stored.hashes().unwrap(),
            "the stored logins' hashes, so the retry matches what the server holds"
        );
        assert_eq!(
            fake.calls()[2],
            format!("init {}", stored.writer.username),
            "the init pushes with the stored writer"
        );
    }

    #[tokio::test]
    async fn a_delete_revokes_and_keeps() {
        let identity = server_claim("pvc-1");
        let path = match &identity.home {
            VolumeHome::Server(repo) => repo.path().clone(),
            other => panic!("{other:?}"),
        };
        let fake = Fake::new(Ok(EnsureResult::Exists), None);
        assert_eq!(
            revoke_on_server(&fake, &install(), &path).await,
            Ok(RevokeResult::Revoked)
        );
        assert_eq!(fake.calls(), [format!("revoke {path}")]);
    }
}
