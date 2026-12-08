//! The chart's git server as a home (docs/csi.md "Remote-backed volumes",
//! docs/helm.md "The git server"): every name on it, built here only, and
//! the two sides of its admin request.
//!
//! On the chart's server each remote-backed volume has a repository of its
//! own, `<install>/<volume>.git`, and a login of its own that reaches only
//! that repository. `<install>` is the install login's username: one agentfs
//! CSI install, unique on the server, so two installs never share a name
//! there. [`ServerRepository`] builds every name: the repository's path,
//! its login file, its URL and its Kubernetes Secret. The refs inside are
//! the volume's prefix, as on any remote ([`agentfs_contracts::replication::Prefix`]).
//!
//! A volume's login is derived, never stored in clear: its password is
//! HMAC-SHA256 of the server's key over `<install>/<volume>/<volumeId>/<generation>`
//! ([`LoginKey`]), so a retried or concurrent create gets the same login and
//! the install's Secret is created once. nginx checks a volume login against
//! its file, one `{SSHA}` line ([`htpasswd_line`]). The admin service
//! (`crate::server_admin`) answers [`EnsureRequest`] with an
//! [`EnsureResult`]; CreateVolume asks through [`AdminClient`], over HTTPS
//! with the server's CA read at each request.

use std::fmt;
use std::path::{Path, PathBuf};

use agentfs_contracts::name::VolumeName;
use agentfs_contracts::volume::VolumeId;
use base64::Engine as _;
use hmac::{KeyInit as _, Mac as _};
use serde::{Deserialize, Serialize};
use sha1::Digest as _;

/// The reserved remote name of the chart's git server: `homeRemote:
/// agentfs-server` makes a server-homed class. No profile may name a remote
/// so.
pub const SERVER_REMOTE: &str = "agentfs-server";

/// The prefix of each volume's Secret, `agentfs-home-<pv>`, in the
/// driver's namespace.
pub const SECRET_PREFIX: &str = "agentfs-home-";

/// The Secret, in the driver's namespace, that holds the install login
/// (`username`, `password`): csi-provisioner hands it to CreateVolume and
/// DeleteVolume.
pub const INSTALL_SECRET: &str = "agentfs-git-server-install";

/// The ConfigMap the setup publishes the default certificate's CA in
/// (`ca.crt`).
pub const CA_CONFIGMAP: &str = "agentfs-git-server-ca";

/// The annotation on a volume's Secret naming its repository,
/// `<install>/<volume>`.
pub const REPOSITORY_ANNOTATION: &str = "agentfs.mcurcio.github.io/repository";

/// The admin request's path, on the server's URL.
pub const ENSURE_PATH: &str = "/admin/v1/ensure";

/// Why a name on the server is refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NameError {
    #[error(
        "install name {0:?} is not a DNS label (lowercase letters, digits and `-`, at most 63 \
         bytes, a letter or digit at each end)"
    )]
    Install(String),
    #[error("volume name {0:?}: {1}")]
    Volume(String, String),
    #[error("{0:?} is not a repository's login name (<install>/<volume>)")]
    Username(String),
    #[error(
        "volume name {0:?} is {1} bytes, and a volume on the chart's git server is at most \
         {MAX_SERVER_VOLUME}: name the claim or its namespace shorter"
    )]
    TooLong(String, usize),
}

/// The longest volume name on the chart's git server, in bytes: its
/// longest file name, the repository's temporary `.<volume>.creating`,
/// then fits the 255 bytes of a file name.
pub const MAX_SERVER_VOLUME: usize = 245;

/// An install's name on the server: its install login's username. A DNS
/// label, so it is one path component.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InstallId(String);

