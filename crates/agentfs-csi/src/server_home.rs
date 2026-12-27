//! The chart's git server as a home (docs/csi.md "Remote-backed volumes",
//! docs/helm.md "The git server"): the logins on it, the volume's Secret,
//! and the two sides of its admin requests.
//!
//! On the chart's server each server-homed (or server-mirrored) volume has a
//! repository of its own, `<install>/<id>.git`
//! ([`agentfs_contracts::identity::ServerPath`]), and two logins of its own
//! that reach only it: a writer and a producer
//! ([`agentfs_contracts::identity::LoginUser`], `<id>-<kind>.<generation>`).
//! Each login's password is 256 random bits ([`Login::generate`]), made once
//! by the provisioner, kept only in the volume's two Secrets, the writer's
//! `agentfs-home-<pv>` and the producer's `agentfs-producer-<pv>`
//! ([`VolumeLogins`]), so a producer can be given its login without the
//! writer's; the server holds its hash
//! ([`LoginHash`]), one `{SSHA}` line per user in its nginx login file
//! ([`htpasswd_line`]). The admin service (`crate::server_admin`) answers
//! [`EnsureRequest`] with an [`EnsureResult`], [`CommitRequest`] with a
//! [`CommitResult`] and [`RevokeRequest`] with a [`RevokeResult`]; the
//! provisioner asks through [`AdminClient`], over
//! HTTPS with the server's CA read at each request. No login crosses the
//! network: only hashes do.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};

use agentfs_contracts::identity::{IdentityError, LoginKind, LoginUser, SERVER_REMOTE, ServerPath};
use agentfs_contracts::volume::VolumeId;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha1::Digest as _;

/// The prefix of each volume's writer Secret, `agentfs-home-<pv>`, in the
/// driver's namespace.
pub const SECRET_PREFIX: &str = "agentfs-home-";

/// The prefix of each volume's producer Secret, `agentfs-producer-<pv>`, in
/// the driver's namespace.
pub const PRODUCER_SECRET_PREFIX: &str = "agentfs-producer-";

/// The Secret, in the driver's namespace, that holds the install login
/// (`username`, `password`): csi-provisioner hands it to CreateVolume and
/// DeleteVolume.
pub const INSTALL_SECRET: &str = "agentfs-git-server-install";

/// The ConfigMap the setup publishes the default certificate's CA in
/// (`ca.crt`).
pub const CA_CONFIGMAP: &str = "agentfs-git-server-ca";

/// The annotation on a volume's Secret naming its repository,
/// `<install>/<id>.git`.
pub const REPOSITORY_ANNOTATION: &str = "agentfs.mcurcio.github.io/repository";

/// The ensure request's path, on the server's URL.
pub const ENSURE_PATH: &str = "/admin/v1/ensure";

/// The revoke request's path, on the server's URL.
pub const REVOKE_PATH: &str = "/admin/v1/revoke";

/// The commit request's path, on the server's URL.
pub const COMMIT_PATH: &str = "/admin/v1/commit";

/// A repository's URL on the server at `server` (`https://host:port`):
/// `<server>/git/<install>/<id>.git`.
pub fn repo_url(server: &str, path: &ServerPath) -> String {
    format!("{}/git/{path}", server.trim_end_matches('/'))
}

/// A remote-backed volume's Secret: `agentfs-home-<pv>`. The chart's
/// node-publish template (`agentfs-home-${pv.name}`) and the admission
/// rules are tested against it.
pub fn secret_name(pv: &str) -> String {
    format!("{SECRET_PREFIX}{pv}")
}

/// A volume's producer Secret: `agentfs-producer-<pv>`, holding the
/// producer login alone (`username`, `password`), so an integrator's
/// account can be given `get` on it by name without the writer login.
pub fn producer_secret_name(pv: &str) -> String {
    format!("{PRODUCER_SECRET_PREFIX}{pv}")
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

/// 256 random bits in base64url, unpadded.
///
/// # Errors
///
/// When the system's random source fails.
pub fn random_password() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| format!("random bytes: {e}"))?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

impl Login {
    /// A new login of `user`: 256 random bits, base64url.
    ///
    /// # Errors
    ///
    /// When the system's random source fails.
    pub fn generate(user: LoginUser) -> Result<Self, String> {
        Ok(Self {
            username: user.to_string(),
            password: random_password()?,
        })
    }

