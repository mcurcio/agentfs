//! The bridge's settings file (docs/configuration.md, "The files bridge
//! (`agentfs-bridge`)"): git-config syntax, read with `git config --file
//! FILE --list -z`, every key checked before anything runs. A key this
//! module does not know is refused, so a misspelt key never passes as a
//! default.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use agentfs_contracts::bridge::ReviewerId;
use agentfs_contracts::name::VolumeName;
use agentfs_contracts::paths::TreeName;
use agentfs_contracts::units::{parse_duration, parse_size};

/// Every key the file may hold, as git-config names it (section and key,
/// case as written in the docs). The reference test checks the docs'
/// table against it.
pub const KEYS: &[&str] = &[
    "bridge.volume",
    "bridge.pv",
    "bridge.claim",
    "bridge.driverNamespace",
    "bridge.serverUrl",
    "forge.kind",
    "forge.url",
    "forge.repository",
    "forge.branch",
    "forge.path",
    "forge.approver",
    "forge.app",
    "forge.tokenFile",
    "forge.caFile",
    "check.image",
    "check.tarImage",
    "check.command",
    "check.mountPath",
    "check.timeout",
    "check.maxBytes",
    "check.namespace",
    "check.runAsUser",
];

/// The keys that may be given more than once: each value one word of the
/// command.
const REPEATABLE: &[&str] = &["check.command"];

/// The git server's port when `bridge.serverUrl` is not set.
const SERVER_PORT: u16 = 8443;
/// The ConfigMap a check's input may fill, whole: under the API server's
/// 1 MiB object bound with room for its metadata.
pub const DEFAULT_MAX_BYTES: u64 = 900 << 10;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(600);
const DEFAULT_RUN_AS_USER: u64 = 65532;
const DEFAULT_MOUNT_PATH: &str = "/input";

/// The settings file could not be read, or a key is wrong.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("{file}: {why}")]
    Read { file: String, why: String },
    #[error("{key}: {why}")]
    Key { key: String, why: String },
    #[error("{key} is required")]
    Missing { key: &'static str },
    #[error("{key} is not a key of agentfs-bridge (docs/configuration.md lists them)")]
    Unknown { key: String },
}

/// Which forge the bridge works with. Only GitHub is built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForgeKind {
    GitHub,
}

/// One bridge's settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub volume: VolumeName,
    pub pv: String,
    /// `<namespace>/<name>` of the claim the PV must be bound to.
    pub claim: (String, String),
    pub driver_namespace: String,
    /// The chart's git server, `https://host:port`.
    pub server_url: String,
    pub forge: ForgeConfig,
    pub check: CheckConfig,
}

/// The forge's settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgeConfig {
    pub kind: ForgeKind,
    /// The forge's web and git address, `https://github.com` or a GitHub
    /// Enterprise Server's.
    pub url: String,
    /// `<owner>/<name>`.
    pub repository: String,
    pub branch: String,
    /// The volume's directory the files branch holds; `None` for the whole
    /// volume.
    pub path: Option<TreeName>,
    pub approver: ReviewerId,
    /// The bridge's GitHub App, by its slug: its id and its bot are read
    /// from the forge.
    pub app: String,
    pub token_file: PathBuf,
    /// Certificates the forge's are checked against, in place of the
    /// system's.
    pub ca_file: Option<PathBuf>,
}

/// The check's settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckConfig {
    /// The consumer's check image, by digest.
    pub image: String,
    /// The plain tar image (busybox), by digest.
    pub tar_image: String,
    /// The check's command, each value one word; empty runs the image's
    /// own entrypoint.
    pub command: Vec<String>,
    pub mount_path: String,
    pub timeout: Duration,
    pub max_bytes: u64,
    pub namespace: String,
    pub run_as_user: u64,
}

impl ForgeConfig {
    /// The forge's REST API: `https://api.github.com` for github.com, else
    /// `<url>/api/v3`, as GitHub Enterprise Server serves it.
    pub fn api(&self) -> String {
        let url = self.url.trim_end_matches('/');
        if url == "https://github.com" {
            "https://api.github.com".to_owned()
        } else {
            format!("{url}/api/v3")
        }
    }

    /// The repository's git URL.
    pub fn git_url(&self) -> String {
        format!("{}/{}.git", self.url.trim_end_matches('/'), self.repository)
    }
}

impl Config {
    /// The settings in `file`.
    ///
    /// # Errors
    ///
    /// [`ConfigError`]: the file cannot be read, a key is unknown, missing
    /// or wrong.
    pub fn read(file: &Path) -> Result<Self, ConfigError> {
        let out = Command::new("git")
            .args(["config", "--file"])
            .arg(file)
            .args(["--list", "-z"])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .map_err(|e| ConfigError::Read {
                file: file.display().to_string(),
                why: e.to_string(),
            })?;
        if !out.status.success() {
            return Err(ConfigError::Read {
                file: file.display().to_string(),
                why: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            });
        }
        Self::parse(&String::from_utf8_lossy(&out.stdout))
    }

