//! Authenticating to one remote over libgit2: the recording engine's pushes
//! and patch-queue fetches. Tree volumes reach remotes through the `git`
//! program (`agentfs_transport::program`).
//!
//! HTTP(S) remotes authenticate through libgit2's credentials callback,
//! which gives one username and password (token) per connection from
//! `agentfsCredentials`, for the remote URL's host only.
//!
//! SSH remotes never go through libgit2's callbacks: agentfs's own SSH
//! transport (`remote::ssh`, the `ssh` feature) checks the host key against
//! `agentfsKnownHosts` before any authentication and then offers only the
//! key from `agentfsSshKey` (decrypted with `agentfsSshKeyPassphrase`) or
//! the identities of the ssh-agent at `agentfsSshAgent`. It finds the remote's [`SshRemote`] and the
//! connection's [`AuthState`] through [`RemoteAuth::ssh_scope`], held
//! around each libgit2 call that may connect.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use git2::{Cred, CredentialType, Error as GitError, ErrorClass, ErrorCode, RemoteCallbacks};

use agentfs_contracts::replication::RemoteSpec;

use agentfs_transport::credentials::{
    Credential, CredentialFile, PassphraseFile, SshKey, SshKeyFile,
};
use agentfs_transport::known_hosts::{self, HostCertificate, KnownHostsFile};
use agentfs_transport::remote_url::{Endpoint, ssh_endpoint};

/// What one connection's authentication saw, read once libgit2 returns.
/// Shared with the SSH transport, which may run on another thread.
#[derive(Debug, Default)]
pub struct AuthState {
    /// The credential or key was refused, or none could be read.
    auth_failed: AtomicBool,
    /// Why the SSH host key was refused, if it was: libgit2 replaces the
    /// transport's message with its own.
    host_key_failure: Mutex<Option<String>>,
}

impl AuthState {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn auth_failed(&self) -> bool {
        self.auth_failed.load(Ordering::SeqCst)
    }

    pub fn fail_auth(&self) {
        self.auth_failed.store(true, Ordering::SeqCst);
    }

    pub fn host_key_failure(&self) -> Option<String> {
        self.host_key_failure
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    // Only the SSH transport refuses host keys.
    #[cfg_attr(not(feature = "ssh"), allow(dead_code))]
    pub(crate) fn refuse_host(&self, why: String) {
        *self
            .host_key_failure
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(why);
    }
}

/// One SSH remote's key and known hosts, bound to its push URL's host and
/// port. Read by the SSH transport (`ssh` feature).
#[cfg_attr(not(feature = "ssh"), allow(dead_code))]
pub struct SshRemote {
    name: String,
    endpoint: Endpoint,
    key: Option<SshKeyFile>,
    passphrase: Option<PassphraseFile>,
    agent: Option<std::path::PathBuf>,
    /// The last key decoded, reused while the key and passphrase files
    /// hold the same content (decryption is deliberately slow).
    #[cfg(feature = "ssh")]
    decoded: Mutex<Option<(SshKey, Arc<russh::keys::PrivateKey>)>>,
    known_hosts: Option<KnownHostsFile>,
}

#[cfg_attr(not(feature = "ssh"), allow(dead_code))]
impl SshRemote {
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The push URL's host and port.
    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// The `agentfsSshKey` file, if set.
    pub fn key_path(&self) -> Option<&std::path::Path> {
        self.key.as_ref().map(SshKeyFile::path)
    }

    /// The private key for a connection to `url`, from the remote's own
    /// file, for its own host and port only. The error names the file.
    pub(crate) fn key(&self, url: &str) -> Result<SshKey, String> {
        let name = &self.name;
        let Some(file) = &self.key else {
            return Err(format!(
                "{url} needs a key and remote.{name}.agentfsSshKey is not set"
            ));
        };
        file.key_for(url, self.passphrase.as_ref())
            .map_err(|e| format!("{}: {e}", file.path().display()))
    }

    /// The `agentfsSshAgent` socket, if set: authenticate with its
    /// identities instead of a key file.
    pub fn agent(&self) -> Option<&std::path::Path> {
        self.agent.as_deref()
    }

    /// The `agentfsSshKeyPassphrase` file, if set.
    pub fn passphrase_path(&self) -> Option<&std::path::Path> {
        self.passphrase.as_ref().map(PassphraseFile::path)
    }

