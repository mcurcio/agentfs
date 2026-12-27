//! StorageClass and PersistentVolume parameters, and what the CO tells a
//! node about the pod (docs/csi.md).
//!
//! Where a volume's history is pushed, and with which login, is set only by
//! its StorageClass from the remote objects ([`crate::remotes`]), never by
//! a claim. A claim sets only what is
//! recorded, through its annotations ([`crate::claim`]).
//!
//! | Parameter | Meaning |
//! |---|---|
//! | `volumeName` | the agentfs volume name, a template over `{pvcNamespace}`, `{pvcName}` and `{pvName}` that must contain `{pvName}`; default [`DEFAULT_TEMPLATE`] (with the provisioner's `--extra-create-metadata`), else the PV name |
//! | `onDelete` | `retain` only: DeleteVolume keeps the volume |
//! | `fork` | `"true"`: a fork class ([`is_fork_class`], read by [`ForkClass`]); `"false"` or absent: an ordinary one |
//! | `homeRemote` | a remote-backed volume: the remote (its remote object) that is its home, or `agentfs-server`, the chart's git server (`VolumeHome::Server`); its claims are ReadWriteOncePod only |
//! | `baseStorageClass` | a volume on a disk of its own, claimed from this StorageClass (`VolumeHome::Disk`), which follows its pod between nodes; it takes no remote yet |
//! | `mirrors` | remotes the volume also pushes to, comma-separated; never the home, never `agentfs-server`; [`CLAIM_NAMESPACE`] for the remote named after the claim's namespace |
//! | `patchRemote` | where the patch queue reads: `none`, the home, a mirror ([`CLAIM_NAMESPACE`] included), or `agentfs-server` beside `serverMirror`; default the home, else `none` |
//! | `serverMirror` | `"true"`: a plain repository for the claim on the chart's git server, `<install>/<id>.git`, beside any home but the server, with its own logins; `"false"` or absent: none |
//!
//! [`CLAIM_NAMESPACE`], `{pvcNamespace}`, stands for the remote named after
//! the claim's namespace wherever `mirrors` or `patchRemote` names a remote,
//! so one class serves every namespace that has a remote object of its own.
//! CreateVolume resolves it from the provisioner's metadata and writes the
//! resolved name into the volume context: every later call reads a named
//! remote and never the namespace. The remote is then judged as any other
//! (`claimNamespaces` included), so a claim of namespace B never reaches
//! namespace A's remote through such a class. A namespace named `none` or
//! `agentfs-server` has no remote of its own: both names are reserved.
//!
//! `profile` is refused, naming the deleted key. `startFrom`,
//! `workloadMounts` and `onDelete: delete` are refused: they
//! are not built on tree volumes. A node-homed volume never moves
//! between nodes; a remote-backed one (`homeRemote`) moves with its pod. Keys under `csi.storage.k8s.io/` (the
//! provisioner's metadata) are read for the template and otherwise
//! ignored; any other key is refused.
//!
//! CreateVolume writes the volume context once, six keys: `identity`, the
//! claim's identity record ([`agentfs_contracts::identity`]), whose volume
//! id, `claim_id(<PV name>)`, is the CSI handle of every volume; `mirrors`
//! (sorted, comma-separated, empty for none); `patchRemote` (`none` or a
//! name); and the claim's `exclude`, `attributes` and `sqlite`. Every node
//! call and the attach step read it back through
//! [`VolumeParams::from_context`], its one parser; a static PV carries
//! every key, an empty one included.
//!
//! A fork class's claim is a keyed fork in its source claim's volume
//! ([`ForkClass`]): `landing` (`automatic`, the default, or `approval`,
//! which Trees refuses) and `link` (`linked` only). It takes everything
//! else from its source.

use std::collections::{BTreeMap, HashMap};

use agentfs_contracts::identity::{
    self, ClaimIdentity, IDENTITY_KEY, IDENTITY_VERSION, IdentityError, InstallId, Role,
    SERVER_REMOTE, ServerPath, ServerRepo, claim_id,
};
use agentfs_contracts::name::{Label, RemoteName, VolumeName};
use agentfs_contracts::pod::PodContext;
use agentfs_contracts::trees::{ForkSettings, Landing};
use agentfs_contracts::volume::{VolumeHome, VolumeId, VolumeIdentity};

use crate::claim::{
    self, ATTRIBUTES, ClaimError, ClaimSettings, EXCLUDE, LIVE_PATCHES, MIRRORS, PATCH_REMOTE,
    SQLITE, Source,
};
use crate::records::VolumeSettings;

/// The provisioner's metadata keys (`--extra-create-metadata`).
pub const PVC_NAME: &str = "csi.storage.k8s.io/pvc/name";
pub const PVC_NAMESPACE: &str = "csi.storage.k8s.io/pvc/namespace";
pub const PV_NAME: &str = "csi.storage.k8s.io/pv/name";

/// `podInfoOnMount` keys in NodePublish's volume context.
pub const POD_NAME: &str = "csi.storage.k8s.io/pod.name";
pub const POD_NAMESPACE: &str = "csi.storage.k8s.io/pod.namespace";
pub const POD_UID: &str = "csi.storage.k8s.io/pod.uid";
/// Set by the kubelet for inline (ephemeral) volumes, which are refused.
pub const EPHEMERAL: &str = "csi.storage.k8s.io/ephemeral";

/// The class parameter naming a remote-backed volume's home.
pub const HOME_REMOTE: &str = "homeRemote";
/// The class parameter naming the StorageClass a volume's own disk is
/// claimed from.
pub const BASE_STORAGE_CLASS: &str = "baseStorageClass";
/// The class parameter naming the remotes a volume mirrors.
pub const MIRRORS_PARAM: &str = "mirrors";
/// The class parameter naming the patch remote.
pub const PATCH_REMOTE_PARAM: &str = "patchRemote";
/// The remote named after the claim's namespace, in `mirrors` or
/// `patchRemote`: an element of exactly this text.
pub const CLAIM_NAMESPACE: &str = "{pvcNamespace}";
/// The deleted key: named profiles are gone.
pub const PROFILE: &str = "profile";
/// The value of `patchRemote` for none.
pub const NO_PATCH_REMOTE: &str = "none";

/// What a remote-backed claim of an access mode other than ReadWriteOncePod
/// is told.
pub const HOME_NEEDS_RWOP: &str = "a remote-backed volume (homeRemote) is used by one pod at a \
    time: its claims must be ReadWriteOncePod";

/// The prefix of keys the CO adds on its own.
const CO_PREFIX: &str = "csi.storage.k8s.io/";

/// Prefixes of the keys the CO adds to a volume context on its own.
const CO_CONTEXT_PREFIXES: [&str; 2] = [CO_PREFIX, "storage.kubernetes.io/"];

/// The default `volumeName` template when the provisioner passes the
/// claim's metadata: unique per PV, readable per claim.
pub const DEFAULT_TEMPLATE: &str = "{pvcNamespace}.{pvcName}.{pvName}";

/// What `onDelete: delete` is told.
pub const ON_DELETE_NOT_BUILT: &str = "onDelete: delete is not built on tree volumes: a deleted \
    claim's volume is kept, because no remote is sure to hold all of its history";
/// What `startFrom` is told.
pub const START_FROM_NOT_BUILT: &str = "startFrom is not built on tree volumes: a volume starts \
    empty; moving a node-homed volume between nodes is not built (docs/runbooks/moving.md); a \
    remote-backed class (homeRemote) makes volumes that move with their pod (docs/csi.md, \
    Remote-backed volumes)";
