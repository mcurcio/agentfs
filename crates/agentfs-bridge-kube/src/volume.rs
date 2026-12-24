//! The bridge's volume (docs/bridge.md, "The volume"): its PV
//! read once, by name, for the volume's identity and the rules its claim
//! froze; the producer login and the server's CA read from the driver's
//! namespace, each by name, and written under the bridge's state directory
//! (0600) for `git` and the ref watch; then `agentfs_service::bridge`'s
//! `VolumeBridge` on the volume's inbox location on the chart's git server.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use agentfs_contracts::bridge::Recorded;
use agentfs_contracts::identity;
use agentfs_contracts::name::RemoteName;
use agentfs_contracts::replication::{CredentialFiles, RemoteSpec};
use agentfs_contracts::volume::VolumeHome;
use agentfs_kube::{Kube, KubeError, secret_bytes};
use agentfs_rules::{RuleSet, RuleTexts, claim_attributes};
use agentfs_service::bridge::{BridgeError, BridgeSettings, Identity, VolumeBridge};
use agentfs_transport::ref_watch::RefWatch;
use serde_json::Value;

use crate::config::Config;

/// The CA ConfigMap the chart's git server publishes.
pub const CA_CONFIGMAP: &str = "agentfs-git-server-ca";
/// A volume's login Secret: `agentfs-home-<pv>`.
pub const SECRET_PREFIX: &str = "agentfs-home-";
/// The identity the bridge's commits carry.
pub const IDENTITY_NAME: &str = "agentfs-bridge";
pub const IDENTITY_EMAIL: &str = "agentfs-bridge@agentfs.invalid";

/// The volume could not be reached.
#[derive(Debug, thiserror::Error)]
pub enum VolumeError {
    #[error(transparent)]
    Kube(#[from] KubeError),
    #[error("{0}")]
    Refused(String),
    #[error("{0}: {1}")]
    Io(PathBuf, std::io::Error),
    #[error(transparent)]
    Bridge(#[from] BridgeError),
}

/// The volume as the bridge reaches it.
pub struct Volume {
    pub bridge: VolumeBridge,
    /// The volume's ref watch, when it can be bound.
    pub watch: Option<RefWatch>,
    /// The inbox location, `https://<server>/inbox/<install>/<id>.git`.
    pub remote: String,
}

/// What the PV says of the volume: its id, its repository's path on the
/// server, and its rules (`None` when a key is missing or they do not
/// build).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FromPv {
    pub volume_id: String,
    pub path: String,
    pub rules: Option<RuleTexts>,
}

/// The PV `pv` read for the bridge of `config`: bound to its claim, of its
/// volume, homed on the chart's git server.
///
/// # Errors
///
/// [`VolumeError::Refused`], naming what is wrong.
pub fn from_pv(config: &Config, pv: &Value) -> Result<FromPv, VolumeError> {
    let refused = |why: String| VolumeError::Refused(format!("PV {}: {why}", config.pv));
    let at = |p: &str| pv.pointer(p).and_then(Value::as_str).unwrap_or("");
    let (ns, name) = &config.claim;
    if at("/spec/claimRef/namespace") != ns || at("/spec/claimRef/name") != name {
        return Err(refused(format!(
            "it is not bound to bridge.claim {ns}/{name} (bound to {}/{})",
            at("/spec/claimRef/namespace"),
            at("/spec/claimRef/name")
        )));
    }
    let handle = at("/spec/csi/volumeHandle");
    let context: BTreeMap<String, String> = pv
        .pointer("/spec/csi/volumeAttributes")
        .and_then(Value::as_object)
        .map(|o| {
            o.iter()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
                .collect()
        })
        .unwrap_or_default();
    let identity = identity::parse(handle, &context).map_err(|e| refused(e.to_string()))?;
    if identity.volume.name != config.volume {
        return Err(refused(format!(
            "its volume is {}, not bridge.volume {}",
            identity.volume.name.as_str(),
            config.volume.as_str()
        )));
    }
    let VolumeHome::Server(repo) = &identity.home else {
        return Err(refused(
            "its volume is not homed on the chart's git server (homeRemote: agentfs-server)"
                .to_owned(),
        ));
    };
    let rules = match (
        context.get("exclude"),
        context.get("attributes"),
        context.get("sqlite"),
    ) {
        (Some(exclude), Some(attributes), Some(sqlite))
            if sqlite == "true" || sqlite == "false" =>
        {
            Some(RuleTexts {
                exclude: exclude.as_bytes().to_vec(),
                attributes: claim_attributes(sqlite == "true", attributes).into_bytes(),
            })
        }
        _ => None,
    };
    Ok(FromPv {
        volume_id: identity.volume.id.0.hyphenated().to_string(),
        path: repo.path().to_string(),
        rules,
    })
}

/// `bytes` written to `path`, 0600, replacing what was there.
fn write_private(path: &Path, bytes: &[u8]) -> Result<(), VolumeError> {
    let io = |e| VolumeError::Io(path.to_path_buf(), e);
    let scratch = path.with_extension("new");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&scratch)
        .map_err(io)?;
    file.write_all(bytes).map_err(io)?;
    file.sync_all().map_err(io)?;
    std::fs::rename(&scratch, path).map_err(io)
}

