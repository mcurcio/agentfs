//! The transport's rules for one remote, their one home (docs/remotes.md):
//! what an SSH remote needs (a known_hosts file, then a key with an optional
//! passphrase file or an ssh-agent socket, and no password or token), and
//! that no other remote takes the SSH keys. The recording engine's settings
//! and the tree volumes' operator settings both check each remote here.

use agentfs_contracts::replication::RemoteSpec;

use crate::remote_url::{self, Transport};

/// Why a remote's URL, credential files and keys do not fit its transport.
/// Each names the key to change ([`ConnectionError::key`]) and why
/// ([`ConnectionError::reason`]); it displays as `<key>: <reason>`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{}: {}", self.key(), self.reason())]
pub enum ConnectionError {
    SshOnly {
        key: String,
    },
    SshNeeds {
        key: String,
    },
    /// Neither identity is set: `key` is the remote's `agentfsSshKey`,
    /// `agent` its `agentfsSshAgent`.
    SshNoIdentity {
        key: String,
        agent: String,
    },
    /// Both identities are set: `key` is the remote's `agentfsSshAgent`,
    /// `ssh_key` its `agentfsSshKey`.
    SshKeyAndAgent {
        key: String,
        ssh_key: String,
    },
    /// `ssh_key` is the remote's `agentfsSshKey`.
    SshPassphraseWithoutKey {
        key: String,
        ssh_key: String,
    },
    SshCredentials {
        key: String,
    },
    SshPassword {
        key: String,
    },
    SshUrl {
        key: String,
        value: String,
    },
    SshUnsupported {
        key: String,
    },
    HttpsUnsupported {
        key: String,
    },
}

impl ConnectionError {
    /// The key to change: `remote.<name>.<variable>`.
    #[must_use]
    pub fn key(&self) -> &str {
        match self {
            Self::SshOnly { key }
            | Self::SshNeeds { key }
            | Self::SshNoIdentity { key, .. }
            | Self::SshKeyAndAgent { key, .. }
            | Self::SshPassphraseWithoutKey { key, .. }
            | Self::SshCredentials { key }
            | Self::SshPassword { key }
            | Self::SshUrl { key, .. }
            | Self::SshUnsupported { key }
            | Self::HttpsUnsupported { key } => key,
        }
    }

    /// Why [`Self::key`] is refused, without the key itself.
    #[must_use]
    pub fn reason(&self) -> String {
        match self {
            Self::SshOnly { .. } => {
                "applies only to ssh remotes, and this remote pushes to a non-ssh URL".to_owned()
            }
            Self::SshNeeds { .. } => "must be set for an ssh remote: an absolute path".to_owned(),
            Self::SshNoIdentity { agent, .. } => {
                format!("must be set for an ssh remote, or else {agent}: an absolute path")
            }
            Self::SshKeyAndAgent { ssh_key, .. } => {
                format!("is set as well as {ssh_key}; an ssh remote uses one of them")
            }
            Self::SshPassphraseWithoutKey { ssh_key, .. } => {
                format!("needs {ssh_key}: it is the passphrase of that key")
            }
            Self::SshCredentials { .. } => {
                "ssh remotes authenticate with agentfsSshKey, not agentfsCredentials".to_owned()
            }
            Self::SshPassword { .. } => {
                "an ssh URL must not carry a password; ssh remotes authenticate with agentfsSshKey"
                    .to_owned()
            }
            Self::SshUrl { value, .. } => format!(
                "{value:?} is not a valid ssh URL (it needs a host, and a numeric port if any)"
            ),
            Self::SshUnsupported { .. } => {
                "ssh remotes need agentfs built with the `ssh` cargo feature".to_owned()
            }
            Self::HttpsUnsupported { .. } => {
                "https remotes need agentfs built with the `https` cargo feature".to_owned()
            }
        }
    }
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

/// [`check_rules`], then the recording engine's build: an `https` remote
/// needs the `https` feature and an ssh remote the `ssh` feature; `url_key`
/// is the key that set the push URL (`remote.<name>.pushurl` or
/// `remote.<name>.url`), which the URL's messages name.
///
/// # Errors
///
/// [`check_rules`]'s, then `HttpsUnsupported` or `SshUnsupported`.
pub fn check_keyed(spec: &RemoteSpec, url_key: &str) -> Result<(), ConnectionError> {
    check_rules(spec, url_key)?;
    match remote_url::transport(&spec.push_url) {
        Transport::Https if !HTTPS => Err(ConnectionError::HttpsUnsupported {
            key: url_key.to_owned(),
        }),
        Transport::Ssh if !cfg!(feature = "ssh") => Err(ConnectionError::SshUnsupported {
            key: url_key.to_owned(),
        }),
        _ => Ok(()),
    }
}

/// Checks `spec`'s credential files and keys against its push URL's
/// transport, whatever this build's features: the rules the `git` program
/// ([`crate::program::check`]) and the recording engine share. `url_key`
/// is as [`check_keyed`]'s.
///
/// # Errors
///
/// [`ConnectionError`]: the first rule `spec` breaks, in the order the
/// variants are listed for an ssh remote, else `SshOnly`.
pub fn check_rules(spec: &RemoteSpec, url_key: &str) -> Result<(), ConnectionError> {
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
    match (files.ssh_key.is_some(), files.ssh_agent.is_some()) {
        (false, false) => {
            return Err(ConnectionError::SshNoIdentity {
                key: key("agentfsSshKey"),
                agent: key("agentfsSshAgent"),
            });
        }
        (true, true) => {
            return Err(ConnectionError::SshKeyAndAgent {
                key: key("agentfsSshAgent"),
                ssh_key: key("agentfsSshKey"),
            });
        }
        _ => {}
    }
    if files.ssh_key_passphrase.is_some() && files.ssh_key.is_none() {
        return Err(ConnectionError::SshPassphraseWithoutKey {
            key: key("agentfsSshKeyPassphrase"),
            ssh_key: key("agentfsSshKey"),
        });
    }
    if files.known_hosts.is_none() {
        return Err(ConnectionError::SshNeeds {
            key: key("agentfsKnownHosts"),
        });
    }
    Ok(())
}
