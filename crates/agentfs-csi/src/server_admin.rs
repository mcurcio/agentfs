//! The chart's git server's admin service (`agentfs-csi server-admin`,
//! docs/helm.md "The git server", docs/runbooks/home-server.md): it makes
//! each volume's repository and its login, and nothing else does.
//!
//! It runs in its own container of the server pod, holds no Kubernetes
//! token, and listens on a Unix socket only nginx reaches
//! ([`serve`]): `POST /admin/v1/ensure`, with an install login it checks
//! itself. The operator runs its other commands in that container
//! (`list`, `login`, `install add`). Its files, under the server's claim
//! ([`ServerRoot`]):
//!
//! - `repos/<install>/<volume>.git`: the repositories, served by git
//!   http-backend; each one's config holds its audit fields
//!   (`agentfs.volumeId`, `agentfs.createdBy`, `agentfs.createdAt`,
//!   `agentfs.generation`, and `agentfs.changedBy`, `agentfs.changedAt`
//!   after a rotation);
//! - `logins/<install>/<volume>`: each repository's nginx login line
//!   (mode 0640, read by nginx's group);
//! - `admin/key`: the key every login is derived from (mode 0600), and
//!   `admin/installs/<install>`: each install's login generation (moved by
//!   `install rotate`), with `admin/installs/<install>.setup` marking the
//!   install the chart's setup added; nginx reads neither.
//!
//! One lock per repository orders the requests on it. A create makes the
//! repository in a temporary directory with its config, renames it in, then
//! writes its login file: a crash leaves no repository, or one with no ref
//! that a retry completes.

use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;

use agentfs_contracts::replication::{CarriedRef, Prefix};
use agentfs_contracts::volume::VolumeId;
use base64::Engine as _;

use crate::server_home::{
    ENSURE_PATH, EnsureRequest, EnsureResult, InstallId, Login, LoginKey, ServerRepository,
    htpasswd_line,
};

/// What the operator's commands and the service's setup can fail with.
#[derive(Debug, thiserror::Error)]
pub enum AdminError {
    #[error("{what}: {source}")]
    Io {
        what: String,
        #[source]
        source: io::Error,
    },
    #[error("{0}")]
    Refused(String),
}

fn io_error(what: impl Into<String>) -> impl FnOnce(io::Error) -> AdminError {
    let what = what.into();
    move |source| AdminError::Io { what, source }
}

/// The server's files on its claim (the module's docs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerRoot(pub PathBuf);

impl ServerRoot {
    pub fn repos(&self) -> PathBuf {
        self.0.join("repos")
    }
    pub fn logins(&self) -> PathBuf {
        self.0.join("logins")
    }
    pub fn admin(&self) -> PathBuf {
        self.0.join("admin")
    }
    pub fn key(&self) -> PathBuf {
        self.admin().join("key")
    }
    pub fn installs(&self) -> PathBuf {
        self.admin().join("installs")
    }
    pub fn locks(&self) -> PathBuf {
        self.admin().join("locks")
    }
    /// The default certificate's files (`tls.crt`, `tls.key`, `ca.crt`).
    pub fn tls(&self) -> PathBuf {
        self.0.join("tls")
    }

    /// The directories, each made when missing with its mode: the
    /// repositories and logins shared with nginx's group (setgid, so what
    /// is made in them keeps the claim's group), the admin files private.
    ///
    /// # Errors
    ///
    /// [`AdminError::Io`].
    pub fn prepare(&self) -> Result<(), AdminError> {
        for (dir, mode) in [
            (self.repos(), 0o2770),
            (self.logins(), 0o2750),
            (self.admin(), 0o700),
            (self.installs(), 0o700),
            (self.locks(), 0o700),
        ] {
            make_dir(&dir, mode)?;
        }
        Ok(())
    }

