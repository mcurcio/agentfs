//! The operator's settings of a tree volume (docs/trees.md, "Operator settings"):
//! `<state>/config`, git-config syntax, holding the `include.path` lines
//! `agentfs init --include` writes; read at every mount. Keys tree volumes do
//! not build are classified, never silently ignored.
//!
//! The file is the launcher's, kept apart from `history.git/config`, which the
//! engine rewrites and its git children read: no operator key reaches them.
//! libgit2 reads it and follows its includes, as git does.

use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use agentfs_contracts::branch::{DEFAULT_CHECK, FilesBranch, RETRY};
use agentfs_contracts::name::{PublishedName, RemoteName};
use agentfs_contracts::patches::PatchAccept;
use agentfs_contracts::paths::{RepoPath, TreeName};
use agentfs_contracts::replication::{CredentialFiles, RemoteSpec};
use agentfs_contracts::settings;
use agentfs_os::fsutil::sync_dir;
use agentfs_transport::program;

/// The operator settings file's name in the state area.
pub const FILE: &str = "config";

/// The key bounding each tree's overlay: the memory the actor holds for
/// changes history has not built yet (docs/configuration.md).
pub const OVERLAY_LIMIT_KEY: &str = "agentfs.overlaylimit";

/// Where every remote's login copies are written
/// ([`CredentialFiles::copies`]); lower-cased as every key is.
const LOGIN_DIR_KEY: &str = "agentfs.logindir";

/// `agentfs.overlayLimit` when unset: 32 MiB, about 40,000 unbuilt creates
/// (a design choice; docs/trees.md, "History trails the files").
pub const DEFAULT_OVERLAY_LIMIT: u64 = 32 << 20;

/// The patch queue's keys tree volumes build whatever their value,
/// lower-cased: [`OperatorSettings::patches`] reads and checks each.
const BUILT_PATCH_KEYS: &[&str] = &[
    "agentfs.patchremote",
    "agentfs.patchfetchtimeout",
    "agentfs.livepatches",
];

/// The patch queue's accept rule, built at `cleanMerge` only
/// ([`OperatorSettings::not_built`]).
const PATCH_ACCEPT_KEY: &str = "agentfs.patchAccept";

/// The keys a mirrored remote's section is built for, lower-cased
/// (`remote.<n>.` stripped), `http.proxy` and `agentfs.loginDir`:
/// [`OperatorSettings::remotes`] reads each, and [`classify`] answers `None` for it. A remote's `url` is
/// not among them: [`OperatorSettings::not_built`] logs it as
/// [`Capability::Alarms`] (docs/configuration.md, "Tree volumes: the
/// operator settings file").
pub const BUILT_KEYS: &[&str] = &[
    "pushurl",
    "agentfscredentials",
    "agentfssshkey",
    "agentfssshkeypassphrase",
    "agentfssshagent",
    "agentfsknownhosts",
    "agentfscainfo",
    "proxy",
    "agentfsrootbranch",
    "agentfsfilesbranch",
    "agentfsfilesfolder",
    "agentfsfilescheck",
    "agentfsfilespattern",
    "agentfsgithubenvironment",
    "agentfspushinterval",
    "agentfsmaxblobsize",
    "agentfsmaxpushsize",
    "http.proxy",
    LOGIN_DIR_KEY,
];

/// The remotes the operator settings name ([`OperatorSettings::remotes`]):
/// those a volume mirrors, and those left out with why.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Remotes {
    /// Each remote mirrored, in name order; every one binds.
    pub mirrored: Vec<RemoteSpec>,
    pub left_out: Vec<LeftOut>,
}

/// One remote left out: the remote's name as written, the key and value
/// that left it out (a URL with its userinfo redacted), and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeftOut {
    pub remote: String,
    pub key: String,
    pub value: String,
    pub why: String,
}

/// The six file keys of a remote, as written, in
/// [`CredentialFiles::paths`] order.
const CREDENTIAL_KEYS: [&str; 6] = [
    "agentfsCredentials",
    "agentfsSshKey",
    "agentfsSshKeyPassphrase",
    "agentfsSshAgent",
    "agentfsKnownHosts",
    "agentfsCAInfo",
];

/// What a configured key would need that tree volumes do not build yet.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Capability {
    Push,
    Patches,
    Lfs,
    /// A mirrored remote: its pushes run, and their failures are logged,
    /// never alarmed.
    Alarms,
    Other,
}

impl Capability {
    /// "push", "patches", "lfs", "alarms", "other": the gauge's attribute
    /// value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Push => "push",
            Self::Patches => "patches",
            Self::Lfs => "lfs",
            Self::Alarms => "alarms",
            Self::Other => "other",
        }
    }

    /// One plain sentence for the boot log.
    pub fn meaning(self) -> &'static str {
        match self {
            Self::Push => {
                "tree volumes do not build this push setting: a mirrored remote is pushed to \
                 without it, and a left-out remote's url pushes nothing"
            }
            Self::Patches => {
                "tree volumes do not build this patch setting: the queue runs without it, and a \
                 patch an approval or a command would accept is held not_judged"
            }
            Self::Lfs => "large files are recorded as ordinary git blobs",
            Self::Alarms => {
                "pushes run; a failed, diverged or refused push is logged on stderr (tree \
                 Push... lines), never alarmed"
            }
            Self::Other => "tree volumes do not read this setting",
        }
    }
}

/// A configured key whose capability tree volumes do not build yet.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct NotBuilt {
    /// As libgit2 reports it: section and variable lower-cased.
    pub key: String,
    pub capability: Capability,
}

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("reading the operator settings {}: {source}", path.display())]
    Read {
        path: PathBuf,
        #[source]
        source: git2::Error,
    },
    #[error("writing the operator settings {}: {source}", path.display())]
    Write {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("include {} is not an absolute path", .0.display())]
    RelativeInclude(PathBuf),
    /// A key tree volumes build, set to a value they refuse.
    #[error("operator settings: {key} = {value:?}: {expected}")]
    BadValue {
        key: String,
        value: String,
        expected: &'static str,
    },
    /// A key agentfs no longer has ([`settings::DELETED_KEYS`]), set at any
    /// value: the mount is refused, naming the key as written.
    #[error("operator settings: {key} is deleted: {why}")]
    Deleted { key: String, why: &'static str },
}

/// The patch queue's keys: `agentfs.patchRemote`,
/// `agentfs.patchFetchTimeout` and `agentfs.patchAccept`, read by
/// [`OperatorSettings::patches`]. `agentfs.patchAccept` set to `approval` or
/// `command`, and the rest of `agentfs.patch*`, stay
/// [`Capability::Patches`] in [`OperatorSettings::not_built`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchSettings {
    /// The remote the inbox is fetched from; `None` for `none`, or when no
    /// single remote is configured and the key is unset.
    pub remote: Option<RemoteSpec>,
    /// How long a run waits for the fetch; `None` for `0` or `off`, which
    /// skips it. Default 30 s.
    pub fetch_timeout: Option<std::time::Duration>,
    /// Default `cleanMerge`.
    pub accept: PatchAccept,
    /// `agentfs.livePatches`: whether the volume takes live patches (ledger
    /// R19; docs/patches.md, "Live patches"). Default `false`: a live patch
    /// is held `not_live`, nothing written. The CSI driver writes it from
    /// the claim's frozen `live-patches` annotation.
    pub live: bool,
}

/// The settings `<state>/config` holds, its includes followed. Only
/// [`OperatorSettings::read`] makes one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperatorSettings {
    /// Every entry, key and value, in file order with includes resolved in
    /// place.
    entries: Vec<(String, String)>,
    /// Every `include.path` at any depth, each resolved against the directory
    /// of the file that includes it, as git resolves it; in the order found.
    includes: Vec<PathBuf>,
}

impl OperatorSettings {
    /// `<state>/config` with its includes followed (libgit2 follows
    /// `include.path`); a missing file is empty settings. Settings that set
    /// a deleted key ([`settings::DELETED_KEYS`]) at any value are refused, naming the
    /// key: no `OperatorSettings` holds one, so every mount and host refuses
    /// it before the volume is staged.
    ///
    /// # Errors
    ///
    /// [`SettingsError::Read`] for a file or include that cannot be read or
    /// parsed; [`SettingsError::Deleted`] for a deleted key.
    pub fn read(state: &Path) -> Result<Self, SettingsError> {
        Self::read_file(&state.join(FILE))
    }

    /// The settings of the git-config file at `path` and its includes, as
    /// [`OperatorSettings::read`] reads a state area's (a CSI remote
    /// definition, for one).
    ///
    /// # Errors
    ///
    /// As [`OperatorSettings::read`].
    pub fn read_file(path: &Path) -> Result<Self, SettingsError> {
        let path = path.to_path_buf();
        let read = |source| SettingsError::Read {
            path: path.clone(),
            source,
        };
        let mut settings = Self {
            entries: Vec::new(),
            includes: Vec::new(),
        };
        if !path.exists() {
            return Ok(settings);
        }
        let config = git2::Config::open(&path).map_err(read)?;
        let mut entries = config.entries(None).map_err(read)?;
        while let Some(entry) = entries.next() {
            let entry = entry.map_err(read)?;
            let key = String::from_utf8_lossy(entry.name_bytes()).into_owned();
            let value = String::from_utf8_lossy(entry.value_bytes()).into_owned();
            settings.entries.push((key, value));
        }
        settings.includes = includes_of(&path)?;
        settings.deleted()?;
        Ok(settings)
    }