impl InstallId {
    /// # Errors
    ///
    /// [`NameError::Install`] for anything but a DNS label.
    pub fn parse(text: &str) -> Result<Self, NameError> {
        let bytes = text.as_bytes();
        let ok = !bytes.is_empty()
            && bytes.len() <= 63
            && bytes
                .iter()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
            && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
            && bytes.last().is_some_and(u8::is_ascii_alphanumeric);
        if ok {
            Ok(Self(text.to_owned()))
        } else {
            Err(NameError::Install(text.to_owned()))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for InstallId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One volume's repository on the chart's server: every name of it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ServerRepository {
    install: InstallId,
    volume: VolumeName,
}

impl ServerRepository {
    /// Both names parsed: the install as [`InstallId`], the volume by
    /// [`VolumeName`]'s grammar, so neither can be `..` or hold a `/`.
    ///
    /// # Errors
    ///
    /// [`NameError`].
    pub fn parse(install: &str, volume: &str) -> Result<Self, NameError> {
        Self::new(
            InstallId::parse(install)?,
            VolumeName::parse(volume)
                .map_err(|e| NameError::Volume(volume.to_owned(), e.to_string()))?,
        )
    }

    /// The repository of `volume` under `install`.
    ///
    /// # Errors
    ///
    /// [`NameError::TooLong`] for a volume name over [`MAX_SERVER_VOLUME`]
    /// bytes.
    pub fn new(install: InstallId, volume: VolumeName) -> Result<Self, NameError> {
        let len = volume.as_str().len();
        if len > MAX_SERVER_VOLUME {
            return Err(NameError::TooLong(volume.as_str().to_owned(), len));
        }
        Ok(Self { install, volume })
    }

    /// The install it is under.
    pub fn install(&self) -> &InstallId {
        &self.install
    }

    /// The volume it holds.
    pub fn volume(&self) -> &VolumeName {
        &self.volume
    }

    /// The repository's path under the server's repositories
    /// (`GIT_PROJECT_ROOT`): `<install>/<volume>.git`.
    pub fn path(&self) -> PathBuf {
        Path::new(self.install.as_str()).join(format!("{}.git", self.volume.as_str()))
    }

    /// Its login file under the server's logins: `<install>/<volume>`.
    pub fn login_file(&self) -> PathBuf {
        Path::new(self.install.as_str()).join(self.volume.as_str())
    }

    /// Its URL on the server at `server` (`https://host:port`):
    /// `<server>/git/<install>/<volume>.git`.
    pub fn url(&self, server: &str) -> String {
        format!(
            "{}/git/{}/{}.git",
            server.trim_end_matches('/'),
            self.install,
            self.volume.as_str()
        )
    }

    /// Its login's username: `<install>/<volume>`.
    pub fn username(&self) -> String {
        format!("{}/{}", self.install, self.volume.as_str())
    }

    /// The repository a login's username names.
    ///
    /// # Errors
    ///
    /// [`NameError`].
    pub fn from_username(username: &str) -> Result<Self, NameError> {
        let (install, volume) = username
            .split_once('/')
            .ok_or_else(|| NameError::Username(username.to_owned()))?;
        Self::parse(install, volume)
    }
}

impl fmt::Display for ServerRepository {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.username())
    }
}

/// A remote-backed volume's Secret: `agentfs-home-<pv>`. The chart's
/// node-publish template (`agentfs-home-${pv.name}`) and the admission
/// rules are tested against it.
pub fn secret_name(pv: &str) -> String {
    format!("{SECRET_PREFIX}{pv}")
}

/// A login: basic auth's username and password.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Login {
    pub username: String,
    pub password: String,
}

impl fmt::Debug for Login {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Login")
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .finish()
    }
}

impl Login {
    /// The login as an agentfs credentials file: `username=` and
    /// `password=` lines (`agentfsCredentials`).
    pub fn credentials_file(&self) -> String {
        format!("username={}\npassword={}\n", self.username, self.password)
    }

    /// A login from a CSI call's secrets (`username`, `password`); none
    /// when either is missing or empty.
    pub fn from_secrets(secrets: &std::collections::HashMap<String, String>) -> Option<Self> {
        let get = |key: &str| secrets.get(key).filter(|v| !v.is_empty()).cloned();
        Some(Self {
            username: get("username")?,
            password: get("password")?,
        })
    }
}