    /// The decoded private key for a connection to `url`
    /// ([`SshRemote::key`], decrypted with its passphrase). The error names
    /// the files; a wrong passphrase says "cannot decrypt".
    #[cfg(feature = "ssh")]
    pub(crate) fn private_key(&self, url: &str) -> Result<Arc<russh::keys::PrivateKey>, String> {
        let key = self.key(url)?;
        let mut decoded = self.decoded.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((cached, private)) = decoded.as_ref()
            && *cached == key
        {
            return Ok(Arc::clone(private));
        }
        let key_path = self
            .key_path()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        let private = match &key.passphrase {
            Some(passphrase) => {
                russh::keys::decode_secret_key(&key.text, Some(passphrase.expose())).map_err(
                    |e| {
                        format!(
                            "cannot decrypt {key_path} with {}: {e} (is it the key's \
                             passphrase?)",
                            self.passphrase_path()
                                .map(|p| p.display().to_string())
                                .unwrap_or_default()
                        )
                    },
                )?
            }
            None => russh::keys::decode_secret_key(&key.text, None)
                .map_err(|e| format!("{key_path}: the SSH key cannot be decoded: {e}"))?,
        };
        let private = Arc::new(private);
        *decoded = Some((key, Arc::clone(&private)));
        Ok(private)
    }

    /// The key types `agentfsKnownHosts` lists for the remote's host and
    /// port, in file order, so that the transport asks for those first, as
    /// OpenSSH does. Empty if the file cannot be read; the host key check
    /// then says why.
    pub(crate) fn known_key_types(&self) -> Vec<String> {
        let Some(file) = &self.known_hosts else {
            return Vec::new();
        };
        file.load()
            .map(|hosts| hosts.key_types(&self.endpoint.host, self.endpoint.port))
            .unwrap_or_default()
    }

    /// Whether the SSH server's host key is trusted: the
    /// host connected to must be the push URL's, and its raw key must be
    /// listed for that host and port in `agentfsKnownHosts`. The error says
    /// which file, name, key type and SHA256 fingerprint, and how to fix
    /// it.
    pub(crate) fn check_host_key(
        &self,
        hostname: &str,
        raw: Option<&[u8]>,
        sha256: Option<&[u8; 32]>,
    ) -> Result<(), String> {
        let name = &self.name;
        let endpoint = &self.endpoint;
        let lookup = known_hosts::lookup_name(&endpoint.host, endpoint.port);
        let Some(file) = &self.known_hosts else {
            return Err(format!(
                "host key of {lookup} not checked: remote.{name}.agentfsKnownHosts is not set"
            ));
        };
        self.check_hostname(hostname)?;
        let Some(raw) = raw else {
            return Err(format!(
                "the SSH server at {lookup} presented no host key that could be checked"
            ));
        };
        let key_type = known_hosts::key_type(raw).unwrap_or("unknown-type");
        let fingerprint = sha256.map_or_else(
            || "(no SHA256 fingerprint)".to_owned(),
            |h| format!("SHA256:{}", STANDARD_NO_PAD.encode(h)),
        );
        file.check(&endpoint.host, endpoint.port, raw).map_err(|e| {
            let port = endpoint
                .port
                .map(|p| format!(" -p {p}"))
                .unwrap_or_default();
            format!(
                "{key_type} host key {fingerprint} of {lookup} refused by {}: {e}; once the \
                 fingerprint is confirmed out of band, list the server's keys with \
                 `ssh-keyscan{port} {}`",
                file.path().display(),
                endpoint.host
            )
        })
    }

    /// Whether `agentfsKnownHosts` has a `@cert-authority` line for the
    /// remote's host and port, so that the transport asks for host
    /// certificates. False if the file cannot be read.
    pub(crate) fn has_cert_authority(&self) -> bool {
        let Some(file) = &self.known_hosts else {
            return false;
        };
        file.load()
            .map(|hosts| {
                !hosts
                    .cert_authorities(&self.endpoint.host, self.endpoint.port)
                    .is_empty()
            })
            .unwrap_or(false)
    }