    /// The patch queue's settings: the patch remote by the rule of
    /// `docs/configuration.md` (the named remote; else the only remote,
    /// when exactly one is configured; else none), bound as
    /// [`OperatorSettings::remotes`] binds a mirrored one.
    ///
    /// # Errors
    ///
    /// [`SettingsError::BadValue`] for a fetch timeout that is no duration,
    /// an accept that is none of the three values, or a patch remote that
    /// names no remote the settings bind.
    pub fn patches(&self) -> Result<PatchSettings, SettingsError> {
        /// `agentfs.patchFetchTimeout` when unset.
        const DEFAULT_FETCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
        let bad = |key: &str, value: String, expected: &'static str| SettingsError::BadValue {
            key: key.to_owned(),
            value,
            expected,
        };
        let remotes = self.remotes();
        let remote = match self.last("agentfs.patchRemote") {
            Some(value) if value == "none" => None,
            Some(value) => Some(
                remotes
                    .mirrored
                    .into_iter()
                    .find(|spec| spec.name.as_str() == value)
                    .ok_or_else(|| {
                        bad(
                            "agentfs.patchRemote",
                            value,
                            "the name of a remote these settings bind, or `none`",
                        )
                    })?,
            ),
            None => {
                let configured = remotes.mirrored.len() + remotes.left_out.len();
                match <[RemoteSpec; 1]>::try_from(remotes.mirrored) {
                    Ok([only]) if configured == 1 => Some(only),
                    _ => None,
                }
            }
        };
        let fetch_timeout = match self.last("agentfs.patchFetchTimeout") {
            None => Some(DEFAULT_FETCH_TIMEOUT),
            Some(value) if value == "0" || value == "off" => None,
            Some(value) => match agentfs_contracts::units::parse_duration(&value) {
                Some(timeout) if !timeout.is_zero() => Some(timeout),
                Some(_) => None,
                None => {
                    return Err(bad(
                        "agentfs.patchFetchTimeout",
                        value,
                        "a duration, such as 30s (ms, s, m, h), or 0 or off to skip the fetch",
                    ));
                }
            },
        };
        let accept = match self.last("agentfs.patchAccept").as_deref() {
            None | Some("cleanMerge") => PatchAccept::CleanMerge,
            Some("approval") => PatchAccept::Approval,
            Some("command") => PatchAccept::Command,
            Some(other) => {
                return Err(bad(
                    "agentfs.patchAccept",
                    other.to_owned(),
                    "cleanMerge, approval or command",
                ));
            }
        };
        let live = match self.last("agentfs.livePatches").as_deref() {
            None => false,
            Some(value) => parse_bool(value).ok_or_else(|| {
                bad(
                    "agentfs.livePatches",
                    value.to_owned(),
                    "a git boolean: true or false",
                )
            })?,
        };
        Ok(PatchSettings {
            remote,
            fetch_timeout,
            accept,
            live,
        })
    }

    /// Every `include.path` at any depth, in the order found, each resolved
    /// against the directory of the file that includes it.
    pub fn includes(&self) -> &[PathBuf] {
        &self.includes
    }

    /// The includes, at any depth, that do not exist (git skips them
    /// silently; the launcher warns).
    pub fn missing_includes(&self) -> Vec<PathBuf> {
        self.includes
            .iter()
            .filter(|include| !include.exists())
            .cloned()
            .collect()
    }

    /// Every configured key tree volumes do not build in full, sorted by
    /// key, one per key. Each `remote.<n>.url` is judged by
    /// [`Self::remotes`]: a mirrored remote's is [`Capability::Alarms`] (its
    /// pushes run, its failures are only logged), a left-out remote's
    /// [`Capability::Push`]. `agentfs.patchAccept` is built at `cleanMerge`
    /// (its last value, git's rule) and [`Capability::Patches`] at any other.
    /// Every other key by [`classify`].
    pub fn not_built(&self) -> Vec<NotBuilt> {
        let mirrored: std::collections::BTreeSet<String> = self
            .remotes()
            .mirrored
            .into_iter()
            .map(|spec| spec.name.as_str().to_owned())
            .collect();
        let mut found = std::collections::BTreeMap::new();
        for (key, _) in &self.entries {
            let url_of = key
                .strip_prefix("remote.")
                .and_then(|rest| rest.rsplit_once('.'))
                .filter(|(_, variable)| variable.eq_ignore_ascii_case("url"))
                .map(|(name, _)| name);
            let capability = match url_of {
                Some(name) if mirrored.contains(name) => Some(Capability::Alarms),
                Some(_) => Some(Capability::Push),
                None if key.eq_ignore_ascii_case(PATCH_ACCEPT_KEY) => {
                    (self.last(PATCH_ACCEPT_KEY).as_deref() != Some("cleanMerge"))
                        .then_some(Capability::Patches)
                }
                None => classify(key),
            };
            if let Some(capability) = capability {
                found.entry(key.clone()).or_insert(capability);
            }
        }
        found
            .into_iter()
            .map(|(key, capability)| NotBuilt { key, capability })
            .collect()
    }

    /// Every `[remote "<name>"]` with a `url`, in name order: `pushurl` (else
    /// `url`), `agentfsRootBranch`, the files branch (`agentfsFilesBranch`,
    /// `agentfsFilesFolder`, `agentfsFilesCheck`, every
    /// `agentfsFilesPattern`, `agentfsGithubEnvironment`; one remote's at
    /// most),
    /// `agentfsPushInterval`, `agentfsMaxBlobSize`, `agentfsMaxPushSize`, the five credential paths (absolute),
    /// `proxy` (else `http.proxy`; empty: none; through
    /// `agentfs_transport::proxy::for_remote`, the recording engine's rule),
    /// then `agentfs_transport::program::check`. `agentfsForkRemote =
    /// true`, `agentfsPush` other than `branch`, a bad name, relative path,
    /// root branch or proxy, or a refused check: left out.
    /// Each value is the last set (git's rule), but the patterns, which are
    /// all read. The one decision of which
    /// remotes a volume mirrors: `Domains::stage` mirrors `mirrored`, and
    /// [`Self::not_built`] reads the same answer.
    pub fn remotes(&self) -> Remotes {
        let mut sections: std::collections::BTreeMap<String, Vec<(String, String)>> =
            std::collections::BTreeMap::new();
        for (key, value) in &self.entries {
            let Some((name, variable)) = key
                .strip_prefix("remote.")
                .and_then(|rest| rest.rsplit_once('.'))
            else {
                continue;
            };
            sections
                .entry(name.to_owned())
                .or_default()
                .push((variable.to_ascii_lowercase(), value.clone()));
        }
        let http_proxy = self.last("http.proxy");
        let login_dir = self.last(LOGIN_DIR_KEY);
        let mut remotes = Remotes::default();
        for (name, values) in sections {
            let last = |variable: &str| {
                values
                    .iter()
                    .rev()
                    .find(|(v, _)| v == &variable.to_ascii_lowercase())
                    .map(|(_, value)| value.clone())
            };
            let patterns: Vec<String> = values
                .iter()
                .filter(|(v, _)| v == "agentfsfilespattern")
                .map(|(_, value)| value.clone())
                .collect();
            let Some(url) = last("url") else { continue };
            match remote_spec(
                &name,
                &url,
                &last,
                &patterns,
                http_proxy.as_deref(),
                login_dir.as_deref(),
            ) {
                // One branch shows a volume's files: its record is one row.
                Ok(spec)
                    if spec.branch.is_some()
                        && remotes.mirrored.iter().any(|other| other.branch.is_some()) =>
                {
                    remotes.left_out.push(LeftOut {
                        remote: name.clone(),
                        key: format!("remote.{name}.agentfsFilesBranch"),
                        value: last("agentfsFilesBranch").unwrap_or_default(),
                        why: "another remote names a files branch: a volume has one".to_owned(),
                    });
                }
                Ok(spec) => remotes.mirrored.push(spec),
                Err(left_out) => remotes.left_out.push(left_out),
            }
        }
        remotes
    }

    /// Every entry, key and value, in file order with includes resolved in
    /// place. Keys are as libgit2 reports them: section and variable
    /// lower-cased, a subsection as written. A caller that must know what a
    /// file sets, beside what it binds (the CSI driver's check that a remote
    /// definition sets only its own section), reads them here.
    pub fn entries(&self) -> impl Iterator<Item = (&str, &str)> {
        self.entries.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    /// The last value of `key` (compared case-insensitively), if set.
    fn last(&self, key: &str) -> Option<String> {
        self.entries
            .iter()
            .rev()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, value)| value.clone())
    }

    /// Refuses settings that set a deleted key ([`settings::DELETED_KEYS`]), whatever
    /// its value: the first such entry in file order, includes resolved in
    /// place. [`Self::read`] is its one caller.
    ///
    /// # Errors
    ///
    /// [`SettingsError::Deleted`], naming the key as written.
    fn deleted(&self) -> Result<(), SettingsError> {
        for (key, _) in &self.entries {
            if let Some(deleted) = settings::deleted(key) {
                return Err(SettingsError::Deleted {
                    key: key.clone(),
                    why: deleted.why,
                });
            }
        }
        Ok(())
    }

    /// `agentfs.overlayLimit`, the last value set (git's rule): a positive
    /// size (`k`, `m`, `g`: powers of 1024, `agentfs_contracts::units::parse_size`), or the
    /// lag gate's default when unset. Tree volumes build it: [`classify`]
    /// answers `None` for it.
    ///
    /// # Errors
    ///
    /// [`SettingsError::BadValue`] for a value that is not a positive size.
    pub fn overlay_limit(&self) -> Result<u64, SettingsError> {
        let Some((key, value)) = self
            .entries
            .iter()
            .rev()
            .find(|(key, _)| key.eq_ignore_ascii_case(OVERLAY_LIMIT_KEY))
        else {
            return Ok(DEFAULT_OVERLAY_LIMIT);
        };
        agentfs_contracts::units::parse_size(value).ok_or_else(|| SettingsError::BadValue {
            key: key.clone(),
            value: value.clone(),
            expected: "a positive size, such as 32m (k, m and g are powers of 1024)",
        })
    }
}