    /// The volume login its username names.
    ///
    /// # Errors
    ///
    /// [`IdentityError::User`] for a username that is no volume's login.
    pub fn user(&self) -> Result<LoginUser, IdentityError> {
        LoginUser::parse(&self.username)
    }

    /// The login as an agentfs credentials file: `username=` and
    /// `password=` lines (`agentfsCredentials`).
    pub fn credentials_file(&self) -> String {
        format!("username={}\npassword={}\n", self.username, self.password)
    }

    /// A login from a CSI call's secrets, or a login Secret's data
    /// (`username`, `password`); none when either is missing or empty.
    pub fn from_secrets(secrets: &HashMap<String, String>) -> Option<Self> {
        let get = |key: &str| secrets.get(key).filter(|v| !v.is_empty()).cloned();
        Some(Self {
            username: get("username")?,
            password: get("password")?,
        })
    }

    /// The login as a login Secret's data: `username` and `password`.
    pub fn to_secret(&self) -> HashMap<String, String> {
        HashMap::from([
            ("username".to_owned(), self.username.clone()),
            ("password".to_owned(), self.password.clone()),
        ])
    }
}

/// A login's hash as nginx checks it: `{SSHA}` and base64 of SHA-1 over the
/// password and an 8-byte salt, then the salt. The salt is the first 8 bytes
/// of SHA-256 of `agentfs login salt` and the password, so one password has
/// one hash: a retried create sends the hash the server holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct LoginHash(String);

impl LoginHash {
    pub fn of(login: &Login) -> Self {
        let salt = sha2::Sha256::new()
            .chain_update(b"agentfs login salt")
            .chain_update(login.password.as_bytes())
            .finalize();
        let salt = &salt[..8];
        let mut bytes = sha1::Sha1::new()
            .chain_update(login.password.as_bytes())
            .chain_update(salt)
            .finalize()
            .to_vec();
        bytes.extend_from_slice(salt);
        Self(format!(
            "{{SSHA}}{}",
            base64::engine::general_purpose::STANDARD.encode(bytes)
        ))
    }

    /// A hash as sent: refused unless it has the form [`LoginHash::of`]
    /// writes (an `{SSHA}` of 20 digest and 8 salt bytes).
    pub fn parse(text: &str) -> Option<Self> {
        let encoded = text.strip_prefix("{SSHA}")?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .ok()?;
        (bytes.len() == 28).then(|| Self(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// One nginx `auth_basic_user_file` line: `<user>:<hash>`.
pub fn htpasswd_line(user: &LoginUser, hash: &LoginHash) -> String {
    format!("{user}:{}\n", hash.as_str())
}

/// A volume's two logins: the writer's, kept in `agentfs-home-<pv>`, and
/// the producer's, kept in `agentfs-producer-<pv>` (each
/// [`Login::to_secret`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeLogins {
    pub writer: Login,
    pub producer: Login,
}

impl VolumeLogins {
    /// Generation 1 of each kind, random.
    ///
    /// # Errors
    ///
    /// When the system's random source fails.
    pub fn generate(volume: VolumeId) -> Result<Self, String> {
        Self::generate_at(volume, 1)
    }

    /// Generation `generation` (from 1) of each kind, random: a create
    /// whose generation the server holds for another attempt takes the
    /// next.
    ///
    /// # Errors
    ///
    /// When the system's random source fails.
    pub fn generate_at(volume: VolumeId, generation: u32) -> Result<Self, String> {
        let user = |kind| LoginUser {
            generation,
            ..LoginUser::first(volume, kind)
        };
        Ok(Self {
            writer: Login::generate(user(LoginKind::Writer))?,
            producer: Login::generate(user(LoginKind::Producer))?,
        })
    }

    /// The one volume both logins name, each of its own kind.
    ///
    /// # Errors
    ///
    /// [`IdentityError::User`] naming the login that is not.
    pub fn volume(&self) -> Result<VolumeId, IdentityError> {
        let writer = self.writer.user()?;
        let producer = self.producer.user()?;
        if writer.kind != LoginKind::Writer {
            return Err(IdentityError::User(self.writer.username.clone()));
        }
        if producer.kind != LoginKind::Producer || producer.volume != writer.volume {
            return Err(IdentityError::User(self.producer.username.clone()));
        }
        Ok(writer.volume)
    }

    /// Each login's user and hash, for an ensure request.
    ///
    /// # Errors
    ///
    /// [`IdentityError::User`] for a login that is no volume's.
    pub fn hashes(&self) -> Result<Vec<EnsureLogin>, IdentityError> {
        [&self.writer, &self.producer]
            .into_iter()
            .map(|login| {
                Ok(EnsureLogin {
                    user: login.user()?.to_string(),
                    hash: LoginHash::of(login).as_str().to_owned(),
                })
            })
            .collect()
    }
}

/// The ensure request: make, or find, the repository `path` of the volume
/// `volume` (its name) with id `volumeId`, in `role`, and hold each login's
/// hash beside the ones held, until a commit. No password: only hashes
/// cross the network.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EnsureRequest {
    pub install: String,
    pub path: String,
    pub role: String,
    pub volume: String,
    pub volume_id: String,
    pub logins: Vec<EnsureLogin>,
    /// The claim asks for live patches: the repository's producer logins
    /// get the `live` right ([`agentfs_contracts::identity::LIVE_PATCHES_KEY`]).
    /// Sent only when true, so a server of an older release refuses it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub live_patches: bool,
}

/// One login of an ensure request: its user and [`LoginHash`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnsureLogin {
    pub user: String,
    pub hash: String,
}

/// The ensure answer, one per HTTP status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum EnsureResult {
    /// 201: made now, with its logins.
    Created,
    /// 200: made before for the same volume; every login held as asked.
    Exists,
    /// 409: the repository is another volume's.
    #[serde(rename_all = "camelCase")]
    OtherVolume { held: String },
    /// 409: the server holds another hash for this user (another
    /// attempt's login of the same generation).
    #[serde(rename_all = "camelCase")]
    LoginMismatch { user: String },
    /// 409: the repository's logins are committed (a create's Secret names
    /// them), and the request names a login they do not hold: nothing is
    /// added until a revoke.
    Committed,
    /// 401: no install login, or a wrong one.
    Unauthorized,
    /// 403: an install login asking for another install's repository.
    Forbidden,
    /// 400: a name, id, role or login that does not parse.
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
            Self::Created => 201,
            Self::Exists => 200,
            Self::OtherVolume { .. } | Self::LoginMismatch { .. } | Self::Committed => 409,
            Self::Unauthorized => 401,
            Self::Forbidden => 403,
            Self::BadRequest { .. } => 400,
            Self::Failed { .. } => 500,
        }
    }
}