    /// Whether the SSH server's host certificate is trusted at Unix time
    /// `now` ([`KnownHosts::check_certificate`]): as for
    /// [`SshRemote::check_host_key`], the host connected to must be the
    /// push URL's. The error says which file, CA and certified key, and
    /// how to inspect the certificate.
    ///
    /// [`KnownHosts::check_certificate`]: agentfs_transport::known_hosts::KnownHosts::check_certificate
    pub(crate) fn check_host_certificate(
        &self,
        hostname: &str,
        cert: &HostCertificate,
        now: u64,
    ) -> Result<(), String> {
        let name = &self.name;
        let endpoint = &self.endpoint;
        let lookup = known_hosts::lookup_name(&endpoint.host, endpoint.port);
        let Some(file) = &self.known_hosts else {
            return Err(format!(
                "host certificate of {lookup} not checked: remote.{name}.agentfsKnownHosts is \
                 not set"
            ));
        };
        self.check_hostname(hostname)?;
        file.check_certificate(&endpoint.host, endpoint.port, cert, now)
            .map_err(|e| {
                format!(
                    "{} host certificate of {lookup} (host key {}) refused by {}: {e}",
                    cert.key_type,
                    known_hosts::fingerprint(&cert.key),
                    file.path().display(),
                )
            })
    }

    /// The host connected to must be the push URL's.
    fn check_hostname(&self, hostname: &str) -> Result<(), String> {
        let connected = hostname
            .strip_prefix('[')
            .and_then(|h| h.strip_suffix(']'))
            .unwrap_or(hostname)
            .to_ascii_lowercase();
        if connected != self.endpoint.host {
            return Err(format!(
                "connected to host {hostname:?}, not {:?} from the push URL; its host key is \
                 not trusted",
                self.endpoint.host
            ));
        }
        Ok(())
    }
}

/// While alive, libgit2 connections made on this thread to an SSH URL use
/// this remote's key and known hosts and report into its [`AuthState`]
/// (see [`RemoteAuth::ssh_scope`]).
#[must_use = "the scope ends when dropped"]
pub struct SshScope {
    #[cfg(feature = "ssh")]
    _scope: Option<crate::remote::ssh::Scope>,
}

/// One remote's credentials, SSH key and known hosts, bound to its push
/// URL's host.
pub struct RemoteAuth {
    name: String,
    credentials: Option<CredentialFile>,
    /// For ssh remotes only.
    ssh: Option<Arc<SshRemote>>,
}

impl RemoteAuth {
    pub fn new(spec: &RemoteSpec) -> Self {
        let url = spec.push_url.as_str();
        let files = &spec.files;
        Self {
            name: spec.name.as_str().to_owned(),
            credentials: files
                .credentials
                .as_ref()
                .map(|path| CredentialFile::new(path, url)),
            ssh: ssh_endpoint(url).map(|endpoint| {
                Arc::new(SshRemote {
                    name: spec.name.as_str().to_owned(),
                    endpoint,
                    key: files
                        .ssh_key
                        .as_ref()
                        .map(|path| SshKeyFile::new(path, url)),
                    passphrase: files
                        .ssh_key_passphrase
                        .as_ref()
                        .map(|path| PassphraseFile::new(path, url)),
                    agent: files.ssh_agent.clone(),
                    #[cfg(feature = "ssh")]
                    decoded: Mutex::new(None),
                    known_hosts: files.known_hosts.as_ref().map(KnownHostsFile::new),
                })
            }),
        }
    }

    /// The push URL's host and port, if it is an ssh remote.
    pub fn ssh(&self) -> Option<&Endpoint> {
        self.ssh.as_deref().map(SshRemote::endpoint)
    }

    /// The remote's SSH side, if it is an ssh remote.
    pub fn ssh_remote(&self) -> Option<&Arc<SshRemote>> {
        self.ssh.as_ref()
    }

    /// Hands this remote's SSH side and `state` to the SSH transport for
    /// libgit2 calls made on this thread until the scope is dropped.
    /// Without it, or for a remote that is not an ssh remote, the transport
    /// refuses every connection.
    pub fn ssh_scope(&self, state: &Arc<AuthState>) -> SshScope {
        #[cfg(feature = "ssh")]
        {
            SshScope {
                _scope: self.ssh.as_ref().map(|remote| {
                    crate::remote::ssh::Scope::enter(Arc::clone(remote), Arc::clone(state))
                }),
            }
        }
        #[cfg(not(feature = "ssh"))]
        {
            let _ = state;
            SshScope {}
        }
    }