/// The variable refused, its value and why.
type Refused = (&'static str, String, String);

/// A remote's files branch from its section's values, none where it names
/// none (docs/branches.md).
fn files_branch(
    last: &dyn Fn(&str) -> Option<String>,
    patterns: &[String],
    published: Option<&PublishedName>,
) -> Result<Option<FilesBranch>, Refused> {
    let (branch, folder, check, environment) = (
        last("agentfsFilesBranch"),
        last("agentfsFilesFolder"),
        last("agentfsFilesCheck"),
        last("agentfsGithubEnvironment"),
    );
    let Some(name) = branch else {
        for (key, value) in [
            ("agentfsFilesFolder", folder),
            ("agentfsFilesCheck", check),
            ("agentfsFilesPattern", patterns.first().cloned()),
            ("agentfsGithubEnvironment", environment),
        ] {
            if let Some(value) = value {
                return Err((key, value, "agentfsFilesBranch is not set".to_owned()));
            }
        }
        return Ok(None);
    };
    let refused = |why: String| ("agentfsFilesBranch", name.clone(), why);
    let branch = PublishedName::parse(&name).map_err(|e| refused(e.to_string()))?;
    if published == Some(&branch) {
        return Err(refused(
            "agentfsRootBranch names this branch, which holds the volume's history".to_owned(),
        ));
    }
    if name.starts_with(RETRY) {
        return Err(refused(format!("{RETRY} holds the refused changes")));
    }
    let Some(folder) = folder else {
        return Err(refused(
            "agentfsFilesFolder is not set: the folder of the branch that shows the files"
                .to_owned(),
        ));
    };
    let folder = RepoPath::new(folder.trim_end_matches('/'))
        .ok()
        .and_then(|path| TreeName::new(path.as_str()).ok())
        .ok_or_else(|| {
            (
                "agentfsFilesFolder",
                folder.clone(),
                "not a folder of a git tree: a relative path such as config".to_owned(),
            )
        })?;
    let check = match check {
        None => DEFAULT_CHECK,
        Some(value) => agentfs_contracts::units::parse_duration(&value)
            .filter(|check| *check >= Duration::from_secs(1))
            .ok_or_else(|| {
                (
                    "agentfsFilesCheck",
                    value,
                    "not a duration of a second or more, such as 30s".to_owned(),
                )
            })?,
    };
    agentfs_rules::FilePatterns::parse(patterns)
        .map_err(|e| ("agentfsFilesPattern", e.value().to_owned(), e.to_string()))?;
    if let Some(name) = environment.as_ref().filter(|name| {
        name.trim().is_empty() || name.chars().count() > 255 || name.chars().any(char::is_control)
    }) {
        return Err((
            "agentfsGithubEnvironment",
            name.clone(),
            "not the name of a GitHub environment: 1 to 255 characters, such as production"
                .to_owned(),
        ));
    }
    Ok(Some(FilesBranch {
        branch,
        folder,
        check,
        patterns: patterns.to_vec(),
        github_environment: environment,
    }))
}

/// One remote's spec from its section's values (`last` answers a
/// variable's last value, `patterns` are its every `agentfsFilesPattern`),
/// or why it is left out.
fn remote_spec(
    name: &str,
    url: &str,
    last: &dyn Fn(&str) -> Option<String>,
    patterns: &[String],
    http_proxy: Option<&str>,
    login_dir: Option<&str>,
) -> Result<RemoteSpec, LeftOut> {
    let left_out = |variable: &str, value: &str, why: String| LeftOut {
        remote: name.to_owned(),
        key: if variable.is_empty() {
            format!("remote.{name}")
        } else {
            format!("remote.{name}.{variable}")
        },
        value: agentfs_transport::failure::redact_url(value),
        why,
    };
    let remote = RemoteName::parse(name).map_err(|e| left_out("", name, e.to_string()))?;
    if let Some(value) = last("agentfsForkRemote")
        && git2::Config::parse_bool(value.as_str()).unwrap_or(false)
    {
        return Err(left_out(
            "agentfsForkRemote",
            &value,
            "a fork remote: forks' remotes are not built on tree volumes".to_owned(),
        ));
    }
    if let Some(value) = last("agentfsPush")
        && value != "branch"
    {
        return Err(left_out(
            "agentfsPush",
            &value,
            "only `branch` is built on tree volumes: a tree volume pushes every commit, so a \
             remote limited to checkpoints is not pushed to"
                .to_owned(),
        ));
    }
    let push_url = last("pushurl").unwrap_or_else(|| url.to_owned());
    let published = match last("agentfsRootBranch") {
        None => None,
        Some(value) => Some(
            PublishedName::parse(&value)
                .map_err(|e| left_out("agentfsRootBranch", &value, e.to_string()))?,
        ),
    };
    let branch = files_branch(last, patterns, published.as_ref())
        .map_err(|(variable, value, why)| left_out(variable, &value, why))?;
    let push_interval = match last("agentfsPushInterval") {
        None => None,
        Some(value) if value.trim() == "0" => Some(Duration::ZERO),
        Some(value) => Some(
            agentfs_contracts::units::parse_duration(&value).ok_or_else(|| {
                left_out(
                    "agentfsPushInterval",
                    &value,
                    "not a duration, such as 5m, or 0 for a sync after every change".to_owned(),
                )
            })?,
        ),
    };
    let size = |key| match last(key) {
        None => Ok(None),
        Some(value) => match agentfs_contracts::units::parse_size(&value) {
            Some(size) => Ok(Some(size)),
            None => Err(left_out(
                key,
                &value,
                "not a positive size, such as 100m (k, m and g are powers of 1024)".to_owned(),
            )),
        },
    };
    let max_blob = size("agentfsMaxBlobSize")?;
    let max_push = size("agentfsMaxPushSize")?;
    let mut paths: [Option<PathBuf>; 6] = Default::default();
    for (slot, key) in paths.iter_mut().zip(CREDENTIAL_KEYS) {
        if let Some(value) = last(key) {
            let path = PathBuf::from(&value);
            if !path.is_absolute() {
                return Err(left_out(key, &value, "not an absolute path".to_owned()));
            }
            *slot = Some(path);
        }
    }
    let [
        credentials,
        ssh_key,
        ssh_key_passphrase,
        ssh_agent,
        known_hosts,
        ca_info,
    ] = paths;
    let copies = match login_dir.map(Path::new) {
        Some(dir) if !dir.is_absolute() => {
            return Err(LeftOut {
                remote: name.to_owned(),
                key: LOGIN_DIR_KEY.to_owned(),
                value: dir.display().to_string(),
                why: "not an absolute path".to_owned(),
            });
        }
        dir => dir.map(Path::to_path_buf),
    };
    let proxy = agentfs_transport::proxy::for_remote(name, last("proxy").as_deref(), http_proxy)
        .map_err(|refused| LeftOut {
            remote: name.to_owned(),
            key: refused.key,
            value: refused.value,
            why: refused.why,
        })?;
    let spec = RemoteSpec {
        name: remote,
        push_url,
        published,
        branch,
        push_interval,
        max_blob,
        max_push,
        files: CredentialFiles {
            credentials,
            ssh_key,
            ssh_key_passphrase,
            ssh_agent,
            known_hosts,
            ca_info,
            copies,
        },
        proxy,
    };
    let url_key = format!(
        "remote.{name}.{}",
        if last("pushurl").is_some() {
            "pushurl"
        } else {
            "url"
        }
    );
    let refused = |key: String, why: String| {
        let value = if key == url_key {
            spec.push_url.clone()
        } else if let Some(proxy) = spec.proxy.as_ref().filter(|p| p.key == key) {
            proxy.url.clone()
        } else {
            spec.files
                .paths()
                .into_iter()
                .find(|(file_key, _)| key == format!("remote.{name}.{file_key}"))
                .map(|(_, path)| path.display().to_string())
                .unwrap_or_default()
        };
        LeftOut {
            remote: name.to_owned(),
            key,
            value: agentfs_transport::failure::redact_url(&value),
            why,
        }
    };
    program::check_keyed(&spec, &url_key)
        .map_err(|e| refused(e.key(&url_key).to_owned(), e.reason()))?;
    Ok(spec)
}

/// The `include.path` entries of `file` and, depth first, of each file it
/// includes, each resolved against the directory of the file naming it (git's
/// rule for a relative include). A missing include is listed and not followed;
/// a file already visited is not read again (an include cycle).
fn includes_of(file: &Path) -> Result<Vec<PathBuf>, SettingsError> {
    let mut found = Vec::new();
    let mut visited = std::collections::BTreeSet::new();
    let mut pending = vec![file.to_path_buf()];
    while let Some(file) = pending.pop() {
        if !visited.insert(file.clone()) || !file.exists() {
            continue;
        }
        let read = |source| SettingsError::Read {
            path: file.clone(),
            source,
        };
        let config = git2::Config::open(&file).map_err(read)?;
        let dir = file.parent().unwrap_or(Path::new("/")).to_path_buf();
        let mut direct = Vec::new();
        let mut entries = config.entries(None).map_err(read)?;
        while let Some(entry) = entries.next() {
            let entry = entry.map_err(read)?;
            // Depth 0: this file's own lines; deeper ones are read from the
            // file that holds them, resolved against its directory.
            if entry.include_depth() == 0
                && String::from_utf8_lossy(entry.name_bytes()).eq_ignore_ascii_case("include.path")
            {
                let value = String::from_utf8_lossy(entry.value_bytes()).into_owned();
                direct.push(dir.join(value));
            }
        }
        found.extend(direct.iter().cloned());
        // Depth first, in file order.
        pending.extend(direct.into_iter().rev());
    }
    Ok(found)
}

/// Makes `includes` exactly the `include.path` lines of `<state>/config`: the
/// file written whole (temporary, fsync, rename, directory fsync), mode 0600.
/// Each must be absolute.
///
/// # Errors
///
/// [`SettingsError::RelativeInclude`] with nothing written;
/// [`SettingsError::Write`] for a failed write.
pub fn write_includes(state: &Path, includes: &[PathBuf]) -> Result<(), SettingsError> {
    if let Some(relative) = includes.iter().find(|include| !include.is_absolute()) {
        return Err(SettingsError::RelativeInclude(relative.clone()));
    }
    let mut text = String::new();
    if !includes.is_empty() {
        text.push_str("[include]\n");
        for include in includes {
            text.push_str("\tpath = ");
            text.push_str(&quoted(&include.to_string_lossy()));
            text.push('\n');
        }
    }
    let path = state.join(FILE);
    let write = |source| SettingsError::Write {
        path: path.clone(),
        source,
    };
    let temporary = state.join(format!("{FILE}.tmp"));
    {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temporary)
            .map_err(write)?;
        file.write_all(text.as_bytes()).map_err(write)?;
        file.sync_all().map_err(write)?;
    }
    fs::rename(&temporary, &path).map_err(write)?;
    // A file replaced keeps its own mode through the rename: make it 0600.
    fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))
        .map_err(write)?;
    File::open(&path)
        .and_then(|file| file.sync_all())
        .map_err(write)?;
    sync_dir(state).map_err(write)
}