/// The commit request, sent by the create whose Secrets now name `logins`:
/// the repository `path`'s logins committed, so no ensure adds one beside
/// them. The first commit naming logins removes every login held but
/// `logins` (other attempts'), even after a seal, except those of a kind
/// in `keep`; later ones remove nothing. With no logins it is a seal: sent
/// by a create that found the writer's Secret made, it commits what is held
/// and removes nothing.
///
/// `keep` is sent only by a create that found the producer Secret an
/// earlier attempt made (`["producer"]`): that attempt's producer login
/// must stay. It is left out of the JSON when empty, so every other request
/// reads as before, and a server of a release before it refuses a request
/// that carries it (400, `deny_unknown_fields`) rather than removing the
/// producer login the Secret names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CommitRequest {
    pub install: String,
    pub path: String,
    pub logins: Vec<EnsureLogin>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keep: Vec<KeptKind>,
}

/// A kind of login a commit keeps every login of ([`CommitRequest::keep`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum KeptKind {
    /// The producer logins: a producer Secret an earlier attempt made holds
    /// one of them.
    Producer,
}

impl KeptKind {
    /// The kind of login it keeps.
    pub fn kind(self) -> LoginKind {
        match self {
            Self::Producer => LoginKind::Producer,
        }
    }
}

/// The commit answer, one per HTTP status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum CommitResult {
    /// 200: the logins committed, `logins` among them.
    Committed,
    /// 404: no repository of that path.
    Absent,
    /// 409: a login of the request the server does not hold with its hash.
    #[serde(rename_all = "camelCase")]
    NotHeld { user: String },
    /// 401.
    Unauthorized,
    /// 403.
    Forbidden,
    /// 400.
    #[serde(rename_all = "camelCase")]
    BadRequest { why: String },
    /// 500.
    #[serde(rename_all = "camelCase")]
    Failed { why: String },
}

impl CommitResult {
    /// Its HTTP status.
    pub fn status(&self) -> u16 {
        match self {
            Self::Committed => 200,
            Self::Absent => 404,
            Self::NotHeld { .. } => 409,
            Self::Unauthorized => 401,
            Self::Forbidden => 403,
            Self::BadRequest { .. } => 400,
            Self::Failed { .. } => 500,
        }
    }
}

