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

use agentfs_contracts::name::{PublishedName, RemoteName};
use agentfs_contracts::replication::{CredentialFiles, RemoteSpec};
use agentfs_os::fsutil::sync_dir;
use agentfs_transport::connection::ConnectionError;
use agentfs_transport::git_remote::{self, BindError};

/// The operator settings file's name in the state area.
pub const FILE: &str = "config";

/// The key bounding each tree's overlay: the memory the actor holds for
/// changes history has not built yet (docs/configuration.md).
pub const OVERLAY_LIMIT_KEY: &str = "agentfs.overlaylimit";

/// `agentfs.overlayLimit` when unset: 32 MiB, about 40,000 unbuilt creates
/// (a design choice; docs/trees.md, "History trails the files").
pub const DEFAULT_OVERLAY_LIMIT: u64 = 32 << 20;

/// The keys a mirrored remote's section is built for, lower-cased
/// (`remote.<n>.` stripped), and `http.proxy`: [`OperatorSettings::remotes`]
/// reads each, and [`classify`] answers `None` for it. A remote's `url` is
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
    "proxy",
    "agentfsrootbranch",
    "http.proxy",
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

/// The five credential keys of a remote, as written, in
/// [`CredentialFiles::paths`] order.
const CREDENTIAL_KEYS: [&str; 5] = [
    "agentfsCredentials",
    "agentfsSshKey",
    "agentfsSshKeyPassphrase",
    "agentfsSshAgent",
    "agentfsKnownHosts",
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
            Self::Patches => "queued patches are not applied",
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
    /// A key tree volumes no longer have ([`DELETED_KEYS`]), set at any
    /// value: the mount is refused, naming the key as written.
    #[error("operator settings: {key} is deleted: {why}")]
    Deleted { key: String, why: &'static str },
}

/// A key tree volumes no longer have. A config that sets it refuses to
/// mount, naming the key, so nothing starts or stops recording silently
/// (docs/configuration.md, "Tree volumes: the operator settings file").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeletedKey {
    /// Lower-cased, as libgit2 reports it.
    pub key: &'static str,
    /// What the operator does instead: one plain sentence.
    pub why: &'static str,
}