/// The operator's rule files for a tree volume, as a launcher installs them.
pub struct RuleFiles<'a> {
    pub exclude: Option<&'a Path>,
    pub attributes: Option<&'a Path>,
}

/// Makes `info/exclude` and `info/attributes` under
/// [`tree_actor::rules_dir`](crate::tree_actor::rules_dir) copies of the
/// given files, each written whole (a temporary file in the same directory,
/// fsynced and renamed over it, then the directory fsynced). A `None` source
/// removes the installed file. Call only while no process serves the volume:
/// rules are read at open.
///
/// # Errors
///
/// `NotFound` when `<state>/history.git` does not exist; the I/O error of a
/// read, write or rename.
pub fn install_rules(state: &Path, rules: RuleFiles<'_>) -> std::io::Result<()> {
    let git = state.join("history.git");
    if !git.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!(
                "no tree volume at {}: {} is missing",
                state.display(),
                git.display()
            ),
        ));
    }
    let info = crate::tree_actor::rules_dir(state);
    fs::create_dir_all(&info)?;
    for (name, source) in [("exclude", rules.exclude), ("attributes", rules.attributes)] {
        let installed = info.join(name);
        match source {
            Some(source) => {
                let bytes = fs::read(source)?;
                let temporary = info.join(format!("{name}.tmp"));
                {
                    let mut file = File::create(&temporary)?;
                    file.write_all(&bytes)?;
                    file.sync_all()?;
                }
                fs::rename(&temporary, &installed)?;
            }
            None => match fs::remove_file(&installed) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            },
        }
    }
    sync_dir(&info)
}

/// A git-config value in double quotes, with `\`, `"` and line breaks escaped.
fn quoted(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Pure. `None` for `include.path` (structure) and for what tree volumes
/// build (`agentfs.overlaylimit`, whose value
/// [`OperatorSettings::overlay_limit`] checks; `agentfs.patchremote` and
/// `agentfs.patchfetchtimeout`, whose values [`OperatorSettings::patches`]
/// checks; `agentfspusher.*`, which `agentfs serve-git` reads; every
/// [`BUILT_KEYS`] key). The key is compared lower-cased (libgit2 lower-cases
/// section and variable names). First match wins: `agentfs.lfsthreshold`,
/// `lfs.*`, `remote.<n>.lfsurl`, `remote.<n>.lfspushurl`,
/// `remote.<n>.agentfslfscredentials`, `remote.<n>.agentfsmaxlfsobjectsize`
/// → Lfs; `agentfs.patch*` → Patches; `remote.<n>.url`,
/// `remote.<n>.agentfspush`, `remote.<n>.agentfsforkremote`,
/// `agentfs.pushinterval`, `agentfs.forkrefs` → Push (a mirrored remote's
/// `url` is [`OperatorSettings::not_built`]'s to judge); every other
/// `remote.<n>.<key>` (`fetch`, `push`, `mirror`, ...) and everything else →
/// Other, `includeif.<c>.path` included (its target is never read).
/// A git boolean, as `git config --bool` reads one: `true`, `yes`, `on`,
/// `1` or an empty value; `false`, `no`, `off` or `0`. Case ignored.
fn parse_bool(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "" | "true" | "yes" | "on" | "1" => Some(true),
        "false" | "no" | "off" | "0" => Some(false),
        _ => None,
    }
}