    /// The server's key, made once.
    ///
    /// # Errors
    ///
    /// [`AdminError`].
    pub fn key_or_make(&self) -> Result<LoginKey, AdminError> {
        let path = self.key();
        match fs::read(&path) {
            Ok(bytes) => LoginKey::from_bytes(&bytes).map_err(AdminError::Refused),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let key = LoginKey::generate().map_err(AdminError::Refused)?;
                write_atomic(&path, key.bytes(), 0o600)?;
                Ok(key)
            }
            Err(e) => Err(io_error(format!("reading {}", path.display()))(e)),
        }
    }

    /// The server's key, which the setup made.
    ///
    /// # Errors
    ///
    /// [`AdminError`].
    pub fn read_key(&self) -> Result<LoginKey, AdminError> {
        let path = self.key();
        let bytes = fs::read(&path).map_err(io_error(format!(
            "reading the server's key {} (the setup makes it)",
            path.display()
        )))?;
        LoginKey::from_bytes(&bytes).map_err(AdminError::Refused)
    }
}

fn make_dir(dir: &Path, mode: u32) -> Result<(), AdminError> {
    match DirBuilder::new().mode(mode).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if let Some(parent) = dir.parent() {
                make_dir(parent, 0o2770)?;
            }
            return make_dir(dir, mode);
        }
        Err(e) => return Err(io_error(format!("making {}", dir.display()))(e)),
    }
    // The umask may have dropped bits, and setgid is never set by mkdir's
    // mode on every system.
    fs::set_permissions(dir, fs::Permissions::from_mode(mode))
        .map_err(io_error(format!("setting the mode of {}", dir.display())))
}

/// `bytes` to `path` atomically, with `mode`: a temporary file, fsync,
/// rename, fsync of the directory.
///
/// # Errors
///
/// [`AdminError::Io`].
pub fn write_atomic(path: &Path, bytes: &[u8], mode: u32) -> Result<(), AdminError> {
    let what = || format!("writing {}", path.display());
    let dir = path.parent().unwrap_or(Path::new("."));
    let tmp = dir.join(format!(
        ".{}.tmp",
        path.file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
    ));
    {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(mode)
            .open(&tmp)
            .map_err(io_error(what()))?;
        file.set_permissions(fs::Permissions::from_mode(mode))
            .map_err(io_error(what()))?;
        file.write_all(bytes).map_err(io_error(what()))?;
        file.sync_all().map_err(io_error(what()))?;
    }
    fs::rename(&tmp, path).map_err(io_error(what()))?;
    fs::File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(io_error(what()))
}

/// One repository as `list` shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub repo: ServerRepository,
    pub volume_id: Option<String>,
    pub born: bool,
    pub generation: u64,
}

/// The admin service over the server's files.
pub struct Admin {
    root: ServerRoot,
    key: LoginKey,
    git: PathBuf,
}

/// What a repository's config says of it.
struct Held {
    id: String,
    generation: u64,
}

impl Admin {
    /// The service over `root`, whose key the setup made, running `git`.
    ///
    /// # Errors
    ///
    /// [`AdminError`].
    pub fn open(root: ServerRoot, git: PathBuf) -> Result<Self, AdminError> {
        root.prepare()?;
        let key = root.read_key()?;
        Ok(Self { root, key, git })
    }

    pub fn root(&self) -> &ServerRoot {
        &self.root
    }

    fn git(&self, git_dir: &Path, args: &[&str]) -> Result<Output, AdminError> {
        Command::new(&self.git)
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("HOME", "/nonexistent")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .arg("--git-dir")
            .arg(git_dir)
            .args(args)
            .output()
            .map_err(io_error(format!("running {}", self.git.display())))
    }

