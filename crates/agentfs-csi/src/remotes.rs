//! The install's remotes (docs/csi.md, "Remotes and credentials"): each one
//! a **remote object**, the Secret `agentfs-remote-<remote>` in the
//! driver's namespace, which the node plugin reads by name, and only for
//! the remotes a StorageClass names (`homeRemote`, `mirrors`). Its owner
//! makes it, and a **grant** (a Role and RoleBinding naming that one
//! Secret) lets the node plugin read it.
//!
//! An object holds `config`, its one `[remote "<name>"]` section with no
//! file key; `claimNamespaces`, the namespaces whose claims may use it
//! (`*` for any); and the contents of each file the section uses, under the
//! git key's own name ([`FILE_KEYS`]). It may also give one claim a files
//! branch there ([`FilesBranch`]), which is no part of the copy: every
//! volume that uses the remote reads the copy. The node plugin writes them as the
//! remote's **node-state copy**, `<node-state>/remotes/<name>/`, which the
//! hosts read (they hold no API token): each file, then `config`, the
//! section with every file key set to its file's path there
//! ([`lay_out`]).
//!
//! Every refusal is a [`RemoteRefusal`]: at CreateVolume, which reads each
//! object afresh and writes no copy, and at each host start.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, DirBuilder};
use std::io;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use agentfs_contracts::identity::SERVER_REMOTE;
use agentfs_contracts::name::{Label, RemoteName};
use agentfs_engine::operator_settings::OperatorSettings;
use serde_json::Value;

use crate::bound_claim::ClaimName;
use crate::error::Error;
use crate::kube::{Kube, KubeError, is_object_name, secret_bytes};
use crate::params::NO_PATCH_REMOTE;
use crate::server_admin::write_atomic;

/// The prefix of every remote object's name: `agentfs-remote-<remote>`.
/// No name of the driver's own Secrets (`agentfs-git-server-install`,
/// `agentfs-home-<pv>`) starts with it.
pub const OBJECT_PREFIX: &str = "agentfs-remote-";

/// The longest remote name an object can carry: a Secret's name is at most
/// 253 characters.
pub const MAX_REMOTE: usize = 253 - OBJECT_PREFIX.len();

/// The data key of the remote's `[remote "<name>"]` section.
pub const CONFIG_KEY: &str = "config";

/// The data key of the namespaces whose claims may use the remote.
pub const NAMESPACES_KEY: &str = "claimNamespaces";

/// The data key of the one claim that has a files branch on the remote.
pub const FILES_BRANCH_CLAIM_KEY: &str = "filesBranchClaim";

/// The data key of that files branch: a `[remote "<name>"]` section of the
/// [`FILES_BRANCH_KEYS`] alone.
pub const FILES_BRANCH_KEY: &str = "filesBranch";

/// The git keys of a files branch (docs/branches.md).
pub const FILES_BRANCH_KEYS: [&str; 5] = [
    "agentfsFilesBranch",
    "agentfsFilesFolder",
    "agentfsFilesCheck",
    "agentfsFilesPattern",
    "agentfsGithubEnvironment",
];

/// The file keys an object may hold, each the contents of the file the git
/// key of that name points at.
pub const FILE_KEYS: [&str; 6] = [
    "agentfsCredentials",
    "agentfsCAInfo",
    "agentfsSshKey",
    "agentfsSshKeyPassphrase",
    "agentfsKnownHosts",
    "agentfsLfsCredentials",
];

/// The SSH agent's socket key: a path no Secret can supply.
const SSH_AGENT_KEY: &str = "agentfsSshAgent";

/// The runbook of every refusal.
pub const RUNBOOK: &str = "docs/runbooks/remote-objects.md";

/// Why a remote cannot be used. Each names its kind, the runbook's heading.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RemoteRefusal {
    #[error(
        "remote {remote}: {}, never a remote object's (reserved-name, {RUNBOOK})",
        if remote == NO_PATCH_REMOTE {
            "none is patchRemote's value for no patch remote, so it is reserved"
        } else {
            "agentfs-server is the reserved name of the chart's git server; name it with \
             homeRemote: agentfs-server or serverMirror"
        }
    )]
    ReservedName { remote: String },
    #[error(
        "remote {remote} cannot name a remote object: {OBJECT_PREFIX}{remote} must be a \
         Kubernetes object name (lowercase letters, digits, '-' and '.'; at most {MAX_REMOTE} \
         characters for the remote) (not-an-object-name, {RUNBOOK})"
    )]
    NotAnObjectName { remote: String },
    #[error(
        "remote {remote} has no remote object: create the Secret {OBJECT_PREFIX}{remote} in the \
         driver's namespace (missing, {RUNBOOK})"
    )]
    Missing { remote: String },
    #[error(
        "the node plugin may not read the remote object {OBJECT_PREFIX}{remote}, which may not \
         exist either: make the object and its grant, a Role and RoleBinding letting the node \
         plugin's account get, list and watch that one Secret (not-granted, {RUNBOOK})"
    )]
    NotGranted { remote: String },
    #[error("remote {remote}'s object: {why} (bad-definition, {RUNBOOK})")]
    BadDefinition { remote: String, why: String },
    #[error(
        "remote {remote}'s config sets {key}, a path: give the file's contents under the data \
         key {key} instead (path-in-config, {RUNBOOK})"
    )]
    PathInConfig { remote: String, key: String },
    #[error(
        "remote {remote}'s object holds the data key {key}, which is none of config, \
         claimNamespaces, filesBranch, filesBranchClaim, {}{} (unknown-data-key, {RUNBOOK})",
        FILE_KEYS.join(", "),
        if key == SSH_AGENT_KEY { "; no SSH agent socket comes from a Secret" } else { "" }
    )]
    UnknownDataKey { remote: String, key: String },
    #[error(
        "claim namespace {namespace} may not use remote {remote}: its claimNamespaces are \
         {allowed} (claim-namespace, {RUNBOOK})"
    )]
    ClaimNamespace {
        remote: String,
        namespace: String,
        allowed: String,
    },
    #[error(
        "remote {remote} admits claims by namespace, and this claim's namespace is unknown: run \
         csi-provisioner with --extra-create-metadata (claim-namespace-unknown, {RUNBOOK})"
    )]
    ClaimNamespaceUnknown { remote: String },
    /// The remote a class's `{pvcNamespace}` named, the claim's
    /// namespace's, is missing or not granted: the namespace has no
    /// remote of its own. Only CreateVolume says so.
    #[error(
        "claim namespace {namespace} has no remote of its own: the class mirrors each claim to \
         the remote named after its namespace ({{pvcNamespace}}), and the node plugin cannot read \
         {OBJECT_PREFIX}{namespace} ({why}): install charts/agentfs-remote with name: {namespace} \
         in the driver's namespace (no-namespace-remote, {RUNBOOK})"
    )]
    NoNamespaceRemote {
        namespace: String,
        why: &'static str,
    },
}