/// The server's key: 32 random bytes on its claim, readable by the admin
/// service and the setup alone. Every login is derived from it.
pub struct LoginKey([u8; 32]);

impl LoginKey {
    /// Its length on disk.
    pub const LEN: usize = 32;

    /// A key from its bytes on disk.
    ///
    /// # Errors
    ///
    /// When `bytes` is not [`LoginKey::LEN`] long.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        let key: [u8; 32] = bytes.try_into().map_err(|_| {
            format!(
                "the server's key is {} bytes, not {}",
                bytes.len(),
                Self::LEN
            )
        })?;
        Ok(Self(key))
    }

    /// A fresh random key.
    ///
    /// # Errors
    ///
    /// When the system's random source fails.
    pub fn generate() -> Result<Self, String> {
        let mut key = [0u8; 32];
        getrandom::fill(&mut key).map_err(|e| format!("random bytes: {e}"))?;
        Ok(Self(key))
    }

    pub fn bytes(&self) -> &[u8; 32] {
        &self.0
    }

    fn mac(&self) -> hmac::Hmac<sha2::Sha256> {
        <hmac::Hmac<sha2::Sha256>>::new_from_slice(&self.0).expect("HMAC takes a key of any length")
    }

    fn derive(&self, input: &str) -> String {
        let mut mac = self.mac();
        mac.update(input.as_bytes());
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
    }

    /// The login of `repo`, whose volume id is `id`, at `generation`: its
    /// password is HMAC-SHA256 over [`volume_login_input`], 256 bits in
    /// base64url.
    pub fn volume_login(&self, repo: &ServerRepository, id: VolumeId, generation: u64) -> Login {
        Login {
            username: repo.username(),
            password: self.derive(&volume_login_input(repo, id, generation)),
        }
    }

    /// The install login of `install` at `generation`.
    pub fn install_login(&self, install: &InstallId, generation: u64) -> Login {
        Login {
            username: install.as_str().to_owned(),
            password: self.derive(&install_login_input(install, generation)),
        }
    }

    /// Whether `password` is the install login of `install` at
    /// `generation`, compared in constant time.
    pub fn verify_install(&self, install: &InstallId, generation: u64, password: &str) -> bool {
        let Ok(given) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(password) else {
            return false;
        };
        let mut mac = self.mac();
        mac.update(install_login_input(install, generation).as_bytes());
        mac.verify_slice(&given).is_ok()
    }
}

/// What a volume login's password is derived over:
/// `<install>/<volume>/<volumeId>/<generation>`. The id keeps a repository
/// made again for another volume from reusing a login; the generation is
/// what a rotation moves.
pub fn volume_login_input(repo: &ServerRepository, id: VolumeId, generation: u64) -> String {
    format!(
        "{}/{}/{}/{generation}",
        repo.install,
        repo.volume.as_str(),
        id.0.hyphenated()
    )
}

/// What an install login's password is derived over:
/// `<install>/<generation>`; never a volume's input, which has four parts.
pub fn install_login_input(install: &InstallId, generation: u64) -> String {
    format!("{install}/{generation}")
}

/// One nginx `auth_basic_user_file` line for `login`: `<username>:{SSHA}`
/// and base64 of SHA-1 over the password and an 8-byte salt, then the
/// salt.
///
/// # Errors
///
/// When the system's random source fails.
pub fn htpasswd_line(login: &Login) -> Result<String, String> {
    let mut salt = [0u8; 8];
    getrandom::fill(&mut salt).map_err(|e| format!("random bytes: {e}"))?;
    Ok(htpasswd_line_salted(login, &salt))
}

