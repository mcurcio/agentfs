//! The CSI Node service (docs/csi.md): validates the calls, resolves the
//! claim, and hands them to the [`Supervisor`]. There is no stage step:
//! NodePublish opens the pod's view at the kubelet's target on the volume's
//! host. NodeGetInfo reports this node's topology
//! ([`crate::identity::TOPOLOGY_KEY`]) and the plugin's
//! ([`crate::identity::PLUGIN_TOPOLOGY_KEY`]) and, where volumes may have
//! disks of their own, theirs ([`crate::identity::DISK_TOPOLOGY_KEY`]), which
//! the kubelet puts on the node as labels and the PVs' node affinity matches.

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

use crate::claim::{ClaimError, ClaimSettings, check_size};
use crate::controller::{claim_error, inspect, recording_format};
use crate::error::Error;
use crate::layout::{Layout, validate_handle};
use agentfs_contracts::identity::{IDENTITY_KEY, IdentityError, LoginKind};
use agentfs_contracts::volume::VolumeHome;

use crate::params::{ParamError, VolumeContext, VolumeParams, is_ephemeral, pod_context};
use crate::records::{self, CLAIM_RECORD_VERSION, ClaimKind, ClaimRecord, ClaimState};
use crate::server_home::Login;
use crate::supervisor::{Supervisor, ViewSpec};
use crate::volume::check_capability;

/// What an inline ephemeral volume is told.
pub const EPHEMERAL_REFUSED: &str = "inline ephemeral volumes are not supported \
    (volumeLifecycleModes: Persistent): use a PersistentVolumeClaim of an agentfs StorageClass";

#[derive(Debug, Clone)]
pub struct NodeService {
    supervisor: Arc<Supervisor>,
}

/// The volume's claim record on this node, of this release. One that does not
/// read is none here: [`NodeService::resolve`] refuses the volume by it.
fn record_held(layout: &Layout, volume: &str) -> Option<ClaimRecord> {
    match records::load_claim_state(layout, volume) {
        Ok(ClaimState::Current(record)) => Some(record),
        _ => None,
    }
}

/// Said once the record of the volume holds the new rules.
fn say_changed(volume: &str) {
    eprintln!("volume {volume}: its claim's rules changed; this start takes them");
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

/// What a NodePublish's volume context names.
enum NodeClaim {
    /// The six keys: a claim's volume.
    Claim(Box<VolumeParams>),
    /// A fork claim's context, or one naming no volume at all: the claim
    /// record decides.
    None,
}

impl NodeClaim {
    fn params(&self) -> Option<&VolumeParams> {
        match self {
            Self::Claim(params) => Some(params),
            Self::None => None,
        }
    }
}

/// Where a volume's data lives, as its claim record or its PV's context
/// says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Base {
    /// This node, a fork claim's included.
    Node,
    Disk,
    Remote,
}

impl Base {
    fn of_record(claim: &ClaimKind) -> Self {
        match claim {
            ClaimKind::Volume { .. } | ClaimKind::Fork { .. } => Self::Node,
            ClaimKind::Remote { .. } => Self::Remote,
            ClaimKind::Disk { .. } => Self::Disk,
        }
    }

    fn of_params(params: &VolumeParams) -> Self {
        match params.home() {
            VolumeHome::Node => Self::Node,
            VolumeHome::Disk => Self::Disk,
            VolumeHome::Remote(_) | VolumeHome::Server(_) => Self::Remote,
        }
    }

    fn is(self) -> &'static str {
        match self {
            Self::Node => "not remote-backed",
            Self::Disk => "on a disk of its own",
            Self::Remote => "remote-backed",
        }
    }

    fn named(self) -> &'static str {
        match self {
            Self::Node => "a node-homed volume or a fork claim",
            Self::Disk => "its disk",
            Self::Remote => "a home",
        }
    }

    fn context_names(self) -> &'static str {
        match self {
            Self::Node => "names none",
            Self::Disk => "names a disk of its own",
            Self::Remote => "names a home",
        }
    }
}

/// The claim a volume context names. A context with `profile`, or whose
/// keys do not read ([`VolumeContext::parse`]: a missing one, a bad rule,
/// an identity whose volume id is not the handle), is `INVALID_ARGUMENT`.
fn claim(handle: &str, context: &HashMap<String, String>) -> Result<NodeClaim, Error> {
    match VolumeContext::parse(handle, context) {
        Ok(VolumeContext::Claim(params)) => Ok(NodeClaim::Claim(params)),
        Ok(VolumeContext::Fork { .. }) | Err(ParamError::Identity(IdentityError::Missing)) => {
            Ok(NodeClaim::None)
        }
        Err(e) => Err(Error::InvalidArgument(e.to_string())),
    }
}