/// What `link: unlinked` and `remotes` are told.
pub const UNLINKED_NOT_BUILT: &str = "unlinked forks are not built";
/// What `workloadMounts` is told.
pub const WORKLOAD_MOUNTS_NOT_BUILT: &str = "workloadMounts is not built on tree volumes: tree \
    volumes record nested repositories as written, without the workload's mount points";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ParamError {
    /// Named profiles are deleted.
    #[error(
        "the {what} `profile` is deleted: named profiles are gone; a class names its remote \
         definitions (homeRemote, mirrors, patchRemote) and a claim sets what is recorded \
         (agentfs.mcurcio.github.io/ annotations); a PV made with a profile is rebound \
         (docs/runbooks/upgrading-the-csi-driver.md)"
    )]
    ProfileDeleted { what: &'static str },
    #[error(
        "unknown StorageClass parameter {0:?} (known: volumeName, onDelete, fork, homeRemote, \
         baseStorageClass, mirrors, patchRemote, serverMirror)"
    )]
    UnknownKey(String),
    #[error(
        "unknown volume attribute {0:?} (known: identity, mirrors, patchRemote, exclude, \
         attributes, sqlite)"
    )]
    UnknownAttribute(String),
    #[error("homeRemote {0:?} is not a valid remote name")]
    BadHomeRemote(String),
    #[error("mirrors: {0}")]
    BadMirrors(String),
    #[error("patchRemote: {0}")]
    BadPatchRemote(String),
    /// `baseStorageClass` that is no StorageClass name.
    #[error("baseStorageClass {0:?} is not the name of a StorageClass")]
    BadBaseClass(String),
    /// `baseStorageClass` beside a remote.
    #[error(
        "baseStorageClass gives the volume a disk of its own, and {0} beside it is not built: \
         such a volume has no remote yet"
    )]
    DiskWithRemote(&'static str),
    /// A server-homed create without the install it is made under.
    #[error(
        "homeRemote agentfs-server makes the volume under the install of the install login, \
         and CreateVolume was given none (its repository is <install>/<volume id>.git)"
    )]
    ServerWithoutInstall,
    /// `serverMirror` is `"true"` or `"false"`.
    #[error("serverMirror {0:?}: expected \"true\" or \"false\"")]
    BadServerMirror(String),
    /// A server mirror of a volume whose home is the server.
    #[error(
        "serverMirror: \"true\" mirrors a volume to the chart's git server, and homeRemote \
         agentfs-server already makes its home there"
    )]
    MirrorOfServerHome,
    /// `{pvcNamespace}` in `mirrors` or `patchRemote` with no claim
    /// namespace to resolve it.
    #[error(
        "{key} names {{pvcNamespace}}, the remote named after the claim's namespace, and the CO \
         did not provide the namespace (run csi-provisioner with --extra-create-metadata)"
    )]
    NoClaimNamespace { key: &'static str },
    /// `{pvcNamespace}` resolved to a name no remote of a namespace may
    /// carry: `none` (no patch remote) or `agentfs-server` (the chart's git
    /// server).
    #[error(
        "{key} names {{pvcNamespace}}, the remote named after the claim's namespace, and the \
         claim's namespace {namespace} has a reserved name ({why}): no namespace of that name \
         has a remote of its own; make the claim in another namespace, or on a class that \
         names its remotes (reserved-name, docs/runbooks/remote-objects.md)"
    )]
    ReservedClaimNamespace {
        key: &'static str,
        namespace: String,
        why: &'static str,
    },
    /// The volume context's identity record.
    #[error("{0}")]
    Identity(#[from] IdentityError),
    /// The claim's settings, or a context's.
    #[error("{0}")]
    Claim(#[from] ClaimError),
    #[error(
        "volumeName {template:?}: unknown placeholder {{{name}}} (known: pvcNamespace, pvcName, pvName)"
    )]
    UnknownPlaceholder { template: String, name: String },
    #[error(
        "volumeName {template:?} uses {{{name}}}, which the CO did not provide (run csi-provisioner with --extra-create-metadata)"
    )]
    MissingMetadata { template: String, name: String },
    #[error(
        "volumeName {template:?} gives {value:?}, which is not a valid agentfs volume name ([A-Za-z0-9][A-Za-z0-9._-]*, no '..', no .lock suffix)"
    )]
    BadVolumeName { template: String, value: String },
    /// Any class: volumeName must contain {pvName}.
    #[error(
        "volumeName {template:?} must contain {{pvName}}, so each claim is a volume of its own"
    )]
    NameNotUnique { template: String },
    #[error("{}", ON_DELETE_NOT_BUILT)]
    OnDeleteNotBuilt,
    #[error("onDelete {0:?} must be \"retain\"")]
    BadOnDelete(String),
    #[error("{}", START_FROM_NOT_BUILT)]
    StartFromNotBuilt,
    #[error("{}", WORKLOAD_MOUNTS_NOT_BUILT)]
    WorkloadMountsNotBuilt,
    #[error("fork {0:?} must be \"true\" or \"false\"")]
    BadFork(String),
    /// A fork class read as an ordinary one: [`ForkClass`] reads it.
    #[error("fork \"true\" makes a fork class, whose claims are forks of a dataSource claim")]
    ForkClass,
    #[error("{0} is a fork class's parameter (fork: \"true\"); an ordinary class has no source")]
    ForkOnly(&'static str),
    #[error("{}", UNLINKED_NOT_BUILT)]
    UnlinkedNotBuilt,
    #[error("landing {0:?} must be \"automatic\" or \"approval\"")]
    BadLanding(String),
    #[error("link {0:?} must be \"linked\" or \"unlinked\"")]
    BadLink(String),
    #[error("{0} is not a fork class's: a fork claim takes its source's")]
    NotForkKey(String),
    #[error("unknown fork class parameter {0:?} (known: fork, landing, link)")]
    UnknownForkKey(String),
    #[error("the pod's {what} {value:?} is not a valid label")]
    BadPod { what: &'static str, value: String },
}

/// A tree volume's settings, from CreateVolume's parameters and claim, or
/// a volume context (a static PV's included).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeParams {
    pub identity: ClaimIdentity,
    /// The remotes it mirrors, sorted, none twice.
    pub mirrors: Vec<RemoteName>,
    /// Where its patch queue reads; `None`: no patch remote.
    pub patch_remote: Option<RemoteName>,
    /// What it records.
    pub claim: ClaimSettings,
    /// CreateVolume's only: the remote `{pvcNamespace}` resolved to, the
    /// one named after the claim's namespace, so a refusal of it can say
    /// that the namespace has no remote of its own. `None` from a context,
    /// which names remotes only by name.
    pub namespace_remote: Option<RemoteName>,
    /// CreateVolume's only: the StorageClass the volume's own disk is
    /// claimed from ([`BASE_STORAGE_CLASS`]). `None` from a context: the
    /// disk's claim exists then, and is found by the volume's id.
    pub base_class: Option<String>,
    /// The claim's `live-patches` annotation, frozen at CreateVolume: each
    /// host start writes `agentfs.livePatches` into the volume's settings,
    /// so the host takes live patches only then (docs/patches.md, "Live
    /// patches").
    pub live_patches: bool,
}

/// The StorageClass parameter that mirrors a claim to the chart's git
/// server: a plain repository beside its home, with its own logins.
pub const SERVER_MIRROR: &str = "serverMirror";

/// Whether the class makes a repository on the chart's git server: its
/// `homeRemote` is the server, or it has `serverMirror: "true"`.
pub fn is_server_class(parameters: &HashMap<String, String>) -> bool {
    parameters
        .get(HOME_REMOTE)
        .is_some_and(|home| home == SERVER_REMOTE)
        || parameters.get(SERVER_MIRROR).is_some_and(|m| m == "true")
}

/// `onDelete`: only `retain` is built.
fn on_delete(value: &str) -> Result<(), ParamError> {
    match value {
        "retain" => Ok(()),
        "delete" => Err(ParamError::OnDeleteNotBuilt),
        other => Err(ParamError::BadOnDelete(other.to_owned())),
    }
}

/// A `mirrors` value: remote names, comma-separated, empty for none;
/// sorted. Refused: an empty element, a name twice, the home, and
/// `agentfs-server` (`serverMirror` mirrors to the chart's git server).
fn parse_mirrors(value: &str, home: &VolumeHome) -> Result<Vec<RemoteName>, ParamError> {
    if value.is_empty() {
        return Ok(Vec::new());
    }
    let mut mirrors = Vec::new();
    for part in value.split(',') {
        if part.is_empty() {
            return Err(ParamError::BadMirrors(format!(
                "{value:?} has an empty element: remote names, comma-separated, no spaces"
            )));
        }
        let name = RemoteName::parse(part)
            .map_err(|_| ParamError::BadMirrors(format!("{part:?} is not a valid remote name")))?;
        if part == SERVER_REMOTE {
            return Err(ParamError::BadMirrors(format!(
                "{SERVER_REMOTE} is the chart's git server: mirror to it with serverMirror: \"true\""
            )));
        }
        if home.remote().as_ref() == Some(&name) {
            return Err(ParamError::BadMirrors(format!(
                "{part} is the volume's home (homeRemote)"
            )));
        }
        if mirrors.contains(&name) {
            return Err(ParamError::BadMirrors(format!("{part} is named twice")));
        }
        mirrors.push(name);
    }
    mirrors.sort();
    Ok(mirrors)
}

