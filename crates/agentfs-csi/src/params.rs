//! StorageClass and PersistentVolume parameters, and what the CO tells a
//! node about the pod (docs/csi.md).
//!
//! Every setting of a volume is the operator's: a StorageClass's
//! `parameters` (or a static PV's `volumeAttributes`) name a **profile**,
//! a config fragment and rule files the driver's own pods mount from its
//! namespace. Pod authors choose only the StorageClass.
//!
//! | Parameter | Meaning |
//! |---|---|
//! | `profile` | required: `<profile>.config`, `.exclude`, `.attributes` in the profiles directory |
//! | `volumeName` | the agentfs volume name, a template over `{pvcNamespace}`, `{pvcName}` and `{pvName}` that must contain `{pvName}`; default [`DEFAULT_TEMPLATE`] (with the provisioner's `--extra-create-metadata`), else the PV name |
//! | `onDelete` | `retain` only: DeleteVolume keeps the volume |
//! | `fork` | `"true"`: a fork class ([`is_fork_class`], read by [`ForkClass`]); `"false"` or absent: an ordinary one |
//! | `homeRemote` | a remote-backed volume: the remote of the profile that is its home, or `agentfs-server`, the chart's git server (`VolumeHome::Server`); its claims are ReadWriteOncePod only |
//! | `serverMirror` | `"true"`: a plain repository for the claim on the chart's git server, `<install>/<id>.git`, beside any home but the server, with its own logins; `"false"` or absent: none |
//!
//! `startFrom`, `workloadMounts` and `onDelete: delete` are refused: they
//! are not built on tree volumes. A node-homed volume never moves
//! between nodes; a remote-backed one (`homeRemote`) moves with its pod. Keys under `csi.storage.k8s.io/` (the
//! provisioner's metadata) are read for the template and otherwise
//! ignored; any other key is refused.
//!
//! CreateVolume writes the volume context once: `profile` and `identity`,
//! the claim's identity record ([`agentfs_contracts::identity`]), whose
//! volume id, `claim_id(<PV name>)`, is the CSI handle of every volume. Every
//! node call and the attach step read it back through
//! [`VolumeParams::from_context`], the identity's one parser; a static PV
//! carries the same two attributes.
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