fn htpasswd_line_salted(login: &Login, salt: &[u8]) -> String {
    let mut hash = sha1::Sha1::new();
    hash.update(login.password.as_bytes());
    hash.update(salt);
    let mut bytes = hash.finalize().to_vec();
    bytes.extend_from_slice(salt);
    format!(
        "{}:{{SSHA}}{}\n",
        login.username,
        base64::engine::general_purpose::STANDARD.encode(bytes)
    )
}

/// The admin request: make, or find, the repository of `volume` under
/// `install`, for the volume `volumeId`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EnsureRequest {
    pub install: String,
    pub volume: String,
    pub volume_id: String,
}

/// The admin service's answer, one per HTTP status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum EnsureResult {
    /// 201: made now, with no ref; its login.
    Created { login: Login },
    /// 200: made before for the same id, still with no root; the same login.
    Unborn { login: Login },
    /// 200: made for the same id and holding history: adopt it. No login:
    /// a born repository's login never crosses the network again.
    Born,
    /// 409: the repository is another volume's.
    #[serde(rename_all = "camelCase")]
    OtherVolume { held: String },
    /// 401: no install login, or a wrong one.
    Unauthorized,
    /// 403: an install login asking for another install's repository.
    Forbidden,
    /// 400: a name or id that does not parse.
    #[serde(rename_all = "camelCase")]
    BadRequest { why: String },
    /// 500: the server's own fault (its files, its locks, `git`).
    #[serde(rename_all = "camelCase")]
    Failed { why: String },
}

impl EnsureResult {
    /// Its HTTP status.
    pub fn status(&self) -> u16 {
        match self {
            Self::Created { .. } => 201,
            Self::Unborn { .. } | Self::Born => 200,
            Self::OtherVolume { .. } => 409,
            Self::Unauthorized => 401,
            Self::Forbidden => 403,
            Self::BadRequest { .. } => 400,
            Self::Failed { .. } => 500,
        }
    }
}

/// Why an admin request got no answer the driver can act on: the server
/// unreachable, its certificate refused, or a server error. CreateVolume
/// answers `UNAVAILABLE`, and csi-provisioner retries.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct Unreached(pub String);

/// The rustls client settings trusting only the certificates in `ca`
/// (PEM), read now: a rotated CA is read by the next request.
///
/// # Errors
///
/// [`Unreached`] naming the file when it is missing or holds no
/// certificate.
pub fn tls_trusting(ca: &Path) -> Result<rustls::ClientConfig, Unreached> {
    use rustls_pki_types::pem::PemObject as _;
    let unreadable = |why: String| Unreached(format!("the CA file {}: {why}", ca.display()));
    let pem = std::fs::read(ca).map_err(|e| unreadable(e.to_string()))?;
    let mut roots = rustls::RootCertStore::empty();
    for cert in rustls_pki_types::CertificateDer::pem_slice_iter(&pem) {
        let cert = cert.map_err(|e| unreadable(e.to_string()))?;
        roots.add(cert).map_err(|e| unreadable(e.to_string()))?;
    }
    if roots.is_empty() {
        return Err(unreadable("no certificate".into()));
    }
    rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| unreadable(e.to_string()))
    .map(|b| b.with_root_certificates(roots).with_no_client_auth())
}

/// How long one HTTPS request may take, connection included.
pub const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// One HTTPS request to `url`, its certificate checked against [`tls_trusting`]`(ca)`,
/// through no proxy (the server and the Kubernetes API are inside the
/// cluster), on a connection of its own: the answer's status and body.
///
/// # Errors
///
/// [`Unreached`]: the CA file, the connection, TLS, or no answer within
/// [`REQUEST_TIMEOUT`].
pub async fn https_request(
    ca: &Path,
    method: &str,
    url: &str,
    headers: &[(&str, String)],
    body: Vec<u8>,
) -> Result<(u16, Vec<u8>), Unreached> {
    tokio::time::timeout(
        REQUEST_TIMEOUT,
        request_once(ca, method, url, headers, body),
    )
    .await
    .map_err(|_| Unreached(format!("{url}: no answer within {REQUEST_TIMEOUT:?}")))?
}