    fn git_ok(&self, git_dir: &Path, args: &[&str]) -> Result<String, AdminError> {
        let out = self.git(git_dir, args)?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
        } else {
            Err(AdminError::Refused(format!(
                "git {} in {}: {}",
                args.join(" "),
                git_dir.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            )))
        }
    }

    fn lock(&self, repo: &ServerRepository) -> Result<agentfs_os::file_lock::FileLock, AdminError> {
        let dir = self.root.locks().join(repo.install().as_str());
        make_dir(&dir, 0o700)?;
        let path = dir.join(format!("{}.lock", repo.volume().as_str()));
        let file = agentfs_os::file_lock::FileLock::open(&path)
            .map_err(io_error(format!("opening {}", path.display())))?;
        agentfs_os::file_lock::FileLock::wait(file, agentfs_os::file_lock::Mode::Exclusive)
            .map_err(io_error(format!("locking {}", path.display())))
    }

    fn repo_dir(&self, repo: &ServerRepository) -> PathBuf {
        self.root.repos().join(repo.path())
    }

    fn held(&self, dir: &Path) -> Result<Held, AdminError> {
        let id = self.git_ok(dir, &["config", "--get", "agentfs.volumeId"])?;
        let generation = self
            .git_ok(dir, &["config", "--get", "agentfs.generation"])?
            .parse()
            .map_err(|_| {
                AdminError::Refused(format!(
                    "{}: agentfs.generation is no number",
                    dir.display()
                ))
            })?;
        Ok(Held { id, generation })
    }

    /// Whether `repo`'s repository at `dir` holds its root: born, by an
    /// init's atomic push. Any other ref (a save) leaves it unborn.
    fn born(&self, dir: &Path, repo: &ServerRepository) -> Result<bool, AdminError> {
        let root = Prefix::of(repo.volume()).carried(CarriedRef::Root);
        Ok(!self
            .git_ok(
                dir,
                &[
                    "for-each-ref",
                    "--count=1",
                    "--format=%(refname)",
                    root.as_str(),
                ],
            )?
            .is_empty())
    }

    fn write_login(&self, repo: &ServerRepository, login: &Login) -> Result<(), AdminError> {
        let path = self.root.logins().join(repo.login_file());
        if let Some(dir) = path.parent() {
            make_dir(dir, 0o2750)?;
        }
        let line = htpasswd_line(login).map_err(AdminError::Refused)?;
        write_atomic(&path, line.as_bytes(), 0o640)
    }

    /// An install's login generation; none for an install never added.
    fn install_generation(&self, install: &InstallId) -> Result<Option<u64>, AdminError> {
        let path = self.root.installs().join(install.as_str());
        match fs::read_to_string(&path) {
            Ok(text) => text
                .trim()
                .parse()
                .map(Some)
                .map_err(|_| AdminError::Refused(format!("{}: no generation", path.display()))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(io_error(format!("reading {}", path.display()))(e)),
        }
    }

    /// Adds the install `name` and prints its login: refused when the
    /// server has an install of that name.
    ///
    /// # Errors
    ///
    /// [`AdminError::Refused`] for a name taken.
    pub fn install_add(&self, name: &InstallId) -> Result<Login, AdminError> {
        if self.install_generation(name)?.is_some() {
            return Err(AdminError::Refused(format!(
                "the server has an install named {name} already: give the new install another \
                 name (an install's name keeps its volumes apart from every other's)"
            )));
        }
        write_atomic(&self.root.installs().join(name.as_str()), b"1\n", 0o600)?;
        Ok(self.key.install_login(name, 1))
    }

    /// The mark of an install the setup added, `installs/<name>.setup`
    /// (an install's name is a DNS label, so holds no `.`).
    fn setup_mark(&self, name: &InstallId) -> PathBuf {
        self.root.installs().join(format!("{name}.setup"))
    }

    /// The setup's own install `name`'s login, the install added (and
    /// marked the setup's) when missing. An install `install add` made is
    /// another cluster's, never taken over: two clusters under one install
    /// name would share every repository name.
    ///
    /// # Errors
    ///
    /// [`AdminError::Refused`] for an install `install add` made.
    pub fn setup_install_login(&self, name: &InstallId) -> Result<Login, AdminError> {
        let mark = self.setup_mark(name);
        match self.install_generation(name)? {
            Some(generation) if mark.exists() => Ok(self.key.install_login(name, generation)),
            Some(_) => Err(AdminError::Refused(format!(
                "the server's install {name} was made by `install add` for another cluster: \
                 give this chart another server.install"
            ))),
            None => {
                // Marked first: a setup cut short between the two finds
                // the install its own.
                write_atomic(&mark, b"", 0o600)?;
                self.install_add(name)
            }
        }
    }

    /// A new login for the install `name`, its old one refused at once:
    /// its generation moved.
    ///
    /// # Errors
    ///
    /// [`AdminError::Refused`] for an install never added.
    pub fn install_rotate(&self, name: &InstallId) -> Result<Login, AdminError> {
        let Some(generation) = self.install_generation(name)? else {
            return Err(AdminError::Refused(format!(
                "the server has no install named {name}"
            )));
        };
        let next = generation + 1;
        write_atomic(
            &self.root.installs().join(name.as_str()),
            format!("{next}\n").as_bytes(),
            0o600,
        )?;
        Ok(self.key.install_login(name, next))
    }

    /// The install a request's `Authorization` header logs in as, when its
    /// login is the install's current one.
    fn authorized(&self, header: Option<&str>) -> Result<Option<InstallId>, AdminError> {
        let Some((user, password)) = header.and_then(basic_auth) else {
            return Ok(None);
        };
        let Ok(install) = InstallId::parse(&user) else {
            return Ok(None);
        };
        Ok(match self.install_generation(&install)? {
            Some(generation) if self.key.verify_install(&install, generation, &password) => {
                Some(install)
            }
            _ => None,
        })
    }

    /// The answer to one ensure request (the module's docs).
    pub fn ensure(&self, authorization: Option<&str>, body: &[u8]) -> EnsureResult {
        match self.try_ensure(authorization, body) {
            Ok(result) => result,
            Err(e) => {
                eprintln!("server-admin: ensure failed: {e}");
                EnsureResult::Failed {
                    why: "the server could not make the repository; its log has why".into(),
                }
            }
        }
    }

    fn try_ensure(
        &self,
        authorization: Option<&str>,
        body: &[u8],
    ) -> Result<EnsureResult, AdminError> {
        let Some(install) = self.authorized(authorization)? else {
            return Ok(EnsureResult::Unauthorized);
        };
        let request: EnsureRequest = match serde_json::from_slice(body) {
            Ok(request) => request,
            Err(e) => {
                return Ok(EnsureResult::BadRequest {
                    why: format!("the request: {e}"),
                });
            }
        };
        if request.install != install.as_str() {
            return Ok(EnsureResult::Forbidden);
        }
        let repo = match ServerRepository::parse(&request.install, &request.volume) {
            Ok(repo) => repo,
            Err(e) => {
                return Ok(EnsureResult::BadRequest { why: e.to_string() });
            }
        };
        let Ok(id) = uuid::Uuid::parse_str(&request.volume_id).map(VolumeId) else {
            return Ok(EnsureResult::BadRequest {
                why: format!("volumeId {:?} is not a UUID", request.volume_id),
            });
        };
        let _lock = self.lock(&repo)?;
        let dir = self.repo_dir(&repo);
        if dir.join("HEAD").exists() {
            let held = self.held(&dir)?;
            if held.id != id.0.hyphenated().to_string() {
                return Ok(EnsureResult::OtherVolume { held: held.id });
            }
            if self.born(&dir, &repo)? {
                return Ok(EnsureResult::Born);
            }
            let login = self.key.volume_login(&repo, id, held.generation);
            self.write_login(&repo, &login)?;
            return Ok(EnsureResult::Unborn { login });
        }
        self.create(&repo, id, &install)?;
        let login = self.key.volume_login(&repo, id, 1);
        self.write_login(&repo, &login)?;
        Ok(EnsureResult::Created { login })
    }

    /// The repository made in a temporary directory with its config, then
    /// renamed in.
    fn create(
        &self,
        repo: &ServerRepository,
        id: VolumeId,
        install: &InstallId,
    ) -> Result<(), AdminError> {
        let dir = self.repo_dir(repo);
        let parent = dir.parent().unwrap_or(Path::new("/"));
        make_dir(parent, 0o2770)?;
        let tmp = parent.join(format!(".{}.creating", repo.volume().as_str()));
        if tmp.exists() {
            fs::remove_dir_all(&tmp).map_err(io_error(format!("removing {}", tmp.display())))?;
        }
        let tmp_text = tmp.display().to_string();
        let out = Command::new(&self.git)
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("HOME", "/nonexistent")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["init", "--quiet", "--bare", "--shared=group", &tmp_text])
            .output()
            .map_err(io_error(format!("running {}", self.git.display())))?;
        if !out.status.success() {
            return Err(AdminError::Refused(format!(
                "git init {tmp_text}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        for (key, value) in [
            ("agentfs.volumeId", id.0.hyphenated().to_string()),
            ("agentfs.createdBy", install.as_str().to_owned()),
            ("agentfs.createdAt", now),
            ("agentfs.generation", "1".to_owned()),
        ] {
            self.git_ok(&tmp, &["config", key, &value])?;
        }
        fs::rename(&tmp, &dir).map_err(io_error(format!("renaming {tmp_text} in")))?;
        fs::File::open(parent)
            .and_then(|d| d.sync_all())
            .map_err(io_error(format!("syncing {}", parent.display())))
    }

    /// Every repository of `install` whose volume name starts with
    /// `prefix`, in name order.
    ///
    /// # Errors
    ///
    /// [`AdminError`].
    pub fn list(&self, install: &InstallId, prefix: &str) -> Result<Vec<Listed>, AdminError> {
        let dir = self.root.repos().join(install.as_str());
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(io_error(format!("reading {}", dir.display()))(e)),
        };
        let mut found = Vec::new();
        for entry in entries {
            let entry = entry.map_err(io_error(format!("reading {}", dir.display())))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(volume) = name.strip_suffix(".git") else {
                continue;
            };
            if !volume.starts_with(prefix) {
                continue;
            }
            let Ok(repo) = ServerRepository::parse(install.as_str(), volume) else {
                continue;
            };
            let path = entry.path();
            let held = self.held(&path).ok();
            found.push(Listed {
                volume_id: held.as_ref().map(|h| h.id.clone()),
                generation: held.map_or(0, |h| h.generation),
                born: self.born(&path, &repo)?,
                repo,
            });
        }
        found.sort_by(|a, b| a.repo.cmp(&b.repo));
        Ok(found)
    }

    /// `repo`'s current login, its login file written again; with
    /// `rotate`, the generation moved first (the old login stops working
    /// at once), recorded with `actor` and the time.
    ///
    /// # Errors
    ///
    /// [`AdminError::Refused`] for no such repository.
    pub fn login(
        &self,
        repo: &ServerRepository,
        rotate: bool,
        actor: &str,
    ) -> Result<Login, AdminError> {
        let _lock = self.lock(repo)?;
        let dir = self.repo_dir(repo);
        if !dir.join("HEAD").exists() {
            return Err(AdminError::Refused(format!(
                "the server has no repository {repo}"
            )));
        }
        let held = self.held(&dir)?;
        let id = uuid::Uuid::parse_str(&held.id).map(VolumeId).map_err(|_| {
            AdminError::Refused(format!("{}: agentfs.volumeId is no UUID", dir.display()))
        })?;
        let mut generation = held.generation;
        if rotate && !self.born(&dir, repo)? {
            return Err(AdminError::Refused(format!(
                "{repo} is unborn: its volume's CreateVolume may still be making it with its \
                 login, whose Secret a rotation would not reach. Rotate it once it holds its \
                 root"
            )));
        }
        if rotate {
            generation += 1;
            let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
            for (key, value) in [
                ("agentfs.generation", generation.to_string()),
                ("agentfs.changedBy", actor.to_owned()),
                ("agentfs.changedAt", now),
            ] {
                self.git_ok(&dir, &["config", key, &value])?;
            }
        }
        let login = self.key.volume_login(repo, id, generation);
        self.write_login(repo, &login)?;
        Ok(login)
    }
}

/// A `Basic` header's username and password.
fn basic_auth(header: &str) -> Option<(String, String)> {
    let encoded = header.strip_prefix("Basic ")?.trim();
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .ok()?;
    let text = String::from_utf8(decoded).ok()?;
    let (user, password) = text.split_once(':')?;
    Some((user.to_owned(), password.to_owned()))
}

/// Serves [`Admin::ensure`] on the Unix socket `socket` (mode 0660, for
/// nginx's group) until `shutdown`.
///
/// # Errors
///
/// [`AdminError::Io`] when the socket cannot be bound.
pub async fn serve(
    admin: Arc<Admin>,
    socket: &Path,
    shutdown: impl std::future::Future<Output = ()>,
) -> Result<(), AdminError> {
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use tokio_stream::StreamExt as _;

    match fs::remove_file(socket) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            return Err(io_error(format!("removing {}", socket.display()))(e));
        }
        _ => {}
    }
    let mut listener = agentfs_os::listening_socket::Listener::bind(socket)
        .and_then(agentfs_os::listening_socket::Listener::into_async)
        .map_err(io_error(format!("binding {}", socket.display())))?;
    fs::set_permissions(socket, fs::Permissions::from_mode(0o660)).map_err(io_error(format!(
        "setting the mode of {}",
        socket.display()
    )))?;
    eprintln!(
        "server-admin {} serving {} on {}",
        env!("CARGO_PKG_VERSION"),
        admin.root().0.display(),
        socket.display()
    );
    tokio::pin!(shutdown);
    loop {
        let stream = tokio::select! {
            () = &mut shutdown => return Ok(()),
            accepted = listener.next() => match accepted {
                Some(Ok(stream)) => stream,
                Some(Err(e)) => {
                    eprintln!("server-admin: accept: {e}");
                    continue;
                }
                None => return Ok(()),
            },
        };
        let admin = Arc::clone(&admin);
        tokio::spawn(async move {
            let service = service_fn(move |req| handle(Arc::clone(&admin), req));
            if let Err(e) = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await
            {
                eprintln!("server-admin: connection: {e}");
            }
        });
    }
}

