//! The CSI Controller service (docs/csi.md), served by every node plugin
//! pod, with csi-provisioner beside it (`--node-deployment`): each node
//! provisions and deletes the volumes on its own disk.
//!
//! - Every volume's CSI handle is its volume id, `claim_id(<PV name>)`
//!   ([`agentfs_contracts::identity::claim_id`]), and its volume context is
//!   its six keys ([`VolumeParams::to_context`]): a retried create names
//!   the same volume, and a claim made again a new one.
//! - CreateVolume reads the claim once ([`ClaimReader`], from the
//!   provisioner's `--extra-create-metadata` keys; a PV name that does not
//!   end in the claim's uid is a claim made again, `FAILED_PRECONDITION`),
//!   checks its `agentfs.mcurcio.github.io/` annotations with the Rules
//!   domain (`INVALID_ARGUMENT`, naming the annotation and its line, which
//!   the provisioner's `ProvisioningFailed` event carries) and every remote
//!   definition the class names (`FAILED_PRECONDITION`), and freezes the
//!   settings into the volume context, at most 4 KiB (`INVALID_ARGUMENT`).
//!   Without the metadata (csi-sanity) the claim has the defaults.
//! - CreateVolume makes `<base>/<id>/state` a tree volume on this node
//!   with `agentfs init --volume-id <id>` (Volume's ensure), which the
//!   request's accessibility requirements must include (`RESOURCE_EXHAUSTED`
//!   otherwise), installs the claim's composed rules, writes `csi.json`, and
//!   answers with this node's topology. Clones go only into fork classes.
//! - CreateVolume of a fork class makes a fork claim: a keyed fork, under
//!   the claim's handle (its PV name), of its `dataSource` claim's tree,
//!   made by Trees on the source volume's host on this node, recording with
//!   its source's rules: an annotated fork claim is `INVALID_ARGUMENT`. It
//!   writes only `csi.json` (`ClaimKind::Fork`). A fork of a fork claim and `landing:
//!   approval` are refused by Trees (`INVALID_ARGUMENT`).
//! - CreateVolume of a remote-backed class (`homeRemote`) makes the volume
//!   on its home (`agentfs init --home`, which adopts a prefix whose root
//!   names the create's own id and refuses another id), keeps nothing on
//!   the node, and answers the plugin's topology ([`plugin_topology`]): any
//!   node running agentfs lays it out. Only ReadWriteOncePod; an
//!   unreachable home, or one that does not advertise `atomic`, is
//!   `FAILED_PRECONDITION`.
//! - On the chart's git server ([`create_on_server`]) the volume's two
//!   logins are random, and the server is the one record of which logins
//!   its Secret `agentfs-home-<pv>` may name: until a create commits, the
//!   server's admin only adds each attempt's hashes (`ensure`, a generation
//!   of its own), so whichever create's Secret the API makes, the server
//!   holds its logins; that create then commits them (`commit`), removing
//!   every other attempt's. A create whose Secret a dry-run create finds,
//!   or whose Secret another create made first, has finished: it seals
//!   what the server holds, removing nothing and leaving the removal to the
//!   Secret's own commit, and makes nothing. No Secret is ever read.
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
    ClaimIdentity, InstallId, LoginUser, SERVER_REMOTE, ServerPath, ServerRepo,
};
use agentfs_contracts::name::{ForkKey, Label};
use agentfs_contracts::ports::{Found, StateArea as _};
use agentfs_contracts::volume::{VolumeHome, VolumeId};
use agentfs_engine::state_area::TreeStateArea;
use tokio::sync::Mutex;
use tonic::{Request, Response, Status};

use crate::attach;
use crate::claim::{self, ClaimError, ClaimSettings};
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
use crate::disk_objects::ClaimRef;
use crate::error::Error;
use crate::identity::{DISK_TOPOLOGY_KEY, PLUGIN_TOPOLOGY_KEY, TOPOLOGY_KEY};
use crate::kube::{Kube, KubeError, Made};
use crate::layout::{Layout, validate_handle};
use crate::params::{
    ForkClass, PVC_NAME, PVC_NAMESPACE, ParamError, VolumeContext, VolumeParams, is_fork_class,
    is_server_class,
};
use crate::records::{self, CLAIM_RECORD_VERSION, ClaimKind, ClaimRecord};
use crate::server_home::{
    AdminClient, CommitRequest, CommitResult, EnsureLogin, EnsureRequest, EnsureResult, KeptKind,
    Login, REPOSITORY_ANNOTATION, RevokeRequest, RevokeResult, ServerConfig, Unreached,
    VolumeLogins, producer_secret_name, secret_name,
};
use crate::supervisor::{StartGuard, Supervisor};
use crate::volume;

#[derive(Clone)]
pub struct ControllerService {
    layout: Arc<Layout>,
    node_id: Arc<str>,
    supervisor: Arc<Supervisor>,
    serial: Arc<Mutex<()>>,
    claims: Arc<dyn ClaimReader>,
}

impl ControllerService {
    /// Reads claims through the Kubernetes API ([`LiveClaims`]).
    pub fn new(layout: Layout, node_id: String, supervisor: Arc<Supervisor>) -> Self {
        Self {
            layout: Arc::new(layout),
            node_id: node_id.into(),
            supervisor,
            serial: Arc::new(Mutex::new(())),
            claims: Arc::new(LiveClaims),
        }
    }

    /// Reads claims through `claims` instead (a test's fake).
    #[must_use]
    pub fn with_claims(mut self, claims: Arc<dyn ClaimReader>) -> Self {
        self.claims = claims;
        self
    }
}

/// What CreateVolume reads of a claim: its uid and annotations.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ClaimObject {
    pub uid: String,
    pub annotations: BTreeMap<String, String>,
}

/// How CreateVolume reads the claim it provisions, once: the provisioner
/// passes only its name and namespace (`--extra-create-metadata`), never
/// its annotations.
#[tonic::async_trait]
pub trait ClaimReader: Send + Sync {
    /// The claim, `None` when there is none. An unreached API is
    /// `UNAVAILABLE`; a refusal `FAILED_PRECONDITION`.
    async fn claim(&self, namespace: &Label, name: &Label) -> Result<Option<ClaimObject>, Error>;
}

/// [`ClaimReader`] through the Kubernetes API, with the node plugin's own
/// token (its account may `get` claims).
pub struct LiveClaims;

#[tonic::async_trait]
impl ClaimReader for LiveClaims {
    async fn claim(&self, namespace: &Label, name: &Label) -> Result<Option<ClaimObject>, Error> {
        let kube = Kube::in_cluster().map_err(|e| Error::Unavailable(e.to_string()))?;
        let path = format!(
            "/api/v1/namespaces/{}/persistentvolumeclaims/{}",
            namespace.as_str(),
            name.as_str()
        );
        let Some(object) = kube.get(&path).await.map_err(kube_error)? else {
            return Ok(None);
        };
        let metadata = &object["metadata"];
        let uid = metadata["uid"].as_str().unwrap_or_default().to_owned();
        let annotations = metadata["annotations"]
            .as_object()
            .map(|map| {
                map.iter()
                    .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_owned())))
                    .collect()
            })
            .unwrap_or_default();
        Ok(Some(ClaimObject { uid, annotations }))
    }
}