impl RemoteRefusal {
    /// The refusal's kind, as the runbook names it.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::ReservedName { .. } => "reserved-name",
            Self::NotAnObjectName { .. } => "not-an-object-name",
            Self::Missing { .. } => "missing",
            Self::NotGranted { .. } => "not-granted",
            Self::BadDefinition { .. } => "bad-definition",
            Self::PathInConfig { .. } => "path-in-config",
            Self::UnknownDataKey { .. } => "unknown-data-key",
            Self::ClaimNamespace { .. } => "claim-namespace",
            Self::ClaimNamespaceUnknown { .. } => "claim-namespace-unknown",
            Self::NoNamespaceRemote { .. } => "no-namespace-remote",
        }
    }
}

/// A refusal as a CSI call's error: a claim from a namespace the remote
/// does not admit is `PERMISSION_DENIED`; every other names something the
/// operator or the remote's owner fixes, `FAILED_PRECONDITION`, retried.
impl From<RemoteRefusal> for Error {
    fn from(refusal: RemoteRefusal) -> Self {
        match refusal {
            RemoteRefusal::ClaimNamespace { .. } => Self::PermissionDenied(refusal.to_string()),
            _ => Self::FailedPrecondition(refusal.to_string()),
        }
    }
}

/// The name of `remote`'s object, `agentfs-remote-<remote>`.
///
/// # Errors
///
/// [`RemoteRefusal::ReservedName`] for `agentfs-server` and `none`
/// (`patchRemote: none`, no patch remote);
/// [`RemoteRefusal::NotAnObjectName`] for a name no Secret can carry.
pub fn object_name(remote: &RemoteName) -> Result<String, RemoteRefusal> {
    let text = remote.as_str();
    if text == SERVER_REMOTE || text == NO_PATCH_REMOTE {
        return Err(RemoteRefusal::ReservedName {
            remote: text.to_owned(),
        });
    }
    let name = format!("{OBJECT_PREFIX}{text}");
    if text.len() > MAX_REMOTE || !is_object_name(&name) {
        return Err(RemoteRefusal::NotAnObjectName {
            remote: text.to_owned(),
        });
    }
    Ok(name)
}

/// The namespaces whose claims may use a remote (`claimNamespaces`):
/// `*`, any; else a comma-separated list. Required: an object without it
/// is refused, so none is open by omission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimNamespaces {
    Any,
    Only(BTreeSet<Label>),
}

impl ClaimNamespaces {
    /// `*`, or one or more namespaces separated by commas (spaces around
    /// each are ignored).
    ///
    /// # Errors
    ///
    /// Why the text is neither.
    pub fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim();
        if text == "*" {
            return Ok(Self::Any);
        }
        let mut only = BTreeSet::new();
        for part in text.split(',') {
            let part = part.trim();
            if part.is_empty() || part == "*" {
                return Err(format!(
                    "claimNamespaces {text:?} is neither \"*\" nor a comma-separated list of \
                     namespaces"
                ));
            }
            let namespace =
                Label::parse(part).map_err(|e| format!("claimNamespaces names {part:?}: {e}"))?;
            only.insert(namespace);
        }
        Ok(Self::Only(only))
    }

    /// Whether a claim in `namespace` may use the remote.
    pub fn admits(&self, namespace: &Label) -> bool {
        match self {
            Self::Any => true,
            Self::Only(only) => only.contains(namespace),
        }
    }
}

impl std::fmt::Display for ClaimNamespaces {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Any => f.write_str("*"),
            Self::Only(only) => {
                let names: Vec<&str> = only.iter().map(Label::as_str).collect();
                f.write_str(&names.join(","))
            }
        }
    }
}

/// A remote object's data, each key's bytes.
pub type ObjectData = BTreeMap<String, Vec<u8>>;

/// A files branch on a remote, for one claim's volume: a branch shows one
/// volume, and a remote serves many.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilesBranch {
    pub claim: ClaimName,
    /// Its section, as given: what that volume's settings include beside
    /// the remote's copy.
    section: String,
}

impl FilesBranch {
    /// The file the claim's volume includes: the section under a comment
    /// that names the claim, so a later start that cannot ask the API knows
    /// whose it was.
    pub fn text(&self) -> String {
        format!("# {}\n{}", self.claim, self.section)
    }

    /// What [`Self::text`] wrote; none for anything else.
    pub fn read(text: &str) -> Option<Self> {
        let (claim, section) = text.strip_prefix("# ")?.split_once('\n')?;
        Some(Self {
            claim: ClaimName::parse(claim).ok()?,
            section: section.to_owned(),
        })
    }
}

/// One remote object, its keys parsed. Its `config` is checked only once
/// written out ([`lay_out`], [`check`]), as git reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteObject {
    pub remote: RemoteName,
    config: String,
    pub claim_namespaces: ClaimNamespaces,
    /// The files branch keys it holds, not judged yet
    /// ([`Self::files_branch`]).
    branch: ObjectData,
    /// Each file key's contents, by key.
    files: BTreeMap<&'static str, Vec<u8>>,
}