    /// The credentials callback of one connection, reporting into `state`.
    pub fn callbacks<'a>(&'a self, state: &'a AuthState) -> RemoteCallbacks<'a> {
        let mut callbacks = RemoteCallbacks::new();
        let calls = Cell::new(0);
        callbacks.credentials(move |url, username, allowed| {
            let result = self
                .answer(url, username, allowed, &calls)
                .and_then(|c| {
                    Cred::userpass_plaintext(&c.username, &c.password)
                        .map_err(|e| e.message().to_owned())
                })
                .map_err(|message| GitError::new(ErrorCode::Auth, ErrorClass::Callback, message));
            if result.is_err() {
                state.fail_auth();
            }
            result
        });
        callbacks
    }

    /// The credentials callback's decision: one username and
    /// password (token) per connection, from the remote's own file, for its
    /// own host only. SSH remotes never get one: their transport is
    /// agentfs's own.
    pub fn answer(
        &self,
        url: &str,
        username: Option<&str>,
        allowed: CredentialType,
        calls: &Cell<u32>,
    ) -> Result<Credential, String> {
        let name = &self.name;
        if self.ssh.is_some() {
            return Err(format!(
                "{url} asked libgit2 for credentials; ssh remotes authenticate only in \
                 agentfs's SSH transport, with remote.{name}.agentfsSshKey or agentfsSshAgent"
            ));
        }
        calls.set(calls.get() + 1);
        if calls.get() > 1 {
            return Err(format!("{url} rejected the credentials for remote {name}"));
        }
        let Some(file) = &self.credentials else {
            return Err(format!(
                "{url} asks for credentials and remote.{name}.agentfsCredentials is not set"
            ));
        };
        if !allowed.contains(CredentialType::USER_PASS_PLAINTEXT) {
            return Err(format!(
                "{url} asks for {allowed:?}; only username and password (token) \
                 credentials are supported"
            ));
        }
        file.credential_for(url, username)
            .map_err(|e| e.to_string())
    }

