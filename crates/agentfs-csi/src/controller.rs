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
//!   logins are random, and its Secret `agentfs-home-<pv>` is the create's
//!   last write, its commit record: a create whose Secret a dry-run create
//!   finds has finished, and touches nothing. Otherwise new logins are
//!   made, any the server holds for the repository are revoked, the
//!   server's admin is given the new hashes (`ensure`), the volume is made
//!   with the writer's, and the Secret is created. No Secret is ever read.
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
//!   published on this node. A node with no claim record of the volume
//!   answers OK and says so in its log ([`NO_CLAIM_RECORD`]). With the install login (a class on the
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
use agentfs_contracts::identity::{
    ClaimIdentity, InstallId, SERVER_REMOTE, ServerPath, ServerRepo,
};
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
use crate::supervisor::{StartGuard, Supervisor};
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

/// What DeleteVolume logs on a node with no claim record of the volume.
pub const NO_CLAIM_RECORD: &str = "no claim record on this node; nothing removed (a \
    remote-backed volume stays on its home, under its prefix)";

/// What CreateVolume and DeleteVolume do on the chart's git server, as
/// ports: the volume's start lock, the admin's two requests, the volume's
/// Secret (probed and created, never read), and `agentfs init --home` with
/// the volume's writer login ([`create_on_server`]).
#[tonic::async_trait]
pub trait ServerOps: Send + Sync {
    /// The volume's start lock, held.
    type Start: Send + Sync;
    /// The volume's start lock, held across a create's whole sequence and
    /// handed to its init: taken once.
    async fn hold_start(&self) -> Self::Start;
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
    /// Whether the Secret `agentfs-home-<pv>` exists, asked with a dry-run
    /// create: it is never read.
    async fn secret_exists(&self, pv: &str) -> Result<bool, Error>;
    /// The Secret `agentfs-home-<pv>` created with `logins`.
    async fn create_secret(&self, pv: &str, logins: &VolumeLogins) -> Result<Made, Error>;
    /// The volume made on the chart's git server, under `start`.
    async fn init(
        &self,
        start: &Self::Start,
        identity: &ClaimIdentity,
        writer: &Login,
    ) -> Result<VolumeId, Error>;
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
/// there, under the volume's start lock from first call to last. The
/// Secret `agentfs-home-<pv>` is the create's commit record, its last
/// write: one a dry-run create finds is a finished create, answered OK
/// with nothing touched. Otherwise new logins are generated; each of the
/// volume's repositories has the logins the server holds revoked (a failed
/// attempt's), then is ensured with the new logins' hashes; a server-homed
/// claim's volume is made on its home with the writer login; then the
/// Secret is created. Another volume's repository, another hash held for a
/// login (`LoginMismatch`), a refused install login or a refused request
/// is `FAILED_PRECONDITION`; no answer is `UNAVAILABLE`, and
/// csi-provisioner retries, with new logins. A Secret made by another
/// create meanwhile is `INTERNAL`.
///
/// # Errors
///
/// [`Error`] as above.
pub async fn create_on_server<O: ServerOps>(
    ops: &O,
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
    let start = ops.hold_start().await;
    if ops.secret_exists(pv).await? {
        return Ok(());
    }
    let logins = VolumeLogins::generate(id).map_err(Error::Internal)?;
    let hashes = logins.hashes().map_err(|e| {
        Error::Internal(format!(
            "the logins made for volume {}: {e}",
            id.0.hyphenated()
        ))
    })?;
    for repo in repos {
        let path = repo.path();
        revoke_on_server(ops, install, path).await?;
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
                     than this create of the Secret {} gave it, after revoking its logins: \
                     another create of the volume ran at once; retried \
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
        let made = ops.init(&start, identity, &logins.writer).await?;
        if made != id {
            return Err(Error::Internal(format!(
                "agentfs init on the chart's git server named volume id {}, not {}",
                made.0.hyphenated(),
                id.0.hyphenated()
            )));
        }
    }
    match ops.create_secret(pv, &logins).await? {
        Made::Created => Ok(()),
        Made::AlreadyExists => Err(Error::Internal(format!(
            "the Secret {} was made by another create of volume {} while this one ran: its \
             logins are not the ones the chart's git server holds now \
             (docs/runbooks/home-server.md)",
            secret_name(pv),
            id.0.hyphenated()
        ))),
    }
}

/// DeleteVolume on the chart's git server: the volume's logins revoked,
/// its repository `<install>/<id>.git` kept. A repository the server does
/// not have is done; a refusal is `FAILED_PRECONDITION`; no answer is
/// `UNAVAILABLE`, and csi-provisioner retries.
///
/// # Errors
///
/// [`Error`] as above.
pub async fn revoke_on_server<O: ServerOps>(
    ops: &O,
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
    /// The node plugin's namespace, where a volume's Secret is made.
    fn namespace(&self) -> Result<&str, Error> {
        let namespace = &self.supervisor.config().plugin.namespace;
        if namespace.is_empty() {
            return Err(Error::FailedPrecondition(
                "the node plugin's namespace is unknown (--namespace, AGENTFS_CSI_NAMESPACE): a \
                 volume's Secret is made there"
                    .into(),
            ));
        }
        Ok(namespace)
    }

    /// The Secret `agentfs-home-<pv>` created with `logins`, or with none
    /// a dry run of that create (the probe, with no data): the same
    /// annotations and labels either way, so the admission policy on the
    /// node plugin's Secrets (deploy/csi/home-admission.yaml) judges the
    /// probe as it judges the create ([`secret_write`]).
    async fn put_secret(&self, pv: &str, logins: Option<&VolumeLogins>) -> Result<Made, Error> {
        let (data, dry_run) = secret_write(logins);
        let namespace = self.namespace()?;
        let repository = server_repos(&self.params()?.identity)
            .first()
            .map(|repo| repo.path().to_string())
            .unwrap_or_default();
        let kube = Kube::in_cluster().map_err(|e| Error::Unavailable(e.to_string()))?;
        kube.create_secret(
            namespace,
            &secret_name(pv),
            &data,
            &BTreeMap::from([(REPOSITORY_ANNOTATION.to_owned(), repository)]),
            &BTreeMap::from([(
                "app.kubernetes.io/managed-by".to_owned(),
                "agentfs-csi".to_owned(),
            )]),
            dry_run,
        )
        .await
        .map_err(kube_error)
    }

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
    type Start = StartGuard;

    async fn hold_start(&self) -> StartGuard {
        self.supervisor.hold_start(self.handle).await
    }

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

    async fn secret_exists(&self, pv: &str) -> Result<bool, Error> {
        let exists = self.put_secret(pv, None).await? == Made::AlreadyExists;
        if exists {
            eprintln!(
                "volume {}: Secret {} exists, so its create finished; nothing redone",
                self.handle,
                secret_name(pv)
            );
        }
        Ok(exists)
    }

    async fn create_secret(&self, pv: &str, logins: &VolumeLogins) -> Result<Made, Error> {
        let made = self.put_secret(pv, Some(logins)).await?;
        if made == Made::Created {
            eprintln!(
                "volume {}: Secret {} made, its create's last write",
                self.handle,
                secret_name(pv)
            );
        }
        Ok(made)
    }

    async fn init(
        &self,
        start: &StartGuard,
        identity: &ClaimIdentity,
        writer: &Login,
    ) -> Result<VolumeId, Error> {
        let params = self.params()?;
        let (VolumeHome::Server(repo), Some(home)) = (&identity.home, identity.home.remote())
        else {
            return Err(Error::Internal(
                "an init on the chart's git server of a volume homed elsewhere".into(),
            ));
        };
        self.supervisor
            .create_on_home(start, params, &home, Some((repo.path(), writer)))
            .await
    }
}

/// A volume Secret's write: with `logins`, their data, created; with none,
/// no data and a dry run, the probe of whether the Secret exists. A write
/// with no logins is never a real create, so no empty Secret is ever made.
fn secret_write(logins: Option<&VolumeLogins>) -> (BTreeMap<String, String>, bool) {
    match logins {
        Some(logins) => (logins.to_secret().into_iter().collect(), false),
        None => (BTreeMap::new(), true),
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
                let start = self.supervisor.hold_start(&handle).await;
                let made = self
                    .supervisor
                    .create_on_home(&start, params, remote, None)
                    .await?;
                // The mirror's create holds the lock itself.
                drop(start);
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
            "kept volume {handle} on {SERVER_REMOTE}: {}",
            match answer {
                RevokeResult::Absent => format!("no repository {path}"),
                _ => format!("repository {path} kept, its logins revoked"),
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
            eprintln!("volume {handle}: {NO_CLAIM_RECORD}");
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
    /// The probe is a dry run with no data; a create carries the logins
    /// and persists. Mutation: send the probe without `dryRun`, which makes
    /// an empty Secret every later create finds → red.
    #[test]
    fn the_probe_is_a_dry_run_and_a_create_is_not() {
        assert_eq!(super::secret_write(None), (BTreeMap::new(), true));
        let logins =
            VolumeLogins::generate(agentfs_contracts::identity::claim_id("pvc-1")).unwrap();
        let (data, dry_run) = super::secret_write(Some(&logins));
        assert!(!dry_run);
        assert_eq!(data, logins.to_secret().into_iter().collect());
    }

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

    /// A fake server and API: every ensure answered `answer`, the Secret
    /// found by the probe when `exists`, the first `init_failures` inits
    /// failing, the Secret's create answered `made`; each port's call
    /// recorded in order, the start lock's release (`unlock`) included.
    struct Fake {
        answer: Result<EnsureResult, Unreached>,
        exists: bool,
        made: Made,
        init_failures: std::sync::Mutex<usize>,
        calls: Arc<std::sync::Mutex<Vec<String>>>,
        hashes: std::sync::Mutex<Vec<Vec<crate::server_home::EnsureLogin>>>,
    }

    /// The fake's start lock: its release is recorded.
    struct FakeStart(Arc<std::sync::Mutex<Vec<String>>>);

    impl Drop for FakeStart {
        fn drop(&mut self) {
            self.0.lock().unwrap().push("unlock".into());
        }
    }

    impl Fake {
        fn new(answer: Result<EnsureResult, Unreached>) -> Self {
            Self {
                answer,
                exists: false,
                made: Made::Created,
                init_failures: std::sync::Mutex::new(0),
                calls: Arc::new(std::sync::Mutex::new(Vec::new())),
                hashes: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }

        fn call(&self, call: String) {
            self.calls.lock().unwrap().push(call);
        }

        /// The hashes each ensure was given, in order.
        fn hashes(&self) -> Vec<Vec<crate::server_home::EnsureLogin>> {
            self.hashes.lock().unwrap().clone()
        }
    }

    #[tonic::async_trait]
    impl ServerOps for Fake {
        type Start = FakeStart;

        async fn hold_start(&self) -> FakeStart {
            self.call("lock".into());
            FakeStart(self.calls.clone())
        }
        async fn ensure(
            &self,
            _install: &Login,
            request: &EnsureRequest,
        ) -> Result<EnsureResult, Unreached> {
            self.call(format!("ensure {} {}", request.path, request.role));
            self.hashes.lock().unwrap().push(request.logins.clone());
            self.answer.clone()
        }
        async fn revoke(
            &self,
            _install: &Login,
            request: &RevokeRequest,
        ) -> Result<RevokeResult, Unreached> {
            self.call(format!("revoke {}", request.path));
            Ok(RevokeResult::Revoked)
        }
        async fn secret_exists(&self, pv: &str) -> Result<bool, Error> {
            self.call(format!("probe {pv}"));
            Ok(self.exists)
        }
        async fn create_secret(&self, pv: &str, logins: &VolumeLogins) -> Result<Made, Error> {
            self.call(format!("secret {pv} {}", logins.writer.username));
            Ok(self.made)
        }
        async fn init(
            &self,
            _start: &FakeStart,
            identity: &ClaimIdentity,
            writer: &Login,
        ) -> Result<VolumeId, Error> {
            self.call(format!("init {}", writer.username));
            let mut failures = self.init_failures.lock().unwrap();
            if *failures > 0 {
                *failures -= 1;
                return Err(Error::FailedPrecondition("the init failed".into()));
            }
            Ok(identity.volume.id)
        }
    }

    fn install() -> Login {
        Login {
            username: "east".into(),
            password: "p".into(),
        }
    }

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

    /// A server-homed create's calls, all of them: the start lock held
    /// from the probe to the Secret.
    fn made(identity: &ClaimIdentity, pv: &str) -> Vec<String> {
        let id = identity.volume.id.0.hyphenated().to_string();
        vec![
            "lock".to_owned(),
            format!("probe {pv}"),
            format!("revoke east/{id}.git"),
            format!("ensure east/{id}.git home"),
            format!("init {id}-writer.1"),
            format!("secret {pv} {id}-writer.1"),
            "unlock".to_owned(),
        ]
    }

    /// `calls` up to `upto` of them, then the lock's release.
    fn cut(calls: &[String], upto: usize) -> Vec<String> {
        let mut cut = calls[..upto].to_vec();
        cut.push("unlock".into());
        cut
    }

    /// A server mirror (`serverMirror: "true"`) beside a node home is a
    /// plain follower: one plain repository, then its Secret, and no init,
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
        let fake = Fake::new(Ok(EnsureResult::Created));
        assert_eq!(
            create_on_server(&fake, &install(), &identity, "pvc-1").await,
            Ok(())
        );
        assert_eq!(
            fake.calls(),
            [
                "lock".to_owned(),
                "probe pvc-1".to_owned(),
                format!("revoke east/{id}.git"),
                format!("ensure east/{id}.git plain"),
                format!("secret pvc-1 {id}-writer.1"),
                "unlock".to_owned(),
            ]
        );
    }

    /// Each answer of the server maps to its CSI code: `created` and
    /// `exists` make the volume with the writer, then the Secret; another
    /// volume's repository, another hash held, or a refusal is never
    /// adopted; no answer is `UNAVAILABLE`.
    #[tokio::test]
    async fn ensure_results_map_to_csi_codes() {
        let identity = server_claim("pvc-1");
        let made = made(&identity, "pvc-1");
        for answer in [EnsureResult::Created, EnsureResult::Exists] {
            let fake = Fake::new(Ok(answer));
            assert_eq!(
                create_on_server(&fake, &install(), &identity, "pvc-1").await,
                Ok(())
            );
            assert_eq!(fake.calls(), made);
        }
        for answer in [
            EnsureResult::OtherVolume { held: "x".into() },
            EnsureResult::LoginMismatch { user: "u".into() },
            EnsureResult::Unauthorized,
            EnsureResult::Forbidden,
            EnsureResult::BadRequest { why: "w".into() },
        ] {
            let fake = Fake::new(Ok(answer.clone()));
            let result = create_on_server(&fake, &install(), &identity, "pvc-1").await;
            assert!(
                matches!(result, Err(Error::FailedPrecondition(_))),
                "{answer:?}: {result:?}"
            );
            assert_eq!(fake.calls(), cut(&made, 4), "{answer:?}: never made");
        }
        for answer in [
            Err(Unreached("refused".into())),
            Ok(EnsureResult::Failed { why: "w".into() }),
        ] {
            let fake = Fake::new(answer);
            let result = create_on_server(&fake, &install(), &identity, "pvc-1").await;
            assert!(matches!(result, Err(Error::Unavailable(_))), "{result:?}");
            assert_eq!(fake.calls(), cut(&made, 4));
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
            let fake = Fake::new(Ok(EnsureResult::Created));
            create_on_server(&fake, &install(), &server_claim(pv), pv)
                .await
                .unwrap();
            paths.push(
                fake.calls()
                    .into_iter()
                    .find(|call| call.starts_with("ensure"))
                    .unwrap(),
            );
        }
        assert_ne!(paths[0], paths[1], "{paths:?}");
        assert!(
            paths[0].contains(&server_claim("pvc-1").volume.id.0.hyphenated().to_string()),
            "{paths:?}"
        );
    }

    /// A Secret the probe finds is a create that finished: OK, and nothing
    /// is touched (no login revoked, sent or made, no init), so the logins
    /// the Secret holds stay the ones the server holds.
    ///
    /// Mutation: go on past a found Secret.
    #[tokio::test]
    async fn a_finished_create_is_not_redone() {
        let identity = server_claim("pvc-1");
        let mut fake = Fake::new(Ok(EnsureResult::Exists));
        fake.exists = true;
        assert_eq!(
            create_on_server(&fake, &install(), &identity, "pvc-1").await,
            Ok(())
        );
        assert_eq!(fake.calls(), ["lock", "probe pvc-1", "unlock"]);
    }

    /// A create whose init failed left the server holding its logins'
    /// hashes and no Secret: the retry makes new logins, revokes the old
    /// before it sends the new (so the server holds no other hash), and
    /// makes the Secret with the new ones.
    ///
    /// Mutation: skip the revoke, or reuse the first attempt's logins.
    #[tokio::test]
    async fn a_retry_after_a_failed_init_makes_new_logins() {
        let identity = server_claim("pvc-1");
        let fake = Fake::new(Ok(EnsureResult::Exists));
        *fake.init_failures.lock().unwrap() = 1;
        let failed = create_on_server(&fake, &install(), &identity, "pvc-1").await;
        assert!(
            matches!(failed, Err(Error::FailedPrecondition(_))),
            "{failed:?}"
        );
        let first = fake.calls();
        assert!(
            !first.iter().any(|call| call.starts_with("secret")),
            "no Secret after a failed init: {first:?}"
        );
        create_on_server(&fake, &install(), &identity, "pvc-1")
            .await
            .unwrap();
        let hashes = fake.hashes();
        assert_eq!(hashes.len(), 2, "{hashes:?}");
        assert_ne!(hashes[0], hashes[1], "the retry made new logins");
        let retry = &fake.calls()[first.len()..];
        assert_eq!(retry, made(&identity, "pvc-1"), "revoked before ensured");
    }

    /// The Secret is the create's last write, its commit record: after
    /// every repository's ensure and the init, under the start lock, with
    /// the logins the server was given. One a racing create made first is
    /// `INTERNAL`: its logins are not the ones the server holds now.
    ///
    /// Mutation: create the Secret before the init, or answer OK to a 409.
    #[tokio::test]
    async fn the_secret_is_the_last_write() {
        let identity = server_claim("pvc-1");
        let fake = Fake::new(Ok(EnsureResult::Created));
        create_on_server(&fake, &install(), &identity, "pvc-1")
            .await
            .unwrap();
        let calls = fake.calls();
        assert_eq!(calls[calls.len() - 2], made(&identity, "pvc-1")[5]);
        assert_eq!(calls.last().map(String::as_str), Some("unlock"));
        let mut fake = Fake::new(Ok(EnsureResult::Created));
        fake.made = Made::AlreadyExists;
        let result = create_on_server(&fake, &install(), &identity, "pvc-1").await;
        assert!(matches!(result, Err(Error::Internal(_))), "{result:?}");
    }

    #[tokio::test]
    async fn a_delete_revokes_and_keeps() {
        let identity = server_claim("pvc-1");
        let path = match &identity.home {
            VolumeHome::Server(repo) => repo.path().clone(),
            other => panic!("{other:?}"),
        };
        let fake = Fake::new(Ok(EnsureResult::Exists));
        assert_eq!(
            revoke_on_server(&fake, &install(), &path).await,
            Ok(RevokeResult::Revoked)
        );
        assert_eq!(fake.calls(), [format!("revoke {path}")]);
    }
}