impl NodeService {
    /// `claim` with what its annotations say now, and whether that changes
    /// what the volume last ran by: each annotation it carries wins over the
    /// PV's value, so an edit takes effect at this start (docs/csi.md,
    /// "Claim settings"). A fork claim runs by its source's rules, so its
    /// start brings its source's record up to date first.
    ///
    /// # Errors
    ///
    /// As [`Self::rules_at_start`].
    async fn as_claimed(&self, handle: &str, claim: NodeClaim) -> Result<(NodeClaim, bool), Error> {
        let layout = &self.supervisor.config().layout;
        let record = record_held(layout, handle).map(|record| record.claim);
        if let Some(ClaimKind::Fork { source }) = &record {
            self.source_as_claimed(source).await?;
            return Ok((claim, false));
        }
        let NodeClaim::Claim(mut params) = claim else {
            return Ok((claim, false));
        };
        let held = record.and_then(|claim| claim.settings().map(|s| s.claim.clone()));
        let said = params.claim.clone();
        params.claim = self
            .rules_at_start(handle, &said, held.as_ref(), |rules| {
                let mut edited = params.clone();
                edited.claim = rules.clone();
                check_size(&edited.to_context())
            })
            .await?;
        let changed = held.is_some_and(|held| held != params.claim);
        Ok((NodeClaim::Claim(params), changed))
    }

    /// The claim record of a fork claim's `source` with the rules its claim
    /// has now, written while no host serves it: whichever pod of the two
    /// starts first, the volume opens by them.
    async fn source_as_claimed(&self, source: &str) -> Result<(), Error> {
        let layout = &self.supervisor.config().layout;
        let record = record_held(layout, source);
        let Some(held) = record.and_then(|r| r.claim.settings().map(|s| s.claim.clone())) else {
            return Ok(());
        };
        let rules = self
            .rules_at_start(source, &held, Some(&held), |_| Ok(()))
            .await?;
        if rules == held {
            return Ok(());
        }
        let _start = self.supervisor.hold_start(source).await;
        if self.supervisor.serves(source) {
            return Err(Error::Unavailable(format!(
                "volume {source} is served on this node: its settings change only while it is not"
            )));
        }
        let Some(mut record) = record_held(layout, source) else {
            return Ok(());
        };
        if let Some(settings) = record.claim.settings_mut() {
            settings.claim = rules;
        }
        records::store_claim(layout, source, &record)?;
        say_changed(source);
        Ok(())
    }

    /// The rules a start of `handle` serves it by: `said` (its PV's, or its
    /// record's) under what its claim's annotations say now, once `fits`
    /// takes them. A volume this node serves already keeps the rules it
    /// `held`, since they are read when it opens: one a pod uses, a fork's
    /// among them, or one laid out for a pod that waits for it.
    ///
    /// # Errors
    ///
    /// `UNAVAILABLE` when the claim cannot be read now, so no start records
    /// by rules its claim no longer has; `INVALID_ARGUMENT` for an
    /// annotation CreateVolume would refuse, naming it and its line. Neither
    /// for a volume served already.
    async fn rules_at_start(
        &self,
        handle: &str,
        said: &ClaimSettings,
        held: Option<&ClaimSettings>,
        fits: impl FnOnce(&ClaimSettings) -> Result<(), ClaimError>,
    ) -> Result<ClaimSettings, Error> {
        let annotations = self.supervisor.config().claims.annotations_of(handle).await;
        let wanted = match &annotations {
            Ok(annotations) => said
                .with_annotations(annotations)
                .and_then(|rules| fits(&rules).map(|()| rules))
                .map_err(claim_error),
            Err(e) => Err(Error::Unavailable(format!(
                "volume {handle}: what its claim records: {e}"
            ))),
        };
        if let Some(held) = held
            && !matches!(&wanted, Ok(rules) if rules == held)
            && let Some(by) = self.supervisor.served_for(handle).await
        {
            eprintln!(
                "volume {handle}: {} and it is in use on this node ({by}): it keeps the rules it \
                 is served with until nothing uses it",
                match &wanted {
                    Err(Error::Unavailable(why)) => format!("{why};"),
                    _ => "its claim's rules changed,".to_owned(),
                },
            );
            return Ok(held.clone());
        }
        wanted
    }