/// A class's `mirrors` or `patchRemote` (`key`) with each element that is
/// exactly [`CLAIM_NAMESPACE`] replaced by the claim's `namespace`, the
/// provisioner's metadata; refused when it names it and there is none.
/// Everything else is left for the remote names' own checks.
fn with_namespace(
    value: &str,
    key: &'static str,
    namespace: Option<&str>,
) -> Result<String, ParamError> {
    if !value.split(',').any(|part| part == CLAIM_NAMESPACE) {
        return Ok(value.to_owned());
    }
    let namespace = namespace.ok_or(ParamError::NoClaimNamespace { key })?;
    let reserved = |why| {
        Err(ParamError::ReservedClaimNamespace {
            key,
            namespace: namespace.to_owned(),
            why,
        })
    };
    if namespace == NO_PATCH_REMOTE {
        return reserved("patchRemote: none means no patch remote");
    }
    if namespace == SERVER_REMOTE {
        return reserved("agentfs-server is the chart's git server");
    }
    Ok(value
        .split(',')
        .map(|part| {
            if part == CLAIM_NAMESPACE {
                namespace
            } else {
                part
            }
        })
        .collect::<Vec<_>>()
        .join(","))
}

/// A `patchRemote` value: `none`, the home's remote, a mirror, or
/// `agentfs-server` beside a server mirror (`server_mirror`). Absent: the
/// home's remote (`agentfs-server` included), else none.
fn parse_patch_remote(
    value: Option<&str>,
    home: &VolumeHome,
    mirrors: &[RemoteName],
    server_mirror: bool,
) -> Result<Option<RemoteName>, ParamError> {
    let Some(value) = value else {
        return Ok(home.remote());
    };
    if value == NO_PATCH_REMOTE {
        return Ok(None);
    }
    let name = RemoteName::parse(value)
        .map_err(|_| ParamError::BadPatchRemote(format!("{value:?} is not a valid remote name")))?;
    if home.remote().as_ref() == Some(&name)
        || mirrors.contains(&name)
        || (server_mirror && value == SERVER_REMOTE)
    {
        return Ok(Some(name));
    }
    Err(ParamError::BadPatchRemote(format!(
        "{value:?} is neither the volume's home nor one of its mirrors, nor {SERVER_REMOTE} \
         beside serverMirror: \"true\" (or \"none\")"
    )))
}

/// A volume on a disk of its own takes no remote: refuses the first key of
/// `asked` that is set.
fn no_remote_beside_a_disk<const N: usize>(
    asked: [(&'static str, bool); N],
) -> Result<(), ParamError> {
    match asked.into_iter().find(|(_, set)| *set) {
        Some((key, _)) => Err(ParamError::DiskWithRemote(key)),
        None => Ok(()),
    }
}

impl VolumeParams {
    /// From CreateVolume: `request_name` is the PV name the CO chose,
    /// `parameters` the StorageClass's (plus the provisioner's metadata),
    /// `install` the install login's, on the chart's git server, and
    /// `claim` the claim's settings, read from its annotations. The volume
    /// id is [`claim_id`]`(request_name)` for every class, so a retried
    /// create names the same volume and a claim made again a new one.
    pub fn from_create(
        request_name: &str,
        parameters: &HashMap<String, String>,
        install: Option<&InstallId>,
        claim: ClaimSettings,
    ) -> Result<Self, ParamError> {
        let mut template = None;
        let mut remote = None;
        let mut base_class = None;
        let mut mirror = false;
        let mut mirrors = None;
        let mut patch_remote = None;
        // Refusals in a fixed order, so a class with several gets the same
        // answer every time.
        let mut keys: Vec<&String> = parameters.keys().collect();
        keys.sort();
        for key in keys {
            let value = &parameters[key];
            match key.as_str() {
                PROFILE => {
                    return Err(ParamError::ProfileDeleted {
                        what: "StorageClass parameter",
                    });
                }
                "volumeName" => template = Some(value.clone()),
                "onDelete" => on_delete(value)?,
                "startFrom" => return Err(ParamError::StartFromNotBuilt),
                "workloadMounts" => return Err(ParamError::WorkloadMountsNotBuilt),
                HOME_REMOTE => remote = Some(remote_name(value)?),
                BASE_STORAGE_CLASS => base_class = Some(storage_class_name(value)?),
                MIRRORS_PARAM => mirrors = Some(value.as_str()),
                PATCH_REMOTE_PARAM => patch_remote = Some(value.as_str()),
                SERVER_MIRROR => {
                    mirror = match value.as_str() {
                        "true" => true,
                        "false" => false,
                        other => return Err(ParamError::BadServerMirror(other.to_owned())),
                    }
                }
                "fork" if value == "false" => {}
                "fork" if value == "true" => return Err(ParamError::ForkClass),
                "fork" => return Err(ParamError::BadFork(value.clone())),
                "landing" => return Err(ParamError::ForkOnly("landing")),
                "link" => return Err(ParamError::ForkOnly("link")),
                "remotes" => return Err(ParamError::ForkOnly("remotes")),
                k if k.starts_with(CO_PREFIX) => {}
                other => return Err(ParamError::UnknownKey(other.to_owned())),
            }
        }
        if base_class.is_some() {
            no_remote_beside_a_disk([
                (HOME_REMOTE, remote.is_some()),
                (MIRRORS_PARAM, mirrors.is_some_and(|m| !m.is_empty())),
                (
                    PATCH_REMOTE_PARAM,
                    patch_remote.is_some_and(|p| p != NO_PATCH_REMOTE),
                ),
                (SERVER_MIRROR, mirror),
            ])?;
        }
        let name = unique_volume_name(request_name, template, parameters)?;
        let id = claim_id(request_name);
        let home = match remote {
            None if base_class.is_some() => VolumeHome::Disk,
            None => VolumeHome::Node,
            Some(remote) if remote.as_str() == SERVER_REMOTE => {
                let install = install.ok_or(ParamError::ServerWithoutInstall)?;
                VolumeHome::Server(ServerRepo::new(
                    ServerPath::of(install.clone(), id),
                    Role::Home,
                ))
            }
            Some(remote) => VolumeHome::Remote(remote),
        };
        let server_mirror = match (mirror, &home) {
            (false, _) => None,
            (true, VolumeHome::Server(_)) => return Err(ParamError::MirrorOfServerHome),
            (true, VolumeHome::Node | VolumeHome::Disk | VolumeHome::Remote(_)) => {
                let install = install.ok_or(ParamError::ServerWithoutInstall)?;
                Some(ServerRepo::new(
                    ServerPath::of(install.clone(), id),
                    Role::Plain,
                ))
            }
        };
        let namespace = parameters.get(PVC_NAMESPACE).map(String::as_str);
        let names_namespace = |value: Option<&str>| {
            value.is_some_and(|v| v.split(',').any(|part| part == CLAIM_NAMESPACE))
        };
        let namespace_remote = if names_namespace(mirrors) || names_namespace(patch_remote) {
            namespace.and_then(|ns| RemoteName::parse(ns).ok())
        } else {
            None
        };
        let mirrors = with_namespace(mirrors.unwrap_or(""), MIRRORS_PARAM, namespace)?;
        let mirrors = parse_mirrors(&mirrors, &home)?;
        let patch_remote = patch_remote
            .map(|value| with_namespace(value, PATCH_REMOTE_PARAM, namespace))
            .transpose()?;
        let patch_remote = parse_patch_remote(
            patch_remote.as_deref(),
            &home,
            &mirrors,
            server_mirror.is_some(),
        )?;
        Ok(Self {
            identity: ClaimIdentity {
                version: IDENTITY_VERSION,
                volume: VolumeIdentity { name, id },
                home,
                server_mirror,
            },
            mirrors,
            patch_remote,
            claim,
            namespace_remote,
            base_class,
            live_patches: false,
        })
    }

    /// From a volume context, which CreateVolume wrote or an operator's
    /// static PV carries: the six keys, each required ([`ClaimError::MissingKey`]),
    /// and `livePatches` (`"true"` or `"false"`), optional, absent `false`,
    /// `identity` read by the identity's one parser against the CSI handle,
    /// the claim's texts checked as CreateVolume checks them, the whole
    /// within the CSI spec's 4 KiB. `profile` is refused, naming it. Keys
    /// under the CO's prefixes are ignored; any other key is refused, so a
    /// typo fails loudly.
    pub fn from_context(
        handle: &str,
        context: &HashMap<String, String>,
    ) -> Result<Self, ParamError> {
        if context.contains_key(PROFILE) {
            return Err(ParamError::ProfileDeleted {
                what: "volume attribute",
            });
        }
        let mut keys: Vec<&String> = context.keys().collect();
        keys.sort();
        for key in keys {
            match key.as_str() {
                IDENTITY_KEY | MIRRORS | PATCH_REMOTE | EXCLUDE | ATTRIBUTES | SQLITE
                | LIVE_PATCHES => {}
                k if CO_CONTEXT_PREFIXES.iter().any(|p| k.starts_with(p)) => {}
                other => return Err(ParamError::UnknownAttribute(other.to_owned())),
            }
        }
        let get = |key: &'static str| {
            context
                .get(key)
                .map(String::as_str)
                .ok_or(ClaimError::MissingKey { key })
        };
        let record: BTreeMap<String, String> =
            BTreeMap::from([(IDENTITY_KEY.to_owned(), get(IDENTITY_KEY)?.to_owned())]);
        let identity = identity::parse(handle, &record)?;
        let mirrors = parse_mirrors(get(MIRRORS)?, &identity.home)?;
        let patch_remote = parse_patch_remote(
            Some(get(PATCH_REMOTE)?),
            &identity.home,
            &mirrors,
            identity.server_mirror.is_some(),
        )?;
        let claim = ClaimSettings {
            exclude: get(EXCLUDE)?.to_owned(),
            attributes: get(ATTRIBUTES)?.to_owned(),
            sqlite: claim::parse_switch(get(SQLITE)?)?,
        };
        claim.check(Source::Context)?;
        let live_patches = match context.get(LIVE_PATCHES) {
            None => false,
            Some(value) => claim::parse_live_switch(value)?,
        };
        let params = Self {
            identity,
            mirrors,
            patch_remote,
            claim,
            namespace_remote: None,
            base_class: None,
            live_patches,
        };
        if params.is_disk() {
            no_remote_beside_a_disk([
                (MIRRORS_PARAM, !params.mirrors.is_empty()),
                (PATCH_REMOTE_PARAM, params.patch_remote.is_some()),
                (SERVER_MIRROR, params.identity.server_mirror.is_some()),
            ])?;
        }
        claim::check_size(&params.to_context())?;
        Ok(params)
    }

    /// The volume context CreateVolume returns, which every node call
    /// carries back: the six keys, and `livePatches` when the claim asks
    /// for live patches. It reads back with
    /// [`VolumeParams::from_context`].
    pub fn to_context(&self) -> HashMap<String, String> {
        let mirrors: Vec<&str> = self.mirrors.iter().map(RemoteName::as_str).collect();
        HashMap::from([
            (IDENTITY_KEY.to_owned(), self.identity.to_context()),
            (MIRRORS.to_owned(), mirrors.join(",")),
            (
                PATCH_REMOTE.to_owned(),
                self.patch_remote
                    .as_ref()
                    .map_or(NO_PATCH_REMOTE, RemoteName::as_str)
                    .to_owned(),
            ),
            (EXCLUDE.to_owned(), self.claim.exclude.clone()),
            (ATTRIBUTES.to_owned(), self.claim.attributes.clone()),
            (SQLITE.to_owned(), self.claim.sqlite.to_string()),
        ])
        .into_iter()
        .chain(
            self.live_patches
                .then(|| (LIVE_PATCHES.to_owned(), "true".to_owned())),
        )
        .collect()
    }

    /// What a claim record keeps of the settings, beside the identity.
    pub fn settings(&self) -> VolumeSettings {
        VolumeSettings {
            mirrors: self.mirrors.clone(),
            patch_remote: self.patch_remote.clone(),
            claim: self.claim.clone(),
            server_mirror: self
                .identity
                .server_mirror
                .as_ref()
                .map(|repo| repo.path().to_string()),
            live_patches: self.live_patches,
        }
    }

    /// The agentfs volume name.
    pub fn name(&self) -> &VolumeName {
        &self.identity.volume.name
    }

    /// The volume id: the CSI handle.
    pub fn id(&self) -> VolumeId {
        self.identity.volume.id
    }

    /// The CSI handle: the volume id's text.
    pub fn handle(&self) -> String {
        self.id().0.hyphenated().to_string()
    }

    /// Where its history lives.
    pub fn home(&self) -> &VolumeHome {
        &self.identity.home
    }

    /// Whether it is remote-backed: its home is a remote.
    pub fn is_remote(&self) -> bool {
        self.identity.home.remote().is_some()
    }

    /// Whether it is on a disk of its own ([`BASE_STORAGE_CLASS`]).
    pub fn is_disk(&self) -> bool {
        self.identity.home == VolumeHome::Disk
    }

    /// The remotes it names, each a remote object: its home when the home
    /// is a remote (not the chart's git server), then its mirrors.
    pub fn definitions(&self) -> Vec<RemoteName> {
        let home = match &self.identity.home {
            VolumeHome::Remote(remote) => Some(remote.clone()),
            VolumeHome::Node | VolumeHome::Disk | VolumeHome::Server(_) => None,
        };
        home.into_iter()
            .chain(self.mirrors.iter().cloned())
            .collect()
    }
}

/// Every volume context the driver reads, by one parser so the attach
/// step, the node and the controller cannot disagree on one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VolumeContext {
    /// The six keys: what CreateVolume writes.
    Claim(Box<VolumeParams>),
    /// A fork claim's: the source volume's handle.
    Fork { source: String },
}