/// Longest profile name: a DNS label, so `<profile>.config` is always a
/// valid ConfigMap key.
pub const MAX_PROFILE_LEN: usize = 63;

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
    #[error("the StorageClass parameter `profile` is required")]
    MissingProfile,
    #[error(
        "profile {0:?} is not a valid name: lower-case letters, digits and '-', starting and \
         ending with a letter or digit, at most 63 characters"
    )]
    BadProfile(String),
    #[error(
        "unknown StorageClass parameter {0:?} (known: profile, volumeName, onDelete, fork, homeRemote, serverMirror)"
    )]
    UnknownKey(String),
    #[error(
        "unknown volume attribute {0:?} (known: profile, identity; from a release before \
         identity records: profile, volume, volumeName, onDelete)"
    )]
    UnknownAttribute(String),
    /// A context from a release before identity records names two volumes.
    #[error("the volume attributes name two volumes: {a:?} and {b:?}")]
    ConflictingNames { a: String, b: String },
    #[error("homeRemote {0:?} is not a valid remote name")]
    BadHomeRemote(String),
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
    /// The volume context's identity record.
    #[error("{0}")]
    Identity(#[from] IdentityError),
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

/// A tree volume's settings, from CreateVolume's parameters or a volume
/// context (a static PV's included).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeParams {
    pub profile: String,
    pub identity: ClaimIdentity,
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

impl VolumeParams {
    /// From CreateVolume: `request_name` is the PV name the CO chose,
    /// `parameters` the StorageClass's (plus the provisioner's metadata),
    /// `install` the install login's, on the chart's git server. The volume
    /// id is [`claim_id`]`(request_name)` for every class, so a retried
    /// create names the same volume and a claim made again a new one.
    pub fn from_create(
        request_name: &str,
        parameters: &HashMap<String, String>,
        install: Option<&InstallId>,
    ) -> Result<Self, ParamError> {
        let mut profile = None;
        let mut template = None;
        let mut remote = None;
        let mut mirror = false;
        // Refusals in a fixed order, so a class with several gets the same
        // answer every time.
        let mut keys: Vec<&String> = parameters.keys().collect();
        keys.sort();
        for key in keys {
            let value = &parameters[key];
            match key.as_str() {
                "profile" => profile = Some(value.clone()),
                "volumeName" => template = Some(value.clone()),
                "onDelete" => on_delete(value)?,
                "startFrom" => return Err(ParamError::StartFromNotBuilt),
                "workloadMounts" => return Err(ParamError::WorkloadMountsNotBuilt),
                HOME_REMOTE => remote = Some(remote_name(value)?),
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
        let profile = profile.ok_or(ParamError::MissingProfile)?;
        validate_profile(&profile)?;
        let name = unique_volume_name(request_name, template, parameters)?;
        let id = claim_id(request_name);
        let home = match remote {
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
            (true, VolumeHome::Node | VolumeHome::Remote(_)) => {
                let install = install.ok_or(ParamError::ServerWithoutInstall)?;
                Some(ServerRepo::new(
                    ServerPath::of(install.clone(), id),
                    Role::Plain,
                ))
            }
        };
        Ok(Self {
            profile,
            identity: ClaimIdentity {
                version: IDENTITY_VERSION,
                volume: VolumeIdentity { name, id },
                home,
                server_mirror,
            },
        })
    }

    /// From a volume context, which CreateVolume wrote or an operator's
    /// static PV carries: `profile` and `identity`, read by the identity's
    /// one parser against the CSI handle. Keys under the CO's prefixes are
    /// ignored; any other key is refused, so a typo fails loudly.
    pub fn from_context(
        handle: &str,
        context: &HashMap<String, String>,
    ) -> Result<Self, ParamError> {
        let mut profile = None;
        let mut keys: Vec<&String> = context.keys().collect();
        keys.sort();
        for key in keys {
            match key.as_str() {
                "profile" => profile = Some(context[key].clone()),
                IDENTITY_KEY => {}
                k if CO_CONTEXT_PREFIXES.iter().any(|p| k.starts_with(p)) => {}
                other => return Err(ParamError::UnknownAttribute(other.to_owned())),
            }
        }
        let profile = profile.ok_or(ParamError::MissingProfile)?;
        validate_profile(&profile)?;
        let record: BTreeMap<String, String> = context
            .get(IDENTITY_KEY)
            .map(|text| (IDENTITY_KEY.to_owned(), text.clone()))
            .into_iter()
            .collect();
        Ok(Self {
            profile,
            identity: identity::parse(handle, &record)?,
        })
    }

    /// A node-homed volume's settings from its state's own identity: a
    /// volume of a release before identity records, adopted.
    pub fn node_homed(profile: String, volume: VolumeIdentity) -> Self {
        Self {
            profile,
            identity: ClaimIdentity {
                version: IDENTITY_VERSION,
                volume,
                home: VolumeHome::Node,
                server_mirror: None,
            },
        }
    }

    /// The volume context CreateVolume returns, which every node call
    /// carries back: `profile` and `identity`, nothing else. It reads back
    /// with [`VolumeParams::from_context`].
    pub fn to_context(&self) -> HashMap<String, String> {
        HashMap::from([
            ("profile".to_owned(), self.profile.clone()),
            (IDENTITY_KEY.to_owned(), self.identity.to_context()),
        ])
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

    /// Whether it is remote-backed (any home but the node).
    pub fn is_remote(&self) -> bool {
        !matches!(self.identity.home, VolumeHome::Node)
    }
}

/// A volume context written by a release before identity records (or a
/// static PV of one): `profile`, `volume` or `volumeName` (a literal name;
/// default the handle) and `onDelete` (`retain` only). Every such volume is
/// node-homed: those releases built no homes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyVolume {
    pub profile: String,
    pub name: VolumeName,
}

/// Every volume context any release wrote, read by one parser so the
/// attach step, the node and the controller cannot disagree on one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VolumeContext {
    /// `profile` and `identity`: what CreateVolume writes today.
    Claim(VolumeParams),
    /// A fork claim's: the source volume's handle.
    Fork { source: String },
    /// A release before identity records: node-homed.
    Legacy(LegacyVolume),
}

impl VolumeContext {
    /// The context's kind: an `identity` key makes it a [`Claim`] (read by
    /// [`VolumeParams::from_context`]), a `source` key a fork claim's, and
    /// anything else must be a context of a release before identity
    /// records, whose keys are refused outside that release's set, so a
    /// typo fails loudly.
    ///
    /// [`Claim`]: VolumeContext::Claim
    pub fn parse(handle: &str, context: &HashMap<String, String>) -> Result<Self, ParamError> {
        if context.contains_key(IDENTITY_KEY) {
            return VolumeParams::from_context(handle, context).map(Self::Claim);
        }
        if let Some(source) = context.get("source") {
            return Ok(Self::Fork {
                source: source.clone(),
            });
        }
        LegacyVolume::from_context(handle, context).map(Self::Legacy)
    }

    /// Whether the context names a remote-backed volume.
    pub fn is_remote(&self) -> bool {
        matches!(self, Self::Claim(params) if params.is_remote())
    }
}

impl LegacyVolume {
    fn from_context(handle: &str, context: &HashMap<String, String>) -> Result<Self, ParamError> {
        let mut profile = None;
        let mut names: Vec<&str> = Vec::new();
        let mut keys: Vec<&String> = context.keys().collect();
        keys.sort();
        for key in keys {
            let value = &context[key];
            match key.as_str() {
                "profile" => profile = Some(value.clone()),
                "volume" | "volumeName" => names.push(value),
                "onDelete" => on_delete(value)?,
                k if CO_CONTEXT_PREFIXES.iter().any(|p| k.starts_with(p)) => {}
                other => return Err(ParamError::UnknownAttribute(other.to_owned())),
            }
        }
        let profile = profile.ok_or(ParamError::MissingProfile)?;
        validate_profile(&profile)?;
        let name = match names.as_slice() {
            [] => handle,
            [one] => *one,
            [a, b] if a == b => *a,
            [a, b, ..] => {
                return Err(ParamError::ConflictingNames {
                    a: (*a).to_owned(),
                    b: (*b).to_owned(),
                });
            }
        };
        let name = VolumeName::parse(name).map_err(|_| ParamError::BadVolumeName {
            template: "volumeName".into(),
            value: name.to_owned(),
        })?;
        Ok(Self { profile, name })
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
    /// `profile`, `volumeName`, `onDelete`, `startFrom`, `branch`,
    /// `workloadMounts`: refused, a fork claim takes its source's. Keys
    /// under the CO's prefix are ignored; any other key is refused.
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
                k @ ("profile" | "volumeName" | "onDelete" | "startFrom" | "branch"
                | "workloadMounts" | HOME_REMOTE) => {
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

/// `[a-z0-9]([a-z0-9-]*[a-z0-9])?`, at most [`MAX_PROFILE_LEN`].
pub fn validate_profile(profile: &str) -> Result<(), ParamError> {
    let b = profile.as_bytes();
    let edge = |c: &u8| c.is_ascii_lowercase() || c.is_ascii_digit();
    let ok = !b.is_empty()
        && b.len() <= MAX_PROFILE_LEN
        && b.first().is_some_and(edge)
        && b.last().is_some_and(edge)
        && b.iter().all(|c| edge(c) || *c == b'-');
    if ok {
        Ok(())
    } else {
        Err(ParamError::BadProfile(profile.to_owned()))
    }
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
        VolumeParams::from_create(name, parameters, None)
    }

    #[test]
    fn every_accepted_key() {
        let p = create("pvc-1", &with_meta(&[("profile", "p")])).unwrap();
        assert_eq!(p.profile, "p");
        assert_eq!(p.name(), &name("apps.data.pvc-1"));
        assert_eq!(p.id(), claim_id("pvc-1"));
        assert_eq!(p.home(), &VolumeHome::Node);
        assert_eq!(p.identity.server_mirror, None);
        // Without the metadata the PV name is the volume name.
        let p = create("pvc-2", &map(&[("profile", "p")])).unwrap();
        assert_eq!(p.name(), &name("pvc-2"));
        let p = create(
            "pvc-1",
            &with_meta(&[
                ("profile", "web-1"),
                ("volumeName", "x-{pvcName}-{pvName}"),
                ("onDelete", "retain"),
                ("fork", "false"),
            ]),
        )
        .unwrap();
        assert_eq!(p.profile, "web-1");
        assert_eq!(p.name(), &name("x-data-pvc-1"));
        let context = p.to_context();
        assert_eq!(
            context
                .keys()
                .map(String::as_str)
                .collect::<std::collections::BTreeSet<_>>(),
            ["identity", "profile"].into(),
            "profile and identity, nothing else"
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
            let mut m = with_meta(&[("profile", "p")]);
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
            "unknown StorageClass parameter \"branch\" (known: profile, volumeName, onDelete, \
             fork, homeRemote, serverMirror)"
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
            create(
                "pvc-1",
                &map(&[("profile", "p"), ("volumeName", "{pvcName}.{pvName}")])
            )
            .unwrap_err()
            .to_string(),
            "volumeName \"{pvcName}.{pvName}\" uses {pvcName}, which the CO did not provide (run \
             csi-provisioner with --extra-create-metadata)"
        );
        assert_eq!(
            create("pvc-1", &map(&[])).unwrap_err(),
            ParamError::MissingProfile
        );
        assert_eq!(
            create("pvc-1", &map(&[("profile", "Bad")])).unwrap_err(),
            ParamError::BadProfile("Bad".into())
        );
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
            "profile",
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

    /// A static PV carries `profile` and `identity`, read against its
    /// handle; a key it does not know is refused.
    #[test]
    fn static_attributes() {
        let p = create("pvc-1", &with_meta(&[("profile", "p")])).unwrap();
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
        for old in ["volumeName", "volume", "homeRemote", "volumeId", "install"] {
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
        assert_eq!(
            VolumeParams::from_context(&p.handle(), &map(&[("profile", "p")])),
            Err(ParamError::Identity(IdentityError::Missing))
        );
        let mut no_profile = p.to_context();
        no_profile.remove("profile");
        assert_eq!(
            VolumeParams::from_context(&p.handle(), &no_profile),
            Err(ParamError::MissingProfile)
        );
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

    /// `homeRemote` makes a remote-backed class; its identity names the
    /// home; a fork class takes its source's.
    #[test]
    fn a_home_remote_and_its_id() {
        let p = create(
            "pvc-1",
            &with_meta(&[("profile", "p"), (HOME_REMOTE, "server")]),
        )
        .unwrap();
        assert_eq!(
            p.home(),
            &VolumeHome::Remote(RemoteName::parse("server").unwrap())
        );
        assert!(p.is_remote());
        assert_eq!(p.id(), claim_id("pvc-1"));
        assert_eq!(
            VolumeParams::from_context(&p.handle(), &p.to_context()),
            Ok(p)
        );
        assert_eq!(
            create("pvc-1", &map(&[("profile", "p"), (HOME_REMOTE, "a b")])),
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
        let class = with_meta(&[("profile", "p"), (HOME_REMOTE, "agentfs-server")]);
        assert!(is_server_class(&class));
        assert!(!is_server_class(&map(&[(HOME_REMOTE, "server")])));
        assert_eq!(
            create("pvc-1", &class),
            Err(ParamError::ServerWithoutInstall)
        );
        let east = InstallId::parse("east").unwrap();
        let p = VolumeParams::from_create("pvc-1", &class, Some(&east)).unwrap();
        let VolumeHome::Server(repo) = p.home() else {
            panic!("{:?}", p.home());
        };
        assert_eq!(repo.path().to_string(), format!("east/{}.git", p.handle()));
        assert_eq!(repo.role(), Role::Home);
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
        let class = with_meta(&[("profile", "p"), (SERVER_MIRROR, "true")]);
        assert!(is_server_class(&class));
        assert!(!is_server_class(&map(&[(SERVER_MIRROR, "false")])));
        assert_eq!(
            create("pvc-1", &class),
            Err(ParamError::ServerWithoutInstall)
        );
        let p = VolumeParams::from_create("pvc-1", &class, Some(&east)).unwrap();
        assert_eq!(p.home(), &VolumeHome::Node);
        let mirror = p.identity.server_mirror.as_ref().unwrap();
        assert_eq!(
            mirror.path().to_string(),
            format!("east/{}.git", p.handle())
        );
        assert_eq!(mirror.role(), Role::Plain);
        assert_eq!(
            VolumeParams::from_context(&p.handle(), &p.to_context()),
            Ok(p)
        );
        let off = with_meta(&[("profile", "p"), (SERVER_MIRROR, "false")]);
        assert_eq!(create("pvc-1", &off).unwrap().identity.server_mirror, None);
        assert_eq!(
            create("pvc-1", &map(&[("profile", "p"), (SERVER_MIRROR, "yes")])),
            Err(ParamError::BadServerMirror("yes".into()))
        );
        let both = with_meta(&[
            ("profile", "p"),
            (HOME_REMOTE, "agentfs-server"),
            (SERVER_MIRROR, "true"),
        ]);
        assert_eq!(
            VolumeParams::from_create("pvc-1", &both, Some(&east)),
            Err(ParamError::MirrorOfServerHome)
        );
    }

    #[test]
    fn legacy_contexts_parse_as_node_homed() {
        let legacy = |ctx: &[(&str, &str)]| VolumeContext::parse("pvc-1", &map(ctx));
        let named = |name: &str| {
            Ok(VolumeContext::Legacy(LegacyVolume {
                profile: "p".into(),
                name: VolumeName::parse(name).unwrap(),
            }))
        };
        // CreateVolume of a release before identity records.
        assert_eq!(legacy(&[("profile", "p"), ("volume", "x")]), named("x"));
        // Its static PVs: volumeName, onDelete, the handle as the default.
        assert_eq!(
            legacy(&[
                ("profile", "p"),
                ("volumeName", "x"),
                ("onDelete", "retain")
            ]),
            named("x")
        );
        assert_eq!(legacy(&[("profile", "p")]), named("pvc-1"));
        assert_eq!(
            legacy(&[("profile", "p"), ("volume", "x"), ("volumeName", "x")]),
            named("x")
        );
        // With the kubelet's pod keys.
        assert_eq!(
            legacy(&[("profile", "p"), ("volume", "x"), (POD_NAME, "w")]),
            named("x")
        );
        assert!(
            !legacy(&[("profile", "p"), ("volume", "x")])
                .unwrap()
                .is_remote()
        );
        // Still refused: two names, a typo, onDelete: delete, no profile.
        assert!(matches!(
            legacy(&[("profile", "p"), ("volume", "x"), ("volumeName", "y")]),
            Err(ParamError::ConflictingNames { .. })
        ));
        assert_eq!(
            legacy(&[("profile", "p"), ("volumee", "x")]),
            Err(ParamError::UnknownAttribute("volumee".into()))
        );
        assert_eq!(
            legacy(&[("profile", "p"), ("onDelete", "delete")]),
            Err(ParamError::OnDeleteNotBuilt)
        );
        assert_eq!(legacy(&[("volume", "x")]), Err(ParamError::MissingProfile));
        // A fork claim's, and today's.
        assert_eq!(
            legacy(&[("source", "v")]),
            Ok(VolumeContext::Fork { source: "v".into() })
        );
        let p = VolumeParams::from_create("pvc-1", &map(&[("profile", "p")]), None).unwrap();
        assert_eq!(
            VolumeContext::parse(&p.handle(), &p.to_context()),
            Ok(VolumeContext::Claim(p.clone()))
        );
        // An identity record decides: no legacy key is read beside it.
        let mut mixed = p.to_context();
        mixed.insert("volume".into(), "x".into());
        assert!(VolumeContext::parse(&p.handle(), &mixed).is_err());
    }
}