    /// For a volume homed or mirrored on the chart's git server
    /// (`serverMirror`), the volume's writer login as the kubelet
    /// brought it from the Secret the PV names (`nodePublishSecretRef`),
    /// stored before the host starts: `FAILED_PRECONDITION` when it is
    /// missing, or its user is not the writer of this claim's volume id
    /// (another volume's Secret). The producer's login is never written on
    /// a node.
    fn store_server_login(
        &self,
        handle: &str,
        params: &VolumeParams,
        secrets: &HashMap<String, String>,
    ) -> Result<(), Error> {
        if !matches!(params.home(), VolumeHome::Server(_))
            && params.identity.server_mirror.is_none()
        {
            return Ok(());
        }
        let login = Login::from_secrets(secrets).ok_or_else(|| {
            Error::FailedPrecondition(format!(
                "volume {handle} is on the chart's git server, and NodePublish brought no login: \
                 its PV must name its own Secret agentfs-home-<pv> (nodePublishSecretRef, which \
                 the class's csi.storage.k8s.io/node-publish-secret-name sets)"
            ))
        })?;
        match login.user() {
            Ok(user) if user.volume == params.id() && user.kind == LoginKind::Writer => {}
            _ => {
                return Err(Error::FailedPrecondition(format!(
                    "volume {handle}'s login is {:?}, not a writer of volume {handle}: its PV \
                     names another volume's Secret",
                    login.username
                )));
            }
        }
        self.supervisor.store_login(handle, &login)
    }