impl RemoteObject {
    /// The object of `remote` from its data.
    ///
    /// # Errors
    ///
    /// [`RemoteRefusal::UnknownDataKey`] for a key that is none of
    /// [`CONFIG_KEY`], [`NAMESPACES_KEY`], [`FILES_BRANCH_KEY`],
    /// [`FILES_BRANCH_CLAIM_KEY`] and [`FILE_KEYS`];
    /// [`RemoteRefusal::BadDefinition`] for a missing or unreadable
    /// `config` or `claimNamespaces`. What is wrong with its files branch
    /// is told by [`Self::files_branch`] alone: one claim's extra costs no
    /// other volume the remote.
    pub fn parse(remote: &RemoteName, data: &ObjectData) -> Result<Self, RemoteRefusal> {
        let bad = |why: String| RemoteRefusal::BadDefinition {
            remote: remote.as_str().to_owned(),
            why,
        };
        let mut files = BTreeMap::new();
        let mut branch = ObjectData::new();
        for (key, value) in data {
            if key == CONFIG_KEY || key == NAMESPACES_KEY {
                continue;
            }
            if key == FILES_BRANCH_KEY || key == FILES_BRANCH_CLAIM_KEY {
                branch.insert(key.clone(), value.clone());
                continue;
            }
            match FILE_KEYS.iter().find(|k| **k == key) {
                Some(k) => {
                    files.insert(*k, value.clone());
                }
                None => {
                    return Err(RemoteRefusal::UnknownDataKey {
                        remote: remote.as_str().to_owned(),
                        key: key.clone(),
                    });
                }
            }
        }
        let text = |key: &str| -> Result<String, RemoteRefusal> {
            let bytes = data.get(key).ok_or_else(|| {
                bad(format!(
                    "it has no {key}{}",
                    if key == NAMESPACES_KEY {
                        ": name the namespaces whose claims may use it, or \"*\" for any"
                    } else {
                        ": its [remote \"<name>\"] section, with its url"
                    }
                ))
            })?;
            String::from_utf8(bytes.clone()).map_err(|_| bad(format!("its {key} is not UTF-8")))
        };
        let config = text(CONFIG_KEY)?;
        let claim_namespaces = ClaimNamespaces::parse(&text(NAMESPACES_KEY)?).map_err(bad)?;
        Ok(Self {
            remote: remote.clone(),
            config,
            claim_namespaces,
            branch,
            files,
        })
    }

    /// The files branch it gives one claim, checked as git reads it, beside
    /// the config of the remote's copy in `dir`, in the file `scratch`
    /// (removed again); none when it holds neither key.
    ///
    /// # Errors
    ///
    /// Why it cannot be given: one key without the other, no claim's name,
    /// or a section that sets another key or binds no branch.
    pub fn files_branch(&self, dir: &Path, scratch: &Path) -> Result<Option<FilesBranch>, String> {
        if self.branch.is_empty() {
            return Ok(None);
        }
        let text = |key: &str| {
            let bytes = self.branch.get(key).ok_or(format!("it has no {key}"))?;
            String::from_utf8(bytes.clone()).map_err(|_| format!("its {key} is not UTF-8"))
        };
        let branch = FilesBranch {
            claim: ClaimName::parse(&text(FILES_BRANCH_CLAIM_KEY)?)?,
            section: text(FILES_BRANCH_KEY)?,
        };
        let write = |text: &str| write_atomic(scratch, text.as_bytes(), 0o600);
        let checked = write(&branch.section)
            .map_err(|e| e.to_string())
            .and_then(|()| check_branch_keys(&self.remote, scratch))
            .and_then(|()| {
                write(&format!("{}{}", self.composed(dir), branch.section))
                    .map_err(|e| e.to_string())
            })
            .and_then(|()| check_branch(scratch));
        let _ = fs::remove_file(scratch);
        checked.map(|()| Some(branch))
    }

    /// Whether a claim in `namespace` may use the remote; `None`, a claim
    /// whose namespace is unknown, is refused.
    ///
    /// # Errors
    ///
    /// [`RemoteRefusal::ClaimNamespace`], naming the allowed ones, or
    /// [`RemoteRefusal::ClaimNamespaceUnknown`].
    pub fn admits(&self, namespace: Option<&Label>) -> Result<(), RemoteRefusal> {
        let remote = self.remote.as_str().to_owned();
        let namespace = namespace.ok_or(RemoteRefusal::ClaimNamespaceUnknown {
            remote: remote.clone(),
        })?;
        if self.claim_namespaces.admits(namespace) {
            Ok(())
        } else {
            Err(RemoteRefusal::ClaimNamespace {
                remote,
                namespace: namespace.as_str().to_owned(),
                allowed: self.claim_namespaces.to_string(),
            })
        }
    }

    /// The config the hosts include, its files in `dir`: the object's
    /// section as given, then a section of its own setting each file key
    /// to `<dir>/<key>`.
    fn composed(&self, dir: &Path) -> String {
        let mut text = self.config.clone();
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        if !self.files.is_empty() {
            text.push_str(&format!("[remote \"{}\"]\n", self.remote.as_str()));
            for key in self.files.keys() {
                let path = dir.join(key).display().to_string();
                let quoted = path.replace('\\', "\\\\").replace('"', "\\\"");
                text.push_str(&format!("\t{key} = \"{quoted}\"\n"));
            }
        }
        text
    }
}

/// A copy or a check that did not finish.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LayOutError {
    #[error(transparent)]
    Refused(#[from] RemoteRefusal),
    #[error("{0}")]
    Io(String),
}

impl From<LayOutError> for Error {
    fn from(e: LayOutError) -> Self {
        match e {
            LayOutError::Refused(refusal) => refusal.into(),
            LayOutError::Io(e) => Self::Internal(e),
        }
    }
}

fn io_error(what: impl std::fmt::Display) -> impl FnOnce(io::Error) -> LayOutError {
    move |e| LayOutError::Io(format!("{what}: {e}"))
}

/// A directory, mode 0700, made with its parents.
fn make_dir(dir: &Path) -> Result<(), LayOutError> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(io_error(format!("creating {}", dir.display())))?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
        .map_err(io_error(format!("setting the mode of {}", dir.display())))
}

/// The name of the config being checked, beside where it goes.
const CHECKED: &str = "config.new";