fn classify(key: &str) -> Option<Capability> {
    let key = key.to_ascii_lowercase();
    let remote_variable = key
        .strip_prefix("remote.")
        .and_then(|rest| rest.rsplit_once('.'))
        .map(|(_, variable)| variable);
    let remote_variable_is = |variable: &str| remote_variable == Some(variable);
    if key == "include.path" {
        return None;
    }
    // libgit2 reading a standalone file evaluates no condition: an
    // includeIf's target is never read, so the line is logged.
    if key.starts_with("includeif.") && key.ends_with(".path") {
        return Some(Capability::Other);
    }
    if key == OVERLAY_LIMIT_KEY
        || BUILT_PATCH_KEYS.contains(&key.as_str())
        || key.starts_with("agentfspusher.")
    {
        return None;
    }
    if key == "agentfs.lfsthreshold"
        || key.starts_with("lfs.")
        || [
            "lfsurl",
            "lfspushurl",
            "agentfslfscredentials",
            "agentfsmaxlfsobjectsize",
        ]
        .into_iter()
        .any(remote_variable_is)
    {
        return Some(Capability::Lfs);
    }
    if key.starts_with("agentfs.patch") {
        return Some(Capability::Patches);
    }
    if BUILT_KEYS.contains(&key.as_str())
        || remote_variable.is_some_and(|variable| BUILT_KEYS.contains(&variable))
    {
        return None;
    }
    if ["url", "agentfspush", "agentfsforkremote"]
        .into_iter()
        .any(remote_variable_is)
        || key == "agentfs.pushinterval"
        || key == "agentfs.forkrefs"
    {
        return Some(Capability::Push);
    }
    Some(Capability::Other)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;
    use std::process::Command;

    use super::*;

    /// The settings `text` names, read as a launcher reads them.
    fn settings_of(text: &str) -> OperatorSettings {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(FILE), text).unwrap();
        OperatorSettings::read(dir.path()).unwrap()
    }

    /// A deleted key is refused by `read` at any value, named as written,
    /// in the file or an include; settings without one read.
    #[test]
    fn a_deleted_key_is_refused_at_any_value() {
        let refused = |text: &str| {
            let dir = tempfile::tempdir().unwrap();
            fs::write(dir.path().join(FILE), text).unwrap();
            OperatorSettings::read(dir.path()).expect_err("refused")
        };
        let fragments = tempfile::tempdir().unwrap();
        let fragment = fragments.path().join("nested");
        fs::write(&fragment, "[agentfs]\n\tNested = exclude\n").unwrap();
        let included = format!("[include]\n\tpath = {}\n", fragment.display());
        let texts = ["exclude", "working-tree", "x"]
            .map(|value| format!("[agentfs]\n\tnested = {value}\n"))
            .into_iter()
            .chain([included]);
        for text in texts {
            let refused = refused(&text);
            assert!(
                matches!(&refused, SettingsError::Deleted { key, .. } if key == "agentfs.nested"),
                "{refused}"
            );
            assert!(refused.to_string().contains("agentfs.nested"), "{refused}");
        }
        let settings = settings_of("[agentfs]\n\toverlayLimit = 1m\n");
        assert_eq!(settings.overlay_limit().unwrap(), 1 << 20);
    }

    /// An http remote's file keys reach their own fields: the login file
    /// `credentials`, and `agentfsCAInfo` as `ca_info` (no other field).
    #[test]
    fn an_http_remotes_file_keys_reach_their_own_fields() {
        let remotes = settings_of(
            "[remote \"a\"]\n\turl = https://git.example/a.git\n\
             \tagentfsCredentials = /run/credentials\n\tagentfsCAInfo = /run/ca\n",
        )
        .remotes();
        assert!(remotes.left_out.is_empty(), "{:?}", remotes.left_out);
        let f = &remotes.mirrored[0].files;
        let path = |p: &Option<PathBuf>| p.as_deref().and_then(|p| p.to_str()).map(str::to_owned);
        let s = |p: &str| Some(p.to_owned());
        assert_eq!(
            [
                path(&f.credentials),
                path(&f.ssh_key),
                path(&f.ssh_key_passphrase),
                path(&f.ssh_agent),
                path(&f.known_hosts),
                path(&f.ca_info),
            ],
            [s("/run/credentials"), None, None, None, None, s("/run/ca")]
        );
    }

    #[test]
    fn remotes_are_read_in_name_order_and_bad_ones_left_out() {
        let remotes = settings_of(
            "[remote \"zed\"]\n\turl = /srv/z.git\n\tagentfsRootBranch = main\n\
             [remote \"alpha\"]\n\turl = http://git.example/a.git\n\tpushurl = /srv/a.git\n\
             [remote \"nourl\"]\n\tagentfsRootBranch = main\n\
             [remote \"fork\"]\n\turl = /srv/f.git\n\tagentfsForkRemote = true\n\
             [remote \"bad branch\"]\n\turl = /srv/b.git\n\
             [remote \"branch\"]\n\turl = /srv/b.git\n\tagentfsRootBranch = agentfs/x\n\
             [remote \"relative\"]\n\turl = /srv/r.git\n\tagentfsCredentials = secrets/r\n\
             [remote \"token\"]\n\turl = http://bot:hunter2@git.example/t.git\n\
             [remote \"creds\"]\n\turl = http://git.example/c.git\n\tagentfsCredentials = /run/c\n\
             [remote \"tls\"]\n\turl = https://git.example/t.git\n\
             [remote \"ssh\"]\n\turl = ssh://git@git.example/s.git\n\tagentfsSshKey = /run/k\n\
             [remote \"sshid\"]\n\turl = ssh://git@git.example/i.git\n\tagentfsKnownHosts = /run/kh\n\
             [remote \"sshok\"]\n\turl = git@git.example:o.git\n\tagentfsKnownHosts = /run/kh\n\
             \tagentfsSshKey = /run/k\n\
             [remote \"cl\"]\n\turl = /srv/cl.git\n\tagentfsPush = changeLine\n\
             [remote \"pushodd\"]\n\turl = /srv/o.git\n\tagentfsPush = everything\n\
             [remote \"pushbranch\"]\n\turl = /srv/p.git\n\tagentfsPush = branch\n\
             [remote \"pxpass\"]\n\turl = https://git.example/p.git\n\
             \tproxy = http://alice:s3cret@proxy.example:3128\n\
             [remote \"pxsocks\"]\n\turl = https://git.example/s.git\n\tproxy = socks5://proxy.example:1080\n\
             [remote \"pxtls\"]\n\turl = https://git.example/t.git\n\tproxy = https://proxy.example\n\
             [remote \"pxbare\"]\n\turl = http://git.example/b.git\n\tproxy = proxy.example\n",
        )
        .remotes();
        let mirrored: Vec<(&str, &str, Option<&str>)> = remotes
            .mirrored
            .iter()
            .map(|r| {
                (
                    r.name.as_str(),
                    r.push_url.as_str(),
                    r.published.as_ref().map(PublishedName::as_str),
                )
            })
            .collect();
        // https and ssh need no build feature: the `git` program reaches
        // them.
        let want = vec![
            ("alpha", "/srv/a.git", None),
            ("pushbranch", "/srv/p.git", None),
            ("pxbare", "http://git.example/b.git", None),
            ("sshok", "git@git.example:o.git", None),
            ("tls", "https://git.example/t.git", None),
            ("zed", "/srv/z.git", Some("main")),
        ];
        assert_eq!(mirrored, want);
        let left: Vec<(&str, &str)> = remotes
            .left_out
            .iter()
            .map(|l| (l.remote.as_str(), l.key.as_str()))
            .collect();
        let want_left = vec![
            ("bad branch", "remote.bad branch"),
            ("branch", "remote.branch.agentfsRootBranch"),
            ("cl", "remote.cl.agentfsPush"),
            // A login is never sent over http://.
            ("creds", "remote.creds.url"),
            ("fork", "remote.fork.agentfsForkRemote"),
            ("pushodd", "remote.pushodd.agentfsPush"),
            ("pxpass", "remote.pxpass.proxy"),
            ("pxsocks", "remote.pxsocks.proxy"),
            ("pxtls", "remote.pxtls.proxy"),
            ("relative", "remote.relative.agentfsCredentials"),
            ("ssh", "remote.ssh.agentfsKnownHosts"),
            ("sshid", "remote.sshid.agentfsSshKey"),
            ("token", "remote.token.url"),
        ];
        assert_eq!(left, want_left);
        // The warning names the key once (docs/remotes.md): why never repeats it.
        for l in &remotes.left_out {
            assert!(!l.why.contains(&l.key), "{l:?}");
        }
        let sshid = remotes
            .left_out
            .iter()
            .find(|l| l.remote == "sshid")
            .unwrap();
        assert_eq!(sshid.value, "");
        assert_eq!(
            sshid.why,
            "must be set for an ssh remote, or else remote.sshid.agentfsSshAgent: an absolute path"
        );
        let creds = remotes
            .left_out
            .iter()
            .find(|l| l.remote == "creds")
            .unwrap();
        assert!(
            creds.why.contains("never sent over http://"),
            "{}",
            creds.why
        );
        let token = remotes
            .left_out
            .iter()
            .find(|l| l.remote == "token")
            .unwrap();
        assert!(!format!("{token:?}").contains("hunter2"), "{token:?}");
        assert!(token.why.contains("agentfsCredentials"), "{}", token.why);
        let pxpass = remotes
            .left_out
            .iter()
            .find(|l| l.remote == "pxpass")
            .unwrap();
        assert!(!format!("{pxpass:?}").contains("s3cret"), "{pxpass:?}");
        // A bare proxy host is git's: http, port 1080.
        let pxbare = remotes
            .mirrored
            .iter()
            .find(|r| r.name.as_str() == "pxbare")
            .unwrap();
        assert_eq!(
            pxbare.proxy.as_ref().map(|p| p.url.as_str()),
            Some("http://proxy.example:1080")
        );
        assert!(settings_of("").remotes().mirrored.is_empty());
    }

    #[test]
    fn the_login_directory_is_every_remotes() {
        let of = |dir: &str| {
            settings_of(&format!(
                "[agentfs]\n\tloginDir = {dir}\n[remote \"a\"]\n\turl = /srv/a.git\n"
            ))
            .remotes()
        };
        let remotes = of("/run/logins");
        assert_eq!(
            remotes.mirrored[0].files.copies.as_deref(),
            Some(Path::new("/run/logins"))
        );
        let remotes = of("logins");
        assert!(remotes.mirrored.is_empty());
        assert_eq!(remotes.left_out[0].key, LOGIN_DIR_KEY);
    }

    #[test]
    fn a_remotes_proxy_is_its_own_else_http_proxy() {
        let remotes = settings_of(
            "[http]\n\tproxy = http://proxy:3128\n\
             [remote \"a\"]\n\turl = http://git.example/a.git\n\
             [remote \"b\"]\n\turl = http://git.example/b.git\n\tproxy = \"\"\n",
        )
        .remotes();
        assert_eq!(
            remotes
                .mirrored
                .iter()
                .map(|r| (r.name.as_str(), r.proxy.as_ref().map(|p| p.key.as_str())))
                .collect::<Vec<_>>(),
            [("a", Some("http.proxy")), ("b", None)]
        );
        assert!(remotes.left_out.is_empty(), "{:?}", remotes.left_out);
        // A refused `http.proxy` leaves out every remote, even one with its
        // own proxy: the recording engine's rule.
        let remotes = settings_of(
            "[http]\n\tproxy = http://bob:pw@proxy:3128\n\
             [remote \"a\"]\n\turl = http://git.example/a.git\n\
             [remote \"b\"]\n\turl = http://git.example/b.git\n\tproxy = proxy:3128\n",
        )
        .remotes();
        assert!(remotes.mirrored.is_empty(), "{:?}", remotes.mirrored);
        assert_eq!(
            remotes
                .left_out
                .iter()
                .map(|l| (l.remote.as_str(), l.key.as_str(), l.value.as_str()))
                .collect::<Vec<_>>(),
            [
                ("a", "http.proxy", "http://***@proxy:3128"),
                ("b", "http.proxy", "http://***@proxy:3128")
            ]
        );
    }

    /// A volume's git directory, as `init` leaves it, and two rule files.
    fn rules_fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("state/history.git")).unwrap();
        let exclude = dir.path().join("exclude.src");
        let attributes = dir.path().join("attributes.src");
        fs::write(&exclude, "*.tmp\n").unwrap();
        fs::write(&attributes, "*.bin binary\n").unwrap();
        (dir, exclude, attributes)
    }

    #[test]
    fn install_rules_installs_replaces_and_removes() {
        let (dir, exclude, attributes) = rules_fixture();
        let state = dir.path().join("state");
        let info = crate::tree_actor::rules_dir(&state);
        install_rules(
            &state,
            RuleFiles {
                exclude: Some(&exclude),
                attributes: Some(&attributes),
            },
        )
        .unwrap();
        assert_eq!(fs::read_to_string(info.join("exclude")).unwrap(), "*.tmp\n");
        assert_eq!(
            fs::read_to_string(info.join("attributes")).unwrap(),
            "*.bin binary\n"
        );
        // Replaced whole, no temporary left.
        fs::write(&exclude, "cache/\n").unwrap();
        install_rules(
            &state,
            RuleFiles {
                exclude: Some(&exclude),
                attributes: Some(&attributes),
            },
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(info.join("exclude")).unwrap(),
            "cache/\n"
        );
        assert!(!info.join("exclude.tmp").exists());
        // `None` removes, and removing again is no error.
        for _ in 0..2 {
            install_rules(
                &state,
                RuleFiles {
                    exclude: None,
                    attributes: Some(&attributes),
                },
            )
            .unwrap();
            assert!(!info.join("exclude").exists());
            assert!(info.join("attributes").exists());
        }
    }

    #[test]
    fn install_rules_needs_a_volume() {
        let (dir, exclude, _) = rules_fixture();
        let none = dir.path().join("none");
        let refused = install_rules(
            &none,
            RuleFiles {
                exclude: Some(&exclude),
                attributes: None,
            },
        )
        .unwrap_err();
        assert_eq!(refused.kind(), std::io::ErrorKind::NotFound);
        assert!(!none.exists(), "nothing written");
    }

    #[test]
    fn each_family_has_its_capability() {
        let cases = [
            // A remote's url is `not_built`'s to judge: `Push` here, for a
            // remote left out.
            ("remote.origin.url", Some(Capability::Push)),
            ("remote.origin.agentfsmaxblobsize", None),
            ("remote.origin.agentfsMaxPushSize", None),
            ("remote.origin.agentfspush", Some(Capability::Push)),
            ("remote.origin.agentfsforkremote", Some(Capability::Push)),
            // The keys a mirrored remote is built for.
            ("remote.Origin.pushurl", None),
            ("remote.origin.agentfscredentials", None),
            ("remote.origin.agentfsSshKey", None),
            ("remote.origin.agentfssshkeypassphrase", None),
            ("remote.origin.agentfssshagent", None),
            ("remote.origin.agentfsknownhosts", None),
            ("remote.origin.proxy", None),
            ("remote.origin.agentfsRootBranch", None),
            ("http.proxy", None),
            // Git's own remote keys tree volumes do not read.
            ("remote.origin.fetch", Some(Capability::Other)),
            ("remote.origin.push", Some(Capability::Other)),
            ("remote.origin.mirror", Some(Capability::Other)),
            // The LFS rules come before the remote's.
            ("remote.origin.lfsurl", Some(Capability::Lfs)),
            ("remote.origin.lfspushurl", Some(Capability::Lfs)),
            ("remote.a.b.agentfslfscredentials", Some(Capability::Lfs)),
            (
                "remote.origin.agentfsmaxlfsobjectsize",
                Some(Capability::Lfs),
            ),
            ("agentfs.lfsthreshold", Some(Capability::Lfs)),
            ("lfs.url", Some(Capability::Lfs)),
            ("agentfs.patchremote", None),
            ("agentfs.patchFetchTimeout", None),
            ("agentfs.patchIntegrate", Some(Capability::Patches)),
            // Built at `cleanMerge` only: `not_built`'s to judge.
            ("agentfs.patchAccept", Some(Capability::Patches)),
            // Read by `serve-git`: quiet at boot.
            ("agentfspusher.x.right", None),
            ("agentfs.pushinterval", Some(Capability::Push)),
            ("agentfs.forkrefs", Some(Capability::Push)),
            ("include.path", None),
            ("includeif.gitdir:/x.path", Some(Capability::Other)),
            ("core.autocrlf", Some(Capability::Other)),
        ];
        for (key, expected) in cases {
            assert_eq!(classify(key), expected, "{key}");
        }
    }

    /// A mirrored remote's url is logged `alarms`, a left-out remote's
    /// `push`; the keys a remote is built for are not logged, whether it is
    /// mirrored or not.
    #[test]
    fn a_remotes_url_is_alarms_when_mirrored_else_push() {
        let settings = settings_of(
            "[remote \"origin\"]\n\turl = /srv/o.git\n\tagentfsRootBranch = main\n\
             \tpushurl = /srv/o.git\n\tfetch = +refs/*:refs/*\n\
             [remote \"bad\"]\n\turl = /srv/b.git\n\tagentfsRootBranch = -x\n",
        );
        let not_built = |key: &str, capability| NotBuilt {
            key: key.to_owned(),
            capability,
        };
        assert_eq!(
            settings.not_built(),
            [
                not_built("remote.bad.url", Capability::Push),
                not_built("remote.origin.fetch", Capability::Other),
                not_built("remote.origin.url", Capability::Alarms),
            ]
        );
    }

    /// Every [`BUILT_KEYS`] key has a row in docs/configuration.md's table
    /// of the keys tree volumes build, and every row there is a
    /// [`BUILT_KEYS`] key, `remote.<name>.url` (whose row says pushes run
    /// and failures are logged, `alarms`) or [`OVERLAY_LIMIT_KEY`].
    #[test]
    fn every_built_key_has_a_row_in_the_configuration_reference() {
        let doc = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/configuration.md"),
        )
        .unwrap();
        let section = doc
            .split("\n### Tree volumes: the operator settings file\n")
            .nth(1)
            .and_then(|rest| rest.split("\n#").next())
            .expect("docs/configuration.md has the section \"Tree volumes: the operator settings file\"");
        let rows: Vec<(String, &str)> = section
            .lines()
            .filter(|line| line.starts_with("| `"))
            .filter_map(|line| {
                let key = line.split('`').nth(1)?;
                Some((key.to_ascii_lowercase(), line))
            })
            .collect();
        let documented = |key: &str| rows.iter().any(|(k, _)| k == key);
        for key in BUILT_KEYS {
            let row = if key.contains('.') {
                (*key).to_owned()
            } else {
                format!("remote.<name>.{key}")
            };
            assert!(
                documented(&row),
                "docs/configuration.md lacks a row for {row}"
            );
        }
        let url = rows
            .iter()
            .find(|(k, _)| k == "remote.<name>.url")
            .map(|(_, line)| *line)
            .expect("docs/configuration.md lacks a row for remote.<name>.url");
        assert!(url.contains("(alarms)"), "{url}");
        for (key, line) in &rows {
            let built = BUILT_KEYS
                .iter()
                .any(|built| key == built || key.strip_prefix("remote.<name>.") == Some(*built));
            let patch = BUILT_PATCH_KEYS.contains(&key.as_str())
                || key.eq_ignore_ascii_case(PATCH_ACCEPT_KEY);
            assert!(
                built || patch || key == "remote.<name>.url" || key == OVERLAY_LIMIT_KEY,
                "a row for a key tree volumes do not build: {line}"
            );
        }
        for key in BUILT_PATCH_KEYS {
            assert!(
                documented(key),
                "docs/configuration.md lacks a row for {key}"
            );
        }
        assert!(
            documented(&PATCH_ACCEPT_KEY.to_ascii_lowercase()),
            "docs/configuration.md lacks a row for {PATCH_ACCEPT_KEY}"
        );
    }

    fn with_config(text: &str) -> (tempfile::TempDir, OperatorSettings) {
        let state = tempfile::tempdir().unwrap();
        fs::write(state.path().join(FILE), text).unwrap();
        let settings = OperatorSettings::read(state.path()).unwrap();
        (state, settings)
    }

    #[test]
    fn the_overlay_limit_is_32_mib_unset() {
        let state = tempfile::tempdir().unwrap();
        let settings = OperatorSettings::read(state.path()).unwrap();
        assert_eq!(settings.overlay_limit().unwrap(), 32 << 20);
    }

    #[test]
    fn the_overlay_limit_is_a_size_the_last_entry_wins() {
        let (_state, settings) = with_config("[agentfs]\n\toverlayLimit = 64m\n");
        assert_eq!(settings.overlay_limit().unwrap(), 64 << 20);
        let (_state, settings) =
            with_config("[agentfs]\n\toverlayLimit = x\n\toverlaylimit = 1k\n");
        assert_eq!(settings.overlay_limit().unwrap(), 1 << 10);
    }

    #[test]
    fn an_overlay_limit_that_is_not_a_positive_size_is_refused() {
        for bad in ["0", "x", "-1"] {
            let (_state, settings) = with_config(&format!("[agentfs]\n\toverlayLimit = {bad}\n"));
            match settings.overlay_limit() {
                Err(SettingsError::BadValue { key, value, .. }) => {
                    assert_eq!(key, "agentfs.overlaylimit");
                    assert_eq!(value, bad);
                }
                other => panic!("{bad}: {other:?}"),
            }
        }
    }

    #[test]
    fn the_overlay_limit_is_built() {
        assert_eq!(classify("agentfs.overlayLimit"), None);
        let (_state, settings) = with_config("[agentfs]\n\toverlayLimit = 1m\n");
        assert!(settings.not_built().is_empty());
    }

    #[test]
    fn a_missing_file_is_empty_settings() {
        let state = tempfile::tempdir().unwrap();
        let settings = OperatorSettings::read(state.path()).unwrap();
        assert!(settings.includes().is_empty());
        assert!(settings.not_built().is_empty());
    }

    #[test]
    fn entries_are_in_file_order_with_includes_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let included = dir.path().join("included");
        fs::write(&included, "[b]\n\tKey = two\n").unwrap();
        let file = dir.path().join("file");
        fs::write(
            &file,
            format!(
                "[remote \"Origin\"]\n\turl = one\n[include]\n\tpath = {}\n[c]\n\tk = three\n",
                included.display()
            ),
        )
        .unwrap();
        let settings = OperatorSettings::read_file(&file).unwrap();
        let entries: Vec<(&str, &str)> = settings
            .entries()
            .filter(|(k, _)| *k != "include.path")
            .collect();
        assert_eq!(
            entries,
            [
                ("remote.Origin.url", "one"),
                ("b.key", "two"),
                ("c.k", "three")
            ]
        );
    }

    #[test]
    fn includes_are_followed_and_unbuilt_keys_named() {
        let state = tempfile::tempdir().unwrap();
        let fragments = tempfile::tempdir().unwrap();
        let fragment = fragments.path().join("remotes");
        fs::write(
            &fragment,
            "[remote \"origin\"]\n\turl = http://example.com/r.git\n\
             \tlfsurl = https://example.com/lfs\n[agentfs]\n\tpatchRemote = queue\n\
             \tpatchIntegrate = merge\n",
        )
        .unwrap();
        let absent = fragments.path().join("absent");
        write_includes(state.path(), &[fragment.clone(), absent.clone()]).unwrap();
        let settings = OperatorSettings::read(state.path()).unwrap();
        assert_eq!(settings.includes(), [fragment, absent.clone()]);
        assert_eq!(settings.missing_includes(), [absent]);
        let not_built = |key: &str, capability| NotBuilt {
            key: key.to_owned(),
            capability,
        };
        assert_eq!(
            settings.not_built(),
            [
                not_built("agentfs.patchintegrate", Capability::Patches),
                not_built("remote.origin.lfsurl", Capability::Lfs),
                not_built("remote.origin.url", Capability::Alarms),
            ]
        );
    }

    /// `agentfs.patchRemote` and `agentfs.patchFetchTimeout` are built;
    /// `agentfs.patchAccept` is built at `cleanMerge` (its last value) and
    /// reported not built at `approval` or `command`.
    #[test]
    fn the_patch_queue_keys_are_built_and_approvals_are_not() {
        let built = settings_of(
            "[agentfs]\n\tpatchRemote = none\n\tpatchFetchTimeout = 5s\n\tpatchAccept = cleanMerge\n",
        );
        assert!(built.not_built().is_empty(), "{:?}", built.not_built());
        for value in ["approval", "command"] {
            let gated = settings_of(&format!(
                "[agentfs]\n\tpatchAccept = cleanMerge\n\tpatchAccept = {value}\n"
            ));
            assert_eq!(
                gated.not_built(),
                [NotBuilt {
                    key: "agentfs.patchaccept".to_owned(),
                    capability: Capability::Patches,
                }],
                "{value}"
            );
        }
    }

    #[test]
    fn a_relative_include_resolves_against_the_state_area() {
        let state = tempfile::tempdir().unwrap();
        fs::write(state.path().join(FILE), "[include]\n\tpath = here\n").unwrap();
        let settings = OperatorSettings::read(state.path()).unwrap();
        assert_eq!(settings.includes(), [state.path().join("here")]);
        assert_eq!(settings.missing_includes(), [state.path().join("here")]);
    }

    /// An include inside an included file is listed too, resolved against
    /// the directory of the file naming it; a missing one is listed as
    /// missing.
    #[test]
    fn nested_includes_are_listed_at_every_depth() {
        let state = tempfile::tempdir().unwrap();
        let fragments = tempfile::tempdir().unwrap();
        let top = fragments.path().join("top");
        let sub = fragments.path().join("sub");
        fs::create_dir(&sub).unwrap();
        fs::write(
            &top,
            "[include]\n\tpath = sub/inner\n\tpath = nested-missing\n",
        )
        .unwrap();
        fs::write(
            sub.join("inner"),
            "[include]\n\tpath = deep\n[core]\n\tx = 1\n",
        )
        .unwrap();
        write_includes(state.path(), std::slice::from_ref(&top)).unwrap();
        let settings = OperatorSettings::read(state.path()).unwrap();
        let missing = fragments.path().join("nested-missing");
        assert_eq!(
            settings.includes(),
            [top, sub.join("inner"), missing.clone(), sub.join("deep")]
        );
        assert_eq!(settings.missing_includes(), [missing, sub.join("deep")]);
    }

    fn written(state: &Path) -> String {
        let output = Command::new("git")
            .arg("config")
            .arg("--file")
            .arg(state.join(FILE))
            .args(["--get-all", "include.path"])
            .output()
            .unwrap();
        String::from_utf8(output.stdout).unwrap()
    }

    #[test]
    fn write_includes_makes_them_exactly_the_includes() {
        let state = tempfile::tempdir().unwrap();
        let odd = PathBuf::from("/etc/agentfs/with \"quote\" and \\ ; # space ");
        write_includes(state.path(), &[PathBuf::from("/a"), odd.clone()]).unwrap();
        assert_eq!(written(state.path()), format!("/a\n{}\n", odd.display()));
        let mode = fs::metadata(state.path().join(FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);

        write_includes(state.path(), &[PathBuf::from("/b")]).unwrap();
        assert_eq!(written(state.path()), "/b\n");

        let before = fs::read(state.path().join(FILE)).unwrap();
        assert!(matches!(
            write_includes(state.path(), &[PathBuf::from("/c"), PathBuf::from("rel")]),
            Err(SettingsError::RelativeInclude(path)) if path == Path::new("rel")
        ));
        assert_eq!(fs::read(state.path().join(FILE)).unwrap(), before);

        write_includes(state.path(), &[]).unwrap();
        assert_eq!(written(state.path()), "");
        assert!(
            OperatorSettings::read(state.path())
                .unwrap()
                .includes()
                .is_empty()
        );
    }

    /// `agentfs.patchRemote` (a bound remote, `none`, or unset with one
    /// remote meaning it), `agentfs.patchFetchTimeout` (30 s unset, `0` and
    /// `off` skip the fetch) and `agentfs.patchAccept` (`cleanMerge` unset).
    #[test]
    fn patches_reads_the_three_keys_and_their_defaults() {
        let unset = settings_of("").patches().unwrap();
        assert_eq!(unset.remote, None);
        assert_eq!(
            unset.fetch_timeout,
            Some(std::time::Duration::from_secs(30))
        );
        assert_eq!(unset.accept, PatchAccept::CleanMerge);

        let one = "[remote \"origin\"]\n\turl = /srv/o.git\n";
        let only = settings_of(one).patches().unwrap();
        assert_eq!(only.remote.unwrap().name.as_str(), "origin");
        let off = settings_of(&format!("{one}[agentfs]\n\tpatchRemote = none\n"))
            .patches()
            .unwrap();
        assert_eq!(off.remote, None);

        let two = format!("{one}[remote \"other\"]\n\turl = /srv/x.git\n");
        assert_eq!(settings_of(&two).patches().unwrap().remote, None);
        let named = settings_of(&format!("{two}[agentfs]\n\tpatchRemote = other\n"))
            .patches()
            .unwrap();
        assert_eq!(named.remote.unwrap().name.as_str(), "other");
        let missing = settings_of(&format!("{two}[agentfs]\n\tpatchRemote = gone\n")).patches();
        assert!(
            matches!(&missing, Err(SettingsError::BadValue { key, value, .. })
                if key == "agentfs.patchRemote" && value == "gone"),
            "{missing:?}"
        );

        for (value, want) in [
            ("5s", Some(std::time::Duration::from_secs(5))),
            ("2m", Some(std::time::Duration::from_secs(120))),
            ("0", None),
            ("off", None),
        ] {
            let settings = settings_of(&format!("[agentfs]\n\tpatchFetchTimeout = {value}\n"));
            assert_eq!(settings.patches().unwrap().fetch_timeout, want, "{value}");
        }
        let soon = settings_of("[agentfs]\n\tpatchFetchTimeout = soon\n").patches();
        assert!(
            matches!(&soon, Err(SettingsError::BadValue { key, .. }) if key == "agentfs.patchFetchTimeout"),
            "{soon:?}"
        );

        for (value, want) in [
            ("cleanMerge", PatchAccept::CleanMerge),
            ("approval", PatchAccept::Approval),
            ("command", PatchAccept::Command),
        ] {
            let settings = settings_of(&format!("[agentfs]\n\tpatchAccept = {value}\n"));
            assert_eq!(settings.patches().unwrap().accept, want, "{value}");
        }
        let other = settings_of("[agentfs]\n\tpatchAccept = always\n").patches();
        assert!(
            matches!(&other, Err(SettingsError::BadValue { key, .. }) if key == "agentfs.patchAccept"),
            "{other:?}"
        );
    }

    /// `agentfs.livePatches`: off unless set to a git boolean that is true;
    /// built (never logged as not built); anything else refused.
    #[test]
    fn live_patches_are_off_unless_the_operator_sets_them() {
        assert!(!settings_of("").patches().unwrap().live);
        for (value, want) in [
            ("true", true),
            ("yes", true),
            ("false", false),
            ("0", false),
        ] {
            let settings = settings_of(&format!("[agentfs]\n\tlivePatches = {value}\n"));
            assert_eq!(settings.patches().unwrap().live, want, "{value}");
            assert!(settings.not_built().is_empty(), "{value}");
        }
        let bad = settings_of("[agentfs]\n\tlivePatches = maybe\n").patches();
        assert!(
            matches!(&bad, Err(SettingsError::BadValue { key, .. }) if key == "agentfs.livePatches"),
            "{bad:?}"
        );
    }

    /// How often a remote is synced: unset, zero or a duration; another value
    /// leaves the remote out.
    #[test]
    fn a_remotes_push_interval_is_read_or_the_remote_left_out() {
        let read = |keys: &str| {
            let dir = tempfile::tempdir().unwrap();
            let url = dir.path().display();
            fs::write(
                dir.path().join(FILE),
                format!("[remote \"a\"]\n\turl = {url}\n\t{keys}\n"),
            )
            .unwrap();
            OperatorSettings::read(dir.path()).unwrap().remotes()
        };
        for (keys, want) in [
            ("", None),
            ("agentfsPushInterval = 0", Some(Duration::ZERO)),
            ("agentfsPushInterval = 5m", Some(Duration::from_secs(300))),
        ] {
            assert_eq!(read(keys).mirrored[0].push_interval, want, "{keys}");
        }
        for bad in ["5", "often", "-1m"] {
            let remotes = read(&format!("agentfsPushInterval = {bad}"));
            assert_eq!(remotes.mirrored, [], "{bad}");
            assert_eq!(remotes.left_out[0].key, "remote.a.agentfsPushInterval");
        }
    }

    /// The largest file and push a remote takes are each a size, or its remote is left out.
    #[test]
    fn a_remotes_limits_are_read_or_the_remote_left_out() {
        let read = |keys: &str| {
            settings_of(&format!("[remote \"a\"]\n\turl = /srv/a.git\n\t{keys}\n")).remotes()
        };
        for (keys, want) in [("", None), ("agentfsMaxBlobSize = 100m", Some(100 << 20))] {
            assert_eq!(read(keys).mirrored[0].max_blob, want, "{keys}");
        }
        for (keys, want) in [("", None), ("agentfsMaxPushSize = 1g", Some(1 << 30))] {
            assert_eq!(read(keys).mirrored[0].max_push, want, "{keys}");
        }
        for key in ["agentfsMaxBlobSize", "agentfsMaxPushSize"] {
            for bad in ["0", "big", "-1"] {
                let remotes = read(&format!("{key} = {bad}"));
                assert_eq!(remotes.mirrored, [], "{bad}");
                assert_eq!(remotes.left_out[0].key, format!("remote.a.{key}"));
            }
        }
    }

    /// The files branch is read whole or its remote is left out, naming the
    /// key to fix; one remote's at most.
    #[test]
    fn a_files_branch_is_read_or_its_remote_left_out() {
        let read = |keys: &str| {
            let dir = tempfile::tempdir().unwrap();
            let url = dir.path().display();
            fs::write(
                dir.path().join(FILE),
                format!("[remote \"a\"]\n\turl = {url}\n\t{keys}\n"),
            )
            .unwrap();
            OperatorSettings::read(dir.path()).unwrap().remotes()
        };
        let remotes = read("agentfsFilesBranch = main\n\tagentfsFilesFolder = a/b/");
        let branch = remotes.mirrored[0].branch.clone().unwrap();
        assert_eq!(branch.branch.as_str(), "main");
        assert_eq!(branch.folder.as_str(), "a/b");
        assert_eq!(branch.check, DEFAULT_CHECK);
        let set =
            read("agentfsFilesBranch = main\n\tagentfsFilesFolder = c\n\tagentfsFilesCheck = 5m");
        let check = set.mirrored[0].branch.as_ref().unwrap().check;
        assert_eq!(check, Duration::from_secs(300));
        assert_eq!(read("").mirrored[0].branch, None);
        assert_eq!(branch.patterns, Vec::<String>::new());
        let some = read(
            "agentfsFilesBranch = main\n\tagentfsFilesFolder = c\n\tagentfsFilesPattern = *\n\t\
             agentfsFilesPattern = !logs/",
        );
        let some = some.mirrored[0].branch.clone().unwrap();
        assert_eq!(some.patterns, ["*", "!logs/"]);
        assert_eq!(some.github_environment, None);
        let told = read(
            "agentfsFilesBranch = main\n\tagentfsFilesFolder = c\n\t\
             agentfsGithubEnvironment = live site",
        );
        let told = told.mirrored[0].branch.clone().unwrap();
        assert_eq!(told.github_environment.as_deref(), Some("live site"));
        for (keys, named) in [
            ("agentfsFilesBranch = main", "agentfsFilesBranch"),
            ("agentfsFilesFolder = c", "agentfsFilesFolder"),
            ("agentfsFilesCheck = 5m", "agentfsFilesCheck"),
            ("agentfsFilesPattern = *", "agentfsFilesPattern"),
            ("agentfsGithubEnvironment = x", "agentfsGithubEnvironment"),
            (
                "agentfsFilesBranch = m\n\tagentfsFilesFolder = c\n\tagentfsGithubEnvironment =",
                "agentfsGithubEnvironment",
            ),
            (
                "agentfsFilesBranch = m\n\tagentfsFilesFolder = c\n\tagentfsFilesPattern = !a",
                "agentfsFilesPattern",
            ),
            (
                "agentfsFilesBranch = refs/x\n\tagentfsFilesFolder = c",
                "agentfsFilesBranch",
            ),
            (
                "agentfsFilesBranch = agentfs-retry/x\n\tagentfsFilesFolder = c",
                "agentfsFilesBranch",
            ),
            (
                "agentfsRootBranch = m\n\tagentfsFilesBranch = m\n\tagentfsFilesFolder = c",
                "agentfsFilesBranch",
            ),
            (
                "agentfsFilesBranch = m\n\tagentfsFilesFolder = /c",
                "agentfsFilesFolder",
            ),
            (
                "agentfsFilesBranch = m\n\tagentfsFilesFolder = c/.git",
                "agentfsFilesFolder",
            ),
            (
                "agentfsFilesBranch = m\n\tagentfsFilesFolder = c\n\tagentfsFilesCheck = 0",
                "agentfsFilesCheck",
            ),
        ] {
            let remotes = read(keys);
            assert_eq!(remotes.mirrored, [], "{keys}");
            assert_eq!(remotes.left_out[0].key, format!("remote.a.{named}"));
        }
        let two = read(
            "agentfsFilesBranch = m\n\tagentfsFilesFolder = c\n[remote \"b\"]\n\turl = /b\n\t\
             agentfsFilesBranch = m\n\tagentfsFilesFolder = c",
        );
        assert_eq!(two.mirrored.len(), 1);
        assert_eq!(two.left_out[0].remote, "b");
    }
}