async fn request_once(
    ca: &Path,
    method: &str,
    url: &str,
    headers: &[(&str, String)],
    body: Vec<u8>,
) -> Result<(u16, Vec<u8>), Unreached> {
    use http_body_util::BodyExt as _;

    let failed = |e: &dyn std::error::Error| Unreached(format!("{url}: {}", chain(e)));
    let uri: hyper::Uri = url.parse().map_err(|e| failed(&e))?;
    if uri.scheme_str() != Some("https") {
        return Err(Unreached(format!("{url}: not an https:// URL")));
    }
    let authority = uri
        .authority()
        .ok_or_else(|| Unreached(format!("{url}: no host")))?
        .clone();
    let host = authority
        .host()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_owned();
    let port = authority.port_u16().unwrap_or(443);
    let name = rustls_pki_types::ServerName::try_from(host.clone()).map_err(|e| failed(&e))?;
    let connector = tokio_rustls::TlsConnector::from(std::sync::Arc::new(tls_trusting(ca)?));
    let tcp = tokio::net::TcpStream::connect((host.as_str(), port))
        .await
        .map_err(|e| failed(&e))?;
    let tls = connector.connect(name, tcp).await.map_err(|e| failed(&e))?;
    let (mut sender, connection) =
        hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(tls))
            .await
            .map_err(|e| failed(&e))?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let mut request = hyper::Request::builder()
        .method(method)
        .uri(uri.path_and_query().map_or("/", |p| p.as_str()))
        .header(hyper::header::HOST, authority.as_str());
    for (name, value) in headers {
        request = request.header(*name, value.as_str());
    }
    let request = request
        .body(http_body_util::Full::new(hyper::body::Bytes::from(body)))
        .map_err(|e| failed(&e))?;
    let response = sender.send_request(request).await.map_err(|e| failed(&e))?;
    let status = response.status().as_u16();
    let bytes = response
        .into_body()
        .collect()
        .await
        .map_err(|e| failed(&e))?
        .to_bytes();
    Ok((status, bytes.to_vec()))
}

/// `Authorization: Basic` for `login`.
fn basic_auth(login: &Login) -> String {
    use base64::Engine as _;
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD
            .encode(format!("{}:{}", login.username, login.password))
    )
}

/// CreateVolume's side of the admin request: `POST <server>/admin/v1/ensure`
/// with the install login, the server's certificate checked against the CA
/// file read at each request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminClient {
    /// `https://host:port`.
    pub server: String,
    /// The server's CA (PEM), as the node trusts it.
    pub ca: PathBuf,
}

impl AdminClient {
    /// The server's answer to `request`.
    ///
    /// # Errors
    ///
    /// [`Unreached`]: no answer, a refused certificate, a server error or
    /// an answer that does not parse.
    pub async fn ensure(
        &self,
        install: &Login,
        request: &EnsureRequest,
    ) -> Result<EnsureResult, Unreached> {
        let url = format!("{}{ENSURE_PATH}", self.server.trim_end_matches('/'));
        let body = serde_json::to_vec(request).map_err(|e| Unreached(e.to_string()))?;
        let (status, body) = https_request(
            &self.ca,
            "POST",
            &url,
            &[
                ("authorization", basic_auth(install)),
                ("content-type", "application/json".to_owned()),
            ],
            body,
        )
        .await?;
        match status {
            401 => return Ok(EnsureResult::Unauthorized),
            403 => return Ok(EnsureResult::Forbidden),
            _ => {}
        }
        let result: EnsureResult = serde_json::from_slice(&body).map_err(|_| {
            Unreached(format!(
                "{url} answered {status}: {}",
                String::from_utf8_lossy(&body)
                    .chars()
                    .take(200)
                    .collect::<String>()
            ))
        })?;
        if let EnsureResult::Failed { why } = &result {
            Err(Unreached(format!("{url} failed: {why}")))
        } else if result.status() == status {
            Ok(result)
        } else {
            Err(Unreached(format!(
                "{url} answered {status} with a {} answer",
                result.status()
            )))
        }
    }
}