/// `object`'s copy in `dir` (0700): each file (0600), then `config`
/// (0600), each written whole and renamed into place, so a host never
/// reads a `config` naming a file not yet written. The config is written
/// and checked first ([`check`]): a refused one changes nothing. Files
/// the object no longer holds are removed after. Its path, `<dir>/config`.
///
/// # Errors
///
/// [`LayOutError::Refused`] for a refused config; [`LayOutError::Io`].
pub fn lay_out(object: &RemoteObject, dir: &Path) -> Result<PathBuf, LayOutError> {
    make_dir(dir)?;
    let staged = dir.join(CHECKED);
    checked(object, dir, &staged)?;
    let write = |path: &Path, bytes: &[u8]| {
        write_atomic(path, bytes, 0o600).map_err(|e| LayOutError::Io(e.to_string()))
    };
    for (key, bytes) in &object.files {
        write(&dir.join(key), bytes)?;
    }
    let config = dir.join(CONFIG_KEY);
    fs::rename(&staged, &config).map_err(io_error(format!("renaming {}", staged.display())))?;
    fs::File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(io_error(format!("syncing {}", dir.display())))?;
    for entry in fs::read_dir(dir).map_err(io_error(format!("reading {}", dir.display())))? {
        let entry = entry.map_err(io_error(format!("reading {}", dir.display())))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let kept = name == CONFIG_KEY || object.files.contains_key(name.as_str());
        if !kept && !name.starts_with('.') {
            fs::remove_file(entry.path())
                .map_err(io_error(format!("removing {}", entry.path().display())))?;
        }
    }
    Ok(config)
}

/// Checks `object`'s config as a copy in `dir` would hold it, writing
/// only the config, to `scratch` (a file), removed after.
///
/// # Errors
///
/// As [`lay_out`].
pub fn check(object: &RemoteObject, dir: &Path, scratch: &Path) -> Result<(), LayOutError> {
    if let Some(parent) = scratch.parent() {
        make_dir(parent)?;
    }
    let result = checked(object, dir, scratch);
    match fs::remove_file(scratch) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            return Err(io_error(format!("removing {}", scratch.display()))(e));
        }
        _ => {}
    }
    result
}

/// Writes `object`'s config, its files in `dir`, to `at` (0600) and
/// checks it as git reads it; a refused one is removed.
fn checked(object: &RemoteObject, dir: &Path, at: &Path) -> Result<(), LayOutError> {
    write_atomic(at, object.composed(dir).as_bytes(), 0o600)
        .map_err(|e| LayOutError::Io(e.to_string()))?;
    let result = check_config(object, at);
    if result.is_err() {
        let _ = fs::remove_file(at);
    }
    result
}

/// The files branch's section, alone at `path`, sets only the
/// [`FILES_BRANCH_KEYS`] of `remote`'s own section: what one claim is given
/// changes nothing else of a remote.
fn check_branch_keys(remote: &RemoteName, path: &Path) -> Result<(), String> {
    let settings = OperatorSettings::read_file(path).map_err(|e| e.to_string())?;
    if !settings.includes().is_empty() {
        return Err("it sets include.path".into());
    }
    let section = format!("remote.{}.", remote.as_str());
    let own = |key: &str| {
        key.strip_prefix(&section).is_some_and(|variable| {
            FILES_BRANCH_KEYS
                .iter()
                .any(|k| k.eq_ignore_ascii_case(variable))
        })
    };
    match settings.entries().find(|(key, _)| !own(key)) {
        None => Ok(()),
        Some((key, _)) => Err(format!(
            "it sets {key}: it is one [remote \"{}\"] section of {}",
            remote.as_str(),
            FILES_BRANCH_KEYS.join(", ")
        )),
    }
}

/// The remote's config and its files branch, together at `path`, bind the
/// remote with that branch and leave nothing out.
fn check_branch(path: &Path) -> Result<(), String> {
    let settings = OperatorSettings::read_file(path).map_err(|e| e.to_string())?;
    let remotes = settings.remotes();
    if let Some(left) = remotes.left_out.first() {
        return Err(format!("{} = {}: {}", left.key, left.value, left.why));
    }
    match remotes.mirrored.as_slice() {
        [spec] if spec.branch.is_some() => Ok(()),
        _ => Err("it names no agentfsFilesBranch".into()),
    }
}

/// The checks of a composed config at `path`: it sets no include; the
/// object's own section sets no file key (only the section the plugin
/// appends does, its last entries); it sets only keys of its own
/// `[remote "<name>"]` section; it binds exactly that one mirrored remote
/// with nothing left out; and it publishes no branch.
fn check_config(object: &RemoteObject, path: &Path) -> Result<(), LayOutError> {
    let name = &object.remote;
    let bad = |why: String| RemoteRefusal::BadDefinition {
        remote: name.as_str().to_owned(),
        why,
    };
    let settings = OperatorSettings::read_file(path).map_err(|e| bad(format!("{e}")))?;
    if !settings.includes().is_empty() {
        return Err(bad(
            "its config sets include.path: a remote is one section, with no includes".into(),
        )
        .into());
    }
    let section = format!("remote.{}.", name.as_str());
    let entries: Vec<(&str, &str)> = settings.entries().collect();
    let given = entries.len().saturating_sub(object.files.len());
    for (key, _) in &entries[..given] {
        if let Some(variable) = key.strip_prefix(&section)
            && let Some(file_key) = FILE_KEYS
                .iter()
                .chain([&SSH_AGENT_KEY])
                .find(|k| k.eq_ignore_ascii_case(variable))
        {
            return Err(RemoteRefusal::PathInConfig {
                remote: name.as_str().to_owned(),
                key: (*file_key).to_owned(),
            }
            .into());
        }
    }
    for (key, _) in &entries {
        let own = key
            .strip_prefix(&section)
            .is_some_and(|variable| !variable.is_empty() && !variable.contains('.'));
        if !own {
            return Err(bad(format!(
                "its config sets {key}: a remote's config sets only keys of its own [remote \
                 \"{}\"] section",
                name.as_str()
            ))
            .into());
        }
    }
    let remotes = settings.remotes();
    if let Some(left) = remotes.left_out.first() {
        return Err(bad(format!(
            "{} = {} leaves it out: {}",
            left.key, left.value, left.why
        ))
        .into());
    }
    match remotes.mirrored.as_slice() {
        [spec] if spec.name == *name => {
            if spec.published.is_some() {
                return Err(bad(
                    "its config sets agentfsRootBranch: a published branch belongs to one \
                     volume, and a remote is shared by every volume of every class that names \
                     it; remove it"
                        .into(),
                )
                .into());
            }
            if spec.branch.is_some() {
                return Err(bad(
                    "its config sets agentfsFilesBranch: a files branch shows one volume, and a \
                     remote is shared by every volume of every class that names it; give it \
                     under the data key filesBranch, and the one claim it is for under \
                     filesBranchClaim"
                        .into(),
                )
                .into());
            }
            Ok(())
        }
        _ => Err(bad(format!(
            "its config defines no remote {}: it holds [remote \"{}\"] with its url",
            name.as_str(),
            name.as_str()
        ))
        .into()),
    }
}