    /// The view NodePublish opens: the claim's own volume, or a fork
    /// claim's fork in its source's, from its `csi.json`; a remote-backed
    /// volume's root (its identity names a home), its `csi.json` written so
    /// its host lays the cache out; or a static PV over a kept volume,
    /// adopted (its `csi.json` written) only over a tree volume of the
    /// identity's name and id.
    ///
    /// The claim record agrees with the PV's context: one missing, of an
    /// older release (named profiles), or with other settings is written
    /// again from the context while no host serves the volume (a node-homed
    /// volume ensured first), and `UNAVAILABLE` while one does. That is how
    /// a rebind to a static PV changes a volume's settings.
    async fn resolve(&self, handle: &str, claim: &NodeClaim) -> Result<(String, TreeRef), Error> {
        let params = claim.params();
        let config = self.supervisor.config();
        let layout = &config.layout;
        let found = inspect(layout, handle)?;
        if found == Found::Other {
            return Err(recording_format(layout, handle));
        }
        let state = records::load_claim_state(layout, handle)?;
        if let ClaimState::Current(record) = &state {
            // The claim record is this node's knowledge of the volume: a
            // context never turns a volume of one base into one of another.
            let recorded = Base::of_record(&record.claim);
            if let Some(asked) = params.map(Base::of_params)
                && asked != recorded
            {
                return Err(Error::FailedPrecondition(format!(
                    "volume {handle} is {} on node {}: its claim record names {}, and the PV's \
                     context {}",
                    recorded.is(),
                    config.node_id,
                    recorded.named(),
                    asked.context_names(),
                )));
            }
            match (&record.claim, params) {
                (ClaimKind::Fork { source }, _) => {
                    let key = ForkKey::parse(handle).map_err(|e| Error::Internal(e.to_string()))?;
                    return Ok((source.clone(), TreeRef::Fork(key)));
                }
                (
                    ClaimKind::Volume { settings, .. }
                    | ClaimKind::Remote { settings, .. }
                    | ClaimKind::Disk { settings, .. },
                    Some(p),
                ) if *settings != p.settings() => {}
                (
                    ClaimKind::Volume { .. } | ClaimKind::Remote { .. } | ClaimKind::Disk { .. },
                    _,
                ) => {
                    return Ok((handle.to_owned(), TreeRef::Root));
                }
            }
        }
        let Some(params) = params else {
            return match (state, &found) {
                (ClaimState::Old(_), _) => Err(records::load_claim(layout, handle)
                    .err()
                    .unwrap_or_else(|| Error::Internal("an old claim record".into()))),
                (_, Found::Volume(_)) => Err(Error::InvalidArgument(format!(
                    "volume {handle}: its volume context has no {IDENTITY_KEY} record, so names \
                     no claim"
                ))),
                _ => Err(Error::NotFound(format!(
                    "no volume {handle} on node {} under {}; the pod waits",
                    config.node_id,
                    layout.base.display()
                ))),
            };
        };
        if params.is_disk() {
            return self.resolve_disk(handle, params, &found).await;
        }
        if params.is_remote() {
            if matches!(found, Found::Volume(_)) {
                // A node-homed volume's state (a kept volume): never served
                // as a remote-backed cache.
                return Err(Error::FailedPrecondition(format!(
                    "volume {handle} is not remote-backed on node {}: a node-homed volume's \
                     state is here, and the PV's context names a home",
                    config.node_id
                )));
            }
            // Under the volume's start lock, so no host starts while its
            // record is rewritten.
            let _start = self.supervisor.hold_start(handle).await;
            if self.supervisor.serves(handle) {
                return Err(Error::Unavailable(format!(
                    "volume {handle} is served on this node: its settings change only while it \
                     is not"
                )));
            }
            let home = params.home().remote().ok_or_else(|| {
                Error::Internal(format!(
                    "volume {handle}: a remote-backed home names no remote"
                ))
            })?;
            // A cache made from one home is never served against another,
            // nor as another volume.
            let capacity_bytes = match records::load_claim_state(layout, handle)? {
                ClaimState::Current(ClaimRecord {
                    capacity_bytes,
                    claim: ClaimKind::Remote { home: held, id, .. },
                    ..
                }) => {
                    if held != home || id != params.id() {
                        return Err(Error::FailedPrecondition(format!(
                            "volume {handle} on node {} is a cache of volume {} on {held}, and \
                             the PV's context names volume {} on {home}",
                            config.node_id,
                            id.0.hyphenated(),
                            params.handle(),
                        )));
                    }
                    capacity_bytes
                }
                _ => 0,
            };
            let install = match params.home() {
                VolumeHome::Server(repo) => Some(repo.install().as_str().to_owned()),
                _ => None,
            };
            // A remote-backed volume: its claim record names its home, and
            // its host lays the cache out (or serves the one left here).
            records::store_claim(
                layout,
                handle,
                &ClaimRecord {
                    v: CLAIM_RECORD_VERSION,
                    capacity_bytes,
                    claim: ClaimKind::Remote {
                        name: params.name().clone(),
                        settings: params.settings(),
                        home,
                        id: params.id(),
                        install,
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
        if identity.name != *params.name() || identity.id != params.id() {
            return Err(Error::AlreadyExists(format!(
                "volume {handle} holds agentfs volume {} ({}), not {} ({})",
                identity.name,
                identity.id.0.hyphenated(),
                params.name(),
                params.handle()
            )));
        }
        let capacity_bytes = match &state {
            ClaimState::Current(record) => record.capacity_bytes,
            _ => 0,
        };
        self.supervisor.ensure(handle, params).await?;
        records::store_claim(
            layout,
            handle,
            &ClaimRecord {
                v: CLAIM_RECORD_VERSION,
                capacity_bytes,
                claim: ClaimKind::Volume {
                    name: params.name().clone(),
                    settings: params.settings(),
                },
            },
        )?;
        eprintln!(
            "adopted volume {handle} (agentfs volume {}) through its PV's context",
            params.name(),
        );
        Ok((handle.to_owned(), TreeRef::Root))
    }

    /// The claim record of a volume on a disk of its own, written from its
    /// PV's context: its host's start finds the disk, and makes the volume
    /// on it when none was ever made there.
    async fn resolve_disk(
        &self,
        handle: &str,
        params: &VolumeParams,
        found: &Found,
    ) -> Result<(String, TreeRef), Error> {
        let config = self.supervisor.config();
        if matches!(found, Found::Volume(_)) {
            return Err(Error::FailedPrecondition(format!(
                "volume {handle} has a disk of its own, and node {} holds a node-homed volume of \
                 that id",
                config.node_id
            )));
        }
        // Under the volume's start lock, so no host starts while its record
        // is rewritten.
        let _start = self.supervisor.hold_start(handle).await;
        if self.supervisor.serves(handle) {
            return Err(Error::Unavailable(format!(
                "volume {handle} is served on this node: its settings change only while it is not"
            )));
        }
        // What is known of the disk's mount outlives a change of settings.
        let (capacity_bytes, opened) = match records::load_claim_state(&config.layout, handle)? {
            ClaimState::Current(ClaimRecord {
                capacity_bytes,
                claim: ClaimKind::Disk { opened, .. },
                ..
            }) => (capacity_bytes, opened),
            _ => (0, None),
        };
        records::store_claim(
            &config.layout,
            handle,
            &ClaimRecord {
                v: CLAIM_RECORD_VERSION,
                capacity_bytes,
                claim: ClaimKind::Disk {
                    name: params.name().clone(),
                    settings: params.settings(),
                    id: params.id(),
                    opened,
                },
            },
        )?;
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
        let (claim, changed) = self
            .as_claimed(&handle, claim(&handle, &req.volume_context)?)
            .await?;
        if let Some(params) = claim.params() {
            self.store_server_login(&handle, params, &req.secrets)?;
        }
        let (volume, tree) = self.resolve(&handle, &claim).await?;
        if changed {
            say_changed(&handle);
        }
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
        let config = self.supervisor.config();
        let node_id = config.node_id.clone();
        Ok(Response::new(NodeGetInfoResponse {
            accessible_topology: Some(crate::controller::node_topology(
                &node_id,
                config.disks.offered(),
            )),
            node_id,
            max_volumes_per_node: 0,
        }))
    }
}