/// `text` in single quotes for `sh`.
fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// The volume of `config`: its PV, its producer login and the server's CA
/// read through `kube`; its repository at `<state>/repo`.
///
/// # Errors
///
/// [`VolumeError`].
pub async fn open(kube: &Kube, config: &Config, state: &Path) -> Result<Volume, VolumeError> {
    let pv = kube
        .get(&format!("/api/v1/persistentvolumes/{}", config.pv))
        .await?
        .ok_or_else(|| VolumeError::Refused(format!("PV {} does not exist", config.pv)))?;
    let found = from_pv(config, &pv)?;
    let ns = &config.driver_namespace;
    let secret = kube
        .get(&format!(
            "/api/v1/namespaces/{ns}/secrets/{SECRET_PREFIX}{}",
            config.pv
        ))
        .await?
        .ok_or_else(|| {
            VolumeError::Refused(format!(
                "Secret {SECRET_PREFIX}{} does not exist in {ns}",
                config.pv
            ))
        })?;
    let data = secret_bytes(&secret);
    let field = |key: &str| {
        data.get(key)
            .map(|v| String::from_utf8_lossy(v).trim().to_owned())
            .filter(|v| !v.is_empty())
            .ok_or_else(|| VolumeError::Refused(format!("the volume's Secret has no {key}")))
    };
    let (user, password) = (field("producerUsername")?, field("producerPassword")?);
    let ca = kube
        .get(&format!(
            "/api/v1/namespaces/{ns}/configmaps/{CA_CONFIGMAP}"
        ))
        .await?
        .and_then(|cm| {
            cm.pointer("/data/ca.crt")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .ok_or_else(|| {
            VolumeError::Refused(format!("ConfigMap {CA_CONFIGMAP} in {ns} has no ca.crt"))
        })?;
    std::fs::create_dir_all(state).map_err(|e| VolumeError::Io(state.to_path_buf(), e))?;
    let login = state.join("producer.login");
    let ca_file = state.join("server-ca.crt");
    write_private(
        &login,
        format!("username={user}\npassword={password}\n").as_bytes(),
    )?;
    write_private(&ca_file, ca.as_bytes())?;

    let server = config.server_url.trim_end_matches('/').to_owned();
    let remote = format!("{server}/inbox/{}", found.path);
    let rules: Option<Box<dyn Recorded + Send + Sync>> = match &found.rules {
        Some(texts) => match RuleSet::build(texts) {
            Ok(set) => Some(Box::new(set)),
            Err(e) => {
                eprintln!(
                    "agentfs-bridge: the volume's rules do not build: {e}; every request is held unsupported"
                );
                None
            }
        },
        None => {
            eprintln!(
                "agentfs-bridge: PV {} lacks a rule key (exclude, attributes, sqlite): every \
                 request is held unsupported",
                config.pv
            );
            None
        }
    };
    let repo = state.join("repo");
    let settings = BridgeSettings {
        volume: config.volume.clone(),
        volume_id: found.volume_id,
        remote: remote.clone(),
        path: config.forge.path.clone(),
        identity: Identity {
            name: IDENTITY_NAME.to_owned(),
            email: IDENTITY_EMAIL.to_owned(),
        },
    };
    let bridge = VolumeBridge::open(&repo, settings, rules)?;
    let git = agentfs_transport::inbox::Producer::new(&repo);
    let helper = format!(
        "!f() {{ test \"$1\" = get && cat {}; }}; f",
        shell_quote(&login.display().to_string())
    );
    git.git(
        &["config", &format!("credential.{server}.helper"), &helper],
        None,
        b"",
    )
    .map_err(BridgeError::from)?;
    git.git(
        &[
            "config",
            &format!("http.{server}/.sslCAInfo"),
            &ca_file.display().to_string(),
        ],
        None,
        b"",
    )
    .map_err(BridgeError::from)?;
    let watch = RemoteName::parse("volume")
        .ok()
        .map(|name| RemoteSpec {
            name,
            push_url: remote.clone(),
            published: None,
            files: CredentialFiles {
                credentials: Some(login.clone()),
                ca_info: Some(ca_file.clone()),
                ..CredentialFiles::default()
            },
            proxy: None,
        })
        .and_then(|spec| match RefWatch::bind(&spec) {
            Ok(watch) => Some(watch),
            Err(e) => {
                eprintln!(
                    "agentfs-bridge: no ref watch of the volume ({e}): it is read every 60 s"
                );
                None
            }
        });
    Ok(Volume {
        bridge,
        watch,
        remote,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ID: &str = "0b3d8ef6-5c1f-5c2e-9a3b-6d9f0e1a2b3c";

    fn config() -> Config {
        let listed = [
            ("bridge.volume", "app"),
            ("bridge.pv", "pvc-1"),
            ("bridge.claim", "apps/config"),
            ("bridge.drivernamespace", "agentfs-csi"),
            ("forge.kind", "github"),
            ("forge.repository", "owner/config"),
            ("forge.branch", "files"),
            ("forge.approver", "42"),
            ("forge.app", "bridge"),
            ("forge.tokenfile", "/run/token"),
            ("check.image", "c@sha256:aa"),
            ("check.tarimage", "b@sha256:bb"),
            ("check.namespace", "checks"),
        ]
        .iter()
        .map(|(k, v)| format!("{k}\n{v}\0"))
        .collect::<String>();
        Config::parse(&listed).unwrap()
    }

    fn pv(context: Value) -> Value {
        json!({
            "spec": {
                "claimRef": {"namespace": "apps", "name": "config"},
                "csi": {"volumeHandle": ID, "volumeAttributes": context},
            }
        })
    }

    fn identity(name: &str) -> String {
        format!(
            r#"{{"version":1,"volume":{{"name":"{name}","id":"{ID}"}},"home":{{"kind":"server","install":"local","path":"local/{ID}.git","role":"home"}},"serverMirror":null}}"#
        )
    }

    #[test]
    fn a_pv_reads_as_its_volume_and_rules() {
        let found = from_pv(
            &config(),
            &pv(json!({
                "identity": identity("app"), "exclude": "*.log\n", "attributes": "",
                "sqlite": "false", "mirrors": "", "patchRemote": "agentfs-server",
            })),
        )
        .unwrap();
        assert_eq!(found.volume_id, ID);
        assert_eq!(found.path, format!("local/{ID}.git"));
        let rules = found.rules.unwrap();
        assert_eq!(rules.exclude, b"*.log\n");
        assert!(
            String::from_utf8(rules.attributes)
                .unwrap()
                .contains("*.db -agentfs")
        );
    }

    /// A rule key missing fails safe: no rules, every request held
    /// `unsupported`. Another claim's or another volume's PV is refused.
    ///
    /// Mutation: default a missing key to empty → red.
    #[test]
    fn a_pv_without_its_rules_or_of_another_claim_is_not_used() {
        let missing = from_pv(
            &config(),
            &pv(json!({"identity": identity("app"), "exclude": "", "attributes": ""})),
        )
        .unwrap();
        assert_eq!(missing.rules, None);
        let other = from_pv(&config(), &pv(json!({"identity": identity("other")})));
        assert!(other.unwrap_err().to_string().contains("bridge.volume"));
        let mut unbound = pv(json!({"identity": identity("app")}));
        unbound["spec"]["claimRef"]["name"] = json!("else");
        assert!(
            from_pv(&config(), &unbound)
                .unwrap_err()
                .to_string()
                .contains("bridge.claim")
        );
    }
}