impl VolumeContext {
    /// The context's kind: `profile` is refused first, naming it; an
    /// `identity` key makes it a [`Claim`] (read by
    /// [`VolumeParams::from_context`]), a `source` key a fork claim's;
    /// anything else names no volume ([`IdentityError::Missing`]).
    ///
    /// [`Claim`]: VolumeContext::Claim
    pub fn parse(handle: &str, context: &HashMap<String, String>) -> Result<Self, ParamError> {
        if context.contains_key(PROFILE) {
            return Err(ParamError::ProfileDeleted {
                what: "volume attribute",
            });
        }
        if context.contains_key(IDENTITY_KEY) {
            return VolumeParams::from_context(handle, context).map(|p| Self::Claim(Box::new(p)));
        }
        if let Some(source) = context.get("source") {
            return Ok(Self::Fork {
                source: source.clone(),
            });
        }
        Err(ParamError::Identity(IdentityError::Missing))
    }

    /// Whether the context names a remote-backed volume.
    pub fn is_remote(&self) -> bool {
        matches!(self, Self::Claim(params) if params.is_remote())
    }

    /// Whether the context names a volume on a disk of its own.
    pub fn is_disk(&self) -> bool {
        matches!(self, Self::Claim(params) if params.is_disk())
    }
}

/// A fork class's settings: what CreateVolume passes to Trees for the
/// claim's fork.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForkClass {
    pub settings: ForkSettings,
}

impl ForkClass {
    /// `fork: "true"`; `landing`: `automatic` (default) | `approval` (passed
    /// on: Trees refuses it); `link`: `linked` (default) | `unlinked`
    /// (refused: [`UNLINKED_NOT_BUILT`]); `remotes`: refused, the same;
    /// `volumeName`, `onDelete`, `startFrom`, `branch`, `workloadMounts`,
    /// `homeRemote`, `baseStorageClass`, `mirrors`, `patchRemote`,
    /// `serverMirror`: refused, a
    /// fork claim takes its source's; `profile`: deleted. Keys under the
    /// CO's prefix are ignored; any other key is refused.
    pub fn from_create(parameters: &HashMap<String, String>) -> Result<Self, ParamError> {
        let mut landing = Landing::Automatic;
        // Refusals in a fixed order, as for an ordinary class.
        let mut keys: Vec<&String> = parameters.keys().collect();
        keys.sort();
        for key in keys {
            let value = &parameters[key];
            match key.as_str() {
                "fork" if value == "true" => {}
                "fork" => return Err(ParamError::BadFork(value.clone())),
                "landing" => {
                    landing = match value.as_str() {
                        "automatic" => Landing::Automatic,
                        "approval" => Landing::Approval,
                        other => return Err(ParamError::BadLanding(other.to_owned())),
                    };
                }
                "link" => match value.as_str() {
                    "linked" => {}
                    "unlinked" => return Err(ParamError::UnlinkedNotBuilt),
                    other => return Err(ParamError::BadLink(other.to_owned())),
                },
                "remotes" => return Err(ParamError::UnlinkedNotBuilt),
                PROFILE => {
                    return Err(ParamError::ProfileDeleted {
                        what: "StorageClass parameter",
                    });
                }
                k @ ("volumeName" | "onDelete" | "startFrom" | "branch" | "workloadMounts"
                | HOME_REMOTE | BASE_STORAGE_CLASS | MIRRORS_PARAM | PATCH_REMOTE_PARAM
                | SERVER_MIRROR) => {
                    return Err(ParamError::NotForkKey(k.to_owned()));
                }
                k if k.starts_with(CO_PREFIX) => {}
                other => return Err(ParamError::UnknownForkKey(other.to_owned())),
            }
        }
        Ok(Self {
            settings: ForkSettings { landing },
        })
    }
}