/// The revoke request: every login of the repository `path` refused from
/// now on, and its logins no longer committed; the repository kept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RevokeRequest {
    pub install: String,
    pub path: String,
}

/// The revoke answer, one per HTTP status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum RevokeResult {
    /// 200: its logins removed; the repository kept.
    Revoked,
    /// 200: no repository of that path, so no login.
    Absent,
    /// 401.
    Unauthorized,
    /// 403.
    Forbidden,
    /// 400.
    #[serde(rename_all = "camelCase")]
    BadRequest { why: String },
    /// 500.
    #[serde(rename_all = "camelCase")]
    Failed { why: String },
}

impl RevokeResult {
    /// Its HTTP status.
    pub fn status(&self) -> u16 {
        match self {
            Self::Revoked | Self::Absent => 200,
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

    let response = open_request(ca, method, url, headers, body).await?;
    let status = response.status().as_u16();
    let bytes = response
        .into_body()
        .collect()
        .await
        .map_err(|e| Unreached(format!("{url}: {}", chain(&e))))?
        .to_bytes();
    Ok((status, bytes.to_vec()))
}

/// A `GET` answered as soon as its first line is: its status, and the bytes
/// up to the first newline, or the whole body when it has none. The request
/// is dropped then, which ends it at the server.
///
/// # Errors
///
/// As [`https_request`].
pub(crate) async fn https_first_line(
    ca: &Path,
    url: &str,
    headers: &[(&str, String)],
) -> Result<(u16, Vec<u8>), Unreached> {
    use http_body_util::BodyExt as _;

    let read = async {
        let response = open_request(ca, "GET", url, headers, Vec::new()).await?;
        let status = response.status().as_u16();
        let mut body = response.into_body();
        let mut line = Vec::new();
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(|e| Unreached(format!("{url}: {}", chain(&e))))?;
            let Some(data) = frame.data_ref() else {
                continue;
            };
            line.extend_from_slice(data);
            if status == 200
                && let Some(end) = line.iter().position(|b| *b == b'\n')
            {
                line.truncate(end);
                break;
            }
        }
        Ok((status, line))
    };
    tokio::time::timeout(REQUEST_TIMEOUT, read)
        .await
        .map_err(|_| Unreached(format!("{url}: no answer within {REQUEST_TIMEOUT:?}")))?
}

/// Sends one request over a connection of its own and reads the answer's
/// head.
async fn open_request(
    ca: &Path,
    method: &str,
    url: &str,
    headers: &[(&str, String)],
    body: Vec<u8>,
) -> Result<hyper::Response<hyper::body::Incoming>, Unreached> {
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
    sender.send_request(request).await.map_err(|e| failed(&e))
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

/// The provisioner's side of the admin requests: `POST <server>/admin/v1/..`
/// with the install login, the server's certificate checked against the CA
/// file read at each request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminClient {
    /// `https://host:port`.
    pub server: String,
    /// The server's CA (PEM), as the node trusts it.
    pub ca: PathBuf,
}

/// An admin answer: its HTTP status, as [`EnsureResult::status`],
/// [`CommitResult::status`] and [`RevokeResult::status`] give it.
trait Answer: serde::de::DeserializeOwned {
    const UNAUTHORIZED: Self;
    const FORBIDDEN: Self;
    fn status(&self) -> u16;
    fn failed(&self) -> Option<&str>;
}

impl Answer for EnsureResult {
    const UNAUTHORIZED: Self = Self::Unauthorized;
    const FORBIDDEN: Self = Self::Forbidden;
    fn status(&self) -> u16 {
        EnsureResult::status(self)
    }
    fn failed(&self) -> Option<&str> {
        match self {
            Self::Failed { why } => Some(why),
            _ => None,
        }
    }
}

impl Answer for CommitResult {
    const UNAUTHORIZED: Self = Self::Unauthorized;
    const FORBIDDEN: Self = Self::Forbidden;
    fn status(&self) -> u16 {
        CommitResult::status(self)
    }
    fn failed(&self) -> Option<&str> {
        match self {
            Self::Failed { why } => Some(why),
            _ => None,
        }
    }
}

impl Answer for RevokeResult {
    const UNAUTHORIZED: Self = Self::Unauthorized;
    const FORBIDDEN: Self = Self::Forbidden;
    fn status(&self) -> u16 {
        RevokeResult::status(self)
    }
    fn failed(&self) -> Option<&str> {
        match self {
            Self::Failed { why } => Some(why),
            _ => None,
        }
    }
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
        self.post(ENSURE_PATH, install, request).await
    }