/// The largest request body read.
const MAX_BODY: usize = 64 * 1024;

async fn handle(
    admin: Arc<Admin>,
    req: hyper::Request<hyper::body::Incoming>,
) -> Result<hyper::Response<http_body_util::Full<hyper::body::Bytes>>, std::convert::Infallible> {
    use http_body_util::BodyExt as _;

    let respond = |status: u16, body: Vec<u8>| {
        let mut response = hyper::Response::new(http_body_util::Full::new(body.into()));
        *response.status_mut() =
            hyper::StatusCode::from_u16(status).unwrap_or(hyper::StatusCode::INTERNAL_SERVER_ERROR);
        response.headers_mut().insert(
            hyper::header::CONTENT_TYPE,
            hyper::header::HeaderValue::from_static("application/json"),
        );
        Ok(response)
    };
    if req.method() != hyper::Method::POST || req.uri().path() != ENSURE_PATH {
        return respond(404, b"{}".to_vec());
    }
    let authorization = req
        .headers()
        .get(hyper::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let body = match http_body_util::Limited::new(req.into_body(), MAX_BODY)
        .collect()
        .await
    {
        Ok(body) => body.to_bytes(),
        Err(_) => return respond(413, b"{}".to_vec()),
    };
    let result = tokio::task::spawn_blocking(move || {
        let result = admin.ensure(authorization.as_deref(), &body);
        let asked = serde_json::from_slice::<EnsureRequest>(&body)
            .map(|r| format!("{}/{}", r.install, r.volume))
            .unwrap_or_default();
        let kind = serde_json::to_value(&result)
            .ok()
            .and_then(|v| v.get("kind").and_then(|k| k.as_str()).map(str::to_owned))
            .unwrap_or_default();
        eprintln!("server-admin: ensure {asked}: {kind}");
        result
    })
    .await
    .unwrap_or_else(|e| EnsureResult::Failed {
        why: format!("the request's task: {e}"),
    });
    let status = result.status();
    respond(status, serde_json::to_vec(&result).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        _dir: tempfile::TempDir,
        admin: Admin,
        east: Login,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let root = ServerRoot(dir.path().to_path_buf());
        root.prepare().unwrap();
        root.key_or_make().unwrap();
        let admin = Admin::open(root, PathBuf::from("git")).unwrap();
        let east = admin
            .install_add(&InstallId::parse("east").unwrap())
            .unwrap();
        Fixture {
            _dir: dir,
            admin,
            east,
        }
    }

    fn header(login: &Login) -> String {
        format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD
                .encode(format!("{}:{}", login.username, login.password))
        )
    }

    fn body(install: &str, volume: &str, id: u128) -> Vec<u8> {
        serde_json::to_vec(&EnsureRequest {
            install: install.into(),
            volume: volume.into(),
            volume_id: uuid::Uuid::from_u128(id).hyphenated().to_string(),
        })
        .unwrap()
    }

    #[test]
    fn a_create_then_a_retry_get_one_login_until_the_repository_is_born() {
        let f = fixture();
        let auth = header(&f.east);
        let EnsureResult::Created { login } = f.admin.ensure(Some(&auth), &body("east", "v", 1))
        else {
            panic!("not created")
        };
        assert_eq!(login.username, "east/v");
        let repo = ServerRepository::parse("east", "v").unwrap();
        let dir = f.admin.root().repos().join(repo.path());
        assert!(dir.join("HEAD").exists());
        let line = fs::read_to_string(f.admin.root().logins().join(repo.login_file())).unwrap();
        assert!(line.starts_with("east/v:{SSHA}"), "{line}");
        let config = |key: &str| f.admin.git_ok(&dir, &["config", "--get", key]).unwrap();
        assert_eq!(config("agentfs.createdBy"), "east");
        assert_eq!(config("agentfs.generation"), "1");
        assert_eq!(
            config("agentfs.volumeId"),
            uuid::Uuid::from_u128(1).hyphenated().to_string()
        );
        assert!(!config("agentfs.createdAt").is_empty());
        assert_eq!(
            f.admin.ensure(Some(&auth), &body("east", "v", 1)),
            EnsureResult::Unborn {
                login: login.clone()
            }
        );
        // Another volume's id is refused, never adopted.
        assert_eq!(
            f.admin.ensure(Some(&auth), &body("east", "v", 2)),
            EnsureResult::OtherVolume {
                held: uuid::Uuid::from_u128(1).hyphenated().to_string()
            }
        );
        // Refs other than its root (a save a holder of its login pushed)
        // leave it unborn: born is a root, which only an init pushes.
        f.admin
            .git_ok(
                &dir,
                &[
                    "update-ref",
                    "refs/agentfs/v/v0/fenced/h/root",
                    &empty_commit(&f.admin, &dir),
                ],
            )
            .unwrap();
        assert_eq!(
            f.admin.ensure(Some(&auth), &body("east", "v", 1)),
            EnsureResult::Unborn {
                login: login.clone()
            }
        );
        // Born: adopted, and no login crosses the network again.
        f.admin
            .git_ok(
                &dir,
                &[
                    "update-ref",
                    "refs/agentfs/v/v0/root",
                    &empty_commit(&f.admin, &dir),
                ],
            )
            .unwrap();
        assert_eq!(
            f.admin.ensure(Some(&auth), &body("east", "v", 1)),
            EnsureResult::Born
        );
    }

    fn empty_commit(admin: &Admin, dir: &Path) -> String {
        let tree = admin
            .git_ok(dir, &["mktree", "--missing"])
            .unwrap_or_else(|_| "4b825dc642cb6eb9a060e54bf8d69288fbee4904".into());
        let out = Command::new("git")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .arg("--git-dir")
            .arg(dir)
            .args(["commit-tree", &tree, "-m", "root"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    /// An install login creates only under its own install, a wrong one
    /// is unauthorized, and a name that is no volume name never reaches a
    /// path.
    #[test]
    fn the_install_login_reaches_only_its_install() {
        let f = fixture();
        let west = f
            .admin
            .install_add(&InstallId::parse("west").unwrap())
            .unwrap();
        assert_eq!(
            f.admin
                .ensure(Some(&header(&f.east)), &body("west", "v", 1)),
            EnsureResult::Forbidden
        );
        assert!(matches!(
            f.admin.ensure(Some(&header(&west)), &body("west", "v", 1)),
            EnsureResult::Created { .. }
        ));
        let wrong = Login {
            username: "east".into(),
            password: west.password.clone(),
        };
        assert_eq!(
            f.admin.ensure(Some(&header(&wrong)), &body("east", "v", 1)),
            EnsureResult::Unauthorized
        );
        assert_eq!(
            f.admin.ensure(None, &body("east", "v", 1)),
            EnsureResult::Unauthorized
        );
        for volume in ["..", "a/b", "%2e%2e"] {
            assert!(
                matches!(
                    f.admin
                        .ensure(Some(&header(&f.east)), &body("east", volume, 1)),
                    EnsureResult::BadRequest { .. }
                ),
                "{volume}"
            );
        }
        let mut made: Vec<String> = fs::read_dir(f.admin.root().repos())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        made.sort();
        assert_eq!(
            made,
            ["west"],
            "nothing made outside an install's own directory"
        );
        // A second install of a taken name is refused.
        assert!(
            f.admin
                .install_add(&InstallId::parse("east").unwrap())
                .is_err()
        );
    }

    #[test]
    fn a_rotation_moves_the_generation_and_the_login() {
        let f = fixture();
        let auth = header(&f.east);
        let EnsureResult::Created { login } = f.admin.ensure(Some(&auth), &body("east", "v", 1))
        else {
            panic!("not created")
        };
        let repo = ServerRepository::parse("east", "v").unwrap();
        assert_eq!(f.admin.login(&repo, false, "op").unwrap(), login);
        let dir = f.admin.root().repos().join(repo.path());
        // An unborn repository's login is not rotated: CreateVolume's
        // retry would push with a login its Secret does not hold.
        assert!(matches!(
            f.admin.login(&repo, true, "op"),
            Err(AdminError::Refused(why)) if why.contains("unborn")
        ));
        let root = empty_commit(&f.admin, &dir);
        f.admin
            .git_ok(&dir, &["update-ref", "refs/agentfs/v/v0/root", &root])
            .unwrap();
        let rotated = f.admin.login(&repo, true, "op").unwrap();
        assert_ne!(rotated.password, login.password);
        assert_eq!(
            f.admin
                .git_ok(&dir, &["config", "--get", "agentfs.generation"])
                .unwrap(),
            "2"
        );
        assert_eq!(
            f.admin
                .git_ok(&dir, &["config", "--get", "agentfs.changedBy"])
                .unwrap(),
            "op"
        );
        let listed = f
            .admin
            .list(&InstallId::parse("east").unwrap(), "")
            .unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].generation, 2);
        assert!(listed[0].born);
        assert!(
            f.admin
                .login(&ServerRepository::parse("east", "w").unwrap(), false, "op")
                .is_err()
        );
    }

    /// A fault on the server's side (here its locks' directory is a
    /// file) is a server error, 500, never a bad request.
    #[test]
    fn a_server_fault_is_a_server_error() {
        let f = fixture();
        fs::create_dir_all(f.admin.root().locks()).unwrap();
        fs::write(f.admin.root().locks().join("east"), b"").unwrap();
        let answer = f
            .admin
            .ensure(Some(&header(&f.east)), &body("east", "v", 1));
        assert!(matches!(answer, EnsureResult::Failed { .. }), "{answer:?}");
        assert_eq!(answer.status(), 500);
    }

    /// `install rotate` moves an install's generation: its old login is
    /// refused at once, the new one served; an install never added is
    /// refused.
    #[test]
    fn an_install_rotation_refuses_the_old_login() {
        let f = fixture();
        let east = InstallId::parse("east").unwrap();
        let rotated = f.admin.install_rotate(&east).unwrap();
        assert_ne!(rotated.password, f.east.password);
        assert_eq!(
            f.admin
                .ensure(Some(&header(&f.east)), &body("east", "v", 1)),
            EnsureResult::Unauthorized
        );
        assert!(matches!(
            f.admin
                .ensure(Some(&header(&rotated)), &body("east", "v", 1)),
            EnsureResult::Created { .. }
        ));
        assert!(
            f.admin
                .install_rotate(&InstallId::parse("west").unwrap())
                .is_err()
        );
    }

    /// The setup's own install: added by the setup when missing and its
    /// login read again at each start, while an install `install add` made
    /// (another cluster's) is never taken over by a setup.
    #[test]
    fn the_setup_takes_only_its_own_install() {
        let f = fixture();
        let own = InstallId::parse("own").unwrap();
        let first = f.admin.setup_install_login(&own).unwrap();
        assert_eq!(f.admin.setup_install_login(&own).unwrap(), first);
        let rotated = f.admin.install_rotate(&own).unwrap();
        assert_eq!(f.admin.setup_install_login(&own).unwrap(), rotated);
        let east = InstallId::parse("east").unwrap();
        assert!(matches!(
            f.admin.setup_install_login(&east),
            Err(AdminError::Refused(why)) if why.contains("install add")
        ));
    }

    #[test]
    fn the_key_and_logins_are_private_to_their_readers() {
        let f = fixture();
        let mode = |p: PathBuf| fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode(f.admin.root().key()), 0o600);
        assert_eq!(mode(f.admin.root().admin()), 0o700);
        let _ = f
            .admin
            .ensure(Some(&header(&f.east)), &body("east", "v", 1));
        assert_eq!(mode(f.admin.root().logins().join("east/v")), 0o640);
    }

    #[test]
    fn basic_auth_parses_its_header() {
        assert_eq!(
            basic_auth("Basic ZWFzdDpwdw=="),
            Some(("east".into(), "pw".into()))
        );
        assert_eq!(basic_auth("Bearer x"), None);
        assert_eq!(basic_auth("Basic !!!"), None);
    }
}