/// An error with its sources, one line.
pub fn chain(e: &dyn std::error::Error) -> String {
    let mut text = e.to_string();
    let mut source = e.source();
    while let Some(next) = source {
        text.push_str(": ");
        text.push_str(&next.to_string());
        source = next.source();
    }
    text
}

/// Where the node plugin reaches the chart's git server
/// (`--server-url`, `--server-ca`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerConfig {
    /// `https://host:port`.
    pub url: String,
    /// The server's CA (PEM), from the ConfigMap the chart mounts. Read at
    /// each use: when it is missing, server-homed calls are `UNAVAILABLE`.
    pub ca: PathBuf,
}

impl ServerConfig {
    /// The CA file, when it is there; else why not, naming what brings it.
    ///
    /// # Errors
    ///
    /// The `UNAVAILABLE` message.
    pub fn ca_present(&self) -> Result<&Path, String> {
        if self.ca.is_file() {
            Ok(&self.ca)
        } else {
            Err(format!(
                "the chart's git server's CA {} is missing: the node plugin mounts it from the \
                 ConfigMap named by homeServer.caConfigMap (default {CA_CONFIGMAP}, which the \
                 server's setup publishes); server-homed volumes wait for it",
                self.ca.display()
            ))
        }
    }
}

/// Why a profile cannot serve a volume: it names a remote `agentfs-server`
/// (the reserved name, which only the driver's own settings define), or
/// makes it its patch remote (no producer holds a volume's login). `remotes`
/// are the profile's remote names, `patch_remote` its
/// `agentfs.patchRemote`.
///
/// # Errors
///
/// The message for the CO.
pub fn refuse_reserved<'a>(
    profile: &str,
    remotes: impl IntoIterator<Item = &'a str>,
    patch_remote: Option<&str>,
) -> Result<(), String> {
    if remotes.into_iter().any(|r| r == SERVER_REMOTE) {
        return Err(format!(
            "profile {profile:?} names a remote {SERVER_REMOTE}, the reserved name of the chart's \
             git server: rename it (the driver defines that remote for each server-homed volume)"
        ));
    }
    if patch_remote == Some(SERVER_REMOTE) {
        return Err(format!(
            "profile {profile:?} makes {SERVER_REMOTE} its patch remote: a volume's repository on \
             the chart's git server takes only the volume's own pushes; queue patches on another \
             remote and name it in agentfs.patchRemote"
        ));
    }
    Ok(())
}