    /// The settings `git config --list -z` printed: `key\nvalue\0` each,
    /// keys lower-cased by git.
    ///
    /// # Errors
    ///
    /// [`ConfigError`].
    pub fn parse(listed: &str) -> Result<Self, ConfigError> {
        let mut values: BTreeMap<&'static str, Vec<String>> = BTreeMap::new();
        for record in listed.split('\0').filter(|r| !r.is_empty()) {
            let (key, value) = record.split_once('\n').unwrap_or((record, ""));
            let known = KEYS
                .iter()
                .find(|k| k.eq_ignore_ascii_case(key))
                .ok_or_else(|| ConfigError::Unknown {
                    key: key.to_owned(),
                })?;
            let entry = values.entry(known).or_default();
            if !entry.is_empty() && !REPEATABLE.contains(known) {
                return Err(ConfigError::Key {
                    key: (*known).to_owned(),
                    why: "given more than once".to_owned(),
                });
            }
            entry.push(value.to_owned());
        }
        let one = |key: &'static str| values.get(key).and_then(|v| v.last()).cloned();
        let need = |key: &'static str| {
            one(key)
                .filter(|v| !v.is_empty())
                .ok_or(ConfigError::Missing { key })
        };
        let bad = |key: &str, why: String| ConfigError::Key {
            key: key.to_owned(),
            why,
        };