/// The gRPC error of a claim's settings: a setting the claim must change
/// is `INVALID_ARGUMENT`.
pub fn claim_error(e: ClaimError) -> Error {
    match e {
        ClaimError::Rules { .. }
        | ClaimError::BadSwitch { .. }
        | ClaimError::TooLarge { .. }
        | ClaimError::OnForkClaim { .. }
        | ClaimError::MissingKey { .. }
        | ClaimError::UnknownAnnotation { .. } => Error::InvalidArgument(e.to_string()),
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
/// (`{TOPOLOGY_KEY: node_id, PLUGIN_TOPOLOGY_KEY: "true"}`), and with
/// `disks` that of volumes' own disks (`{DISK_TOPOLOGY_KEY: "true"}`).
pub fn node_topology(node_id: &str, disks: bool) -> Topology {
    let mut t = topology(node_id);
    t.segments.extend(plugin_topology().segments);
    if disks {
        t.segments.extend(disk_topology().segments);
    }
    t
}

/// The topology of a volume on a disk of its own: any node whose plugin
/// can use one (`{DISK_TOPOLOGY_KEY: "true"}`).
pub fn disk_topology() -> Topology {
    Topology {
        segments: [(DISK_TOPOLOGY_KEY.to_owned(), "true".to_owned())].into(),
    }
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

/// What a fork claim of a source on a disk of its own is told, for the same
/// reasons.
pub const FORK_OF_DISK: &str = "forks of volumes on a disk of their own are not built";

/// What a create or delete on the chart's git server without the install
/// login is told.
pub const NO_INSTALL_LOGIN: &str = "a volume on the chart's git server is made with the install \
    login: the class must name the Secret agentfs-git-server-install \
    (csi.storage.k8s.io/provisioner-secret-name and -namespace), and csi-provisioner hands it \
    over";

/// What DeleteVolume logs on a node with no claim record of the volume.
pub const NO_CLAIM_RECORD: &str = "no claim record on this node; nothing removed (a \
    remote-backed volume stays on its home, under its prefix, and one on a disk of its own on \
    that disk)";

/// What CreateVolume and DeleteVolume do on the chart's git server, as
/// ports: the volume's start lock, the admin's three requests, the volume's
/// two Secrets (created, the writer's also probed, never read), and
/// `agentfs init --home` with the volume's writer login
/// ([`create_on_server`]).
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
    async fn commit(
        &self,
        install: &Login,
        request: &CommitRequest,
    ) -> Result<CommitResult, Unreached>;
    async fn revoke(
        &self,
        install: &Login,
        request: &RevokeRequest,
    ) -> Result<RevokeResult, Unreached>;
    /// Whether the Secret `agentfs-home-<pv>` exists, asked with a dry-run
    /// create: it is never read.
    async fn secret_exists(&self, pv: &str) -> Result<bool, Error>;
    /// The Secret `agentfs-home-<pv>` created with the writer login of
    /// `logins` alone.
    async fn create_secret(&self, pv: &str, logins: &VolumeLogins) -> Result<Made, Error>;
    /// The Secret `agentfs-producer-<pv>` created with the producer login
    /// of `logins` alone.
    async fn create_producer_secret(&self, pv: &str, logins: &VolumeLogins) -> Result<Made, Error>;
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
        VolumeHome::Node | VolumeHome::Disk | VolumeHome::Remote(_) => None,
    };
    home.into_iter()
        .chain(identity.server_mirror.as_ref())
        .collect()
}

/// CreateVolume on the chart's git server, for a claim homed or mirrored
/// there, under the volume's start lock from first call to last. The
/// server is the one record of which logins the volume's Secrets
/// `agentfs-home-<pv>` (the writer's) and `agentfs-producer-<pv>` (the
/// producer's) may name, and the writer's Secret is the create's last
/// write: one a dry-run create finds is a finished create, answered OK
/// once the server's logins are sealed ([`seal`]). Otherwise new logins are
/// generated, of generation 1, and each of the volume's repositories is
/// ensured with their hashes, which the server adds beside any it holds
/// (another attempt's); a generation the server holds for another login
/// (`LoginMismatch`) is passed over for the next, with new logins. A
/// server-homed claim's volume is made on its home with the writer login;
/// then the producer's Secret is created, then the writer's, and the server
/// commits the logins this create's Secrets hold, removing every other
/// attempt's, even when another create's seal came first. A producer
/// Secret an earlier attempt made is that attempt's, whose producer login
/// the server holds, since only a commit removes one: the commit then
/// names the writer alone and asks the server to keep every producer login
/// ([`KeptKind::Producer`]), which a server too old to know it refuses. A
/// writer Secret another create made first is that
/// create's, whose logins the server holds: this create seals and answers
/// OK. Logins the server holds committed when this create's are not
/// among them (`Committed`) are another create's finished one: OK when its
/// Secret exists. Another volume's repository, a refused install login or a
/// refused request is `FAILED_PRECONDITION`; no answer is `UNAVAILABLE`,
/// and csi-provisioner retries, with new logins.
///
/// # Errors
///
/// [`Error`] as above.
pub async fn create_on_server<O: ServerOps>(
    ops: &O,
    install: &Login,
    identity: &ClaimIdentity,
    pv: &str,
    live_patches: bool,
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
        return seal(ops, install, &repos).await;
    }
    let mut generation = 1;
    let logins = loop {
        let logins = VolumeLogins::generate_at(id, generation).map_err(Error::Internal)?;
        let hashes = logins.hashes().map_err(|e| {
            Error::Internal(format!(
                "the logins made for volume {}: {e}",
                id.0.hyphenated()
            ))
        })?;
        match ensure_repos(ops, install, identity, &repos, &hashes, live_patches).await? {
            Ensured::Held => break logins,
            Ensured::Taken { user } => {
                let taken = LoginUser::parse(&user).map_err(|e| {
                    Error::Internal(format!("the chart's git server named login {user:?}: {e}"))
                })?;
                if taken.generation < generation || taken.generation == u32::MAX {
                    return Err(Error::Internal(format!(
                        "the chart's git server refused login generation {generation} of volume \
                         {} for {user}",
                        id.0.hyphenated()
                    )));
                }
                generation = taken.generation + 1;
            }
            Ensured::Committed => {
                return if ops.secret_exists(pv).await? {
                    Ok(())
                } else {
                    Err(Error::FailedPrecondition(format!(
                        "the chart's git server holds the logins of volume {} committed, and \
                         their Secret {} is gone: no password is kept anywhere else \
                         (docs/runbooks/home-server.md)",
                        id.0.hyphenated(),
                        secret_name(pv)
                    )))
                };
            }
        }
    };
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
    let producer = ops.create_producer_secret(pv, &logins).await?;
    if producer == Made::AlreadyExists {
        eprintln!(
            "volume {}: Secret {} was made by an earlier attempt of the volume's create, whose \
             producer login the chart's git server holds; it is kept",
            id.0.hyphenated(),
            producer_secret_name(pv)
        );
    }
    match ops.create_secret(pv, &logins).await? {
        Made::Created => {
            let mut hashes = logins
                .hashes()
                .map_err(|e| Error::Internal(e.to_string()))?;
            let mut keep = Vec::new();
            if producer == Made::AlreadyExists {
                // The producer Secret is another attempt's: the commit
                // names the writer alone and keeps every producer login,
                // explicitly, so a server too old to know `keep` refuses
                // it rather than removing the Secret's producer.
                hashes.retain(|login| login.user == logins.writer.username);
                keep.push(KeptKind::Producer);
            }
            commit_repos(ops, install, &repos, &hashes, &keep).await
        }
        Made::AlreadyExists => {
            eprintln!(
                "volume {}: Secret {} was made by another create of the volume, whose logins \
                 the chart's git server holds; this create's are removed at its commit",
                id.0.hyphenated(),
                secret_name(pv)
            );
            seal(ops, install, &repos).await
        }
    }
}

/// How the ensures of one generation of logins went.
enum Ensured {
    /// Every repository holds them.
    Held,
    /// A repository holds `user` with another hash: another attempt's.
    Taken { user: String },
    /// A repository's logins are committed without them.
    Committed,
}