/// The settings file a server-homed volume's host and create include
/// first: the remote `agentfs-server` at the repository's URL, with the
/// volume's login file and the server's CA, and `agentfs.patchRemote =
/// none` (the volume's patch remote, if any, is another remote the
/// profile names: no producer holds the volume's login).
pub fn home_settings(url: &str, login: &Path, ca: &Path) -> String {
    format!(
        "[agentfs]\n\tpatchRemote = none\n[remote \"{SERVER_REMOTE}\"]\n\turl = {url}\n\t\
         agentfsCredentials = {}\n\tagentfsCAInfo = {}\n",
        login.display(),
        ca.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> ServerRepository {
        ServerRepository::parse("east", "apps.data.pvc-0b1c").unwrap()
    }

    fn id(n: u128) -> VolumeId {
        VolumeId(uuid::Uuid::from_u128(n))
    }

    #[test]
    fn every_name_on_the_server_comes_from_one_place() {
        let r = repo();
        assert_eq!(r.path(), Path::new("east/apps.data.pvc-0b1c.git"));
        assert_eq!(r.login_file(), Path::new("east/apps.data.pvc-0b1c"));
        assert_eq!(
            r.url("https://agentfs-git-server.agentfs-csi.svc:8443/"),
            "https://agentfs-git-server.agentfs-csi.svc:8443/git/east/apps.data.pvc-0b1c.git"
        );
        assert_eq!(r.username(), "east/apps.data.pvc-0b1c");
        assert_eq!(ServerRepository::from_username(&r.username()), Ok(r));
        assert_eq!(secret_name("pvc-0b1c"), "agentfs-home-pvc-0b1c");
    }

    /// The admin service parses both names with `VolumeName`'s grammar
    /// and a DNS label: `..`, an escaped dot or a `/` never reach a path.
    #[test]
    fn admin_parses_names_with_volume_name() {
        for (install, volume) in [
            ("east", ".."),
            ("east", "a/b"),
            ("east", "%2e%2e"),
            ("east", "../x"),
            ("..", "v"),
            ("East", "v"),
            ("a/b", "v"),
            ("-a", "v"),
            ("", "v"),
            ("east", ""),
        ] {
            assert!(
                ServerRepository::parse(install, volume).is_err(),
                "{install:?} {volume:?}"
            );
        }
        assert!(ServerRepository::from_username("east").is_err());
        assert!(ServerRepository::from_username("east/a/b").is_err());
    }

    /// A volume's name is at most [`MAX_SERVER_VOLUME`] bytes on the server,
    /// so every file it names there (`.<volume>.creating` the longest)
    /// fits a file name's 255 bytes.
    #[test]
    fn a_volume_name_fits_every_file_the_server_names() {
        let longest = "v".repeat(MAX_SERVER_VOLUME);
        assert!(ServerRepository::parse("east", &longest).is_ok());
        assert_eq!(format!(".{longest}.creating").len(), 255);
        let over = "v".repeat(MAX_SERVER_VOLUME + 1);
        assert!(matches!(
            ServerRepository::parse("east", &over),
            Err(NameError::TooLong(..))
        ));
        assert!(ServerRepository::from_username(&format!("east/{over}")).is_err());
    }

    /// The HMAC input holds the volume's id and the generation: either one
    /// changed is another login.
    #[test]
    fn login_input_holds_id_and_generation() {
        let key = LoginKey::from_bytes(&[7u8; 32]).unwrap();
        let r = repo();
        assert_eq!(
            volume_login_input(&r, id(1), 3),
            format!("east/apps.data.pvc-0b1c/{}/3", id(1).0.hyphenated())
        );
        let first = key.volume_login(&r, id(1), 1);
        assert_eq!(first, key.volume_login(&r, id(1), 1), "derived, so stable");
        assert_ne!(first.password, key.volume_login(&r, id(2), 1).password);
        assert_ne!(first.password, key.volume_login(&r, id(1), 2).password);
        let other = LoginKey::from_bytes(&[8u8; 32]).unwrap();
        assert_ne!(first.password, other.volume_login(&r, id(1), 1).password);
        assert_eq!(first.username, "east/apps.data.pvc-0b1c");
        // 256 bits in base64url, unpadded.
        assert_eq!(first.password.len(), 43);
    }

    #[test]
    fn an_install_login_verifies_only_at_its_generation() {
        let key = LoginKey::from_bytes(&[7u8; 32]).unwrap();
        let east = InstallId::parse("east").unwrap();
        let login = key.install_login(&east, 1);
        assert!(key.verify_install(&east, 1, &login.password));
        assert!(!key.verify_install(&east, 2, &login.password));
        assert!(!key.verify_install(&InstallId::parse("west").unwrap(), 1, &login.password));
        assert!(!key.verify_install(&east, 1, "not base64!"));
        assert!(!key.verify_install(&east, 1, ""));
    }

    #[test]
    fn an_htpasswd_line_is_ssha_of_the_password_and_salt() {
        let login = Login {
            username: "east/v".into(),
            password: "secret".into(),
        };
        let line = htpasswd_line_salted(&login, b"saltsalt");
        let (user, hash) = line.trim_end().split_once(':').unwrap();
        assert_eq!(user, "east/v");
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(hash.strip_prefix("{SSHA}").unwrap())
            .unwrap();
        let (digest, salt) = bytes.split_at(20);
        assert_eq!(salt, b"saltsalt");
        let mut h = sha1::Sha1::new();
        h.update(b"secret");
        h.update(b"saltsalt");
        assert_eq!(digest, h.finalize().as_slice());
        assert!(htpasswd_line(&login).unwrap().starts_with("east/v:{SSHA}"));
    }

    #[test]
    fn ensure_results_carry_their_status() {
        let login = Login {
            username: "u".into(),
            password: "p".into(),
        };
        for (result, status) in [
            (
                EnsureResult::Created {
                    login: login.clone(),
                },
                201,
            ),
            (EnsureResult::Unborn { login }, 200),
            (EnsureResult::Born, 200),
            (EnsureResult::OtherVolume { held: "x".into() }, 409),
            (EnsureResult::Unauthorized, 401),
            (EnsureResult::Forbidden, 403),
            (EnsureResult::BadRequest { why: "w".into() }, 400),
            (EnsureResult::Failed { why: "w".into() }, 500),
        ] {
            assert_eq!(result.status(), status);
            let json = serde_json::to_string(&result).unwrap();
            assert_eq!(serde_json::from_str::<EnsureResult>(&json).unwrap(), result);
        }
        let request = EnsureRequest {
            install: "east".into(),
            volume: "v".into(),
            volume_id: "id".into(),
        };
        assert_eq!(
            serde_json::to_string(&request).unwrap(),
            r#"{"install":"east","volume":"v","volumeId":"id"}"#
        );
    }

    #[test]
    fn a_login_never_prints_its_password() {
        let login = Login {
            username: "u".into(),
            password: "hunter2".into(),
        };
        assert!(!format!("{login:?}").contains("hunter2"));
        assert_eq!(login.credentials_file(), "username=u\npassword=hunter2\n");
    }

    #[test]
    fn the_home_settings_name_the_server_remote_its_login_and_ca() {
        let text = home_settings(
            "https://s:8443/git/east/v.git",
            Path::new("/n/logins/pvc-1"),
            Path::new("/etc/ca/ca.crt"),
        );
        assert!(text.contains("[remote \"agentfs-server\"]"), "{text}");
        assert!(text.contains("url = https://s:8443/git/east/v.git"));
        assert!(text.contains("agentfsCredentials = /n/logins/pvc-1"));
        assert!(text.contains("agentfsCAInfo = /etc/ca/ca.crt"));
        assert!(text.contains("patchRemote = none"));
    }

    /// `agentfs-server` is never a mirror or a patch remote: the profile
    /// that names it is refused.
    #[test]
    fn server_kind_is_refused_as_mirror_or_patch_remote() {
        assert!(refuse_reserved("p", ["origin", "backup"], None).is_ok());
        assert!(refuse_reserved("p", ["origin"], Some("origin")).is_ok());
        let named = refuse_reserved("p", ["origin", "agentfs-server"], None).unwrap_err();
        assert!(named.contains("reserved name"), "{named}");
        let patches = refuse_reserved("p", ["origin"], Some("agentfs-server")).unwrap_err();
        assert!(patches.contains("patch remote"), "{patches}");
    }

    #[test]
    fn the_ca_file_is_read_at_each_request() {
        let dir = tempfile::tempdir().unwrap();
        let ca = dir.path().join("ca.crt");
        assert!(tls_trusting(&ca).is_err(), "missing");
        std::fs::write(&ca, "not a certificate").unwrap();
        assert!(tls_trusting(&ca).is_err(), "no certificate");
        let cert = rcgen::generate_simple_self_signed(vec!["s".into()]).unwrap();
        std::fs::write(&ca, cert.cert.pem()).unwrap();
        assert!(tls_trusting(&ca).is_ok(), "written after: read now");
    }
}