        let volume = VolumeName::parse(&need("bridge.volume")?)
            .map_err(|e| bad("bridge.volume", e.to_string()))?;
        let pv = need("bridge.pv")?;
        let claim_text = need("bridge.claim")?;
        let claim = claim_text
            .split_once('/')
            .filter(|(ns, name)| !ns.is_empty() && !name.is_empty() && !name.contains('/'))
            .map(|(ns, name)| (ns.to_owned(), name.to_owned()))
            .ok_or_else(|| {
                bad(
                    "bridge.claim",
                    format!("{claim_text:?} is not <namespace>/<name>"),
                )
            })?;
        let driver_namespace = need("bridge.driverNamespace")?;
        let server_url = one("bridge.serverUrl")
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| {
                format!("https://agentfs-git-server.{driver_namespace}.svc:{SERVER_PORT}")
            });
        if !server_url.starts_with("https://") {
            return Err(bad(
                "bridge.serverUrl",
                format!("{server_url:?} is not https://"),
            ));
        }

        let kind = match need("forge.kind")?.as_str() {
            "github" => ForgeKind::GitHub,
            other => {
                return Err(bad(
                    "forge.kind",
                    format!("{other:?}: only github is built"),
                ));
            }
        };
        let url = one("forge.url")
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "https://github.com".to_owned());
        if !url.starts_with("https://") {
            return Err(bad("forge.url", format!("{url:?} is not https://")));
        }
        let repository = need("forge.repository")?;
        if repository.split('/').count() != 2 || repository.split('/').any(str::is_empty) {
            return Err(bad(
                "forge.repository",
                format!("{repository:?} is not <owner>/<name>"),
            ));
        }
        let branch = need("forge.branch")?;
        let path = match one("forge.path").filter(|v| !v.is_empty()) {
            Some(p) => Some(
                TreeName::new(p.trim_matches('/')).map_err(|e| bad("forge.path", e.to_string()))?,
            ),
            None => None,
        };
        let approver = need("forge.approver")?;
        let approver = ReviewerId(approver.parse().map_err(|_| {
            bad(
                "forge.approver",
                format!("{approver:?} is not a numeric account id"),
            )
        })?);
        let app = need("forge.app")?;
        let token_file = PathBuf::from(need("forge.tokenFile")?);
        let ca_file = one("forge.caFile")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);

        let image = need("check.image")?;
        let tar_image = need("check.tarImage")?;
        for (key, value) in [("check.image", &image), ("check.tarImage", &tar_image)] {
            if !value.contains("@sha256:") {
                return Err(bad(
                    key,
                    format!("{value:?} is not pinned by digest (@sha256:)"),
                ));
            }
        }
        let command = values
            .get("check.command")
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|w| !w.is_empty())
            .collect();
        let mount_path = one("check.mountPath")
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| DEFAULT_MOUNT_PATH.to_owned());
        if !mount_path.starts_with('/') {
            return Err(bad(
                "check.mountPath",
                format!("{mount_path:?} is not absolute"),
            ));
        }
        let timeout = match one("check.timeout").filter(|v| !v.is_empty()) {
            Some(v) => parse_duration(&v).ok_or_else(|| {
                bad(
                    "check.timeout",
                    format!("{v:?} is not a duration (5m, 30s)"),
                )
            })?,
            None => DEFAULT_TIMEOUT,
        };
        let max_bytes = match one("check.maxBytes").filter(|v| !v.is_empty()) {
            Some(v) => parse_size(&v)
                .ok_or_else(|| bad("check.maxBytes", format!("{v:?} is not a size (900k)")))?,
            None => DEFAULT_MAX_BYTES,
        };
        let namespace = need("check.namespace")?;
        let run_as_user = match one("check.runAsUser").filter(|v| !v.is_empty()) {
            Some(v) => v.parse().ok().filter(|uid| *uid != 0).ok_or_else(|| {
                bad(
                    "check.runAsUser",
                    format!("{v:?} is not a uid other than 0"),
                )
            })?,
            None => DEFAULT_RUN_AS_USER,
        };
        Ok(Self {
            volume,
            pv,
            claim,
            driver_namespace,
            server_url,
            forge: ForgeConfig {
                kind,
                url,
                repository,
                branch,
                path,
                approver,
                app,
                token_file,
                ca_file,
            },
            check: CheckConfig {
                image,
                tar_image,
                command,
                mount_path,
                timeout,
                max_bytes,
                namespace,
                run_as_user,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listed(pairs: &[(&str, &str)]) -> String {
        pairs.iter().map(|(k, v)| format!("{k}\n{v}\0")).collect()
    }

    fn minimal() -> Vec<(&'static str, &'static str)> {
        vec![
            ("bridge.volume", "app"),
            ("bridge.pv", "pvc-1"),
            ("bridge.claim", "apps/config"),
            ("bridge.drivernamespace", "agentfs-csi"),
            ("forge.kind", "github"),
            ("forge.repository", "owner/config"),
            ("forge.branch", "files"),
            ("forge.approver", "42"),
            ("forge.app", "my-bridge"),
            ("forge.tokenfile", "/run/token"),
            ("check.image", "example/check@sha256:aa"),
            ("check.tarimage", "busybox@sha256:bb"),
            ("check.namespace", "agentfs-checks"),
        ]
    }

    #[test]
    fn the_minimal_file_takes_every_default() {
        let config = Config::parse(&listed(&minimal())).unwrap();
        assert_eq!(config.claim, ("apps".into(), "config".into()));
        assert_eq!(
            config.server_url,
            "https://agentfs-git-server.agentfs-csi.svc:8443"
        );
        assert_eq!(config.forge.api(), "https://api.github.com");
        assert_eq!(
            config.forge.git_url(),
            "https://github.com/owner/config.git"
        );
        assert_eq!(config.forge.path, None);
        assert_eq!(config.check.max_bytes, DEFAULT_MAX_BYTES);
        assert_eq!(config.check.timeout, DEFAULT_TIMEOUT);
        assert_eq!(config.check.run_as_user, 65532);
        assert_eq!(config.check.mount_path, "/input");
        assert!(config.check.command.is_empty());
    }

    #[test]
    fn an_enterprise_server_is_reached_at_its_api() {
        let mut pairs = minimal();
        pairs.push(("forge.url", "https://git.example.test/"));
        pairs.push(("forge.path", "/config/"));
        pairs.push(("check.command", "sh"));
        pairs.push(("check.command", "-c"));
        pairs.push(("check.command", "test -f /input/x"));
        let config = Config::parse(&listed(&pairs)).unwrap();
        assert_eq!(config.forge.api(), "https://git.example.test/api/v3");
        assert_eq!(config.forge.path.unwrap().as_str(), "config");
        assert_eq!(config.check.command, ["sh", "-c", "test -f /input/x"]);
    }

    /// Mutation: accept an unknown key, a second value of a single key, an
    /// image by tag, uid 0 or a forge other than GitHub → red.
    #[test]
    fn a_wrong_file_is_refused_naming_its_key() {
        let refused = |extra: (&'static str, &'static str), names: &str| {
            let mut pairs = minimal();
            pairs.retain(|(k, _)| !k.eq_ignore_ascii_case(extra.0));
            pairs.push(extra);
            if extra.0 == "forge.branch" {
                pairs.push(extra);
            }
            let error = Config::parse(&listed(&pairs)).unwrap_err().to_string();
            assert!(error.contains(names), "{error}");
        };
        refused(("forge.colour", "red"), "forge.colour");
        refused(("forge.branch", "a"), "given more than once");
        refused(("check.image", "example/check:1"), "check.image");
        refused(("check.runAsUser", "0"), "check.runAsUser");
        refused(("forge.kind", "gitlab"), "only github");
        refused(("bridge.claim", "config"), "bridge.claim");
        refused(("forge.approver", "someone"), "forge.approver");
        let mut missing = minimal();
        missing.retain(|(k, _)| *k != "forge.app");
        assert!(matches!(
            Config::parse(&listed(&missing)),
            Err(ConfigError::Missing { key: "forge.app" })
        ));
    }

    #[test]
    fn a_file_is_read_by_git() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("bridge.conf");
        let mut text = String::new();
        let mut section = "";
        for (key, value) in minimal() {
            let (s, k) = key.split_once('.').unwrap();
            if s != section {
                text.push_str(&format!("[{s}]\n"));
                section = s;
            }
            text.push_str(&format!("\t{k} = {value}\n"));
        }
        std::fs::write(&file, text).unwrap();
        let config = Config::read(&file).unwrap();
        assert_eq!(config.forge.repository, "owner/config");
    }
}