    /// [`SshRemote::check_host_key`] for an ssh remote.
    #[cfg(test)]
    pub(crate) fn check_host_key(
        &self,
        hostname: &str,
        raw: Option<&[u8]>,
        sha256: Option<&[u8; 32]>,
    ) -> Result<(), String> {
        match &self.ssh {
            Some(remote) => remote.check_host_key(hostname, raw, sha256),
            None => Err(format!("remote {} is not an ssh remote", self.name)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use agentfs_contracts::name::RemoteName;
    use agentfs_contracts::replication::CredentialFiles;

    use super::*;

    fn ssh_string(out: &mut Vec<u8>, data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(data);
    }

    /// An Ed25519 public key blob whose key bytes are all `seed`.
    fn ed25519(seed: u8) -> Vec<u8> {
        let mut blob = Vec::new();
        ssh_string(&mut blob, b"ssh-ed25519");
        ssh_string(&mut blob, &[seed; 32]);
        blob
    }

    /// An ECDSA P-256 public key blob whose point bytes are all `seed`.
    fn ecdsa(seed: u8) -> Vec<u8> {
        let mut blob = Vec::new();
        ssh_string(&mut blob, b"ecdsa-sha2-nistp256");
        ssh_string(&mut blob, b"nistp256");
        let mut point = vec![4u8];
        point.extend([seed; 64]);
        ssh_string(&mut blob, &point);
        blob
    }

    /// A known_hosts line for `hosts` with the key `blob`.
    fn line(hosts: &str, blob: &[u8]) -> String {
        format!(
            "{hosts} {} {} comment",
            known_hosts::key_type(blob).unwrap(),
            base64::engine::general_purpose::STANDARD.encode(blob)
        )
    }

    /// The remote `origin` at `url`, with no files.
    fn spec(url: &str) -> RemoteSpec {
        RemoteSpec {
            name: RemoteName::parse("origin").unwrap(),
            push_url: url.into(),
            published: None,
            branch: None,
            push_interval: None,
            max_blob: None,
            max_push: None,
            files: CredentialFiles::default(),
            proxy: None,
        }
    }

    #[test]
    fn credentials_callback_without_a_file_is_an_auth_error() {
        let auth = RemoteAuth::new(&spec("/srv/r.git"));
        let calls = Cell::new(0);
        let err = auth
            .answer(
                "https://h/r",
                None,
                CredentialType::USER_PASS_PLAINTEXT,
                &calls,
            )
            .unwrap_err();
        assert!(err.contains("agentfsCredentials is not set"), "{err}");
    }

    #[test]
    fn credentials_callback_gives_one_credential_per_connection() {
        let dir = tempfile::tempdir().unwrap();
        let cred = dir.path().join("token");
        fs::write(&cred, "tok\n").unwrap();
        let url = "https://git.example/o/r.git";
        let mut remote = spec(url);
        remote.files.credentials = Some(cred);
        let auth = RemoteAuth::new(&remote);
        let calls = Cell::new(0);
        assert_eq!(
            auth.answer(url, None, CredentialType::USER_PASS_PLAINTEXT, &calls),
            Ok(Credential {
                username: agentfs_transport::credentials::DEFAULT_USERNAME.into(),
                password: "tok".into()
            })
        );
        let again = auth
            .answer(url, None, CredentialType::USER_PASS_PLAINTEXT, &calls)
            .unwrap_err();
        assert!(again.contains("rejected the credentials"), "{again}");
        // Never for another host, never an SSH key, and a user name alone
        // is not answered for a non-ssh remote.
        let calls = Cell::new(0);
        assert!(
            auth.answer(
                "https://evil.example/o/r.git",
                None,
                CredentialType::USER_PASS_PLAINTEXT,
                &calls
            )
            .is_err()
        );
        for allowed in [
            CredentialType::SSH_KEY,
            CredentialType::SSH_MEMORY | CredentialType::SSH_KEY,
            CredentialType::USERNAME,
        ] {
            let calls = Cell::new(0);
            assert!(
                auth.answer(url, None, allowed, &calls).is_err(),
                "{allowed:?}"
            );
        }
    }

    /// An unencrypted OpenSSH private key file; only its header and cipher
    /// name are parsed by these tests (the transport decodes the rest).
    fn openssh_key() -> String {
        let mut body = b"openssh-key-v1\0".to_vec();
        for field in [&b"none"[..], b"none", b""] {
            body.extend_from_slice(&(field.len() as u32).to_be_bytes());
            body.extend_from_slice(field);
        }
        body.extend_from_slice(&[0u8; 64]);
        format!(
            "-----BEGIN OPENSSH PRIVATE KEY-----\n{}\n-----END OPENSSH PRIVATE KEY-----\n",
            base64::engine::general_purpose::STANDARD.encode(&body)
        )
    }

    const SSH_URL: &str = "ssh://git@git.example:2222/o/r.git";

    /// The ssh remote `origin` with a key and a known_hosts file listing
    /// `known` for `[git.example]:2222`, in `dir`. Runs without the `ssh`
    /// feature.
    fn ssh_spec(dir: &std::path::Path, known: &[u8]) -> (RemoteSpec, PathBuf, PathBuf) {
        let key = dir.join("id");
        fs::write(&key, openssh_key()).unwrap();
        let kh = dir.join("known_hosts");
        fs::write(&kh, line("[git.example]:2222", known)).unwrap();
        let mut remote = spec(SSH_URL);
        remote.files.ssh_key = Some(key.clone());
        remote.files.known_hosts = Some(kh.clone());
        (remote, key, kh)
    }

    #[test]
    fn ssh_remotes_get_only_their_own_key() {
        let dir = tempfile::tempdir().unwrap();
        let (remote, _key, _kh) = ssh_spec(dir.path(), &ed25519(1));
        let auth = RemoteAuth::new(&remote);
        // libgit2's credentials callback never serves an ssh remote: its
        // transport is agentfs's own.
        for allowed in [
            CredentialType::USERNAME,
            CredentialType::SSH_KEY | CredentialType::SSH_MEMORY,
            CredentialType::USER_PASS_PLAINTEXT,
        ] {
            let err = auth
                .answer(SSH_URL, None, allowed, &Cell::new(0))
                .unwrap_err();
            assert!(err.contains("agentfs's SSH transport"), "{err}");
        }
        let ssh = auth.ssh_remote().unwrap();
        assert_eq!(ssh.key(SSH_URL).unwrap().text, openssh_key());
        // Never for another host or port.
        for url in [
            "ssh://git@evil.example:2222/o/r.git",
            "ssh://git@git.example/o/r.git",
        ] {
            let err = ssh.key(url).unwrap_err();
            assert!(err.contains("bound to host"), "{err}");
        }
    }

    #[test]
    fn ssh_key_problems_are_auth_errors() {
        let dir = tempfile::tempdir().unwrap();
        let (mut remote, key, _kh) = ssh_spec(dir.path(), &ed25519(1));
        fs::write(&key, "ssh-ed25519 AAAA me@host\n").unwrap();
        let auth = RemoteAuth::new(&remote);
        let ssh = auth.ssh_remote().unwrap();
        let err = ssh.key(SSH_URL).unwrap_err();
        assert!(err.contains("no private key"), "{err}");
        assert!(err.contains(&key.display().to_string()), "{err}");
        fs::remove_file(&key).unwrap();
        assert!(
            ssh.key(SSH_URL)
                .unwrap_err()
                .contains("reading credentials")
        );
        remote.files.ssh_key = None;
        let auth = RemoteAuth::new(&remote);
        let err = auth.ssh_remote().unwrap().key(SSH_URL).unwrap_err();
        assert!(err.contains("agentfsSshKey is not set"), "{err}");
    }

    #[test]
    fn host_key_verdicts() {
        let dir = tempfile::tempdir().unwrap();
        let trusted = ed25519(1);
        let (remote, _key, kh) = ssh_spec(dir.path(), &trusted);
        let auth = RemoteAuth::new(&remote);
        let hash = [7u8; 32];
        let fingerprint = format!("SHA256:{}", STANDARD_NO_PAD.encode(hash));
        auth.check_host_key("git.example", Some(&trusted), Some(&hash))
            .unwrap();
        auth.check_host_key("GIT.example", Some(&trusted), None)
            .unwrap();
        let refused = |hostname: &str, raw: Option<&[u8]>| {
            auth.check_host_key(hostname, raw, Some(&hash)).unwrap_err()
        };
        let common = |err: &str, key_type: &str| {
            for part in [
                &kh.display().to_string(),
                "[git.example]:2222",
                key_type,
                &fingerprint,
                "ssh-keyscan -p 2222 git.example",
            ] {
                assert!(err.contains(part), "{part:?} missing from {err}");
            }
        };
        // A changed key of the same type.
        let err = refused("git.example", Some(&ed25519(2)));
        common(&err, "ssh-ed25519");
        assert!(err.contains("does not match"), "{err}");
        // A key type known_hosts does not list.
        let err = refused("git.example", Some(&ecdsa(1)));
        common(&err, "ecdsa-sha2-nistp256");
        assert!(err.contains("lists only ssh-ed25519"), "{err}");
        // Revoked.
        let mut text = fs::read_to_string(&kh).unwrap();
        text.push_str(&format!("\n@revoked {}\n", line("*", &trusted)));
        fs::write(&kh, text).unwrap();
        let err = refused("git.example", Some(&trusted));
        common(&err, "ssh-ed25519");
        assert!(err.contains("@revoked"), "{err}");
        // Unknown: the file names another host.
        fs::write(&kh, line("[otherhost]:2222", &trusted)).unwrap();
        let err = refused("git.example", Some(&trusted));
        common(&err, "ssh-ed25519");
        assert!(err.contains("unknown"), "{err}");
        // Unreadable.
        fs::remove_file(&kh).unwrap();
        let err = refused("git.example", Some(&trusted));
        assert!(err.contains("reading known_hosts"), "{err}");
        assert!(err.contains(&kh.display().to_string()), "{err}");
        // Another host than the push URL's, and no raw key.
        let err = refused("evil.example", Some(&trusted));
        assert!(err.contains("not \"git.example\""), "{err}");
        let err = refused("git.example", None);
        assert!(err.contains("no host key"), "{err}");
    }

    #[test]
    fn host_key_check_needs_an_ssh_remote() {
        let auth = RemoteAuth::new(&spec("/srv/r.git"));
        assert!(auth.ssh().is_none());
        assert!(auth.check_host_key("h", Some(&ed25519(1)), None).is_err());
    }
}