/// Removes the copy in `dir`; none is no error.
///
/// # Errors
///
/// [`LayOutError::Io`].
pub fn remove_copy(dir: &Path) -> Result<(), LayOutError> {
    match fs::remove_dir_all(dir) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            Err(io_error(format!("removing {}", dir.display()))(e))
        }
        _ => Ok(()),
    }
}

/// Why a remote object was not read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SourceError {
    /// The API refused the read (403): no grant names the object.
    #[error("{0}")]
    NotGranted(String),
    /// No answer, or one that can pass (a 5xx, a timeout).
    #[error("{0}")]
    Unreached(String),
}

/// What a watch round saw of one object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// The object as it is now.
    Object(ObjectData),
    /// It does not exist (deleted, or a list that does not hold it).
    Deleted,
    /// Nothing changed this round.
    Quiet,
}

/// Where the node plugin reads remote objects: the Kubernetes API in a
/// pod ([`LiveRemotes`]).
#[tonic::async_trait]
pub trait RemoteSource: Send + Sync + std::fmt::Debug {
    /// The data of the object named `object`; `None` when it does not
    /// exist (404).
    async fn read(&self, object: &str) -> Result<Option<ObjectData>, SourceError>;

    /// One round of a watch of `object` from `version` (`None`: read it
    /// whole first and set `version`), ending when the source ends it:
    /// its last change.
    async fn next_change(
        &self,
        object: &str,
        version: &mut Option<String>,
    ) -> Result<Change, SourceError>;
}

/// No source: a node plugin outside a pod (csi-sanity). Every read is
/// unreached, so only a class that names no remote serves.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoRemotes;

const NO_SOURCE: &str =
    "this node plugin runs outside a pod and reads no remote object (no Kubernetes API)";

#[tonic::async_trait]
impl RemoteSource for NoRemotes {
    async fn read(&self, _: &str) -> Result<Option<ObjectData>, SourceError> {
        Err(SourceError::Unreached(NO_SOURCE.into()))
    }

    async fn next_change(&self, _: &str, _: &mut Option<String>) -> Result<Change, SourceError> {
        Err(SourceError::Unreached(NO_SOURCE.into()))
    }
}

/// Remote objects through the Kubernetes API, as Secrets of `namespace`,
/// each read by its name: a `get`, and a list and watch with the field
/// selector `metadata.name=<object>`, which a grant's `resourceNames`
/// admits.
#[derive(Debug, Clone)]
pub struct LiveRemotes {
    pub kube: Kube,
    pub namespace: String,
}

impl LiveRemotes {
    fn collection(&self, object: &str) -> String {
        format!(
            "/api/v1/namespaces/{}/secrets?fieldSelector=metadata.name%3D{object}",
            self.namespace
        )
    }
}

fn source_error(e: KubeError) -> SourceError {
    match e {
        KubeError::Refused { status: 403, .. } => SourceError::NotGranted(e.to_string()),
        e => SourceError::Unreached(e.to_string()),
    }
}

#[tonic::async_trait]
impl RemoteSource for LiveRemotes {
    async fn read(&self, object: &str) -> Result<Option<ObjectData>, SourceError> {
        let path = format!("/api/v1/namespaces/{}/secrets/{object}", self.namespace);
        Ok(self
            .kube
            .get(&path)
            .await
            .map_err(source_error)?
            .map(|secret| secret_bytes(&secret)))
    }

    async fn next_change(
        &self,
        object: &str,
        version: &mut Option<String>,
    ) -> Result<Change, SourceError> {
        use tokio_stream::StreamExt as _;
        let path = self.collection(object);
        let Some(from) = version.clone() else {
            let (items, at) = self.kube.list(&path).await.map_err(source_error)?;
            *version = Some(at);
            return Ok(of_list(&items, object));
        };
        let mut events = self.kube.watch(&path, &from).await.map_err(source_error)?;
        let mut change = Change::Quiet;
        while let Some(event) = events.next().await {
            let (object_seen, next) = match event.map_err(source_error)? {
                crate::kube::WatchEvent::Added(o) | crate::kube::WatchEvent::Modified(o) => {
                    (o.clone(), Change::Object(secret_bytes(&o)))
                }
                crate::kube::WatchEvent::Deleted(o) => (o, Change::Deleted),
                crate::kube::WatchEvent::Gone => {
                    // The version is gone: the next round reads it whole.
                    *version = None;
                    return Ok(change);
                }
            };
            if let Some(at) = object_seen["metadata"]["resourceVersion"].as_str() {
                *version = Some(at.to_owned());
            }
            change = next;
        }
        Ok(change)
    }
}

/// What a list of one object's name says of it.
fn of_list(items: &[Value], object: &str) -> Change {
    items
        .iter()
        .find(|item| item["metadata"]["name"].as_str() == Some(object))
        .map_or(Change::Deleted, |item| Change::Object(secret_bytes(item)))
}

/// Remote objects held in memory, for tests and tools that run a node
/// plugin without a cluster: each object's data, or the error its read
/// answers. A watch round answers at once with what is held now.
#[derive(Debug, Default)]
pub struct FixedRemotes {
    objects: std::sync::Mutex<BTreeMap<String, Result<ObjectData, SourceError>>>,
    changed: tokio::sync::Notify,
    /// Whether an object not held answers 403 instead of 404
    /// ([`FixedRemotes::grant_only_held`]).
    only_held_granted: std::sync::atomic::AtomicBool,
}