/// Every deleted key: the one table [`OperatorSettings::deleted`] reads.
pub const DELETED_KEYS: &[DeletedKey] = &[DeletedKey {
    key: "agentfs.nested",
    why: "tree volumes record nested repositories like any other files; name paths in \
          info/exclude or mark them -agentfs in info/attributes to keep them out",
}];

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
    /// `include.path`); a missing file is empty settings.
    ///
    /// # Errors
    ///
    /// [`SettingsError::Read`] for a file or include that cannot be read or
    /// parsed.
    pub fn read(state: &Path) -> Result<Self, SettingsError> {
        let path = state.join(FILE);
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
        Ok(settings)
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
    /// [`Capability::Push`]. Every other key by [`classify`].
    pub fn not_built(&self) -> Vec<NotBuilt> {
        let mirrored: std::collections::BTreeSet<String> = self
            .remotes()
            .mirrored
            .into_iter()
            .map(|spec| spec.name.as_str().to_owned())
            .collect();
        let mut found = std::collections::BTreeMap::new();
        for (key, value) in &self.entries {
            let url_of = key
                .strip_prefix("remote.")
                .and_then(|rest| rest.rsplit_once('.'))
                .filter(|(_, variable)| variable.eq_ignore_ascii_case("url"))
                .map(|(name, _)| name);
            let capability = match url_of {
                Some(name) if mirrored.contains(name) => Some(Capability::Alarms),
                Some(_) => Some(Capability::Push),
                None => classify(key, value),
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
    /// `url`), `agentfsRootBranch`, the five credential paths (absolute),
    /// `proxy` (else `http.proxy`; empty: none; through
    /// `agentfs_transport::proxy::for_remote`, the recording engine's rule),
    /// then `agentfs_transport::git_remote::check`. `agentfsForkRemote =
    /// true`, `agentfsPush` other than `branch`, a bad name, relative path,
    /// root branch or proxy, or a refused check: left out.
    /// Each value is the last set (git's rule). The one decision of which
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
        let mut remotes = Remotes::default();
        for (name, values) in sections {
            let last = |variable: &str| {
                values
                    .iter()
                    .rev()
                    .find(|(v, _)| v == &variable.to_ascii_lowercase())
                    .map(|(_, value)| value.clone())
            };
            let Some(url) = last("url") else { continue };
            match remote_spec(&name, &url, &last, http_proxy.as_deref()) {
                Ok(spec) => remotes.mirrored.push(spec),
                Err(left_out) => remotes.left_out.push(left_out),
            }
        }
        remotes
    }

    /// The last value of `key` (compared case-insensitively), if set.
    fn last(&self, key: &str) -> Option<String> {
        self.entries
            .iter()
            .rev()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, value)| value.clone())
    }

    /// Refuses settings that set a deleted key ([`DELETED_KEYS`]), whatever
    /// its value: the first such entry in file order, includes resolved in
    /// place. Checked at every mount and host before the volume is staged,
    /// beside [`Self::overlay_limit`].
    ///
    /// # Errors
    ///
    /// [`SettingsError::Deleted`], naming the key as written.
    pub fn deleted(&self) -> Result<(), SettingsError> {
        for (key, _) in &self.entries {
            if let Some(deleted) = DELETED_KEYS
                .iter()
                .find(|deleted| key.eq_ignore_ascii_case(deleted.key))
            {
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

/// One remote's spec from its section's values (`last` answers a
/// variable's last value), or why it is left out.
fn remote_spec(
    name: &str,
    url: &str,
    last: &dyn Fn(&str) -> Option<String>,
    http_proxy: Option<&str>,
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
    let mut paths: [Option<PathBuf>; 5] = Default::default();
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
    ] = paths;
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
        files: CredentialFiles {
            credentials,
            ssh_key,
            ssh_key_passphrase,
            ssh_agent,
            known_hosts,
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
    git_remote::check_keyed(&spec, &url_key)
        .map_err(|e| refused(refused_key(&e, &url_key), e.to_string()))?;
    Ok(spec)
}

/// The key a refused check names: a credential file's, the section's for
/// an SSH identity, else the push URL's.
fn refused_key(e: &BindError, url_key: &str) -> String {
    match e {
        BindError::Connection(
            ConnectionError::SshOnly { key }
            | ConnectionError::SshNeeds { key }
            | ConnectionError::SshCredentials { key }
            | ConnectionError::SshPassphraseWithoutKey { key, .. },
        ) => key.clone(),
        BindError::Connection(
            ConnectionError::SshNoIdentity { remote } | ConnectionError::SshKeyAndAgent { remote },
        ) => remote.clone(),
        _ => url_key.to_owned(),
    }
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
/// build (`agentfs.nested` = `exclude`, case-insensitive; `agentfs.overlaylimit`,
/// whose value [`OperatorSettings::overlay_limit`] checks; every
/// [`BUILT_KEYS`] key). The key is compared lower-cased (libgit2 lower-cases
/// section and variable names). First match wins: `agentfs.lfsthreshold`,
/// `lfs.*`, `remote.<n>.lfsurl`, `remote.<n>.lfspushurl`,
/// `remote.<n>.agentfslfscredentials`, `remote.<n>.agentfsmaxlfsobjectsize`
/// → Lfs; `agentfs.patch*`, `agentfspusher.*` → Patches; `remote.<n>.url`,
/// `remote.<n>.agentfsmaxblobsize`, `remote.<n>.agentfsmaxpushsize`,
/// `remote.<n>.agentfspush`, `remote.<n>.agentfsforkremote`,
/// `agentfs.pushinterval`, `agentfs.forkrefs` → Push (a mirrored remote's
/// `url` is [`OperatorSettings::not_built`]'s to judge); every other
/// `remote.<n>.<key>` (`fetch`, `push`, `mirror`, ...) and everything else →
/// Other, `includeif.<c>.path` included (its target is never read).
fn classify(key: &str, value: &str) -> Option<Capability> {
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
    if key == "agentfs.nested" && value.trim().eq_ignore_ascii_case("exclude") {
        return None;
    }
    if key == OVERLAY_LIMIT_KEY {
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
    if key.starts_with("agentfs.patch") || key.starts_with("agentfspusher.") {
        return Some(Capability::Patches);
    }
    if BUILT_KEYS.contains(&key.as_str())
        || remote_variable.is_some_and(|variable| BUILT_KEYS.contains(&variable))
    {
        return None;
    }
    if [
        "url",
        "agentfsmaxblobsize",
        "agentfsmaxpushsize",
        "agentfspush",
        "agentfsforkremote",
    ]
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

    /// A deleted key is refused at any value, named as written; settings
    /// without one pass.
    #[test]
    fn a_deleted_key_is_refused_at_any_value() {
        for value in ["exclude", "working-tree", "x"] {
            let refused = settings_of(&format!("[agentfs]\n\tnested = {value}\n"))
                .deleted()
                .expect_err("refused");
            assert!(
                matches!(&refused, SettingsError::Deleted { key, .. } if key == "agentfs.nested"),
                "{refused}"
            );
            assert!(refused.to_string().contains("agentfs.nested"), "{refused}");
        }
        assert!(
            settings_of("[agentfs]\n\toverlayLimit = 1m\n")
                .deleted()
                .is_ok()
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
             [remote \"cl\"]\n\turl = /srv/cl.git\n\tagentfsPush = changeLine\n\
             [remote \"pushodd\"]\n\turl = /srv/o.git\n\tagentfsPush = everything\n\
             [remote \"pushbranch\"]\n\turl = /srv/p.git\n\tagentfsPush = branch\n\
             [remote \"pxpass\"]\n\turl = https://git.example/p.git\n\
             \tproxy = http://alice:s3cret@proxy.example:3128\n\
             [remote \"pxsocks\"]\n\turl = https://git.example/s.git\n\tproxy = socks5://proxy.example:1080\n\
             [remote \"pxtls\"]\n\turl = https://git.example/t.git\n\tproxy = https://proxy.example\n\
             [remote \"pxbare\"]\n\turl = https://git.example/b.git\n\tproxy = proxy.example\n",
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
        assert_eq!(
            mirrored,
            [
                ("alpha", "/srv/a.git", None),
                ("creds", "http://git.example/c.git", None),
                ("pushbranch", "/srv/p.git", None),
                ("pxbare", "https://git.example/b.git", None),
                ("tls", "https://git.example/t.git", None),
                ("zed", "/srv/z.git", Some("main"))
            ]
        );
        let left: Vec<(&str, &str)> = remotes
            .left_out
            .iter()
            .map(|l| (l.remote.as_str(), l.key.as_str()))
            .collect();
        assert_eq!(
            left,
            [
                ("bad branch", "remote.bad branch"),
                ("branch", "remote.branch.agentfsRootBranch"),
                ("cl", "remote.cl.agentfsPush"),
                ("fork", "remote.fork.agentfsForkRemote"),
                ("pushodd", "remote.pushodd.agentfsPush"),
                ("pxpass", "remote.pxpass.proxy"),
                ("pxsocks", "remote.pxsocks.proxy"),
                ("pxtls", "remote.pxtls.proxy"),
                ("relative", "remote.relative.agentfsCredentials"),
                ("ssh", "remote.ssh.agentfsKnownHosts"),
                ("token", "remote.token.url"),
            ]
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
            ("remote.origin.url", "x", Some(Capability::Push)),
            (
                "remote.origin.agentfsmaxblobsize",
                "1m",
                Some(Capability::Push),
            ),
            (
                "remote.origin.agentfsMaxPushSize",
                "1m",
                Some(Capability::Push),
            ),
            ("remote.origin.agentfspush", "false", Some(Capability::Push)),
            (
                "remote.origin.agentfsforkremote",
                "true",
                Some(Capability::Push),
            ),
            // The keys a mirrored remote is built for.
            ("remote.Origin.pushurl", "x", None),
            ("remote.origin.agentfscredentials", "/c", None),
            ("remote.origin.agentfsSshKey", "/k", None),
            ("remote.origin.agentfssshkeypassphrase", "/p", None),
            ("remote.origin.agentfssshagent", "/a", None),
            ("remote.origin.agentfsknownhosts", "/h", None),
            ("remote.origin.proxy", "http://p", None),
            ("remote.origin.agentfsRootBranch", "main", None),
            ("http.proxy", "http://p", None),
            // Git's own remote keys tree volumes do not read.
            (
                "remote.origin.fetch",
                "+refs/*:refs/*",
                Some(Capability::Other),
            ),
            ("remote.origin.push", "refs/*", Some(Capability::Other)),
            ("remote.origin.mirror", "true", Some(Capability::Other)),
            // The LFS rules come before the remote's.
            ("remote.origin.lfsurl", "x", Some(Capability::Lfs)),
            ("remote.origin.lfspushurl", "x", Some(Capability::Lfs)),
            (
                "remote.a.b.agentfslfscredentials",
                "x",
                Some(Capability::Lfs),
            ),
            (
                "remote.origin.agentfsmaxlfsobjectsize",
                "1m",
                Some(Capability::Lfs),
            ),
            ("agentfs.lfsthreshold", "1m", Some(Capability::Lfs)),
            ("lfs.url", "x", Some(Capability::Lfs)),
            ("agentfs.patchremote", "x", Some(Capability::Patches)),
            ("agentfs.patchAccept", "x", Some(Capability::Patches)),
            ("agentfspusher.x.right", "x", Some(Capability::Patches)),
            ("agentfs.pushinterval", "5m", Some(Capability::Push)),
            ("agentfs.forkrefs", "x", Some(Capability::Push)),
            ("agentfs.nested", "exclude", None),
            ("agentfs.nested", "Exclude", None),
            ("agentfs.nested", "working-tree", Some(Capability::Other)),
            ("include.path", "/x", None),
            ("includeif.gitdir:/x.path", "/x", Some(Capability::Other)),
            ("core.autocrlf", "true", Some(Capability::Other)),
        ];
        for (key, value, expected) in cases {
            assert_eq!(classify(key, value), expected, "{key}={value}");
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
            assert!(
                built || key == "remote.<name>.url" || key == OVERLAY_LIMIT_KEY,
                "a row for a key tree volumes do not build: {line}"
            );
        }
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
        assert_eq!(classify("agentfs.overlayLimit", "1m"), None);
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
    fn includes_are_followed_and_unbuilt_keys_named() {
        let state = tempfile::tempdir().unwrap();
        let fragments = tempfile::tempdir().unwrap();
        let fragment = fragments.path().join("remotes");
        fs::write(
            &fragment,
            "[remote \"origin\"]\n\turl = https://example.com/r.git\n\
             \tlfsurl = https://example.com/lfs\n[agentfs]\n\tnested = exclude\n\
             \tpatchRemote = queue\n",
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
                not_built("agentfs.patchremote", Capability::Patches),
                not_built("remote.origin.lfsurl", Capability::Lfs),
                not_built("remote.origin.url", Capability::Alarms),
            ]
        );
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
}