/// Each of `repos` ensured with `hashes`.
async fn ensure_repos<O: ServerOps>(
    ops: &O,
    install: &Login,
    identity: &ClaimIdentity,
    repos: &[&ServerRepo],
    hashes: &[EnsureLogin],
    live_patches: bool,
) -> Result<Ensured, Error> {
    for repo in repos {
        let path = repo.path();
        let request = EnsureRequest {
            install: repo.install().as_str().to_owned(),
            path: path.to_string(),
            role: repo.role().as_str().to_owned(),
            volume: identity.volume.name.as_str().to_owned(),
            volume_id: identity.volume.id.0.hyphenated().to_string(),
            logins: hashes.to_vec(),
            live_patches,
        };
        let answer = ops
            .ensure(install, &request)
            .await
            .map_err(|e| Error::Unavailable(format!("the chart's git server: {e}; retried")))?;
        match answer {
            EnsureResult::Created | EnsureResult::Exists => {}
            EnsureResult::LoginMismatch { user } => return Ok(Ensured::Taken { user }),
            EnsureResult::Committed => return Ok(Ensured::Committed),
            EnsureResult::OtherVolume { held } => {
                return Err(Error::FailedPrecondition(format!(
                    "the chart's git server holds repository {path} for volume id {held}, not \
                     {}: it is another volume's, and is never adopted",
                    identity.volume.id.0.hyphenated()
                )));
            }
            EnsureResult::Unauthorized => return Err(install_refused(install)),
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
    Ok(Ensured::Held)
}

/// What a refused install login is told.
fn install_refused(install: &Login) -> Error {
    Error::FailedPrecondition(format!(
        "the chart's git server refused the install login {:?}: the Secret \
         agentfs-git-server-install holds a login the server does not know \
         (docs/runbooks/home-server.md)",
        install.username
    ))
}

/// A finished create's seal: each of `repos` commits the logins it holds,
/// removing none, so no ensure adds one beside the logins the Secret names;
/// the Secret's own commit, if it comes later, still removes the others.
async fn seal<O: ServerOps>(ops: &O, install: &Login, repos: &[&ServerRepo]) -> Result<(), Error> {
    commit_repos(ops, install, repos, &[], &[]).await
}

/// Each of `repos` commits `hashes` (none: a seal), keeping every login of
/// the kinds in `keep`.
async fn commit_repos<O: ServerOps>(
    ops: &O,
    install: &Login,
    repos: &[&ServerRepo],
    hashes: &[EnsureLogin],
    keep: &[KeptKind],
) -> Result<(), Error> {
    for repo in repos {
        let path = repo.path();
        let request = CommitRequest {
            install: repo.install().as_str().to_owned(),
            path: path.to_string(),
            logins: hashes.to_vec(),
            keep: keep.to_vec(),
        };
        let answer = ops
            .commit(install, &request)
            .await
            .map_err(|e| Error::Unavailable(format!("the chart's git server: {e}; retried")))?;
        match answer {
            CommitResult::Committed => {}
            CommitResult::Unauthorized => return Err(install_refused(install)),
            CommitResult::Absent => {
                return Err(Error::FailedPrecondition(format!(
                    "the chart's git server has no repository {path} to commit the logins of"
                )));
            }
            CommitResult::NotHeld { user } => {
                return Err(Error::FailedPrecondition(format!(
                    "the chart's git server does not hold login {user} of repository {path}, \
                     which this create's Secret names: its logins were revoked meanwhile \
                     (docs/runbooks/home-server.md)"
                )));
            }
            CommitResult::Forbidden | CommitResult::BadRequest { .. } => {
                return Err(Error::FailedPrecondition(format!(
                    "the chart's git server refused the commit of {path}: {answer:?}"
                )));
            }
            CommitResult::Failed { why } => {
                return Err(Error::Unavailable(format!(
                    "the chart's git server failed committing {path}: {why}; retried"
                )));
            }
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
    supervisor: &'a Arc<Supervisor>,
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

    /// The login Secret `name` created with `login`, or with none a dry run
    /// of that create (the probe, with no data): the same annotations and
    /// labels either way, so the admission policy on the node plugin's
    /// Secrets (deploy/csi/home-admission.yaml) judges the probe as it
    /// judges the create ([`secret_write`]).
    async fn put_secret(&self, name: &str, login: Option<&Login>) -> Result<Made, Error> {
        let namespace = self.namespace()?;
        let repository = server_repos(&self.params()?.identity)
            .first()
            .map(|repo| repo.path().to_string())
            .unwrap_or_default();
        let (data, dry_run) = secret_write(login);
        let kube = Kube::in_cluster().map_err(|e| Error::Unavailable(e.to_string()))?;
        kube.create_secret(
            namespace,
            name,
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

    async fn commit(
        &self,
        install: &Login,
        request: &CommitRequest,
    ) -> Result<CommitResult, Unreached> {
        self.admin()?.commit(install, request).await
    }

    async fn revoke(
        &self,
        install: &Login,
        request: &RevokeRequest,
    ) -> Result<RevokeResult, Unreached> {
        self.admin()?.revoke(install, request).await
    }

    async fn secret_exists(&self, pv: &str) -> Result<bool, Error> {
        let exists = self.put_secret(&secret_name(pv), None).await? == Made::AlreadyExists;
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
        let made = self
            .put_secret(&secret_name(pv), Some(&logins.writer))
            .await?;
        if made == Made::Created {
            eprintln!(
                "volume {}: Secret {} made, its create's last write",
                self.handle,
                secret_name(pv)
            );
        }
        Ok(made)
    }

    async fn create_producer_secret(&self, pv: &str, logins: &VolumeLogins) -> Result<Made, Error> {
        let made = self
            .put_secret(&producer_secret_name(pv), Some(&logins.producer))
            .await?;
        if made == Made::Created {
            eprintln!(
                "volume {}: Secret {} made with the producer login",
                self.handle,
                producer_secret_name(pv)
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

/// A login Secret's write: with `login`, its data, created; with none, no
/// data and a dry run, the probe of whether the Secret exists. A write with
/// no login is never a real create, so no empty Secret is ever made.
fn secret_write(login: Option<&Login>) -> (BTreeMap<String, String>, bool) {
    match login {
        Some(login) => (login.to_secret().into_iter().collect(), false),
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
    /// The claim CreateVolume provisions, read once when the provisioner
    /// names it (`--extra-create-metadata`); `None` without the metadata. A
    /// claim that is gone, or whose uid the PV name does not end in (the
    /// claim was made again), is `FAILED_PRECONDITION`.
    async fn read_claim(&self, req: &CreateVolumeRequest) -> Result<Option<ClaimObject>, Error> {
        let (Some(name), Some(namespace)) = (
            req.parameters.get(PVC_NAME),
            req.parameters.get(PVC_NAMESPACE),
        ) else {
            return Ok(None);
        };
        let label = |what: &str, value: &str| {
            Label::parse(value).map_err(|_| {
                Error::InvalidArgument(format!("the claim's {what} {value:?} is not a valid label"))
            })
        };
        let (namespace, name) = (label("namespace", namespace)?, label("name", name)?);
        let claim = self.claims.claim(&namespace, &name).await?.ok_or_else(|| {
            Error::FailedPrecondition(format!(
                "claim {}/{} is gone: nothing to provision",
                namespace.as_str(),
                name.as_str()
            ))
        })?;
        if claim.uid.is_empty() || !req.name.ends_with(&claim.uid) {
            return Err(Error::FailedPrecondition(format!(
                "claim {}/{} has uid {:?}, and PV {} was named for another: the claim was made \
                 again",
                namespace.as_str(),
                name.as_str(),
                claim.uid,
                req.name
            )));
        }
        Ok(Some(claim))
    }

    /// The remote objects the class names (its home's and its mirrors'),
    /// each read afresh, its claim namespace judged by its
    /// `claimNamespaces` (the provisioner's `--extra-create-metadata`
    /// names it; without it, unknown and refused), and its config checked:
    /// nothing is written for good. A class that names none reads none.
    async fn check_remotes(
        &self,
        req: &CreateVolumeRequest,
        params: &VolumeParams,
    ) -> Result<(), Error> {
        let names = params.definitions();
        if names.is_empty() {
            return Ok(());
        }
        let namespace = req
            .parameters
            .get(PVC_NAMESPACE)
            .map(|ns| {
                Label::parse(ns).map_err(|_| {
                    Error::InvalidArgument(format!(
                        "the claim's namespace {ns:?} is not a valid label"
                    ))
                })
            })
            .transpose()?;
        let objects = self.supervisor.read_remotes(params).await?;
        for object in &objects {
            object.admits(namespace.as_ref())?;
        }
        self.supervisor.check_remotes(&objects)
    }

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
        let claim = self.read_claim(req).await?;
        if fork_class {
            let source = source.ok_or_else(|| Error::InvalidArgument(FORK_NEEDS_SOURCE.into()))?;
            if let Some(claim) = &claim
                && ClaimSettings::has_annotations(&claim.annotations)
            {
                return Err(claim_error(ClaimError::OnForkClaim {
                    of: source.to_owned(),
                }));
            }
            return self.create_fork(req, source).await;
        }
        let settings = match &claim {
            Some(claim) => {
                ClaimSettings::from_annotations(&claim.annotations).map_err(claim_error)?
            }
            None => {
                // Without the provisioner's metadata no claim is read, so
                // none of its annotations can be honoured: said on every
                // such create.
                eprintln!(
                    "volume {}: the provisioner passed no claim (its --extra-create-metadata is \
                     off), so the claim's annotations were not read: it records everything, \
                     with SQLite files as database groups (docs/csi.md)",
                    req.name
                );
                ClaimSettings::default()
            }
        };
        let live_patches = match &claim {
            Some(claim) => claim::live_patches(&claim.annotations).map_err(claim_error)?,
            None => false,
        };
        if live_patches && !is_server_class(&req.parameters) {
            return Err(Error::InvalidArgument(format!(
                "{}: live patches need the chart's git server (homeRemote: agentfs-server, or \
                 serverMirror: \"true\"), whose ref watch and producer logins carry them",
                claim::LIVE_PATCHES_ANNOTATION
            )));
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
        let mut params = VolumeParams::from_create(
            &req.name,
            &req.parameters,
            install.as_ref().map(|i| &i.1),
            settings,
        )
        .map_err(invalid)?;
        params.live_patches = live_patches;
        claim::check_size(&params.to_context()).map_err(claim_error)?;
        self.check_remotes(req, &params).await?;
        let handle = params.handle();
        let handle = handle.as_str();
        let capacity_bytes = capacity(req)?;
        if params.is_remote() {
            return self
                .create_on_home(
                    req,
                    &params,
                    capacity_bytes,
                    install.map(|i| i.0),
                    live_patches,
                )
                .await;
        }
        if let Some(class) = &params.base_class {
            return self
                .create_on_disk(req, &params, class, capacity_bytes, claim.as_ref())
                .await;
        }
        check_accessible(req, node_id)?;
        let claim = ClaimKind::Volume {
            name: params.name().clone(),
            settings: params.settings(),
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
        self.mirror_on_server(req, &params, install.map(|i| i.0), live_patches)
            .await?;
        self.supervisor.ensure(handle, &params).await?;
        records::store_claim(
            layout,
            handle,
            &ClaimRecord {
                v: CLAIM_RECORD_VERSION,
                capacity_bytes,
                claim,
            },
        )?;
        eprintln!(
            "created volume {handle} for claim {} on node {node_id} (agentfs volume {})",
            req.name,
            params.name(),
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
        live_patches: bool,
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
        create_on_server(&ops, &install, &params.identity, &req.name, live_patches).await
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
        live_patches: bool,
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
            VolumeHome::Node | VolumeHome::Disk => {
                return Err(Error::Internal(
                    "create_on_home of a class without a home remote".into(),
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
                self.mirror_on_server(req, params, install, live_patches)
                    .await?;
            }
            VolumeHome::Server(_) => {
                let install = install
                    .ok_or_else(|| Error::FailedPrecondition(NO_INSTALL_LOGIN.to_owned()))?;
                let ops = LiveServer {
                    supervisor: &self.supervisor,
                    handle: &handle,
                    params: Some(params),
                };
                create_on_server(&ops, &install, &params.identity, &req.name, live_patches).await?;
            }
        }
        let home = params
            .home()
            .remote()
            .map(|r| r.as_str().to_owned())
            .unwrap_or_default();
        eprintln!(
            "created volume {handle} for claim {} on its home {home} (agentfs volume {})",
            req.name,
            params.name(),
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

    /// CreateVolume of a class with `baseStorageClass`: the volume's own
    /// disk is claimed from that class for this node, and waited for. The
    /// volume itself is made on it at its first NodePublish, once a node has
    /// the disk mounted. Nothing is written on this node: the disk's claim is
    /// the create's record, so a repeated call finds it.
    async fn create_on_disk(
        &self,
        req: &CreateVolumeRequest,
        params: &VolumeParams,
        class: &str,
        capacity_bytes: i64,
        claim: Option<&ClaimObject>,
    ) -> Result<CreateVolumeResponse, Error> {
        let handle = params.handle();
        let bytes = u64::try_from(capacity_bytes)
            .ok()
            .filter(|bytes| *bytes > 0)
            .ok_or_else(|| {
                Error::InvalidArgument(
                    "a volume on a disk of its own needs the size its claim requests".into(),
                )
            })?;
        let served = claim.and_then(|claim| {
            Some(ClaimRef {
                namespace: req.parameters.get(PVC_NAMESPACE)?.clone(),
                name: req.parameters.get(PVC_NAME)?.clone(),
                uid: claim.uid.clone(),
            })
        });
        self.supervisor
            .config()
            .disks
            .make(&handle, class, bytes, served.as_ref())
            .await?;
        eprintln!(
            "claimed a disk of StorageClass {class} for volume {handle} of claim {} (agentfs \
             volume {})",
            req.name,
            params.name(),
        );
        Ok(CreateVolumeResponse {
            volume: Some(Volume {
                capacity_bytes,
                volume_id: handle,
                volume_context: params.to_context(),
                content_source: None,
                accessible_topology: vec![disk_topology()],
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
                 source's node (give its pod affinity to the source's pods), and {FORK_OF_REMOTE}, \
                 and {FORK_OF_DISK}"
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
            ClaimKind::Disk { .. } => {
                return Err(Error::InvalidArgument(FORK_OF_DISK.into()));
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
                v: CLAIM_RECORD_VERSION,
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
        // A claim record of a release with named profiles: its kind is read,
        // never its settings, so a volume of its own is kept without the
        // host start that would push it last.
        match records::load_old_kind(layout, handle)? {
            Some(records::OldClaim::Remote { home }) => {
                return self.keep_on_home(handle, &home).await;
            }
            Some(records::OldClaim::Volume) => {
                if let Some(published) = self.supervisor.in_use(handle).await {
                    return Err(in_use(handle, &published));
                }
                keep(layout, handle)?;
                eprintln!(
                    "kept volume {handle} at {} without a last push: its claim record is of a \
                     release with named profiles, whose settings this driver does not read; its \
                     history is in its state area, and a static PV with the six keys adopts it \
                     and pushes it (docs/runbooks/upgrading-the-csi-driver.md)",
                    layout.volume_dir(handle).display()
                );
                return Ok(());
            }
            None => {}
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
            ClaimKind::Disk { .. } => {
                if let Some(published) = self.supervisor.in_use(handle).await {
                    return Err(in_use(handle, &published));
                }
                eprintln!(
                    "kept volume {handle} on its disk: a deleted claim's disk stays, to be bound \
                     again or deleted by hand (docs/runbooks/disk-volumes.md)"
                );
                Ok(())
            }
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
    // it and the home is not asked. So it is for one on a disk of its own.
    let elsewhere = VolumeContext::parse(handle, &req.volume_context)
        .is_ok_and(|context| context.is_remote() || context.is_disk());
    if !elsewhere && records::load_claim(layout, handle)?.is_none() {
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
        // Nor does one that waits for a disk, which writes nothing here.
        if !is_fork_class(&req.parameters)
            && [
                crate::params::HOME_REMOTE,
                crate::params::BASE_STORAGE_CLASS,
            ]
            .iter()
            .any(|key| req.parameters.contains_key(*key))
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
        for login in [&logins.writer, &logins.producer] {
            let (data, dry_run) = super::secret_write(Some(login));
            assert!(!dry_run);
            assert_eq!(data, login.to_secret().into_iter().collect());
        }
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
        /// The producer Secret's create answered this.
        producer_made: Made,
        /// Each commit answered this.
        commit: Result<CommitResult, Unreached>,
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
                producer_made: Made::Created,
                commit: Ok(CommitResult::Committed),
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
        async fn commit(
            &self,
            _install: &Login,
            request: &CommitRequest,
        ) -> Result<CommitResult, Unreached> {
            let keep = if request.keep.is_empty() {
                String::new()
            } else {
                format!(" keep {:?}", request.keep)
            };
            self.call(format!(
                "commit {} {}{keep}",
                request.path,
                request.logins.len()
            ));
            self.commit.clone()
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
        async fn create_producer_secret(
            &self,
            pv: &str,
            logins: &VolumeLogins,
        ) -> Result<Made, Error> {
            self.call(format!("producer {pv} {}", logins.producer.username));
            Ok(self.producer_made)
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
            ("homeRemote".to_owned(), "agentfs-server".to_owned()),
            (crate::params::PVC_NAME.to_owned(), "data".to_owned()),
            (crate::params::PVC_NAMESPACE.to_owned(), "apps".to_owned()),
        ]);
        VolumeParams::from_create(
            pv,
            &parameters,
            Some(&InstallId::parse("east").unwrap()),
            Default::default(),
        )
        .unwrap()
        .identity
    }

    /// A server-homed create's calls, all of them: the start lock held
    /// from the probe to the commit of the two Secrets' logins, the
    /// producer's Secret made before the writer's.
    fn made(identity: &ClaimIdentity, pv: &str) -> Vec<String> {
        let id = identity.volume.id.0.hyphenated().to_string();
        vec![
            "lock".to_owned(),
            format!("probe {pv}"),
            format!("ensure east/{id}.git home"),
            format!("init {id}-writer.1"),
            format!("producer {pv} {id}-producer.1"),
            format!("secret {pv} {id}-writer.1"),
            format!("commit east/{id}.git 2"),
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
    /// plain follower: one plain repository, then its Secret and its
    /// commit, and no init, so its home stays where the class put it.
    #[tokio::test]
    async fn a_server_mirror_is_a_plain_follower() {
        let parameters = std::collections::HashMap::from([(
            crate::params::SERVER_MIRROR.to_owned(),
            "true".to_owned(),
        )]);
        let identity = VolumeParams::from_create(
            "pvc-1",
            &parameters,
            Some(&InstallId::parse("east").unwrap()),
            Default::default(),
        )
        .unwrap()
        .identity;
        let id = identity.volume.id.0.hyphenated().to_string();
        let fake = Fake::new(Ok(EnsureResult::Created));
        assert_eq!(
            create_on_server(&fake, &install(), &identity, "pvc-1", false).await,
            Ok(())
        );
        assert_eq!(
            fake.calls(),
            [
                "lock".to_owned(),
                "probe pvc-1".to_owned(),
                format!("ensure east/{id}.git plain"),
                format!("producer pvc-1 {id}-producer.1"),
                format!("secret pvc-1 {id}-writer.1"),
                format!("commit east/{id}.git 2"),
                "unlock".to_owned(),
            ]
        );
    }

    /// Each answer of the server maps to its CSI code: `created` and
    /// `exists` make the volume with the writer, then the Secret; another
    /// volume's repository or a refusal is never adopted; no answer is
    /// `UNAVAILABLE`.
    #[tokio::test]
    async fn ensure_results_map_to_csi_codes() {
        let identity = server_claim("pvc-1");
        let made = made(&identity, "pvc-1");
        for answer in [EnsureResult::Created, EnsureResult::Exists] {
            let fake = Fake::new(Ok(answer));
            assert_eq!(
                create_on_server(&fake, &install(), &identity, "pvc-1", false).await,
                Ok(())
            );
            assert_eq!(fake.calls(), made);
        }
        for answer in [
            EnsureResult::OtherVolume { held: "x".into() },
            EnsureResult::Unauthorized,
            EnsureResult::Forbidden,
            EnsureResult::BadRequest { why: "w".into() },
        ] {
            let fake = Fake::new(Ok(answer.clone()));
            let result = create_on_server(&fake, &install(), &identity, "pvc-1", false).await;
            assert!(
                matches!(result, Err(Error::FailedPrecondition(_))),
                "{answer:?}: {result:?}"
            );
            assert_eq!(fake.calls(), cut(&made, 3), "{answer:?}: never made");
        }
        for answer in [
            Err(Unreached("refused".into())),
            Ok(EnsureResult::Failed { why: "w".into() }),
        ] {
            let fake = Fake::new(answer);
            let result = create_on_server(&fake, &install(), &identity, "pvc-1", false).await;
            assert!(matches!(result, Err(Error::Unavailable(_))), "{result:?}");
            assert_eq!(fake.calls(), cut(&made, 3));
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
            create_on_server(&fake, &install(), &server_claim(pv), pv, false)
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
    /// is made (no login sent or made, no init); the server's logins are
    /// sealed, none removed, so the logins the Secret holds stay held.
    ///
    /// Mutation: go on past a found Secret.
    #[tokio::test]
    async fn a_finished_create_is_not_redone() {
        let identity = server_claim("pvc-1");
        let id = identity.volume.id.0.hyphenated().to_string();
        let mut fake = Fake::new(Ok(EnsureResult::Exists));
        fake.exists = true;
        assert_eq!(
            create_on_server(&fake, &install(), &identity, "pvc-1", false).await,
            Ok(())
        );
        assert_eq!(
            fake.calls(),
            [
                "lock".to_owned(),
                "probe pvc-1".to_owned(),
                format!("commit east/{id}.git 0"),
                "unlock".to_owned()
            ]
        );
    }

    /// A create whose init failed left the server holding its logins'
    /// hashes and no Secret: the retry makes new logins, and makes the
    /// Secret with them, then commits them.
    ///
    /// Mutation: reuse the first attempt's logins.
    #[tokio::test]
    async fn a_retry_after_a_failed_init_makes_new_logins() {
        let identity = server_claim("pvc-1");
        let fake = Fake::new(Ok(EnsureResult::Exists));
        *fake.init_failures.lock().unwrap() = 1;
        let failed = create_on_server(&fake, &install(), &identity, "pvc-1", false).await;
        assert!(
            matches!(failed, Err(Error::FailedPrecondition(_))),
            "{failed:?}"
        );
        let first = fake.calls();
        assert!(
            !first
                .iter()
                .any(|call| call.starts_with("secret") || call.starts_with("producer")),
            "no Secret after a failed init: {first:?}"
        );
        create_on_server(&fake, &install(), &identity, "pvc-1", false)
            .await
            .unwrap();
        let hashes = fake.hashes();
        assert_eq!(hashes.len(), 2, "{hashes:?}");
        assert_ne!(hashes[0], hashes[1], "the retry made new logins");
        let retry = &fake.calls()[first.len()..];
        assert_eq!(retry, made(&identity, "pvc-1"));
    }

    /// The Secret is the create's last write to the API: after every
    /// repository's ensure and the init, under the start lock, with the
    /// logins the server was given, then committed. One a racing create
    /// made first is that create's, whose logins the server holds: OK, and
    /// this create seals, committing none of its own.
    ///
    /// Mutation: create the Secret before the init, or commit this create's
    /// logins over a Secret another create made.
    #[tokio::test]
    async fn the_secret_is_the_last_write() {
        let identity = server_claim("pvc-1");
        let id = identity.volume.id.0.hyphenated().to_string();
        let fake = Fake::new(Ok(EnsureResult::Created));
        create_on_server(&fake, &install(), &identity, "pvc-1", false)
            .await
            .unwrap();
        assert_eq!(fake.calls(), made(&identity, "pvc-1"));
        let mut fake = Fake::new(Ok(EnsureResult::Created));
        fake.made = Made::AlreadyExists;
        let result = create_on_server(&fake, &install(), &identity, "pvc-1", false).await;
        assert_eq!(result, Ok(()));
        let calls = fake.calls();
        assert_eq!(calls[calls.len() - 2], format!("commit east/{id}.git 0"));
    }

    /// A producer Secret an earlier attempt made is kept, with its login:
    /// the create that makes the writer's Secret commits the writer alone,
    /// so the server removes no producer login.
    ///
    /// Mutation: commit this create's producer over another attempt's
    /// producer Secret, or leave out `keep` → red.
    #[tokio::test]
    async fn an_earlier_producer_secret_is_kept() {
        let identity = server_claim("pvc-1");
        let id = identity.volume.id.0.hyphenated().to_string();
        let mut fake = Fake::new(Ok(EnsureResult::Created));
        fake.producer_made = Made::AlreadyExists;
        assert_eq!(
            create_on_server(&fake, &install(), &identity, "pvc-1", false).await,
            Ok(())
        );
        let calls = fake.calls();
        assert_eq!(
            calls[calls.len() - 2],
            format!("commit east/{id}.git 1 keep [Producer]")
        );
    }

    /// Two node plugins' creates of one claim on the real admin service:
    /// one server, one Secret store that creates only what is absent and
    /// is never read.
    /// The Kubernetes API's Secrets in the driver's namespace, by name:
    /// created only when absent, never read by a create.
    type Store = std::sync::Mutex<std::collections::HashMap<String, Login>>;

    /// The logins `pv`'s two Secrets hold.
    fn secret_of(secrets: &Store, pv: &str) -> VolumeLogins {
        let secrets = secrets.lock().unwrap();
        VolumeLogins {
            writer: secrets.get(&secret_name(pv)).cloned().unwrap(),
            producer: secrets.get(&producer_secret_name(pv)).cloned().unwrap(),
        }
    }

    struct Node<'a> {
        admin: &'a crate::server_admin::Admin,
        install: Login,
        secrets: &'a Store,
        /// Waited on before the node's first request to the server.
        before_server: Option<Arc<tokio::sync::Notify>>,
        /// Notified after each ensure the server answered.
        ensured: Arc<tokio::sync::Notify>,
        /// Waited on before the node creates the producer Secret.
        before_producer: Option<Arc<tokio::sync::Notify>>,
        /// Notified once the node's producer Secret create was answered.
        after_producer: Option<Arc<tokio::sync::Notify>>,
        /// Waited on before the node creates the Secret.
        before_secret: Option<Arc<tokio::sync::Notify>>,
        /// Notified once the node's Secret create was answered.
        after_secret: Option<Arc<tokio::sync::Notify>>,
        /// Waited on before a commit naming logins (not a seal).
        before_commit: Option<Arc<tokio::sync::Notify>>,
        /// Notified after each commit the server answered.
        committed: Option<Arc<tokio::sync::Notify>>,
        asked: std::sync::Mutex<bool>,
    }

    impl<'a> Node<'a> {
        /// A node with no gates.
        fn plain(
            admin: &'a crate::server_admin::Admin,
            install: &Login,
            secrets: &'a Store,
        ) -> Self {
            Node {
                admin,
                install: install.clone(),
                secrets,
                before_server: None,
                ensured: Arc::new(tokio::sync::Notify::new()),
                before_producer: None,
                after_producer: None,
                before_secret: None,
                after_secret: None,
                before_commit: None,
                committed: None,
                asked: std::sync::Mutex::new(false),
            }
        }
    }

    impl Node<'_> {
        fn header(&self) -> String {
            use base64::Engine as _;
            format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD.encode(format!(
                    "{}:{}",
                    self.install.username, self.install.password
                ))
            )
        }

        /// The Secret `name` created with `login`, unless it exists.
        fn put(&self, name: &str, login: &Login) -> Made {
            let mut secrets = self.secrets.lock().unwrap();
            if secrets.contains_key(name) {
                Made::AlreadyExists
            } else {
                secrets.insert(name.to_owned(), login.clone());
                Made::Created
            }
        }

        async fn first_request(&self) {
            let asked = std::mem::replace(&mut *self.asked.lock().unwrap(), true);
            if !asked && let Some(gate) = &self.before_server {
                gate.notified().await;
            }
        }
    }

    /// Whether `login`'s hash is held for `path` on the server.
    fn held(admin: &crate::server_admin::Admin, path: &ServerPath, login: &Login) -> bool {
        let kind = login.user().unwrap().kind;
        let line = format!(
            "{}:{}",
            login.username,
            crate::server_home::LoginHash::of(login).as_str()
        );
        std::fs::read_to_string(admin.root().login_file(path, kind))
            .unwrap_or_default()
            .lines()
            .any(|held| held == line)
    }

    /// Every user held for `path`, writers first.
    fn users(admin: &crate::server_admin::Admin, path: &ServerPath) -> Vec<String> {
        use agentfs_contracts::identity::LoginKind;
        [LoginKind::Writer, LoginKind::Producer]
            .into_iter()
            .flat_map(|kind| {
                std::fs::read_to_string(admin.root().login_file(path, kind))
                    .unwrap_or_default()
                    .lines()
                    .filter_map(|line| line.split_once(':').map(|(user, _)| user.to_owned()))
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    #[tonic::async_trait]
    impl ServerOps for Node<'_> {
        type Start = ();

        async fn hold_start(&self) {}
        async fn ensure(
            &self,
            _install: &Login,
            request: &EnsureRequest,
        ) -> Result<EnsureResult, Unreached> {
            self.first_request().await;
            let body = serde_json::to_vec(request).unwrap();
            let answer = self.admin.ensure(Some(&self.header()), &body);
            self.ensured.notify_one();
            Ok(answer)
        }
        async fn commit(
            &self,
            _install: &Login,
            request: &CommitRequest,
        ) -> Result<CommitResult, Unreached> {
            if !request.logins.is_empty()
                && let Some(gate) = &self.before_commit
            {
                gate.notified().await;
            }
            let body = serde_json::to_vec(request).unwrap();
            let answer = self.admin.commit(Some(&self.header()), &body);
            if let Some(done) = &self.committed {
                done.notify_one();
            }
            Ok(answer)
        }
        async fn revoke(
            &self,
            _install: &Login,
            request: &RevokeRequest,
        ) -> Result<RevokeResult, Unreached> {
            self.first_request().await;
            let body = serde_json::to_vec(request).unwrap();
            Ok(self.admin.revoke(Some(&self.header()), &body))
        }
        async fn secret_exists(&self, pv: &str) -> Result<bool, Error> {
            Ok(self.secrets.lock().unwrap().contains_key(&secret_name(pv)))
        }
        async fn create_secret(&self, pv: &str, logins: &VolumeLogins) -> Result<Made, Error> {
            if let Some(gate) = &self.before_secret {
                gate.notified().await;
            }
            let made = self.put(&secret_name(pv), &logins.writer);
            if let Some(done) = &self.after_secret {
                done.notify_one();
            }
            Ok(made)
        }
        async fn create_producer_secret(
            &self,
            pv: &str,
            logins: &VolumeLogins,
        ) -> Result<Made, Error> {
            if let Some(gate) = &self.before_producer {
                gate.notified().await;
            }
            let made = self.put(&producer_secret_name(pv), &logins.producer);
            if let Some(done) = &self.after_producer {
                done.notify_one();
            }
            Ok(made)
        }
        /// The init reaches the home only with a writer login it holds.
        async fn init(
            &self,
            _start: &(),
            identity: &ClaimIdentity,
            writer: &Login,
        ) -> Result<VolumeId, Error> {
            let VolumeHome::Server(repo) = &identity.home else {
                panic!("{:?}", identity.home);
            };
            if !held(self.admin, repo.path(), writer) {
                return Err(Error::FailedPrecondition(
                    "the home refused the writer login".into(),
                ));
            }
            Ok(identity.volume.id)
        }
    }

    /// Two creates of one claim on two nodes at once (a claim rescheduled
    /// while a cancelled create still runs), in the order that once left
    /// the PV bound to logins the server did not hold: B ensures, A
    /// ensures, B creates the Secret, A finds it. The server holds the
    /// logins the Secret names, and once the create that made the Secret
    /// has finished, only them; A's retry answers OK.
    ///
    /// Mutation: revoke a repository's logins before an ensure, let ensure
    /// replace a held login, never prune a create's leftovers, or give up
    /// on a generation the server holds for another login.
    #[tokio::test]
    async fn two_creates_of_one_claim_leave_the_secrets_logins_on_the_server() {
        let dir = tempfile::tempdir().unwrap();
        let admin = crate::server_admin::Admin::open(
            crate::server_admin::ServerRoot(dir.path().to_path_buf()),
            std::path::PathBuf::from("git"),
            agentfs_os::durable::Durable::at(dir.path()),
        )
        .unwrap();
        let install = admin
            .install_add(&InstallId::parse("east").unwrap())
            .unwrap();
        let identity = server_claim("pvc-1");
        let VolumeHome::Server(repo) = &identity.home else {
            panic!("{:?}", identity.home);
        };
        let path = repo.path().clone();
        let secrets = std::sync::Mutex::new(std::collections::HashMap::new());
        let b_ensured = Arc::new(tokio::sync::Notify::new());
        let a_ensured = Arc::new(tokio::sync::Notify::new());
        let b_done = Arc::new(tokio::sync::Notify::new());
        let a = Node {
            before_server: Some(b_ensured.clone()),
            ensured: a_ensured.clone(),
            before_secret: Some(b_done.clone()),
            ..Node::plain(&admin, &install, &secrets)
        };
        let b = Node {
            ensured: b_ensured,
            before_secret: Some(a_ensured),
            ..Node::plain(&admin, &install, &secrets)
        };
        let (first_a, first_b) = bounded(async {
            tokio::join!(
                create_on_server(&a, &install, &identity, "pvc-1", false),
                async {
                    let made = create_on_server(&b, &install, &identity, "pvc-1", false).await;
                    b_done.notify_one();
                    made
                }
            )
        })
        .await;
        assert_eq!(first_b, Ok(()), "B made the Secret");
        assert_eq!(
            first_a,
            Ok(()),
            "A passed over B's generation, found B's Secret and sealed"
        );
        // A's retry (csi-provisioner's).
        let retry = Node {
            before_secret: None,
            ..a
        };
        assert_eq!(
            create_on_server(&retry, &install, &identity, "pvc-1", false).await,
            Ok(())
        );
        let secret = secret_of(&secrets, "pvc-1");
        for login in [&secret.writer, &secret.producer] {
            assert!(
                held(&admin, &path, login),
                "the server holds the Secret's {}: {:?}",
                login.username,
                users(&admin, &path)
            );
        }
        assert_eq!(
            users(&admin, &path),
            [
                secret.writer.username.clone(),
                secret.producer.username.clone()
            ],
            "and only them"
        );
    }

    /// `creates` run to their end, or a panic naming a gate that waited on
    /// a step that never came (a create that ended early under a mutation).
    async fn bounded<F: std::future::Future>(creates: F) -> F::Output {
        tokio::time::timeout(std::time::Duration::from_secs(30), creates)
            .await
            .expect("every create ended: a gate waited on a step that never came")
    }

    /// A real admin service on a new claim, with install `east`'s login.
    fn server() -> (tempfile::TempDir, crate::server_admin::Admin, Login) {
        let dir = tempfile::tempdir().unwrap();
        let admin = crate::server_admin::Admin::open(
            crate::server_admin::ServerRoot(dir.path().to_path_buf()),
            std::path::PathBuf::from("git"),
            agentfs_os::durable::Durable::at(dir.path()),
        )
        .unwrap();
        let install = admin
            .install_add(&InstallId::parse("east").unwrap())
            .unwrap();
        (dir, admin, install)
    }

    /// The repository `identity` is homed in on the server.
    fn home_path(identity: &ClaimIdentity) -> ServerPath {
        let VolumeHome::Server(repo) = &identity.home else {
            panic!("{:?}", identity.home);
        };
        repo.path().clone()
    }

    /// The server holds the logins `pv`'s Secret names, and only them.
    fn only_the_secrets(
        admin: &crate::server_admin::Admin,
        path: &ServerPath,
        secrets: &Store,
        pv: &str,
    ) {
        let secret = secret_of(secrets, pv);
        for login in [&secret.writer, &secret.producer] {
            assert!(
                held(admin, path, login),
                "the server holds the Secret's {}: {:?}",
                login.username,
                users(admin, path)
            );
        }
        assert_eq!(
            users(admin, path),
            [
                secret.writer.username.clone(),
                secret.producer.username.clone()
            ],
            "and only them"
        );
    }

    /// The other order of two creates of one claim: B creates the Secret,
    /// A finds it and seals before B's commit. B's commit still removes A's
    /// logins, which no Secret names: a seal blocks further ensures but
    /// leaves the prune to the create that made the Secret.
    ///
    /// Mutation: let a seal mark the logins pruned (B's commit then removes
    /// nothing) → red.
    #[tokio::test]
    async fn a_seal_before_the_secrets_commit_leaves_only_the_secrets_logins() {
        let (_dir, admin, install) = server();
        let identity = server_claim("pvc-1");
        let path = home_path(&identity);
        let secrets = std::sync::Mutex::new(std::collections::HashMap::new());
        let b_ensured = Arc::new(tokio::sync::Notify::new());
        let a_ensured = Arc::new(tokio::sync::Notify::new());
        let b_secret = Arc::new(tokio::sync::Notify::new());
        let a_sealed = Arc::new(tokio::sync::Notify::new());
        let a = Node {
            before_server: Some(b_ensured.clone()),
            ensured: a_ensured.clone(),
            before_secret: Some(b_secret.clone()),
            committed: Some(a_sealed.clone()),
            ..Node::plain(&admin, &install, &secrets)
        };
        let b = Node {
            ensured: b_ensured,
            before_secret: Some(a_ensured),
            after_secret: Some(b_secret),
            before_commit: Some(a_sealed),
            ..Node::plain(&admin, &install, &secrets)
        };
        let (made_a, made_b) = bounded(async {
            tokio::join!(
                create_on_server(&a, &install, &identity, "pvc-1", false),
                create_on_server(&b, &install, &identity, "pvc-1", false)
            )
        })
        .await;
        assert_eq!(made_b, Ok(()), "B made the Secret");
        assert_eq!(made_a, Ok(()), "A found it and sealed");
        let secret = secret_of(&secrets, "pvc-1");
        assert!(secret.writer.username.ends_with("-writer.1"), "B's");
        only_the_secrets(&admin, &path, &secrets, "pvc-1");
    }

    /// A create that stopped before its Secret left logins of generation 1
    /// on the server: the next create passes over that generation, makes
    /// the Secret with generation 2 and its commit removes the stopped
    /// create's.
    ///
    /// Mutation: give up on a generation the server holds for another
    /// login, or never prune → red.
    #[tokio::test]
    async fn a_stopped_creates_logins_are_passed_over_and_removed() {
        let (_dir, admin, install) = server();
        let identity = server_claim("pvc-1");
        let path = home_path(&identity);
        let secrets = std::sync::Mutex::new(std::collections::HashMap::new());
        let stopped = Node::plain(&admin, &install, &secrets);
        let logins = VolumeLogins::generate_at(identity.volume.id, 1).unwrap();
        let hashes = logins.hashes().unwrap();
        let repos = server_repos(&identity);
        assert!(matches!(
            ensure_repos(&stopped, &install, &identity, &repos, &hashes, false).await,
            Ok(Ensured::Held)
        ));
        let node = Node::plain(&admin, &install, &secrets);
        assert_eq!(
            create_on_server(&node, &install, &identity, "pvc-1", false).await,
            Ok(())
        );
        let secret = secret_of(&secrets, "pvc-1");
        assert!(secret.writer.username.ends_with("-writer.2"), "{secret:?}");
        only_the_secrets(&admin, &path, &secrets, "pvc-1");
    }

    /// A create that stopped after its producer Secret and before the
    /// writer's: the next create finds the producer Secret made, makes the
    /// writer's with its own generation, and commits the writer alone. The
    /// server then holds both Secrets' logins: the producer Secret's login
    /// pushes, whoever made it.
    ///
    /// Mutation: commit both kinds whatever the producer Secret's answer,
    /// or prune every kind at the server → red.
    #[tokio::test]
    async fn a_stopped_creates_producer_secret_keeps_its_login() {
        let (_dir, admin, install) = server();
        let identity = server_claim("pvc-1");
        let path = home_path(&identity);
        let secrets = Store::default();
        let stopped = Node::plain(&admin, &install, &secrets);
        let logins = VolumeLogins::generate_at(identity.volume.id, 1).unwrap();
        let hashes = logins.hashes().unwrap();
        let repos = server_repos(&identity);
        assert!(matches!(
            ensure_repos(&stopped, &install, &identity, &repos, &hashes, false).await,
            Ok(Ensured::Held)
        ));
        assert_eq!(
            stopped.create_producer_secret("pvc-1", &logins).await,
            Ok(Made::Created)
        );
        let node = Node::plain(&admin, &install, &secrets);
        assert_eq!(
            create_on_server(&node, &install, &identity, "pvc-1", false).await,
            Ok(())
        );
        let secret = secret_of(&secrets, "pvc-1");
        assert!(secret.writer.username.ends_with("-writer.2"), "{secret:?}");
        assert_eq!(secret.producer, logins.producer, "the earlier attempt's");
        for login in [&secret.writer, &secret.producer] {
            assert!(
                held(&admin, &path, login),
                "the server holds {}: {:?}",
                login.username,
                users(&admin, &path)
            );
        }
        assert!(
            !users(&admin, &path).contains(&logins.writer.username),
            "the stopped create's writer is removed: {:?}",
            users(&admin, &path)
        );
    }

    /// The split race: two creates of one claim, A's producer Secret made
    /// first, B's writer Secret made first. B's commit names its writer
    /// alone and keeps every producer (B found A's producer Secret), so A's
    /// producer login, the one the producer Secret holds, stays; A then
    /// finds B's writer Secret and seals. The server holds both Secrets'
    /// logins; A's writer is removed, and B's producer login, which no
    /// Secret holds, is the accepted orphan a rotation clears.
    ///
    /// Mutation: commit B's producer too, or drop `keep` at the server, or
    /// let A's seal remove anything → red.
    #[tokio::test]
    async fn a_split_race_keeps_each_secrets_login() {
        let (_dir, admin, install) = server();
        let identity = server_claim("pvc-1");
        let path = home_path(&identity);
        let secrets = Store::default();
        let a_ensured = Arc::new(tokio::sync::Notify::new());
        let a_producer = Arc::new(tokio::sync::Notify::new());
        let b_committed = Arc::new(tokio::sync::Notify::new());
        let a = Node {
            ensured: a_ensured.clone(),
            after_producer: Some(a_producer.clone()),
            before_secret: Some(b_committed.clone()),
            ..Node::plain(&admin, &install, &secrets)
        };
        let b = Node {
            before_server: Some(a_ensured),
            before_producer: Some(a_producer),
            committed: Some(b_committed),
            ..Node::plain(&admin, &install, &secrets)
        };
        let (made_a, made_b) = bounded(async {
            tokio::join!(
                create_on_server(&a, &install, &identity, "pvc-1", false),
                create_on_server(&b, &install, &identity, "pvc-1", false)
            )
        })
        .await;
        assert_eq!(made_b, Ok(()), "B made the writer's Secret and committed");
        assert_eq!(made_a, Ok(()), "A found it and sealed");
        let secret = secret_of(&secrets, "pvc-1");
        assert!(secret.producer.username.ends_with("-producer.1"), "A's");
        assert!(secret.writer.username.ends_with("-writer.2"), "B's");
        for login in [&secret.writer, &secret.producer] {
            assert!(
                held(&admin, &path, login),
                "the server holds the Secrets' {}: {:?}",
                login.username,
                users(&admin, &path)
            );
        }
        let id = identity.volume.id.0.hyphenated().to_string();
        assert_eq!(
            users(&admin, &path),
            [
                secret.writer.username.clone(),
                format!("{id}-producer.1"),
                format!("{id}-producer.2"),
            ],
            "A's writer removed; B's producer the orphan"
        );
    }

    /// Logins the server holds committed without this create's: OK while
    /// their Secret exists (a create that finished after this one's probe),
    /// `FAILED_PRECONDITION` once it is gone, since no password is kept
    /// anywhere else.
    ///
    /// Mutation: answer OK whatever the Secret → red.
    #[tokio::test]
    async fn committed_logins_answer_by_their_secret() {
        let (_dir, admin, install) = server();
        let identity = server_claim("pvc-1");
        let path = home_path(&identity);
        let secrets = std::sync::Mutex::new(std::collections::HashMap::new());
        let b_done = Arc::new(tokio::sync::Notify::new());
        let a = Node {
            before_server: Some(b_done.clone()),
            ..Node::plain(&admin, &install, &secrets)
        };
        let b = Node::plain(&admin, &install, &secrets);
        let (made_a, made_b) = bounded(async {
            tokio::join!(
                create_on_server(&a, &install, &identity, "pvc-1", false),
                async {
                    let made = create_on_server(&b, &install, &identity, "pvc-1", false).await;
                    b_done.notify_one();
                    made
                }
            )
        })
        .await;
        assert_eq!(made_b, Ok(()));
        assert_eq!(
            made_a,
            Ok(()),
            "A's probe missed B's Secret; its ensure found it"
        );
        only_the_secrets(&admin, &path, &secrets, "pvc-1");
        secrets.lock().unwrap().clear();
        let c = Node::plain(&admin, &install, &secrets);
        let made_c = create_on_server(&c, &install, &identity, "pvc-1", false).await;
        assert!(
            matches!(&made_c, Err(Error::FailedPrecondition(why)) if why.contains("is gone")),
            "{made_c:?}"
        );
    }

    /// Each commit answer maps to its CSI code: a repository or login the
    /// server lost, or a refusal, is `FAILED_PRECONDITION`; no answer or a
    /// fault on the server's side is `UNAVAILABLE`, retried.
    #[tokio::test]
    async fn commit_results_map_to_csi_codes() {
        let identity = server_claim("pvc-1");
        for (answer, precondition) in [
            (Ok(CommitResult::Absent), true),
            (Ok(CommitResult::NotHeld { user: "u".into() }), true),
            (Ok(CommitResult::Forbidden), true),
            (Ok(CommitResult::BadRequest { why: "w".into() }), true),
            (Ok(CommitResult::Unauthorized), true),
            (Ok(CommitResult::Failed { why: "w".into() }), false),
            (Err(Unreached("refused".into())), false),
        ] {
            let mut fake = Fake::new(Ok(EnsureResult::Created));
            fake.commit = answer.clone();
            let result = create_on_server(&fake, &install(), &identity, "pvc-1", false).await;
            if precondition {
                assert!(
                    matches!(result, Err(Error::FailedPrecondition(_))),
                    "{answer:?}: {result:?}"
                );
            } else {
                assert!(
                    matches!(result, Err(Error::Unavailable(_))),
                    "{answer:?}: {result:?}"
                );
            }
        }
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
