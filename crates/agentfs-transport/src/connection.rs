//! The transport's rules for one remote, their one home (docs/remotes.md):
//! what an SSH remote needs (a known_hosts file, then a key with an optional
//! passphrase file or an ssh-agent socket, and no password or token), and
//! that no other remote takes the SSH keys. The recording engine's settings
//! and the tree volumes' operator settings both check each remote here.

use agentfs_contracts::replication::RemoteSpec;

use crate::remote_url::{self, Transport};

/// Why a remote's URL, credential files and keys do not fit its transport.
/// Each message names the key to change.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConnectionError {
    #[error("{key} applies only to ssh remotes, and this remote pushes to a non-ssh URL")]
    SshOnly { key: String },
    #[error("{key} must be set for an ssh remote: an absolute path")]
    SshNeeds { key: String },
    #[error(
        "{remote}.agentfsSshKey or {remote}.agentfsSshAgent must be set for an ssh remote: an \
         absolute path"
    )]
    SshNoIdentity { remote: String },
    #[error(
        "{remote}.agentfsSshKey and {remote}.agentfsSshAgent are both set; an ssh remote uses \
         one of them"
    )]
    SshKeyAndAgent { remote: String },
    #[error("{key} needs {remote}.agentfsSshKey: it is the passphrase of that key")]
    SshPassphraseWithoutKey { key: String, remote: String },
    #[error("{key}: ssh remotes authenticate with agentfsSshKey, not agentfsCredentials")]
    SshCredentials { key: String },
    #[error(
        "{key}: an ssh URL must not carry a password; ssh remotes authenticate with agentfsSshKey"
    )]
    SshPassword { key: String },
    #[error("{key}: {value:?} is not a valid ssh URL (it needs a host, and a numeric port if any)")]
    SshUrl { key: String, value: String },
    #[error("{key}: ssh remotes need agentfs built with the `ssh` cargo feature")]
    SshUnsupported { key: String },
    #[error("{key}: https remotes need agentfs built with the `https` cargo feature")]
    HttpsUnsupported { key: String },
}

/// Whether this build pushes to `https://` remotes (the `https` feature,
/// which cargo unifies across a build): without it [`check_keyed`] refuses
/// them.
pub const HTTPS: bool = cfg!(feature = "https");

/// [`check_keyed`], naming the push URL's key `remote.<name>.url`.
///
/// # Errors
///
/// As [`check_keyed`].
pub fn check(spec: &RemoteSpec) -> Result<(), ConnectionError> {
    check_keyed(spec, &format!("remote.{}.url", spec.name.as_str()))
}

/// Checks `spec`'s credential files and keys against its push URL's
/// transport; `url_key` is the key that set the push URL
/// (`remote.<name>.pushurl` or `remote.<name>.url`), which the URL's
/// messages name.
///
/// # Errors
///
/// [`ConnectionError`]: the first rule `spec` breaks, in the order the
/// variants are listed for an ssh remote, else `SshOnly`.
pub fn check_keyed(spec: &RemoteSpec, url_key: &str) -> Result<(), ConnectionError> {
    let key = |k: &str| format!("remote.{}.{k}", spec.name.as_str());
    let url = spec.push_url.as_str();
    let files = &spec.files;
    let transport = remote_url::transport(url);
    if transport != Transport::Ssh {
        for (k, set) in [
            ("agentfsSshKey", files.ssh_key.is_some()),
            ("agentfsKnownHosts", files.known_hosts.is_some()),
            ("agentfsSshAgent", files.ssh_agent.is_some()),
            (
                "agentfsSshKeyPassphrase",
                files.ssh_key_passphrase.is_some(),
            ),
        ] {
            if set {
                return Err(ConnectionError::SshOnly { key: key(k) });
            }
        }
        if transport == Transport::Https && !HTTPS {
            return Err(ConnectionError::HttpsUnsupported {
                key: url_key.to_owned(),
            });
        }
        return Ok(());
    }
    let url_key = url_key.to_owned();
    if remote_url::has_password(url) {
        return Err(ConnectionError::SshPassword { key: url_key });
    }
    if remote_url::ssh_endpoint(url).is_none() {
        return Err(ConnectionError::SshUrl {
            key: url_key,
            // No password: has_password was checked first.
            value: url.to_owned(),
        });
    }
    if files.credentials.is_some() {
        return Err(ConnectionError::SshCredentials {
            key: key("agentfsCredentials"),
        });
    }
    let section = format!("remote.{}", spec.name.as_str());
    match (files.ssh_key.is_some(), files.ssh_agent.is_some()) {
        (false, false) => return Err(ConnectionError::SshNoIdentity { remote: section }),
        (true, true) => return Err(ConnectionError::SshKeyAndAgent { remote: section }),
        _ => {}
    }
    if files.ssh_key_passphrase.is_some() && files.ssh_key.is_none() {
        return Err(ConnectionError::SshPassphraseWithoutKey {
            key: key("agentfsSshKeyPassphrase"),
            remote: section,
        });
    }
    if files.known_hosts.is_none() {
        return Err(ConnectionError::SshNeeds {
            key: key("agentfsKnownHosts"),
        });
    }
    if !cfg!(feature = "ssh") {
        return Err(ConnectionError::SshUnsupported { key: url_key });
    }
    Ok(())
}