/// A `homeRemote` value: a remote name.
fn remote_name(value: &str) -> Result<RemoteName, ParamError> {
    RemoteName::parse(value).map_err(|_| ParamError::BadHomeRemote(value.to_owned()))
}

/// A `baseStorageClass` value: a DNS subdomain name.
fn storage_class_name(value: &str) -> Result<String, ParamError> {
    let label = |l: &str| {
        !l.is_empty()
            && l.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            && !l.starts_with('-')
            && !l.ends_with('-')
    };
    if value.len() <= 253 && value.split('.').all(label) {
        Ok(value.to_owned())
    } else {
        Err(ParamError::BadBaseClass(value.to_owned()))
    }
}

/// Whether the StorageClass is a fork class (`fork: "true"`).
pub fn is_fork_class(parameters: &HashMap<String, String>) -> bool {
    parameters.get("fork").is_some_and(|v| v == "true")
}

/// The default `volumeName` template: [`DEFAULT_TEMPLATE`] when the
/// provisioner passes the claim's metadata, else `{pvName}`.
fn default_template(parameters: &HashMap<String, String>) -> String {
    if parameters.contains_key(PVC_NAME) && parameters.contains_key(PVC_NAMESPACE) {
        DEFAULT_TEMPLATE.to_owned()
    } else {
        "{pvName}".to_owned()
    }
}

/// The volume name of a class's `volumeName` template (default
/// [`default_template`]) for the PV `name`: it must contain `{pvName}`.
fn unique_volume_name(
    name: &str,
    template: Option<String>,
    parameters: &HashMap<String, String>,
) -> Result<VolumeName, ParamError> {
    let template = template.unwrap_or_else(|| default_template(parameters));
    if !template.contains("{pvName}") {
        return Err(ParamError::NameNotUnique { template });
    }
    let pv_name = parameters.get(PV_NAME).map_or(name, String::as_str);
    let value = render(&template, parameters, pv_name)?;
    VolumeName::parse(&value).map_err(|_| ParamError::BadVolumeName { template, value })
}

fn render(
    template: &str,
    parameters: &HashMap<String, String>,
    pv_name: &str,
) -> Result<String, ParamError> {
    let mut out = String::new();
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let Some(end) = after.find('}') else {
            out.push_str(&rest[start..]);
            rest = "";
            break;
        };
        let name = &after[..end];
        let value = match name {
            "pvcNamespace" => parameters.get(PVC_NAMESPACE).map(String::as_str),
            "pvcName" => parameters.get(PVC_NAME).map(String::as_str),
            "pvName" => Some(pv_name),
            _ => {
                return Err(ParamError::UnknownPlaceholder {
                    template: template.to_owned(),
                    name: name.to_owned(),
                });
            }
        };
        let Some(value) = value else {
            return Err(ParamError::MissingMetadata {
                template: template.to_owned(),
                name: name.to_owned(),
            });
        };
        out.push_str(value);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// The pod context of a view: the pod's namespace, name and uid from the
/// `podInfoOnMount` keys (each absent when the CO does not send it, as
/// csi-sanity does not), and this node.
pub fn pod_context(
    volume_context: &HashMap<String, String>,
    node: &str,
) -> Result<PodContext, ParamError> {
    let label = |what: &'static str, value: Option<&str>| {
        value
            .filter(|v| !v.is_empty())
            .map(|v| {
                Label::parse(v).map_err(|_| ParamError::BadPod {
                    what,
                    value: v.to_owned(),
                })
            })
            .transpose()
    };
    let get = |key: &str| volume_context.get(key).map(String::as_str);
    Ok(PodContext {
        namespace: label("namespace", get(POD_NAMESPACE))?,
        pod: label("name", get(POD_NAME))?,
        pod_uid: label("uid", get(POD_UID))?,
        node: label("node", Some(node))?,
    })
}