    /// The server's answer to `request`.
    ///
    /// # Errors
    ///
    /// [`Unreached`], as [`AdminClient::ensure`].
    pub async fn commit(
        &self,
        install: &Login,
        request: &CommitRequest,
    ) -> Result<CommitResult, Unreached> {
        self.post(COMMIT_PATH, install, request).await
    }

    /// The server's answer to `request`.
    ///
    /// # Errors
    ///
    /// [`Unreached`], as [`AdminClient::ensure`].
    pub async fn revoke(
        &self,
        install: &Login,
        request: &RevokeRequest,
    ) -> Result<RevokeResult, Unreached> {
        self.post(REVOKE_PATH, install, request).await
    }

    async fn post<A: Answer>(
        &self,
        path: &str,
        install: &Login,
        request: &impl Serialize,
    ) -> Result<A, Unreached> {
        let url = format!("{}{path}", self.server.trim_end_matches('/'));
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
            401 => return Ok(A::UNAUTHORIZED),
            403 => return Ok(A::FORBIDDEN),
            _ => {}
        }
        let result: A = serde_json::from_slice(&body).map_err(|_| {
            Unreached(format!(
                "{url} answered {status}: {}",
                String::from_utf8_lossy(&body)
                    .chars()
                    .take(200)
                    .collect::<String>()
            ))
        })?;
        if let Some(why) = result.failed() {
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

/// The settings file a server-homed volume's host and create include
/// first: the remote `agentfs-server` at the repository's URL, with the
/// volume's login file and the server's CA. It names no patch remote: the
/// volume's `volume.config`, included last, does (by default the home, so
/// the queue reads the inbox its producers push to,
/// `/inbox/<install>/<id>.git`, while laying out).
pub fn home_settings(url: &str, login: &Path, ca: &Path) -> String {
    format!(
        "[remote \"{SERVER_REMOTE}\"]\n\turl = {url}\n\t\
         agentfsCredentials = {}\n\tagentfsCAInfo = {}\n",
        login.display(),
        ca.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u128) -> VolumeId {
        VolumeId(uuid::Uuid::from_u128(n))
    }

    #[test]
    fn every_name_on_the_server_comes_from_one_place() {
        let path = ServerPath::of(
            agentfs_contracts::identity::InstallId::parse("east").unwrap(),
            id(1),
        );
        assert_eq!(
            repo_url("https://agentfs-git-server.agentfs-csi.svc:8443/", &path),
            "https://agentfs-git-server.agentfs-csi.svc:8443/git/east/\
             00000000-0000-0000-0000-000000000001.git"
        );
        assert_eq!(secret_name("pvc-0b1c"), "agentfs-home-pvc-0b1c");
    }

    /// Mutation: a random salt.
    #[test]
    fn a_login_hash_is_stable_per_password() {
        let login = Login::generate(LoginUser::first(id(1), LoginKind::Writer)).unwrap();
        let hash = LoginHash::of(&login);
        assert_eq!(hash, LoginHash::of(&login), "one password, one hash");
        let other = Login::generate(LoginUser::first(id(1), LoginKind::Writer)).unwrap();
        assert_ne!(other.password, login.password, "random");
        assert_ne!(LoginHash::of(&other), hash);
        // 256 bits in base64url, unpadded.
        assert_eq!(login.password.len(), 43);
        // nginx's {SSHA}: SHA-1 of the password and the salt, then the salt.
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(hash.as_str().strip_prefix("{SSHA}").unwrap())
            .unwrap();
        let (digest, salt) = bytes.split_at(20);
        let mut h = sha1::Sha1::new();
        h.update(login.password.as_bytes());
        h.update(salt);
        assert_eq!(digest, h.finalize().as_slice());
        assert_eq!(LoginHash::parse(hash.as_str()), Some(hash.clone()));
        assert_eq!(LoginHash::parse("{SSHA}AAAA"), None);
        assert_eq!(LoginHash::parse("plain"), None);
        let user = login.user().unwrap();
        assert_eq!(
            htpasswd_line(&user, &hash),
            format!("{}-writer.1:{}\n", id(1).0.hyphenated(), hash.as_str())
        );
    }

    #[test]
    fn volume_logins_name_one_volume_each_of_its_kind() {
        let logins = VolumeLogins::generate(id(1)).unwrap();
        assert_eq!(logins.volume(), Ok(id(1)));
        // Each Secret holds its one login, under the same two keys.
        for login in [&logins.writer, &logins.producer] {
            assert_eq!(Login::from_secrets(&login.to_secret()), Some(login.clone()));
            assert_eq!(login.to_secret().len(), 2);
        }
        let other = VolumeLogins::generate(id(2)).unwrap();
        let crossed = VolumeLogins {
            writer: logins.writer.clone(),
            producer: other.producer,
        };
        assert!(crossed.volume().is_err());
        let swapped = VolumeLogins {
            writer: logins.producer.clone(),
            producer: logins.writer.clone(),
        };
        assert!(swapped.volume().is_err());
        let mut missing = logins.writer.to_secret();
        missing.remove("password");
        assert_eq!(Login::from_secrets(&missing), None);
        let hashes = logins.hashes().unwrap();
        assert_eq!(hashes.len(), 2);
        assert_eq!(hashes[0].user, logins.writer.username);
        assert_eq!(hashes[0].hash, LoginHash::of(&logins.writer).as_str());
    }

    #[test]
    fn a_producer_secret_is_named_after_its_pv() {
        assert_eq!(
            producer_secret_name("pvc-0b1c"),
            "agentfs-producer-pvc-0b1c"
        );
    }

    #[test]
    fn admin_answers_carry_their_status() {
        for (result, status) in [
            (EnsureResult::Created, 201),
            (EnsureResult::Exists, 200),
            (EnsureResult::OtherVolume { held: "x".into() }, 409),
            (EnsureResult::LoginMismatch { user: "u".into() }, 409),
            (EnsureResult::Committed, 409),
            (EnsureResult::Unauthorized, 401),
            (EnsureResult::Forbidden, 403),
            (EnsureResult::BadRequest { why: "w".into() }, 400),
            (EnsureResult::Failed { why: "w".into() }, 500),
        ] {
            assert_eq!(result.status(), status);
            let json = serde_json::to_string(&result).unwrap();
            assert_eq!(serde_json::from_str::<EnsureResult>(&json).unwrap(), result);
        }
        for (result, status) in [
            (RevokeResult::Revoked, 200),
            (RevokeResult::Absent, 200),
            (RevokeResult::Unauthorized, 401),
            (RevokeResult::Forbidden, 403),
            (RevokeResult::BadRequest { why: "w".into() }, 400),
            (RevokeResult::Failed { why: "w".into() }, 500),
        ] {
            assert_eq!(result.status(), status);
            let json = serde_json::to_string(&result).unwrap();
            assert_eq!(serde_json::from_str::<RevokeResult>(&json).unwrap(), result);
        }
        for (result, status) in [
            (CommitResult::Committed, 200),
            (CommitResult::Absent, 404),
            (CommitResult::NotHeld { user: "u".into() }, 409),
            (CommitResult::Unauthorized, 401),
            (CommitResult::Forbidden, 403),
            (CommitResult::BadRequest { why: "w".into() }, 400),
            (CommitResult::Failed { why: "w".into() }, 500),
        ] {
            assert_eq!(result.status(), status);
            let json = serde_json::to_string(&result).unwrap();
            assert_eq!(serde_json::from_str::<CommitResult>(&json).unwrap(), result);
        }
        let request = EnsureRequest {
            install: "east".into(),
            path: "east/x.git".into(),
            role: "home".into(),
            volume: "v".into(),
            volume_id: "id".into(),
            logins: vec![EnsureLogin {
                user: "u".into(),
                hash: "h".into(),
            }],
            live_patches: false,
        };
        assert_eq!(
            serde_json::to_string(&request).unwrap(),
            r#"{"install":"east","path":"east/x.git","role":"home","volume":"v","volumeId":"id","logins":[{"user":"u","hash":"h"}]}"#
        );
        let live = EnsureRequest {
            live_patches: true,
            ..request.clone()
        };
        let json = serde_json::to_string(&live).unwrap();
        assert!(json.ends_with(r#","livePatches":true}"#), "{json}");
        assert_eq!(serde_json::from_str::<EnsureRequest>(&json).unwrap(), live);
        // No password field exists to send.
        assert!(
            !serde_json::to_string(&request)
                .unwrap()
                .contains("password")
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
        assert!(
            !text.contains("patchRemote"),
            "the home may be the patch remote: {text}"
        );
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