impl FixedRemotes {
    /// Sets `remote`'s object to `data` (its keys and text values).
    pub fn set(&self, remote: &str, data: &[(&str, &str)]) {
        let data = data
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.as_bytes().to_vec()))
            .collect();
        self.put(remote, Ok(data));
    }

    /// Makes every read of `remote`'s object answer `error`.
    pub fn fail(&self, remote: &str, error: SourceError) {
        self.put(remote, Err(error));
    }

    /// Deletes `remote`'s object.
    pub fn delete(&self, remote: &str) {
        self.objects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&format!("{OBJECT_PREFIX}{remote}"));
        self.changed.notify_waiters();
    }

    /// Makes a read of an object not held answer
    /// [`SourceError::NotGranted`], as the Kubernetes API answers the node
    /// plugin about a Secret no grant names: in a cluster, a remote that
    /// was never installed has neither its object nor its grant.
    pub fn grant_only_held(&self) {
        self.only_held_granted
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    fn put(&self, remote: &str, value: Result<ObjectData, SourceError>) {
        self.objects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(format!("{OBJECT_PREFIX}{remote}"), value);
        self.changed.notify_waiters();
    }

    fn now(&self, object: &str) -> Result<Option<ObjectData>, SourceError> {
        let held = self
            .objects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(object)
            .cloned();
        match held {
            None if self
                .only_held_granted
                .load(std::sync::atomic::Ordering::Relaxed) =>
            {
                Err(SourceError::NotGranted(format!(
                    "secrets \"{object}\" is forbidden"
                )))
            }
            held => held.transpose(),
        }
    }
}

#[tonic::async_trait]
impl RemoteSource for FixedRemotes {
    async fn read(&self, object: &str) -> Result<Option<ObjectData>, SourceError> {
        self.now(object)
    }