/// Whether the volume context is an inline ephemeral volume's.
pub fn is_ephemeral(volume_context: &HashMap<String, String>) -> bool {
    volume_context.get(EPHEMERAL).is_some_and(|v| v == "true")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    fn name(text: &str) -> VolumeName {
        VolumeName::parse(text).unwrap()
    }

    const META: [(&str, &str); 3] = [
        (PVC_NAME, "data"),
        (PVC_NAMESPACE, "apps"),
        (PV_NAME, "pvc-1"),
    ];

    fn with_meta(extra: &[(&str, &str)]) -> HashMap<String, String> {
        let mut m = map(&META);
        m.extend(map(extra));
        m
    }

    fn create(
        name: &str,
        parameters: &HashMap<String, String>,
    ) -> Result<VolumeParams, ParamError> {
        VolumeParams::from_create(name, parameters, None, ClaimSettings::default())
    }

    fn remote(text: &str) -> RemoteName {
        RemoteName::parse(text).unwrap()
    }

    #[test]
    fn every_accepted_key() {
        let p = create("pvc-1", &with_meta(&[])).unwrap();
        assert_eq!(p.name(), &name("apps.data.pvc-1"));
        assert_eq!(p.id(), claim_id("pvc-1"));
        assert_eq!(p.home(), &VolumeHome::Node);
        assert_eq!(p.identity.server_mirror, None);
        // Without the metadata the PV name is the volume name.
        let p = create("pvc-2", &map(&[])).unwrap();
        assert_eq!(p.name(), &name("pvc-2"));
        let p = create(
            "pvc-1",
            &with_meta(&[
                ("volumeName", "x-{pvcName}-{pvName}"),
                ("onDelete", "retain"),
                ("fork", "false"),
            ]),
        )
        .unwrap();
        assert_eq!(p.name(), &name("x-data-pvc-1"));
        let context = p.to_context();
        assert_eq!(
            context
                .keys()
                .map(String::as_str)
                .collect::<std::collections::BTreeSet<_>>(),
            [
                "attributes",
                "exclude",
                "identity",
                "mirrors",
                "patchRemote",
                "sqlite"
            ]
            .into(),
            "the six keys, nothing else"
        );
        // The context reads back against the handle, the volume id.
        assert_eq!(
            VolumeParams::from_context(&p.handle(), &context).unwrap(),
            p
        );
    }

    #[test]
    fn every_refusal_and_its_message() {
        let refused = |extra: &[(&str, &str)]| {
            let mut m = with_meta(&[]);
            m.extend(map(extra));
            create("pvc-1", &m).unwrap_err().to_string()
        };
        assert_eq!(
            refused(&[("onDelete", "delete")]),
            "onDelete: delete is not built on tree volumes: a deleted claim's volume is kept, \
             because no remote is sure to hold all of its history"
        );
        assert_eq!(
            refused(&[("onDelete", "Retain")]),
            "onDelete \"Retain\" must be \"retain\""
        );
        assert_eq!(
            refused(&[("startFrom", "origin:agentfs/v@x")]),
            START_FROM_NOT_BUILT
        );
        assert!(
            START_FROM_NOT_BUILT.contains("moving a node-homed volume between nodes is not built")
                && START_FROM_NOT_BUILT.contains("homeRemote")
        );
        assert_eq!(
            refused(&[("workloadMounts", "/workspace")]),
            "workloadMounts is not built on tree volumes: tree volumes record nested \
             repositories as written, without the workload's mount points"
        );
        assert_eq!(
            refused(&[("branch", "main")]),
            "unknown StorageClass parameter \"branch\" (known: volumeName, onDelete, fork, \
             homeRemote, baseStorageClass, mirrors, patchRemote, serverMirror)"
        );
        assert_eq!(
            refused(&[("link", "linked")]),
            "link is a fork class's parameter (fork: \"true\"); an ordinary class has no source"
        );
        assert_eq!(
            refused(&[("remotes", "r")]),
            "remotes is a fork class's parameter (fork: \"true\"); an ordinary class has no \
             source"
        );
        assert_eq!(
            refused(&[("fork", "yes")]),
            "fork \"yes\" must be \"true\" or \"false\""
        );
        assert_eq!(
            refused(&[("fork", "true")]),
            "fork \"true\" makes a fork class, whose claims are forks of a dataSource claim"
        );
        assert_eq!(
            refused(&[("landing", "automatic")]),
            "landing is a fork class's parameter (fork: \"true\"); an ordinary class has no \
             source"
        );
        assert_eq!(
            refused(&[("volumeName", "{pvcName}")]),
            "volumeName \"{pvcName}\" must contain {pvName}, so each claim is a volume of its own"
        );
        assert_eq!(
            refused(&[("volumeName", "{pvName}-{zone}")]),
            "volumeName \"{pvName}-{zone}\": unknown placeholder {zone} (known: pvcNamespace, \
             pvcName, pvName)"
        );
        assert_eq!(
            refused(&[("volumeName", "-{pvName}")]),
            "volumeName \"-{pvName}\" gives \"-pvc-1\", which is not a valid agentfs volume \
             name ([A-Za-z0-9][A-Za-z0-9._-]*, no '..', no .lock suffix)"
        );
        assert_eq!(
            create("pvc-1", &map(&[("volumeName", "{pvcName}.{pvName}")]))
                .unwrap_err()
                .to_string(),
            "volumeName \"{pvcName}.{pvName}\" uses {pvcName}, which the CO did not provide (run \
             csi-provisioner with --extra-create-metadata)"
        );
        assert_eq!(
            create("pvc-1", &map(&[("profile", "ci")])).unwrap_err(),
            ParamError::ProfileDeleted {
                what: "StorageClass parameter"
            }
        );
        assert!(refused(&[("profile", "ci")]).contains("`profile` is deleted"));
    }

    #[test]
    fn fork_classes() {
        assert!(is_fork_class(&map(&[("fork", "true")])));
        assert!(!is_fork_class(&map(&[("fork", "false")])));
        assert!(!is_fork_class(&map(&[])));
    }

    fn fork_class(extra: &[(&str, &str)]) -> Result<ForkClass, ParamError> {
        let mut m = with_meta(&[("fork", "true")]);
        m.extend(map(extra));
        ForkClass::from_create(&m)
    }

    #[test]
    fn fork_class_keys() {
        let automatic = ForkSettings {
            landing: Landing::Automatic,
        };
        assert_eq!(fork_class(&[]).unwrap().settings, automatic);
        assert_eq!(
            fork_class(&[("landing", "automatic"), ("link", "linked")])
                .unwrap()
                .settings,
            automatic
        );
        // Passed on: Trees is the one that refuses it.
        assert_eq!(
            fork_class(&[("landing", "approval")]).unwrap().settings,
            ForkSettings {
                landing: Landing::Approval
            }
        );
    }

    #[test]
    fn every_fork_class_refusal_and_its_message() {
        let refused = |extra: &[(&str, &str)]| fork_class(extra).unwrap_err().to_string();
        assert_eq!(
            refused(&[("link", "unlinked")]),
            "unlinked forks are not built"
        );
        assert_eq!(refused(&[("remotes", "r")]), "unlinked forks are not built");
        assert_eq!(
            refused(&[("link", "loose")]),
            "link \"loose\" must be \"linked\" or \"unlinked\""
        );
        assert_eq!(
            refused(&[("landing", "manual")]),
            "landing \"manual\" must be \"automatic\" or \"approval\""
        );
        for key in [
            "mirrors",
            "patchRemote",
            "serverMirror",
            "homeRemote",
            "volumeName",
            "onDelete",
            "startFrom",
            "branch",
            "workloadMounts",
        ] {
            assert_eq!(
                refused(&[(key, "x")]),
                format!("{key} is not a fork class's: a fork claim takes its source's")
            );
        }
        assert_eq!(
            fork_class(&[("profile", "x")]),
            Err(ParamError::ProfileDeleted {
                what: "StorageClass parameter"
            })
        );
        assert_eq!(
            refused(&[("zone", "a")]),
            "unknown fork class parameter \"zone\" (known: fork, landing, link)"
        );
        assert_eq!(
            ForkClass::from_create(&map(&[("fork", "yes")]))
                .unwrap_err()
                .to_string(),
            "fork \"yes\" must be \"true\" or \"false\""
        );
    }

    /// A static PV carries the six keys, read against its handle; a key it
    /// does not know is refused, a missing one named, `profile` refused.
    #[test]
    fn static_attributes() {
        let p = create("pvc-1", &with_meta(&[])).unwrap();
        let mut context = p.to_context();
        context.insert(
            "storage.kubernetes.io/csiProvisionerIdentity".into(),
            "x".into(),
        );
        context.insert(POD_NAME.into(), "w".into());
        assert_eq!(
            VolumeParams::from_context(&p.handle(), &context),
            Ok(p.clone())
        );
        for old in [
            "volumeName",
            "volume",
            "homeRemote",
            "volumeId",
            "install",
            "source",
        ] {
            let mut stale = p.to_context();
            stale.insert(old.into(), "x".into());
            assert_eq!(
                VolumeParams::from_context(&p.handle(), &stale),
                Err(ParamError::UnknownAttribute(old.into()))
            );
        }
        assert_eq!(
            VolumeParams::from_context("pvc-1", &p.to_context()),
            Err(ParamError::Identity(IdentityError::HandleNotId {
                handle: "pvc-1".into(),
                id: p.handle()
            }))
        );
        for key in [
            IDENTITY_KEY,
            MIRRORS,
            PATCH_REMOTE,
            EXCLUDE,
            ATTRIBUTES,
            SQLITE,
        ] {
            let mut missing = p.to_context();
            missing.remove(key);
            assert_eq!(
                VolumeParams::from_context(&p.handle(), &missing),
                Err(ParamError::Claim(ClaimError::MissingKey { key })),
                "{key}"
            );
        }
        let mut profile = p.to_context();
        profile.insert("profile".into(), "ci".into());
        assert_eq!(
            VolumeParams::from_context(&p.handle(), &profile),
            Err(ParamError::ProfileDeleted {
                what: "volume attribute"
            })
        );
        let mut bad = p.to_context();
        bad.insert(ATTRIBUTES.into(), "a\nx agentfs.lfs=1\n".into());
        let e = VolumeParams::from_context(&p.handle(), &bad)
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("volume attribute attributes") && e.contains("line 2"),
            "{e}"
        );
        let mut switch = p.to_context();
        switch.insert(SQLITE.into(), "on".into());
        assert!(matches!(
            VolumeParams::from_context(&p.handle(), &switch),
            Err(ParamError::Claim(ClaimError::BadSwitch { .. }))
        ));
        let mut big = p.to_context();
        big.insert(EXCLUDE.into(), "x".repeat(claim::CONTEXT_LIMIT));
        assert!(matches!(
            VolumeParams::from_context(&p.handle(), &big),
            Err(ParamError::Claim(ClaimError::TooLarge { .. }))
        ));
        let mut on_delete = p.to_context();
        on_delete.insert("onDelete".into(), "retain".into());
        assert!(VolumeParams::from_context(&p.handle(), &on_delete).is_err());
    }

    #[test]
    fn pod_contexts_and_ephemeral() {
        let ctx = map(&[
            (POD_NAME, "writer-a"),
            (POD_NAMESPACE, "apps"),
            (POD_UID, "1234"),
            ("csi.storage.k8s.io/serviceAccount.name", "default"),
        ]);
        let pod = pod_context(&ctx, "node-1").unwrap();
        assert_eq!(pod.pod.unwrap().as_str(), "writer-a");
        assert_eq!(pod.namespace.unwrap().as_str(), "apps");
        assert_eq!(pod.pod_uid.unwrap().as_str(), "1234");
        assert_eq!(pod.node.unwrap().as_str(), "node-1");
        let bare = pod_context(&map(&[]), "node-1").unwrap();
        assert_eq!(bare.pod, None);
        assert_eq!(bare.namespace, None);
        assert_eq!(bare.node.unwrap().as_str(), "node-1");
        assert!(pod_context(&map(&[(POD_NAME, "a b")]), "n").is_err());
        assert!(!is_ephemeral(&ctx));
        assert!(is_ephemeral(&map(&[(EPHEMERAL, "true")])));
        assert!(!is_ephemeral(&map(&[(EPHEMERAL, "false")])));
    }

    /// A claim's live patches ride the volume context as the optional
    /// `livePatches`, read back, and reach the host's settings: absent
    /// (every older PV) is `false`, and anything but a switch is refused.
    #[test]
    fn live_patches_ride_the_context_and_reach_the_volume_settings() {
        let mut p = create("pvc-1", &with_meta(&[(HOME_REMOTE, "server")])).unwrap();
        assert!(
            !p.to_context().contains_key(LIVE_PATCHES),
            "absent when off"
        );
        p.live_patches = true;
        let context = p.to_context();
        assert_eq!(context[LIVE_PATCHES], "true");
        let read = VolumeParams::from_context(&p.handle(), &context).unwrap();
        assert!(read.live_patches);
        assert!(read.settings().live_patches);
        let mut bad = context.clone();
        bad.insert(LIVE_PATCHES.into(), "yes".into());
        assert!(VolumeParams::from_context(&p.handle(), &bad).is_err());
        assert_eq!(
            crate::supervisor::volume_config(None, true),
            "[agentfs]\n\tpatchRemote = none\n\tlivePatches = true\n"
        );
        assert_eq!(
            crate::supervisor::volume_config(None, false),
            "[agentfs]\n\tpatchRemote = none\n"
        );
    }

    /// `homeRemote` makes a remote-backed class; its identity names the
    /// home; a fork class takes its source's.
    #[test]
    fn a_home_remote_and_its_id() {
        let p = create("pvc-1", &with_meta(&[(HOME_REMOTE, "server")])).unwrap();
        assert_eq!(
            p.home(),
            &VolumeHome::Remote(RemoteName::parse("server").unwrap())
        );
        assert!(p.is_remote());
        assert_eq!(p.id(), claim_id("pvc-1"));
        assert_eq!(
            p.patch_remote,
            Some(remote("server")),
            "the home by default"
        );
        assert_eq!(
            VolumeParams::from_context(&p.handle(), &p.to_context()),
            Ok(p.clone())
        );
        assert_eq!(p.definitions(), [remote("server")]);
        assert_eq!(
            create("pvc-1", &map(&[(HOME_REMOTE, "a b")])),
            Err(ParamError::BadHomeRemote("a b".into()))
        );
        assert_eq!(
            ForkClass::from_create(&map(&[("fork", "true"), (HOME_REMOTE, "server")])),
            Err(ParamError::NotForkKey(HOME_REMOTE.into()))
        );
    }

    /// `agentfs-server` is the chart's git server: its repository is
    /// `<install>/<id>.git` under the install login's install, which the
    /// create must be given.
    #[test]
    fn server_kind_is_resolved_once() {
        let class = with_meta(&[(HOME_REMOTE, "agentfs-server")]);
        assert!(is_server_class(&class));
        assert!(!is_server_class(&map(&[(HOME_REMOTE, "server")])));
        assert_eq!(
            create("pvc-1", &class),
            Err(ParamError::ServerWithoutInstall)
        );
        let east = InstallId::parse("east").unwrap();
        let p = VolumeParams::from_create("pvc-1", &class, Some(&east), ClaimSettings::default())
            .unwrap();
        let VolumeHome::Server(repo) = p.home() else {
            panic!("{:?}", p.home());
        };
        assert_eq!(repo.path().to_string(), format!("east/{}.git", p.handle()));
        assert_eq!(repo.role(), Role::Home);
        assert_eq!(p.patch_remote, Some(remote(SERVER_REMOTE)));
        assert!(
            p.definitions().is_empty(),
            "the server is never a definition"
        );
        assert_eq!(
            VolumeParams::from_context(&p.handle(), &p.to_context()),
            Ok(p)
        );
    }

    /// `serverMirror: "true"` makes a plain repository on the chart's git
    /// server beside a node or remote home, under the install login's
    /// install; a server home has none.
    #[test]
    fn a_server_mirror_is_plain() {
        let east = InstallId::parse("east").unwrap();
        let class = with_meta(&[(SERVER_MIRROR, "true")]);
        assert!(is_server_class(&class));
        assert!(!is_server_class(&map(&[(SERVER_MIRROR, "false")])));
        assert_eq!(
            create("pvc-1", &class),
            Err(ParamError::ServerWithoutInstall)
        );
        let p = VolumeParams::from_create("pvc-1", &class, Some(&east), ClaimSettings::default())
            .unwrap();
        assert_eq!(p.home(), &VolumeHome::Node);
        let mirror = p.identity.server_mirror.as_ref().unwrap();
        assert_eq!(
            mirror.path().to_string(),
            format!("east/{}.git", p.handle())
        );
        assert_eq!(mirror.role(), Role::Plain);
        // The host start defines it from the claim record's settings.
        assert_eq!(
            p.settings().server_mirror,
            Some(format!("east/{}.git", p.handle()))
        );
        assert_eq!(
            VolumeParams::from_context(&p.handle(), &p.to_context()),
            Ok(p)
        );
        // Its patch remote may be the server mirror.
        let patched = with_meta(&[(SERVER_MIRROR, "true"), (PATCH_REMOTE_PARAM, SERVER_REMOTE)]);
        let p = VolumeParams::from_create("pvc-1", &patched, Some(&east), ClaimSettings::default())
            .unwrap();
        assert_eq!(p.patch_remote, Some(remote(SERVER_REMOTE)));
        assert_eq!(
            VolumeParams::from_context(&p.handle(), &p.to_context()),
            Ok(p)
        );
        let off = with_meta(&[(SERVER_MIRROR, "false")]);
        assert_eq!(create("pvc-1", &off).unwrap().identity.server_mirror, None);
        assert_eq!(
            create("pvc-1", &map(&[(SERVER_MIRROR, "yes")])),
            Err(ParamError::BadServerMirror("yes".into()))
        );
        let both = with_meta(&[(HOME_REMOTE, "agentfs-server"), (SERVER_MIRROR, "true")]);
        assert_eq!(
            VolumeParams::from_create("pvc-1", &both, Some(&east), ClaimSettings::default()),
            Err(ParamError::MirrorOfServerHome)
        );
    }

    #[test]
    fn a_disk_of_its_own_is_the_classs_choice_and_takes_no_remote() {
        let on_disk = |extra: &[(&str, &str)]| {
            let mut m = with_meta(&[(BASE_STORAGE_CLASS, "fast")]);
            m.extend(map(extra));
            create("pvc-1", &m)
        };
        let p = on_disk(&[(PATCH_REMOTE_PARAM, "none")]).unwrap();
        assert!(p.is_disk() && !p.is_remote());
        assert_eq!(p.base_class.as_deref(), Some("fast"));
        assert_eq!(p.definitions(), []);
        // The PV names no class: the disk is found by the volume's id.
        let mut context = p.to_context();
        let read = VolumeParams::from_context(&p.handle(), &context).unwrap();
        assert!(read.is_disk());
        assert_eq!(read.base_class, None);
        for (key, value) in [
            (HOME_REMOTE, "origin"),
            (MIRRORS_PARAM, "origin"),
            (PATCH_REMOTE_PARAM, "origin"),
            (SERVER_MIRROR, "true"),
        ] {
            assert_eq!(
                on_disk(&[(key, value)]),
                Err(ParamError::DiskWithRemote(key)),
                "{key}"
            );
        }
        // A static PV is held to the same.
        context.insert(MIRRORS.into(), "origin".into());
        assert_eq!(
            VolumeParams::from_context(&p.handle(), &context),
            Err(ParamError::DiskWithRemote(MIRRORS_PARAM))
        );
        for bad in ["", "Fast", "a..b", "-a", "a/b"] {
            assert_eq!(
                create("pvc-1", &with_meta(&[(BASE_STORAGE_CLASS, bad)])),
                Err(ParamError::BadBaseClass(bad.into()))
            );
        }
    }

    #[test]
    fn mirrors_and_the_patch_remote() {
        let p = create(
            "pvc-1",
            &with_meta(&[(HOME_REMOTE, "home"), (MIRRORS_PARAM, "b,a")]),
        )
        .unwrap();
        assert_eq!(p.mirrors, [remote("a"), remote("b")], "canonical order");
        assert_eq!(p.to_context()[MIRRORS], "a,b");
        assert_eq!(p.patch_remote, Some(remote("home")));
        assert_eq!(p.definitions(), [remote("home"), remote("a"), remote("b")]);
        assert_eq!(
            VolumeParams::from_context(&p.handle(), &p.to_context()),
            Ok(p)
        );
        // Node-homed: no patch remote unless named.
        let p = create("pvc-1", &with_meta(&[(MIRRORS_PARAM, "origin")])).unwrap();
        assert_eq!(p.patch_remote, None);
        assert_eq!(p.to_context()[PATCH_REMOTE], "none");
        let p = create(
            "pvc-1",
            &with_meta(&[(MIRRORS_PARAM, "origin"), (PATCH_REMOTE_PARAM, "origin")]),
        )
        .unwrap();
        assert_eq!(p.patch_remote, Some(remote("origin")));
        let p = create(
            "pvc-1",
            &with_meta(&[(HOME_REMOTE, "home"), (PATCH_REMOTE_PARAM, "none")]),
        )
        .unwrap();
        assert_eq!(p.patch_remote, None);
        let refused = |extra: &[(&str, &str)]| create("pvc-1", &with_meta(extra)).unwrap_err();
        for (extra, want) in [
            (&[(MIRRORS_PARAM, "a,,b")][..], "empty element"),
            (&[(MIRRORS_PARAM, "a,a")][..], "named twice"),
            (&[(HOME_REMOTE, "h"), (MIRRORS_PARAM, "h")][..], "home"),
            (&[(MIRRORS_PARAM, "agentfs-server")][..], "serverMirror"),
            (&[(MIRRORS_PARAM, "a b")][..], "not a valid remote name"),
        ] {
            let e = refused(extra);
            assert!(
                matches!(e, ParamError::BadMirrors(_)) && e.to_string().contains(want),
                "{extra:?}: {e}"
            );
        }
        let e = refused(&[(MIRRORS_PARAM, "a"), (PATCH_REMOTE_PARAM, "b")]);
        assert!(matches!(e, ParamError::BadPatchRemote(_)), "{e}");
        let e = refused(&[(PATCH_REMOTE_PARAM, "agentfs-server")]);
        assert!(matches!(e, ParamError::BadPatchRemote(_)), "{e}");
    }

    /// `{pvcNamespace}` names the remote of the claim's namespace, resolved
    /// once at CreateVolume: the context holds the name, so every later
    /// read is a named remote's.
    #[test]
    fn the_claims_namespace_names_its_remote() {
        let shared = [
            (HOME_REMOTE, "home"),
            (MIRRORS_PARAM, CLAIM_NAMESPACE),
            (PATCH_REMOTE_PARAM, CLAIM_NAMESPACE),
        ];
        let p = create("pvc-1", &with_meta(&shared)).unwrap();
        assert_eq!(p.mirrors, [remote("apps")]);
        assert_eq!(p.patch_remote, Some(remote("apps")));
        assert_eq!(p.definitions(), [remote("home"), remote("apps")]);
        assert_eq!(p.to_context()[MIRRORS], "apps");
        assert_eq!(p.to_context()[PATCH_REMOTE], "apps");
        // CreateVolume marks the remote it resolved; a context never does.
        assert_eq!(p.namespace_remote, Some(remote("apps")));
        assert_eq!(
            VolumeParams::from_context(&p.handle(), &p.to_context()),
            Ok(VolumeParams {
                namespace_remote: None,
                ..p
            })
        );
        // A class naming its remotes marks none.
        let named = create("pvc-1", &with_meta(&[(MIRRORS_PARAM, "origin")])).unwrap();
        assert_eq!(named.namespace_remote, None);
        // Another namespace, another remote, through the same class.
        let mut other = with_meta(&shared);
        other.insert(PVC_NAMESPACE.to_owned(), "team-b".to_owned());
        let p = create("pvc-1", &other).unwrap();
        assert_eq!(p.mirrors, [remote("team-b")]);
        assert_eq!(p.patch_remote, Some(remote("team-b")));
        // Beside named remotes, sorted with them.
        let p = create(
            "pvc-1",
            &with_meta(&[(MIRRORS_PARAM, "zeta,{pvcNamespace}")]),
        )
        .unwrap();
        assert_eq!(p.mirrors, [remote("apps"), remote("zeta")]);
        assert_eq!(p.patch_remote, None);
        // Without the provisioner's metadata there is no namespace.
        for key in [MIRRORS_PARAM, PATCH_REMOTE_PARAM] {
            let mut bare = map(&[(MIRRORS_PARAM, "origin")]);
            bare.insert(key.to_owned(), CLAIM_NAMESPACE.to_owned());
            assert_eq!(
                create("pvc-1", &bare),
                Err(ParamError::NoClaimNamespace { key })
            );
        }
        // Resolved, it is judged as any remote name: the home, twice, the
        // chart's git server, not a mirror.
        let refused = |extra: &[(&str, &str)], ns: &str| {
            let mut m = with_meta(extra);
            m.insert(PVC_NAMESPACE.to_owned(), ns.to_owned());
            create("pvc-1", &m).unwrap_err().to_string()
        };
        let e = refused(
            &[(HOME_REMOTE, "apps"), (MIRRORS_PARAM, CLAIM_NAMESPACE)],
            "apps",
        );
        assert!(e.contains("home"), "{e}");
        let e = refused(&[(MIRRORS_PARAM, "apps,{pvcNamespace}")], "apps");
        assert!(e.contains("named twice"), "{e}");
        // A namespace of a reserved name has no remote of its own: `none`
        // would read as no patch remote, `agentfs-server` as the chart's
        // git server.
        for (key, ns) in [
            (MIRRORS_PARAM, SERVER_REMOTE),
            (PATCH_REMOTE_PARAM, SERVER_REMOTE),
            (MIRRORS_PARAM, NO_PATCH_REMOTE),
            (PATCH_REMOTE_PARAM, NO_PATCH_REMOTE),
        ] {
            let e = refused(&[(key, CLAIM_NAMESPACE)], ns);
            assert!(
                e.contains("reserved name") && e.contains(&format!("namespace {ns} ")),
                "{e}"
            );
        }
        let e = refused(&[(PATCH_REMOTE_PARAM, CLAIM_NAMESPACE)], "apps");
        assert!(e.contains("neither the volume's home"), "{e}");
        // Only a whole element: a placeholder inside a name, or as the
        // home, is no remote name.
        let e = refused(&[(MIRRORS_PARAM, "x-{pvcNamespace}")], "apps");
        assert!(e.contains("not a valid remote name"), "{e}");
        let e = refused(&[(HOME_REMOTE, CLAIM_NAMESPACE)], "apps");
        assert!(e.contains("not a valid remote name"), "{e}");
        // A context names remotes only by name: a static PV's
        // `{pvcNamespace}` is refused.
        let p = create("pvc-1", &with_meta(&[(MIRRORS_PARAM, "origin")])).unwrap();
        let mut context = p.to_context();
        context.insert(MIRRORS.to_owned(), CLAIM_NAMESPACE.to_owned());
        let e = VolumeParams::from_context(&p.handle(), &context).unwrap_err();
        assert!(e.to_string().contains("not a valid remote name"), "{e}");
    }

    #[test]
    fn the_claims_settings_are_frozen_into_the_context() {
        let claim = ClaimSettings {
            exclude: "*.log\n".into(),
            attributes: "secrets/** -agentfs\n".into(),
            sqlite: false,
        };
        let p = VolumeParams::from_create("pvc-1", &with_meta(&[]), None, claim.clone()).unwrap();
        let ctx = p.to_context();
        assert_eq!(ctx[EXCLUDE], "*.log\n");
        assert_eq!(ctx[ATTRIBUTES], "secrets/** -agentfs\n");
        assert_eq!(ctx[SQLITE], "false");
        let back = VolumeParams::from_context(&p.handle(), &ctx).unwrap();
        assert_eq!(back.claim, claim);
        assert_eq!(back.settings(), p.settings());
    }

    #[test]
    fn the_one_parser_of_every_context() {
        let parse = |ctx: &[(&str, &str)]| VolumeContext::parse("pvc-1", &map(ctx));
        assert_eq!(
            parse(&[("source", "v")]),
            Ok(VolumeContext::Fork { source: "v".into() })
        );
        assert_eq!(
            parse(&[("profile", "p"), ("volume", "x")]),
            Err(ParamError::ProfileDeleted {
                what: "volume attribute"
            })
        );
        assert_eq!(
            parse(&[("volume", "x")]),
            Err(ParamError::Identity(IdentityError::Missing))
        );
        let p = create("pvc-1", &map(&[])).unwrap();
        assert_eq!(
            VolumeContext::parse(&p.handle(), &p.to_context()),
            Ok(VolumeContext::Claim(Box::new(p.clone())))
        );
        let mut mixed = p.to_context();
        mixed.insert("volume".into(), "x".into());
        assert!(VolumeContext::parse(&p.handle(), &mixed).is_err());
    }
}