    async fn next_change(
        &self,
        object: &str,
        version: &mut Option<String>,
    ) -> Result<Change, SourceError> {
        if version.is_some() {
            self.changed.notified().await;
        }
        *version = Some(String::new());
        Ok(self.now(object)?.map_or(Change::Deleted, Change::Object))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(text: &str) -> RemoteName {
        RemoteName::parse(text).unwrap()
    }

    fn data(pairs: &[(&str, &str)]) -> ObjectData {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.as_bytes().to_vec()))
            .collect()
    }

    const ORIGIN: &str = "[remote \"origin\"]\n\turl = https://git.example.com/a.git\n";

    fn origin(extra: &[(&str, &str)]) -> ObjectData {
        let mut d = data(&[(CONFIG_KEY, ORIGIN), (NAMESPACES_KEY, "*")]);
        d.extend(data(extra));
        d
    }

    /// The object name is the prefix and the remote; the reserved name, a
    /// name with an uppercase letter or '_', and one over 238 characters
    /// are refused, each by its kind.
    ///
    /// Mutation: drop the length bound → the 239-character name passes.
    #[test]
    fn object_names() {
        assert_eq!(
            object_name(&name("origin")).unwrap(),
            "agentfs-remote-origin"
        );
        assert_eq!(object_name(&name("a.b-c")).unwrap(), "agentfs-remote-a.b-c");
        assert_eq!(
            object_name(&name(&"o".repeat(MAX_REMOTE))).unwrap().len(),
            253
        );
        assert_eq!(
            object_name(&name(SERVER_REMOTE)).unwrap_err().kind(),
            "reserved-name"
        );
        for bad in ["Origin", "a_b", "a-", "a.-b", &"o".repeat(MAX_REMOTE + 1)] {
            assert_eq!(
                object_name(&name(bad)).unwrap_err().kind(),
                "not-an-object-name",
                "{bad}"
            );
        }
    }

    /// `*` admits any namespace, a list only its own; an empty value, an
    /// empty element or `*` in a list is refused.
    #[test]
    fn claim_namespaces() {
        let ns = |t: &str| Label::parse(t).unwrap();
        assert!(ClaimNamespaces::parse(" * ").unwrap().admits(&ns("any")));
        let only = ClaimNamespaces::parse("apps, tools").unwrap();
        assert!(only.admits(&ns("apps")) && only.admits(&ns("tools")));
        assert!(!only.admits(&ns("other")));
        assert_eq!(only.to_string(), "apps,tools");
        for bad in ["", "a,,b", "a,*", " "] {
            assert!(ClaimNamespaces::parse(bad).is_err(), "{bad:?}");
        }
    }

    /// A claim's namespace is judged by the object: admitted, refused
    /// naming the allowed ones, and unknown (no metadata) refused. The
    /// refusals are PERMISSION_DENIED and FAILED_PRECONDITION.
    #[test]
    fn a_claim_namespace_is_judged() {
        let mut d = origin(&[]);
        d.insert(NAMESPACES_KEY.into(), b"apps".to_vec());
        let object = RemoteObject::parse(&name("origin"), &d).unwrap();
        let apps = Label::parse("apps").unwrap();
        let other = Label::parse("other").unwrap();
        object.admits(Some(&apps)).unwrap();
        let refused = object.admits(Some(&other)).unwrap_err();
        assert_eq!(refused.kind(), "claim-namespace");
        assert!(
            refused.to_string().contains("claimNamespaces are apps"),
            "{refused}"
        );
        assert!(matches!(Error::from(refused), Error::PermissionDenied(_)));
        let unknown = object.admits(None).unwrap_err();
        assert_eq!(unknown.kind(), "claim-namespace-unknown");
        assert!(matches!(Error::from(unknown), Error::FailedPrecondition(_)));
    }

    /// The data keys: an unknown key and `agentfsSshAgent` are refused;
    /// a missing config or claimNamespaces is a bad definition, so an
    /// object with no namespaces is never open to all.
    #[test]
    fn data_keys() {
        let remote = name("origin");
        for key in ["agentfsSshAgent", "token", "url"] {
            let e = RemoteObject::parse(&remote, &origin(&[(key, "x")])).unwrap_err();
            assert_eq!(e.kind(), "unknown-data-key", "{key}");
        }
        let e = RemoteObject::parse(&remote, &origin(&[("agentfsSshAgent", "x")])).unwrap_err();
        assert!(e.to_string().contains("no SSH agent socket"), "{e}");
        let e = RemoteObject::parse(&remote, &data(&[(CONFIG_KEY, ORIGIN)])).unwrap_err();
        assert_eq!(e.kind(), "bad-definition");
        assert!(e.to_string().contains("no claimNamespaces"), "{e}");
        let e = RemoteObject::parse(&remote, &data(&[(NAMESPACES_KEY, "*")])).unwrap_err();
        assert!(e.to_string().contains("no config"), "{e}");
        RemoteObject::parse(&remote, &origin(&[("agentfsCredentials", "u")])).unwrap();
    }

    /// A files branch and the claim it is for: both keys or neither, the
    /// claim named whole, and a section that binds, of its own keys alone. A
    /// bad one is told, and the remote's copy, which every other volume
    /// reads, is laid out all the same and never holds it.
    ///
    /// Mutations: check no key of the section → its url passes; refuse the
    /// object for it → the remote is lost to every volume.
    #[test]
    fn a_files_branch_is_one_claims() {
        const BRANCH: &str = "[remote \"origin\"]\n\tagentfsFilesBranch = main\n\t\
                              agentfsFilesFolder = config\n\t\
                              agentfsFilesPattern = *\n\t\
                              agentfsFilesPattern = !logs/\n\t\
                              agentfsGithubEnvironment = live\n";
        let root = tempfile::tempdir().unwrap();
        let scratch = root.path().join("scratch");
        let judged = |extra: &[(&str, &str)]| {
            let object = RemoteObject::parse(&name("origin"), &origin(extra)).unwrap();
            let dir = root.path().join("origin");
            let config = lay_out(&object, &dir).unwrap();
            let copy = fs::read_to_string(config).unwrap();
            assert!(!copy.contains("Files"), "{copy}");
            let branch = object.files_branch(&dir, &scratch);
            assert!(!scratch.exists());
            branch
        };
        assert_eq!(judged(&[]), Ok(None));
        let claim = (FILES_BRANCH_CLAIM_KEY, "apps/data");
        let given = judged(&[claim, (FILES_BRANCH_KEY, BRANCH)])
            .unwrap()
            .unwrap();
        assert_eq!(given.claim.to_string(), "apps/data");
        assert_eq!(given.section, BRANCH);
        assert_eq!(FilesBranch::read(&given.text()), Some(given));
        assert_eq!(FilesBranch::read(BRANCH), None);
        // An SSH remote binds only with its keys, which the copy names.
        let ssh = "[remote \"origin\"]\n\turl = ssh://git@h.example/r.git\n";
        let ssh = judged(&[
            claim,
            (FILES_BRANCH_KEY, BRANCH),
            (CONFIG_KEY, ssh),
            ("agentfsSshKey", "k"),
            ("agentfsKnownHosts", "h.example ssh-ed25519 AAAA\n"),
        ]);
        assert!(matches!(ssh, Ok(Some(_))), "{ssh:?}");
        let url = format!("{BRANCH}\turl = /elsewhere\n");
        let other = BRANCH.replace("origin", "other");
        let include = format!("{BRANCH}[include]\n\tpath = /none\n");
        let rooted = BRANCH.replace("= config", "= /config");
        let chooses_none = BRANCH.replace("= *", "= !a");
        let no_folder = "[remote \"origin\"]\n\tagentfsFilesBranch = main\n";
        for (extra, says) in [
            (vec![claim], "it has no filesBranch"),
            (
                vec![(FILES_BRANCH_KEY, BRANCH)],
                "it has no filesBranchClaim",
            ),
            (
                vec![(FILES_BRANCH_CLAIM_KEY, "data"), (FILES_BRANCH_KEY, BRANCH)],
                "<namespace>/<claim>",
            ),
            (vec![claim, (FILES_BRANCH_KEY, &url)], "remote.origin.url"),
            (vec![claim, (FILES_BRANCH_KEY, &other)], "remote.other."),
            (vec![claim, (FILES_BRANCH_KEY, &include)], "include.path"),
            (vec![claim, (FILES_BRANCH_KEY, &rooted)], "/config"),
            (
                vec![claim, (FILES_BRANCH_KEY, &chooses_none)],
                "agentfsFilesPattern",
            ),
            (vec![claim, (FILES_BRANCH_KEY, "")], "no agentfsFilesBranch"),
            (
                vec![claim, (FILES_BRANCH_KEY, no_folder)],
                "agentfsFilesFolder is not set",
            ),
        ] {
            let why = judged(&extra).unwrap_err();
            assert!(why.contains(says), "{why}");
        }
    }

    /// A copy: the directory 0700, each file 0600 with the object's bytes,
    /// and `config` naming each file by its path there; the hosts read it
    /// as a mirrored remote with those files. A later object without a
    /// file removes it; a refused object leaves the copy as it was.
    ///
    /// Mutation: write config without the file keys → the credentials are
    /// not bound.
    #[test]
    fn a_copy_is_laid_out_and_replaced() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("remotes/origin");
        let object = RemoteObject::parse(
            &name("origin"),
            &origin(&[
                ("agentfsCredentials", "username=u\npassword=p\n"),
                ("agentfsCAInfo", "ca"),
            ]),
        )
        .unwrap();
        let config = lay_out(&object, &dir).unwrap();
        assert_eq!(config, dir.join("config"));
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        for file in ["config", "agentfsCredentials", "agentfsCAInfo"] {
            assert_eq!(mode(&dir.join(file)), 0o600, "{file}");
        }
        assert_eq!(
            fs::read_to_string(dir.join("agentfsCredentials")).unwrap(),
            "username=u\npassword=p\n"
        );
        let settings = OperatorSettings::read_file(&config).unwrap();
        let remotes = settings.remotes();
        assert!(remotes.left_out.is_empty(), "{remotes:?}");
        let spec = &remotes.mirrored[0];
        assert_eq!(spec.files.credentials, Some(dir.join("agentfsCredentials")));
        assert_eq!(spec.files.ca_info, Some(dir.join("agentfsCAInfo")));

        // Rotated, and the CA dropped: the credentials replaced, the CA gone.
        let rotated = RemoteObject::parse(
            &name("origin"),
            &origin(&[("agentfsCredentials", "username=u\npassword=q\n")]),
        )
        .unwrap();
        lay_out(&rotated, &dir).unwrap();
        assert!(
            fs::read_to_string(dir.join("agentfsCredentials"))
                .unwrap()
                .contains("password=q")
        );
        assert!(!dir.join("agentfsCAInfo").exists());
        assert!(!dir.join(CHECKED).exists());

        // Refused: nothing of the copy changes.
        let before = fs::read_to_string(&config).unwrap();
        let bad = RemoteObject::parse(
            &name("origin"),
            &data(&[
                (
                    CONFIG_KEY,
                    "[remote \"origin\"]\n\turl = https://h/a.git\n\tagentfsRootBranch = main\n",
                ),
                (NAMESPACES_KEY, "*"),
                ("agentfsCredentials", "username=u\npassword=r\n"),
            ]),
        )
        .unwrap();
        let e = lay_out(&bad, &dir).unwrap_err();
        assert!(e.to_string().contains("agentfsRootBranch"), "{e}");
        assert_eq!(fs::read_to_string(&config).unwrap(), before);
        assert!(
            fs::read_to_string(dir.join("agentfsCredentials"))
                .unwrap()
                .contains("password=q"),
            "a refused object writes no file"
        );
        assert!(!dir.join(CHECKED).exists());
        remove_copy(&dir).unwrap();
        assert!(!dir.exists());
        remove_copy(&dir).unwrap();
    }

    /// Every refusal of a config, each by its kind and reason, through the
    /// check CreateVolume runs (nothing left in the scratch file).
    #[test]
    fn every_config_refusal() {
        let root = tempfile::tempdir().unwrap();
        let cases: &[(&str, &str, &str, &str)] = &[
            (
                "a",
                "[agentfs]\n\toverlayLimit = 1g\n[remote \"a\"]\n\turl = https://h/a.git\n",
                "bad-definition",
                "agentfs.overlaylimit",
            ),
            (
                "b",
                "[remote \"b\"]\n\turl = https://h/b.git\n[remote \"x\"]\n\turl = https://h/x.git\n",
                "bad-definition",
                "remote.x.url",
            ),
            (
                "c",
                "[include]\n\tpath = /etc/other\n[remote \"c\"]\n\turl = https://h/c.git\n",
                "bad-definition",
                "include",
            ),
            (
                "d",
                "[remote \"other\"]\n\turl = https://h/d.git\n",
                "bad-definition",
                "remote.other.url",
            ),
            (
                "e",
                "[remote \"e\"]\n\turl = https://h/e.git\n\tagentfsCredentials = /etc/c\n",
                "path-in-config",
                "agentfsCredentials",
            ),
            (
                "f",
                "[remote \"f\"]\n\tpushurl = https://h/f.git\n",
                "bad-definition",
                "defines no remote f",
            ),
            (
                "g",
                "[remote \"g\"]\n\turl = ssh://git@h/g.git\n\tagentfssshagent = /run/agent\n",
                "path-in-config",
                "agentfsSshAgent",
            ),
            (
                "h",
                "[remote \"h\"]\n\turl = https://h/h.git\n\tagentfsRootBranch = main\n",
                "bad-definition",
                "agentfsRootBranch",
            ),
            (
                "i",
                "[remote \"i\"]\n\turl = https://h/i.git\n\tagentfsFilesBranch = main\n\t\
                 agentfsFilesFolder = c\n",
                "bad-definition",
                "agentfsFilesBranch",
            ),
        ];
        for (remote, config, kind, why) in cases {
            let object = RemoteObject::parse(
                &name(remote),
                &data(&[(CONFIG_KEY, config), (NAMESPACES_KEY, "*")]),
            )
            .unwrap();
            let scratch = root.path().join("check/config");
            let e = check(&object, &root.path().join(remote), &scratch).unwrap_err();
            let LayOutError::Refused(refusal) = &e else {
                panic!("{remote}: {e}")
            };
            assert_eq!(refusal.kind(), *kind, "{remote}: {e}");
            assert!(e.to_string().contains(why), "{remote}: {e}");
            assert!(!scratch.exists(), "{remote}");
        }
        // A login over http:// is judged with the files the object holds.
        let object = RemoteObject::parse(
            &name("p"),
            &data(&[
                (CONFIG_KEY, "[remote \"p\"]\n\turl = http://h/p.git\n"),
                (NAMESPACES_KEY, "*"),
                ("agentfsCredentials", "username=u\npassword=p\n"),
            ]),
        )
        .unwrap();
        let e = check(
            &object,
            &root.path().join("p"),
            &root.path().join("check/p"),
        )
        .unwrap_err();
        assert!(e.to_string().contains("leaves it out"), "{e}");
    }

    /// A watch's first round lists the object by name; a list without it
    /// is a delete, the one change that removes a copy.
    #[test]
    fn a_list_without_the_object_is_a_delete() {
        let item = serde_json::json!({
            "metadata": {"name": "agentfs-remote-origin"},
            "data": {"config": "eA=="},
        });
        assert_eq!(
            of_list(std::slice::from_ref(&item), "agentfs-remote-origin"),
            Change::Object(data(&[("config", "x")]))
        );
        assert_eq!(of_list(&[], "agentfs-remote-origin"), Change::Deleted);
        assert_eq!(of_list(&[item], "agentfs-remote-other"), Change::Deleted);
    }

    /// A 403 is not granted; any other failure is unreached, which keeps
    /// a copy.
    #[test]
    fn a_403_is_not_granted() {
        let refused = |status| KubeError::Refused {
            what: "GET".into(),
            status,
            message: String::new(),
        };
        assert!(matches!(
            source_error(refused(403)),
            SourceError::NotGranted(_)
        ));
        assert!(matches!(
            source_error(refused(500)),
            SourceError::Unreached(_)
        ));
        assert!(matches!(
            source_error(KubeError::Unreached("x".into())),
            SourceError::Unreached(_)
        ));
    }
}
