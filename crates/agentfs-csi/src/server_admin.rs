//! The chart's git server's admin service (`agentfs-csi server-admin`,
//! docs/helm.md "The git server", docs/runbooks/home-server.md): it makes
//! each volume's repository and holds its logins' hashes, and nothing else
//! does.
//!
//! It runs in its own container of the server pod, holds no Kubernetes
//! token, and listens on a Unix socket only nginx reaches ([`serve`]):
//! `POST /admin/v1/ensure`, `POST /admin/v1/commit` and `POST
//! /admin/v1/revoke`, each with an install login it checks itself, and the
//! ref watch (`GET /admin/v1/watch/..`, nginx checking the volume's login)
//! with its notices (`POST /admin/v1/notify`, from the `post-receive`
//! hook), `crate::server_watch`. The operator runs its other commands in that
//! container (`list`, `install add`, `install rotate`, `rotate begin`,
//! `rotate finish`, `resolve`). Its files, under the server's claim
//! ([`ServerRoot`]):
//!
//! - `repos/<install>/<id>.git`: the repositories, served by git
//!   http-backend; each one's config holds what it is
//!   (`agentfs.volume`, `agentfs.volumeId`, `agentfs.role`, and
//!   `agentfs.livePatches` when its claim asks for live patches) and its audit
//!   fields (`agentfs.createdBy`, `agentfs.createdAt`, and
//!   `agentfs.changedBy`, `agentfs.changedAt` once its logins change), and
//!   `agentfs.loginsCommitted` once a create's Secret names its logins
//!   (`sealed`, or `true` once the Secret's commit removed every other);
//! - `logins/<install>/<id>.writer`: its writers' nginx lines, and
//!   `logins/<install>/<id>.producer` its producers' (mode 0640, read by
//!   nginx's group), one `<user>:{SSHA}..` line per login: hashes only,
//!   sent by the provisioner, which made the logins. A rotation adds a
//!   login's next generation (`rotate begin`), and both are valid until
//!   `rotate finish` removes the older once the home holds nothing the old
//!   login wrote last;
//! - `admin/installs/<install>`: each install login's hash, with
//!   `admin/installs/<install>.setup` marking the install the chart's setup
//!   added; nginx reads neither.
//!
//! One lock per repository orders the requests on it. A create makes the
//! repository in a temporary directory with its config, renames it in, then
//! writes its login files: a crash leaves no repository, or one whose
//! logins a retry adds.
//!
//! The server is the one record of which logins a volume's Secret may
//! name, without reading the Secret: until a create commits, ensure only
//! adds (each attempt's logins of its own generation, a held user never
//! overwritten), so whichever create's Secret the Kubernetes API makes,
//! the server holds its logins. That create's commit then removes every
//! other attempt's (a create that found a producer Secret an earlier
//! attempt made names only its writer and asks to keep every producer
//! login, `keep`), and from then on ensure adds none; so does a seal, by a
//! create that found the Secret made, which removes nothing and leaves the
//! removal to the Secret's own commit, whichever comes first. Only a revoke
//! (the claim deleted) uncommits. At the server's start, before it serves, the setup
//! removes every ref lock a killed receive-pack left
//! ([`ServerRoot::clear_stale_locks`]): one replica, so none is live then.

use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;

use agentfs_contracts::identity::{
    InstallId, LIVE_PATCHES_KEY, LoginKind, LoginUser, Role, ServerPath,
};
use agentfs_contracts::name::VolumeName;
use agentfs_contracts::replication::line::{self, LineState};
use agentfs_contracts::replication::{CommitId, HomeName, Prefix};
use base64::Engine as _;

use crate::server_home::{
    COMMIT_PATH, CommitRequest, CommitResult, ENSURE_PATH, EnsureLogin, EnsureRequest,
    EnsureResult, Login, LoginHash, REVOKE_PATH, RevokeRequest, RevokeResult, htpasswd_line,
    random_password,
};

/// The repository config key set once a create's Secret names its logins:
/// [`SEALED`] by a create that found the Secret made, [`PRUNED`] by the
/// commit of the create that made it, which removed every other login.
const COMMITTED: &str = "agentfs.loginsCommitted";
/// [`COMMITTED`]'s value after a seal: no ensure adds a login, and the
/// Secret's own commit still removes the others.
const SEALED: &str = "sealed";
/// [`COMMITTED`]'s value once the Secret's logins alone are held.
const PRUNED: &str = "true";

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
    /// A rotation's finish before the home allows it: the operator runs it
    /// again (exit 75).
    #[error("the rotation is not finished yet: {why}")]
    RotationPending { why: String },
    /// `resolve` of a ref that is not one of the volume's `fenced/*` or
    /// `diverged/*` saves.
    #[error("{name} is not a fenced/ or diverged/ save of this repository's volume")]
    NotResolvable { name: String },
}

/// A rotation finished: the login kept, and the older ones removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rotated {
    pub user: LoginUser,
    pub removed: Vec<LoginUser>,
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

    /// The repository `path`'s directory.
    pub fn repo(&self, path: &ServerPath) -> PathBuf {
        self.repos().join(path.to_string())
    }

    /// The login file nginx checks `kind`'s logins of `path` against:
    /// `<install>/<id>.writer` for writers (the location `/git/`),
    /// `<install>/<id>.producer` for producers (`/inbox/`).
    pub fn login_file(&self, path: &ServerPath, kind: LoginKind) -> PathBuf {
        let id = path.volume().0.hyphenated();
        self.logins()
            .join(path.install().as_str())
            .join(format!("{id}.{}", kind.as_str()))
    }

    /// Removes every ref lock a killed receive-pack left in a repository
    /// (each `*.lock` under its `refs/`, and its `packed-refs.lock`), which
    /// would refuse every later write: run at the server's start, before it
    /// serves, when no receive-pack runs (one replica). The paths removed.
    ///
    /// # Errors
    ///
    /// [`AdminError::Io`].
    pub fn clear_stale_locks(&self) -> Result<Vec<PathBuf>, AdminError> {
        fn locks_under(dir: &Path, found: &mut Vec<PathBuf>) -> Result<(), AdminError> {
            let entries = match fs::read_dir(dir) {
                Ok(entries) => entries,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(io_error(format!("reading {}", dir.display()))(e)),
            };
            for entry in entries {
                let entry = entry.map_err(io_error(format!("reading {}", dir.display())))?;
                let path = entry.path();
                let kind = entry
                    .file_type()
                    .map_err(io_error(format!("reading {}", path.display())))?;
                if kind.is_dir() {
                    locks_under(&path, found)?;
                } else if path.extension().is_some_and(|e| e == "lock") {
                    found.push(path);
                }
            }
            Ok(())
        }
        let mut found = Vec::new();
        let installs = match fs::read_dir(self.repos()) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(found),
            Err(e) => return Err(io_error(format!("reading {}", self.repos().display()))(e)),
        };
        for install in installs {
            let install = install
                .map_err(io_error("reading the repositories"))?
                .path();
            if !install.is_dir() {
                continue;
            }
            for repo in fs::read_dir(&install)
                .map_err(io_error(format!("reading {}", install.display())))?
            {
                let repo = repo
                    .map_err(io_error(format!("reading {}", install.display())))?
                    .path();
                if !repo.join("HEAD").exists() {
                    continue;
                }
                locks_under(&repo.join("refs"), &mut found)?;
                let packed = repo.join("packed-refs.lock");
                if packed.exists() {
                    found.push(packed);
                }
            }
        }
        for lock in &found {
            remove_file(lock)?;
        }
        Ok(found)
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
    sync_dir(dir)
}

fn sync_dir(dir: &Path) -> Result<(), AdminError> {
    fs::File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(io_error(format!("syncing {}", dir.display())))
}

fn remove_file(path: &Path) -> Result<bool, AdminError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(io_error(format!("removing {}", path.display()))(e)),
    }
}

/// The lines of a login file: each user and its hash, in file order.
/// A login file's lines, each a user and its hash.
type LoginLines = Vec<(String, String)>;

fn read_logins(path: &Path) -> Result<LoginLines, AdminError> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(text
            .lines()
            .filter_map(|line| line.split_once(':'))
            .map(|(user, hash)| (user.to_owned(), hash.to_owned()))
            .collect()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(io_error(format!("reading {}", path.display()))(e)),
    }
}

/// One repository as `list` shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub path: ServerPath,
    pub volume: Option<String>,
    pub role: Option<String>,
    /// Every login user it holds, writers first.
    pub users: Vec<String>,
}

/// The admin service over the server's files.
pub struct Admin {
    root: ServerRoot,
    git: PathBuf,
}

/// A parsed ensure request.
struct Asked {
    path: ServerPath,
    role: Role,
    volume: VolumeName,
    logins: Vec<(LoginUser, LoginHash)>,
    /// Whether its producer logins get the `live` right.
    live: bool,
}

/// The time an audit field records.
fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

impl Admin {
    /// The service over `root`, running `git`.
    ///
    /// # Errors
    ///
    /// [`AdminError`].
    pub fn open(root: ServerRoot, git: PathBuf) -> Result<Self, AdminError> {
        root.prepare()?;
        Ok(Self { root, git })
    }

    pub fn root(&self) -> &ServerRoot {
        &self.root
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.git);
        command
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("HOME", "/nonexistent")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0");
        command
    }

    fn git(&self, git_dir: &Path, args: &[&str]) -> Result<Output, AdminError> {
        self.command()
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

    /// The ref list of `path`'s repository, one `<oid> <ref>` line each in
    /// ref order: what its watch answers (`crate::server_watch`). None when
    /// the repository is absent.
    ///
    /// # Errors
    ///
    /// [`AdminError`] when git fails.
    pub fn refs(&self, path: &ServerPath) -> Result<Option<String>, AdminError> {
        let dir = self.root.repo(path);
        if !dir.join("HEAD").exists() {
            return Ok(None);
        }
        let out = self.git(&dir, &["for-each-ref", "--format=%(objectname) %(refname)"])?;
        if !out.status.success() {
            return Err(AdminError::Refused(format!(
                "git for-each-ref in {}: {}",
                dir.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(Some(String::from_utf8_lossy(&out.stdout).into_owned()))
    }

    /// Whether the repository gives its producer logins the `live` right
    /// ([`LIVE_PATCHES_KEY`]).
    fn live_patches(&self, dir: &Path) -> Result<bool, AdminError> {
        Ok(self.config(dir, LIVE_PATCHES_KEY)?.as_deref() == Some("true"))
    }

    /// [`LIVE_PATCHES_KEY`] set to `true`, or removed.
    fn set_live_patches(&self, dir: &Path, live: bool) -> Result<(), AdminError> {
        if live {
            self.git_ok(dir, &["config", LIVE_PATCHES_KEY, "true"])?;
        } else {
            self.git_ok(dir, &["config", "--unset-all", LIVE_PATCHES_KEY])?;
        }
        Ok(())
    }

    /// A key of the repository's config; none when unset.
    fn config(&self, dir: &Path, key: &str) -> Result<Option<String>, AdminError> {
        self.read_opt(dir, &["config", "--get", key])
    }

    fn lock(&self, path: &ServerPath) -> Result<agentfs_os::file_lock::FileLock, AdminError> {
        let dir = self.root.locks().join(path.install().as_str());
        make_dir(&dir, 0o700)?;
        let file = dir.join(format!("{}.lock", path.volume().0.hyphenated()));
        let lock = agentfs_os::file_lock::FileLock::open(&file)
            .map_err(io_error(format!("opening {}", file.display())))?;
        agentfs_os::file_lock::FileLock::wait(lock, agentfs_os::file_lock::Mode::Exclusive)
            .map_err(io_error(format!("locking {}", file.display())))
    }

    /// An install's login hash; none for an install never added.
    fn install_hash(&self, install: &InstallId) -> Result<Option<String>, AdminError> {
        let path = self.root.installs().join(install.as_str());
        match fs::read_to_string(&path) {
            Ok(text) => Ok(Some(text.trim().to_owned())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(io_error(format!("reading {}", path.display()))(e)),
        }
    }

    /// A new random login for `name`, its hash written: the old one refused
    /// from now on.
    fn new_install_login(&self, name: &InstallId) -> Result<Login, AdminError> {
        let login = Login {
            username: name.as_str().to_owned(),
            password: random_password().map_err(AdminError::Refused)?,
        };
        write_atomic(
            &self.root.installs().join(name.as_str()),
            format!("{}\n", LoginHash::of(&login).as_str()).as_bytes(),
            0o600,
        )?;
        Ok(login)
    }

    /// Adds the install `name` and prints its login, random: refused when
    /// the server has an install of that name. The server keeps only its
    /// hash.
    ///
    /// # Errors
    ///
    /// [`AdminError::Refused`] for a name taken.
    pub fn install_add(&self, name: &InstallId) -> Result<Login, AdminError> {
        if self.install_hash(name)?.is_some() {
            return Err(AdminError::Refused(format!(
                "the server has an install named {name} already: give the new install another \
                 name (an install's name keeps its volumes apart from every other's)"
            )));
        }
        self.new_install_login(name)
    }

    /// The mark of an install the setup added, `installs/<name>.setup`
    /// (an install's name is a DNS label, so holds no `.`).
    fn setup_mark(&self, name: &InstallId) -> PathBuf {
        self.root.installs().join(format!("{name}.setup"))
    }

    /// The setup's own install `name`'s login: `current` (its Secret's, as
    /// the setup read it) while the server holds its hash, else a new one,
    /// the install added (and marked the setup's) when missing. An install
    /// `install add` made is another cluster's, never taken over: two
    /// clusters under one install name would share every repository.
    ///
    /// # Errors
    ///
    /// [`AdminError::Refused`] for an install `install add` made.
    pub fn setup_install_login(
        &self,
        name: &InstallId,
        current: Option<&Login>,
    ) -> Result<Login, AdminError> {
        let mark = self.setup_mark(name);
        let hash = self.install_hash(name)?;
        if hash.is_some() && !mark.exists() {
            return Err(AdminError::Refused(format!(
                "the server's install {name} was made by `install add` for another cluster: \
                 give this chart another server.install"
            )));
        }
        if let (Some(hash), Some(login)) = (&hash, current)
            && login.username == name.as_str()
            && LoginHash::of(login).as_str() == hash
        {
            return Ok(login.clone());
        }
        // Marked first: a setup cut short between the two finds the
        // install its own.
        write_atomic(&mark, b"", 0o600)?;
        self.new_install_login(name)
    }

    /// A new random login for the install `name`, its old one refused at
    /// once.
    ///
    /// # Errors
    ///
    /// [`AdminError::Refused`] for an install never added.
    pub fn install_rotate(&self, name: &InstallId) -> Result<Login, AdminError> {
        if self.install_hash(name)?.is_none() {
            return Err(AdminError::Refused(format!(
                "the server has no install named {name}"
            )));
        }
        self.new_install_login(name)
    }

    /// The install a request's `Authorization` header logs in as, when its
    /// login's hash is the one the server holds.
    fn authorized(&self, header: Option<&str>) -> Result<Option<InstallId>, AdminError> {
        let Some((user, password)) = header.and_then(basic_auth) else {
            return Ok(None);
        };
        let Ok(install) = InstallId::parse(&user) else {
            return Ok(None);
        };
        let given = LoginHash::of(&Login {
            username: user,
            password,
        });
        Ok(match self.install_hash(&install)? {
            Some(hash) if given.as_str() == hash => Some(install),
            _ => None,
        })
    }

    /// The answer to one ensure request (the module's docs): the
    /// repository made, or found for the same volume, and each login's hash
    /// held beside the ones held; a user the server holds another hash for
    /// is `LoginMismatch`, never overwritten, and a login not held of a
    /// repository whose logins are committed is `Committed`.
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
        let asked = match asked(&request) {
            Ok(asked) => asked,
            Err(why) => return Ok(EnsureResult::BadRequest { why }),
        };
        if *asked.path.install() != install {
            return Ok(EnsureResult::Forbidden);
        }
        let _lock = self.lock(&asked.path)?;
        let dir = self.root.repo(&asked.path);
        let id = asked.path.volume().0.hyphenated().to_string();
        let mut committed = false;
        let created = if dir.join("HEAD").exists() {
            let held = self.config(&dir, "agentfs.volumeId")?.unwrap_or_default();
            if held != id {
                return Ok(EnsureResult::OtherVolume { held });
            }
            let role = self.config(&dir, "agentfs.role")?.unwrap_or_default();
            if role != asked.role.as_str() {
                return Ok(EnsureResult::BadRequest {
                    why: format!(
                        "repository {} was made as a {role} repository, not {}",
                        asked.path,
                        asked.role.as_str()
                    ),
                });
            }
            committed = self.config(&dir, COMMITTED)?.is_some();
            // Frozen once its CreateVolume committed: a later ensure (none
            // runs for a claim whose CreateVolume returned) changes nothing.
            if !committed && self.live_patches(&dir)? != asked.live {
                self.set_live_patches(&dir, asked.live)?;
                self.changed(&dir, install.as_str())?;
            }
            false
        } else {
            self.create(&asked, &install)?;
            true
        };
        match self.hold_logins(&asked.path, &asked.logins, committed)? {
            Held::All { added } => {
                if added && !created {
                    self.changed(&dir, install.as_str())?;
                }
            }
            Held::Mismatch { user } => return Ok(EnsureResult::LoginMismatch { user }),
            Held::Committed => return Ok(EnsureResult::Committed),
        }
        Ok(if created {
            EnsureResult::Created
        } else {
            EnsureResult::Exists
        })
    }

    /// Adds each login's line to its file beside the lines held, with
    /// nothing written unless every login is held or added: a user held
    /// with another hash is never overwritten (`Mismatch`), and nothing is
    /// added once the logins are `committed`.
    fn hold_logins(
        &self,
        path: &ServerPath,
        logins: &[(LoginUser, LoginHash)],
        committed: bool,
    ) -> Result<Held, AdminError> {
        let mut files = Vec::new();
        for kind in [LoginKind::Writer, LoginKind::Producer] {
            let file = self.root.login_file(path, kind);
            let mut lines = read_logins(&file)?;
            let mut changed = false;
            for (user, hash) in logins.iter().filter(|(u, _)| u.kind == kind) {
                let name = user.to_string();
                match lines.iter().find(|(held, _)| *held == name) {
                    Some((_, held)) if held == hash.as_str() => {}
                    Some(_) => return Ok(Held::Mismatch { user: name }),
                    None if committed => return Ok(Held::Committed),
                    None => {
                        lines.push((name, hash.as_str().to_owned()));
                        changed = true;
                    }
                }
            }
            if changed {
                files.push((file, lines));
            }
        }
        let added = !files.is_empty();
        for (file, lines) in files {
            self.write_logins(&file, &lines)?;
        }
        Ok(Held::All { added })
    }

    /// The answer to one commit request ([`CommitRequest`]): every login it
    /// names must be held with its hash, and the logins are committed. The
    /// first commit that names logins (the Secrets') removes every other
    /// login, even after a seal, but those of a kind it keeps
    /// ([`CommitRequest::keep`]); a seal, and any commit after that first,
    /// removes nothing. A commit that names a login of a kind it keeps is
    /// refused.
    pub fn commit(&self, authorization: Option<&str>, body: &[u8]) -> CommitResult {
        match self.try_commit(authorization, body) {
            Ok(result) => result,
            Err(e) => {
                eprintln!("server-admin: commit failed: {e}");
                CommitResult::Failed {
                    why: "the server could not commit the logins; its log has why".into(),
                }
            }
        }
    }

    fn try_commit(
        &self,
        authorization: Option<&str>,
        body: &[u8],
    ) -> Result<CommitResult, AdminError> {
        let Some(install) = self.authorized(authorization)? else {
            return Ok(CommitResult::Unauthorized);
        };
        let request: CommitRequest = match serde_json::from_slice(body) {
            Ok(request) => request,
            Err(e) => {
                return Ok(CommitResult::BadRequest {
                    why: format!("the request: {e}"),
                });
            }
        };
        let path = match ServerPath::parse(&request.path) {
            Ok(path) => path,
            Err(e) => return Ok(CommitResult::BadRequest { why: e.to_string() }),
        };
        if request.install != install.as_str() || *path.install() != install {
            return Ok(CommitResult::Forbidden);
        }
        let named = match logins_of(&path, &request.logins) {
            Ok(named) => named,
            Err(why) => return Ok(CommitResult::BadRequest { why }),
        };
        let kept: Vec<LoginKind> = request.keep.iter().map(|k| k.kind()).collect();
        if let Some((user, _)) = named.iter().find(|(u, _)| kept.contains(&u.kind)) {
            return Ok(CommitResult::BadRequest {
                why: format!(
                    "the commit names login {user} and keeps every {} login",
                    user.kind.as_str()
                ),
            });
        }
        let names: Vec<String> = named.iter().map(|(user, _)| user.to_string()).collect();
        let _lock = self.lock(&path)?;
        let dir = self.root.repo(&path);
        if !dir.join("HEAD").exists() {
            return Ok(CommitResult::Absent);
        }
        let held = self.config(&dir, COMMITTED)?;
        let done = held.as_deref() == Some(PRUNED);
        let mut pruned = Vec::new();
        for kind in [LoginKind::Writer, LoginKind::Producer] {
            let file = self.root.login_file(&path, kind);
            let lines = read_logins(&file)?;
            for (user, hash) in named.iter().filter(|(u, _)| u.kind == kind) {
                let name = user.to_string();
                if !lines.iter().any(|(u, h)| *u == name && h == hash.as_str()) {
                    return Ok(CommitResult::NotHeld { user: name });
                }
            }
            // A kind the commit keeps (`keep`) keeps every login: a
            // producer Secret an earlier attempt made holds one of them.
            if done || named.is_empty() || kept.contains(&kind) {
                continue;
            }
            let mine: LoginLines = lines
                .iter()
                .filter(|(user, _)| names.contains(user))
                .cloned()
                .collect();
            if mine.len() < lines.len() {
                pruned.push((file, mine));
            }
        }
        for (file, lines) in pruned {
            self.write_logins(&file, &lines)?;
        }
        let value = match held.as_deref() {
            Some(PRUNED) => PRUNED,
            _ if !named.is_empty() => PRUNED,
            _ => SEALED,
        };
        if held.as_deref() != Some(value) {
            self.git_ok(&dir, &["config", COMMITTED, value])?;
            self.changed(&dir, install.as_str())?;
        }
        Ok(CommitResult::Committed)
    }

    /// The repository made in a temporary directory with its config, then
    /// renamed in.
    fn create(&self, asked: &Asked, install: &InstallId) -> Result<(), AdminError> {
        let dir = self.root.repo(&asked.path);
        let parent = dir.parent().unwrap_or(Path::new("/"));
        make_dir(parent, 0o2770)?;
        let tmp = parent.join(format!(".{}.creating", asked.path.volume().0.hyphenated()));
        if tmp.exists() {
            fs::remove_dir_all(&tmp).map_err(io_error(format!("removing {}", tmp.display())))?;
        }
        let tmp_text = tmp.display().to_string();
        let out = self
            .command()
            .args(["init", "--quiet", "--bare", "--shared=group", &tmp_text])
            .output()
            .map_err(io_error(format!("running {}", self.git.display())))?;
        if !out.status.success() {
            return Err(AdminError::Refused(format!(
                "git init {tmp_text}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        for (key, value) in [
            ("agentfs.volume", asked.volume.as_str().to_owned()),
            (
                "agentfs.volumeId",
                asked.path.volume().0.hyphenated().to_string(),
            ),
            ("agentfs.role", asked.role.as_str().to_owned()),
            ("agentfs.createdBy", install.as_str().to_owned()),
            ("agentfs.createdAt", now()),
        ] {
            self.git_ok(&tmp, &["config", key, &value])?;
        }
        if asked.live {
            self.set_live_patches(&tmp, true)?;
        }
        fs::rename(&tmp, &dir).map_err(io_error(format!("renaming {tmp_text} in")))?;
        sync_dir(parent)
    }

    /// The answer to one revoke request: every login file of the
    /// repository removed, so nginx refuses each of its logins; the
    /// repository and its history kept (principle 7), its config recording
    /// who revoked them and when.
    pub fn revoke(&self, authorization: Option<&str>, body: &[u8]) -> RevokeResult {
        match self.try_revoke(authorization, body) {
            Ok(result) => result,
            Err(e) => {
                eprintln!("server-admin: revoke failed: {e}");
                RevokeResult::Failed {
                    why: "the server could not revoke the logins; its log has why".into(),
                }
            }
        }
    }

    fn try_revoke(
        &self,
        authorization: Option<&str>,
        body: &[u8],
    ) -> Result<RevokeResult, AdminError> {
        let Some(install) = self.authorized(authorization)? else {
            return Ok(RevokeResult::Unauthorized);
        };
        let request: RevokeRequest = match serde_json::from_slice(body) {
            Ok(request) => request,
            Err(e) => {
                return Ok(RevokeResult::BadRequest {
                    why: format!("the request: {e}"),
                });
            }
        };
        let path = match ServerPath::parse(&request.path) {
            Ok(path) => path,
            Err(e) => return Ok(RevokeResult::BadRequest { why: e.to_string() }),
        };
        if request.install != install.as_str() || *path.install() != install {
            return Ok(RevokeResult::Forbidden);
        }
        let _lock = self.lock(&path)?;
        let mut removed = false;
        for kind in [LoginKind::Writer, LoginKind::Producer] {
            removed |= remove_file(&self.root.login_file(&path, kind))?;
        }
        if let Some(dir) = self.root.login_file(&path, LoginKind::Writer).parent() {
            sync_dir(dir).ok();
        }
        let dir = self.root.repo(&path);
        if !dir.join("HEAD").exists() {
            return Ok(RevokeResult::Absent);
        }
        if self.config(&dir, COMMITTED)?.is_some() {
            self.git_ok(&dir, &["config", "--unset", COMMITTED])?;
            removed = true;
        }
        if removed {
            for (key, value) in [
                ("agentfs.changedBy", install.as_str().to_owned()),
                ("agentfs.changedAt", now()),
            ] {
                self.git_ok(&dir, &["config", key, &value])?;
            }
        }
        Ok(RevokeResult::Revoked)
    }

    /// The repository `path`, which must exist, with its volume's prefix
    /// and role.
    fn existing(&self, path: &ServerPath) -> Result<(PathBuf, Prefix, Role), AdminError> {
        let dir = self.root.repo(path);
        if !dir.join("HEAD").exists() {
            return Err(AdminError::Refused(format!(
                "the server has no repository {path}"
            )));
        }
        let get = |key: &str| -> Result<String, AdminError> {
            self.config(&dir, key)?
                .ok_or_else(|| AdminError::Refused(format!("repository {path} names no {key}")))
        };
        let volume = get("agentfs.volume")?;
        let volume = VolumeName::parse(&volume)
            .map_err(|e| AdminError::Refused(format!("agentfs.volume {volume:?}: {e}")))?;
        let role =
            Role::parse(&get("agentfs.role")?).map_err(|e| AdminError::Refused(e.to_string()))?;
        Ok((dir, Prefix::of(&volume), role))
    }

    /// The audit fields of a change to the repository's logins or refs.
    fn changed(&self, dir: &Path, by: &str) -> Result<(), AdminError> {
        for (key, value) in [
            ("agentfs.changedBy", by.to_owned()),
            ("agentfs.changedAt", now()),
        ] {
            self.git_ok(dir, &["config", key, &value])?;
        }
        Ok(())
    }

    /// The users of `kind` in `path`'s login file, oldest generation
    /// first, with every line of the file.
    fn generations(
        &self,
        path: &ServerPath,
        kind: LoginKind,
    ) -> Result<(Vec<LoginUser>, LoginLines), AdminError> {
        let lines = read_logins(&self.root.login_file(path, kind))?;
        let mut users: Vec<LoginUser> = lines
            .iter()
            .filter_map(|(user, _)| LoginUser::parse(user).ok())
            .filter(|user| user.kind == kind && user.volume == path.volume())
            .collect();
        users.sort_by_key(|user| user.generation);
        Ok((users, lines))
    }

    /// `rotate begin`: a new random login of `kind` for `path`, its
    /// generation one past the newest held, added beside the logins held,
    /// so both are valid until [`Admin::rotate_finish`]. The login is
    /// returned once; the server keeps only its hash.
    ///
    /// # Errors
    ///
    /// [`AdminError::Refused`] for a repository the server lacks, or whose
    /// logins of `kind` are revoked.
    pub fn rotate_begin(&self, path: &ServerPath, kind: LoginKind) -> Result<Login, AdminError> {
        let _lock = self.lock(path)?;
        let (dir, _, _) = self.existing(path)?;
        let (users, mut lines) = self.generations(path, kind)?;
        let newest = users.last().ok_or_else(|| {
            AdminError::Refused(format!(
                "repository {path} holds no {} login: it was revoked",
                kind.as_str()
            ))
        })?;
        let login = Login::generate(newest.next()).map_err(AdminError::Refused)?;
        lines.push((
            login.username.clone(),
            LoginHash::of(&login).as_str().to_owned(),
        ));
        self.write_logins(&self.root.login_file(path, kind), &lines)?;
        self.changed(&dir, "server-admin rotate begin")?;
        Ok(login)
    }

    /// `rotate finish`: the logins of `kind` older than the newest removed,
    /// once the home holds nothing an older writer login could still need
    /// (R1): its `line` released, or last moved by the newest login (its
    /// reflog's committer, which git http-backend names after the login),
    /// and no `fenced/*` save left. It waits on nothing: until then it is
    /// [`AdminError::RotationPending`], and the operator runs it again. A
    /// producer login's older generations are removed at once.
    ///
    /// # Errors
    ///
    /// [`AdminError::RotationPending`]; [`AdminError::Refused`] for a
    /// repository the server lacks or a login revoked.
    pub fn rotate_finish(&self, path: &ServerPath, kind: LoginKind) -> Result<Rotated, AdminError> {
        let _lock = self.lock(path)?;
        let (dir, prefix, role) = self.existing(path)?;
        let (users, lines) = self.generations(path, kind)?;
        let newest = *users.last().ok_or_else(|| {
            AdminError::Refused(format!(
                "repository {path} holds no {} login: it was revoked",
                kind.as_str()
            ))
        })?;
        let removed: Vec<LoginUser> = users[..users.len() - 1].to_vec();
        if removed.is_empty() {
            return Ok(Rotated {
                user: newest,
                removed,
            });
        }
        if kind == LoginKind::Writer && role == Role::Home {
            self.home_allows_finish(&dir, &prefix, &newest)?;
        }
        let old: Vec<String> = removed.iter().map(ToString::to_string).collect();
        let kept: Vec<(String, String)> = lines
            .into_iter()
            .filter(|(user, _)| !old.contains(user))
            .collect();
        self.write_logins(&self.root.login_file(path, kind), &kept)?;
        self.changed(&dir, "server-admin rotate finish")?;
        Ok(Rotated {
            user: newest,
            removed,
        })
    }

    /// Whether the home in `dir` lets a writer rotation to `newest` finish
    /// (the method above); [`AdminError::RotationPending`] naming why not.
    fn home_allows_finish(
        &self,
        dir: &Path,
        prefix: &Prefix,
        newest: &LoginUser,
    ) -> Result<(), AdminError> {
        let pending = |why: String| AdminError::RotationPending { why };
        let fenced = self.git_ok(
            dir,
            &[
                "for-each-ref",
                "--format=%(refname)",
                &format!("{}fenced/", prefix.refs()),
                &format!("{}fenced/", prefix.notes()),
            ],
        )?;
        if let Some(first) = fenced.lines().next() {
            return Err(pending(format!(
                "{first} is a fenced writer's save: resolve it first (`resolve --ref`)"
            )));
        }
        let line_ref = prefix.line();
        let Some(value) = self.read_opt(
            dir,
            &["rev-parse", "--verify", "--quiet", line_ref.as_str()],
        )?
        else {
            return Ok(());
        };
        let message = self.git_ok(dir, &["log", "-1", "--format=%B", &value])?;
        let state = line::decode(&message)
            .map_err(|e| AdminError::Refused(format!("{}: {e}", line_ref.as_str())))?
            .state();
        if state == LineState::Released {
            return Ok(());
        }
        let mover = self.git_ok(dir, &["log", "-g", "-1", "--format=%gn", line_ref.as_str()])?;
        if mover == newest.to_string() {
            return Ok(());
        }
        Err(pending(format!(
            "{} is held and was last moved by {}, not {newest}: restart the volume's pod with \
             the new login, then run this again",
            line_ref.as_str(),
            if mover.is_empty() {
                "an unknown login"
            } else {
                mover.as_str()
            }
        )))
    }

    /// `args`' output, trimmed; none when git exits 1 (a key or a ref
    /// that is not there).
    fn read_opt(&self, dir: &Path, args: &[&str]) -> Result<Option<String>, AdminError> {
        let out = self.git(dir, args)?;
        match out.status.code() {
            Some(0) => Ok(Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())),
            Some(1) => Ok(None),
            _ => Err(AdminError::Refused(format!(
                "git {} in {}: {}",
                args.join(" "),
                dir.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            ))),
        }
    }

    /// `resolve`: one `fenced/*` or `diverged/*` save of the volume's
    /// prefix deleted at the operator's request, once the operator has
    /// kept what it holds (docs/runbooks/home-server.md); its value
    /// returned. Any other ref is never deleted (principle 7).
    ///
    /// # Errors
    ///
    /// [`AdminError::NotResolvable`] for any other ref, or one the
    /// repository lacks.
    pub fn resolve(&self, path: &ServerPath, name: &str) -> Result<CommitId, AdminError> {
        let _lock = self.lock(path)?;
        let (dir, prefix, _) = self.existing(path)?;
        let not = || AdminError::NotResolvable {
            name: name.to_owned(),
        };
        let rest = name
            .strip_prefix(prefix.refs().as_str())
            .or_else(|| name.strip_prefix(prefix.notes().as_str()))
            .ok_or_else(not)?;
        let save = match prefix.classify(name) {
            Some(HomeName::Fenced) => true,
            Some(HomeName::Other) => rest.starts_with("diverged/"),
            _ => false,
        };
        if !save {
            return Err(not());
        }
        let value = self
            .read_opt(&dir, &["rev-parse", "--verify", "--quiet", name])?
            .ok_or_else(not)?;
        let commit: CommitId = value
            .parse()
            .map_err(|e| AdminError::Refused(format!("{name}: {e}")))?;
        self.git_ok(&dir, &["update-ref", "-d", name, &value])?;
        self.changed(&dir, "server-admin resolve")?;
        Ok(commit)
    }

    /// `lines` written as the login file `file`, its hashes in nginx's form.
    fn write_logins(&self, file: &Path, lines: &[(String, String)]) -> Result<(), AdminError> {
        if let Some(dir) = file.parent() {
            make_dir(dir, 0o2750)?;
        }
        let text: String = lines
            .iter()
            .filter_map(|(user, hash)| {
                Some(htpasswd_line(
                    &LoginUser::parse(user).ok()?,
                    &LoginHash::parse(hash)?,
                ))
            })
            .collect();
        write_atomic(file, text.as_bytes(), 0o640)
    }

    /// Every repository of `install`, in path order: its volume, role and
    /// login users.
    ///
    /// # Errors
    ///
    /// [`AdminError`].
    pub fn list(&self, install: &InstallId) -> Result<Vec<Listed>, AdminError> {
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
            let Ok(path) = ServerPath::parse(&format!("{install}/{name}")) else {
                continue;
            };
            let repo = entry.path();
            let mut users = Vec::new();
            for kind in [LoginKind::Writer, LoginKind::Producer] {
                users.extend(
                    read_logins(&self.root.login_file(&path, kind))?
                        .into_iter()
                        .map(|(user, _)| user),
                );
            }
            found.push(Listed {
                volume: self.config(&repo, "agentfs.volume").ok().flatten(),
                role: self.config(&repo, "agentfs.role").ok().flatten(),
                users,
                path,
            });
        }
        found.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(found)
    }
}

/// What [`Admin::hold_logins`] did.
enum Held {
    /// Every login held, `added` whether any line was written.
    All { added: bool },
    /// A user held with another hash.
    Mismatch { user: String },
    /// A login not held, of committed logins.
    Committed,
}

/// A request's logins parsed: each a login of `path`'s volume, named once,
/// with a hash of [`LoginHash::of`]'s form.
fn logins_of(
    path: &ServerPath,
    logins: &[EnsureLogin],
) -> Result<Vec<(LoginUser, LoginHash)>, String> {
    let mut parsed: Vec<(LoginUser, LoginHash)> = Vec::new();
    for login in logins {
        let user = LoginUser::parse(&login.user).map_err(|e| e.to_string())?;
        if user.volume != path.volume() {
            return Err(format!("login {user} is not of repository {path}"));
        }
        if parsed.iter().any(|(u, _)| *u == user) {
            return Err(format!("login {user} is named twice"));
        }
        let hash = LoginHash::parse(&login.hash)
            .ok_or_else(|| format!("login {user}'s hash is not an {{SSHA}} hash"))?;
        parsed.push((user, hash));
    }
    Ok(parsed)
}

/// An ensure request's fields parsed: every login a login of the path's
/// volume, each user once.
fn asked(request: &EnsureRequest) -> Result<Asked, String> {
    let path = ServerPath::parse(&request.path).map_err(|e| e.to_string())?;
    let role = Role::parse(&request.role).map_err(|e| e.to_string())?;
    let volume = VolumeName::parse(&request.volume).map_err(|e| e.to_string())?;
    if request.volume_id != path.volume().0.hyphenated().to_string() {
        return Err(format!(
            "volumeId {:?} is not the id of repository {path}",
            request.volume_id
        ));
    }
    let logins = logins_of(&path, &request.logins)?;
    Ok(Asked {
        path,
        role,
        volume,
        logins,
        live: request.live_patches,
    })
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

/// Serves [`Admin::ensure`], [`Admin::commit`] and [`Admin::revoke`], and
/// the ref watch and its notices (`crate::server_watch`), on the Unix
/// socket `socket` (mode 0660, for nginx's group and the hooks) until
/// `shutdown`.
///
/// # Errors
///
/// [`AdminError::Io`] when the socket cannot be bound.
pub async fn serve(
    admin: Arc<Admin>,
    socket: &Path,
    shutdown: impl std::future::Future<Output = ()>,
) -> Result<(), AdminError> {
    let listener = bind(socket)?;
    serve_on(
        admin,
        listener,
        crate::server_watch::Watches::default(),
        shutdown,
    )
    .await
}

/// The admin socket at `socket`, listening when this returns (a stale
/// socket file removed first, mode 0660): [`serve_on`] answers on it. Call
/// inside a Tokio runtime.
///
/// # Errors
///
/// [`AdminError`] for a socket that cannot be bound or given its mode.
pub fn bind(socket: &Path) -> Result<AdminListener, AdminError> {
    match fs::remove_file(socket) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            return Err(io_error(format!("removing {}", socket.display()))(e));
        }
        _ => {}
    }
    let listener = agentfs_os::listening_socket::Listener::bind(socket)
        .and_then(agentfs_os::listening_socket::Listener::into_async)
        .map_err(io_error(format!("binding {}", socket.display())))?;
    fs::set_permissions(socket, fs::Permissions::from_mode(0o660)).map_err(io_error(format!(
        "setting the mode of {}",
        socket.display()
    )))?;
    Ok(AdminListener {
        listener,
        socket: socket.to_path_buf(),
    })
}

/// A bound admin socket ([`bind`]).
pub struct AdminListener {
    listener: agentfs_os::listening_socket::AsyncListener,
    socket: std::path::PathBuf,
}

/// How long the loop waits after a failed accept (out of descriptors,
/// say) before it accepts again, so a failure that repeats does not spin.
const ACCEPT_BACKOFF: std::time::Duration = std::time::Duration::from_millis(100);

/// [`serve`] on a bound socket with `watches`.
///
/// # Errors
///
/// None today: a failed accept or connection is logged and serving goes on.
pub async fn serve_on(
    admin: Arc<Admin>,
    listener: AdminListener,
    watches: crate::server_watch::Watches,
    shutdown: impl std::future::Future<Output = ()>,
) -> Result<(), AdminError> {
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use tokio_stream::StreamExt as _;

    let AdminListener {
        mut listener,
        socket,
    } = listener;
    eprintln!(
        "server-admin {} serving {} on {}",
        env!("CARGO_PKG_VERSION"),
        admin.root().0.display(),
        socket.display()
    );
    let watches = Arc::new(watches);
    tokio::pin!(shutdown);
    loop {
        let stream = tokio::select! {
            () = &mut shutdown => return Ok(()),
            accepted = listener.next() => match accepted {
                Some(Ok(stream)) => stream,
                Some(Err(e)) => {
                    eprintln!("server-admin: accept: {e}");
                    tokio::select! {
                        () = &mut shutdown => return Ok(()),
                        () = tokio::time::sleep(ACCEPT_BACKOFF) => {}
                    }
                    continue;
                }
                None => return Ok(()),
            },
        };
        let admin = Arc::clone(&admin);
        let watches = Arc::clone(&watches);
        tokio::spawn(async move {
            let service =
                service_fn(move |req| handle(Arc::clone(&admin), Arc::clone(&watches), req));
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

/// A watch's or a notice's answer: `text/plain`, with its `ETag` when it
/// has one.
fn plain(
    status: u16,
    etag: Option<String>,
    body: Vec<u8>,
) -> hyper::Response<http_body_util::Full<hyper::body::Bytes>> {
    plain_after(status, etag, body, None)
}

/// [`plain`], with `Retry-After` when `retry_after` is given.
fn plain_after(
    status: u16,
    etag: Option<String>,
    body: Vec<u8>,
    retry_after: Option<u64>,
) -> hyper::Response<http_body_util::Full<hyper::body::Bytes>> {
    let mut response = hyper::Response::new(http_body_util::Full::new(body.into()));
    *response.status_mut() =
        hyper::StatusCode::from_u16(status).unwrap_or(hyper::StatusCode::INTERNAL_SERVER_ERROR);
    response.headers_mut().insert(
        hyper::header::CONTENT_TYPE,
        hyper::header::HeaderValue::from_static("text/plain"),
    );
    if let Some(etag) = etag.and_then(|e| hyper::header::HeaderValue::from_str(&e).ok()) {
        response.headers_mut().insert(hyper::header::ETAG, etag);
    }
    if let Some(seconds) = retry_after {
        response
            .headers_mut()
            .insert(hyper::header::RETRY_AFTER, seconds.into());
    }
    response
}

async fn handle(
    admin: Arc<Admin>,
    watches: Arc<crate::server_watch::Watches>,
    req: hyper::Request<hyper::body::Incoming>,
) -> Result<hyper::Response<http_body_util::Full<hyper::body::Bytes>>, std::convert::Infallible> {
    use crate::server_watch::{NOTIFY_PATH, WATCH_PREFIX, prefer_wait};
    use http_body_util::BodyExt as _;

    if let Some(repo) = req.uri().path().strip_prefix(WATCH_PREFIX)
        && req.method() == hyper::Method::GET
    {
        let Ok(path) = ServerPath::parse(repo) else {
            return Ok(plain(404, None, Vec::new()));
        };
        let header = |name: hyper::header::HeaderName| {
            req.headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        };
        let if_none_match = header(hyper::header::IF_NONE_MATCH);
        let wait = prefer_wait(header(hyper::header::HeaderName::from_static("prefer")).as_deref());
        let answer = watches.answer(admin, path, if_none_match, wait).await;
        return Ok(plain_after(
            answer.status,
            answer.etag,
            answer.body,
            answer.retry_after,
        ));
    }
    if req.uri().path() == NOTIFY_PATH && req.method() == hyper::Method::POST {
        let body = match http_body_util::Limited::new(req.into_body(), 1024)
            .collect()
            .await
        {
            Ok(body) => body.to_bytes(),
            Err(_) => return Ok(plain(413, None, Vec::new())),
        };
        let text = String::from_utf8_lossy(&body);
        return Ok(match ServerPath::parse(text.trim()) {
            Ok(path) => {
                watches.notify(&path);
                plain(204, None, Vec::new())
            }
            Err(_) => plain(400, None, Vec::new()),
        });
    }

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
    let path = req.uri().path().to_owned();
    if req.method() != hyper::Method::POST
        || ![ENSURE_PATH, COMMIT_PATH, REVOKE_PATH].contains(&path.as_str())
    {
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
    let answered = tokio::task::spawn_blocking(move || {
        let asked = serde_json::from_slice::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| v.get("path").and_then(|p| p.as_str()).map(str::to_owned))
            .unwrap_or_default();
        let (status, json) = if path == ENSURE_PATH {
            let result = admin.ensure(authorization.as_deref(), &body);
            (result.status(), serde_json::to_value(&result))
        } else if path == COMMIT_PATH {
            let result = admin.commit(authorization.as_deref(), &body);
            (result.status(), serde_json::to_value(&result))
        } else {
            let result = admin.revoke(authorization.as_deref(), &body);
            (result.status(), serde_json::to_value(&result))
        };
        let json = json.unwrap_or_default();
        let kind = json
            .get("kind")
            .and_then(|k| k.as_str())
            .unwrap_or_default();
        eprintln!(
            "server-admin: {} {asked}: {kind}",
            path.trim_start_matches("/admin/v1/")
        );
        (status, json.to_string().into_bytes())
    })
    .await
    .unwrap_or_else(|e| {
        (
            500,
            serde_json::json!({"kind": "failed", "why": format!("the request's task: {e}")})
                .to_string()
                .into_bytes(),
        )
    });
    respond(answered.0, answered.1)
}

#[cfg(test)]
mod tests {
    use agentfs_contracts::identity::claim_id;
    use agentfs_contracts::volume::VolumeId;

    use crate::server_home::{EnsureLogin, KeptKind, VolumeLogins};

    use super::*;

    struct Fixture {
        _dir: tempfile::TempDir,
        admin: Admin,
        east: Login,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let root = ServerRoot(dir.path().to_path_buf());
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

    fn path(install: &str, id: VolumeId) -> ServerPath {
        ServerPath::of(InstallId::parse(install).unwrap(), id)
    }

    fn request(install: &str, id: VolumeId, logins: &VolumeLogins) -> EnsureRequest {
        EnsureRequest {
            install: install.into(),
            path: path(install, id).to_string(),
            role: "home".into(),
            volume: "apps.data.pvc-1".into(),
            volume_id: id.0.hyphenated().to_string(),
            logins: logins.hashes().unwrap(),
            live_patches: false,
        }
    }

    fn body(request: &EnsureRequest) -> Vec<u8> {
        serde_json::to_vec(request).unwrap()
    }

    /// A claim that asks for live patches has its repository say so, at
    /// its create or at a later ensure before its commit; one that does not
    /// leaves it unset; once committed, an ensure changes nothing.
    #[test]
    fn an_ensure_writes_whether_producers_may_push_live_patches() {
        let f = fixture();
        let auth = header(&f.east);
        let id = claim_id("pvc-1");
        let logins = VolumeLogins::generate(id).unwrap();
        let live = EnsureRequest {
            live_patches: true,
            ..request("east", id, &logins)
        };
        assert_eq!(
            f.admin.ensure(Some(&auth), &body(&live)),
            EnsureResult::Created
        );
        let dir = f.admin.root().repo(&path("east", id));
        assert!(f.admin.live_patches(&dir).unwrap());
        assert_eq!(
            f.admin.config(&dir, LIVE_PATCHES_KEY).unwrap().as_deref(),
            Some("true")
        );
        let plain = request("east", id, &logins);
        assert_eq!(
            f.admin.ensure(Some(&auth), &body(&plain)),
            EnsureResult::Exists
        );
        assert!(!f.admin.live_patches(&dir).unwrap());
        // Committed, the right is frozen: a later ensure leaves it.
        let committing = CommitRequest {
            install: "east".into(),
            path: path("east", id).to_string(),
            logins: logins.hashes().unwrap(),
            keep: vec![],
        };
        assert_eq!(
            f.admin
                .commit(Some(&auth), &serde_json::to_vec(&committing).unwrap()),
            CommitResult::Committed
        );
        f.admin.ensure(Some(&auth), &body(&live));
        assert!(!f.admin.live_patches(&dir).unwrap(), "frozen at its commit");
        let other = claim_id("pvc-2");
        let theirs = VolumeLogins::generate(other).unwrap();
        f.admin
            .ensure(Some(&auth), &body(&request("east", other, &theirs)));
        let unset = f.admin.root().repo(&path("east", other));
        assert_eq!(f.admin.config(&unset, LIVE_PATCHES_KEY).unwrap(), None);
    }

    #[test]
    fn a_create_then_a_retry_hold_the_same_hashes() {
        let f = fixture();
        let auth = header(&f.east);
        let id = claim_id("pvc-1");
        let logins = VolumeLogins::generate(id).unwrap();
        let asked = request("east", id, &logins);
        assert_eq!(
            f.admin.ensure(Some(&auth), &body(&asked)),
            EnsureResult::Created
        );
        let p = path("east", id);
        let dir = f.admin.root().repo(&p);
        assert!(dir.join("HEAD").exists());
        let writers = fs::read_to_string(f.admin.root().login_file(&p, LoginKind::Writer)).unwrap();
        assert_eq!(
            writers,
            htpasswd_line(
                &logins.writer.user().unwrap(),
                &LoginHash::of(&logins.writer)
            )
        );
        let producers =
            fs::read_to_string(f.admin.root().login_file(&p, LoginKind::Producer)).unwrap();
        assert!(producers.starts_with(&format!("{}:{{SSHA}}", logins.producer.username)));
        assert!(
            !writers.contains(&logins.writer.password),
            "a hash, never the password"
        );
        let config = |key: &str| f.admin.git_ok(&dir, &["config", "--get", key]).unwrap();
        assert_eq!(config("agentfs.createdBy"), "east");
        assert_eq!(config("agentfs.volume"), "apps.data.pvc-1");
        assert_eq!(config("agentfs.volumeId"), id.0.hyphenated().to_string());
        assert_eq!(config("agentfs.role"), "home");
        assert!(!config("agentfs.createdAt").is_empty());
        // A retry with the same logins: found, nothing changed.
        assert_eq!(
            f.admin.ensure(Some(&auth), &body(&asked)),
            EnsureResult::Exists
        );
        assert_eq!(
            fs::read_to_string(f.admin.root().login_file(&p, LoginKind::Writer)).unwrap(),
            writers
        );
        // A repository made for one role is never another's.
        let mut plain = asked.clone();
        plain.role = "plain".into();
        assert!(matches!(
            f.admin.ensure(Some(&auth), &body(&plain)),
            EnsureResult::BadRequest { .. }
        ));
    }

    /// Mutation: overwrite the line.
    #[test]
    fn ensure_mismatch_is_refused() {
        let f = fixture();
        let auth = header(&f.east);
        let id = claim_id("pvc-1");
        let first = VolumeLogins::generate(id).unwrap();
        assert_eq!(
            f.admin
                .ensure(Some(&auth), &body(&request("east", id, &first))),
            EnsureResult::Created
        );
        let other = VolumeLogins::generate(id).unwrap();
        assert_eq!(
            f.admin
                .ensure(Some(&auth), &body(&request("east", id, &other))),
            EnsureResult::LoginMismatch {
                user: first.writer.username.clone()
            }
        );
        let p = path("east", id);
        let writers = fs::read_to_string(f.admin.root().login_file(&p, LoginKind::Writer)).unwrap();
        assert!(
            writers.contains(LoginHash::of(&first.writer).as_str()),
            "the held line is kept: {writers}"
        );
        assert!(!writers.contains(LoginHash::of(&other.writer).as_str()));
        assert_eq!(
            EnsureResult::LoginMismatch { user: "u".into() }.status(),
            409
        );
    }

    /// Until a create commits, ensure adds each attempt's logins beside the
    /// ones held; the commit of the logins a Secret names removes every
    /// other, and from then on ensure adds none, a seal removes nothing,
    /// and a login not held is refused; a revoke uncommits.
    ///
    /// Mutation: refuse an add before a commit, add after one, keep
    /// another attempt's login at the commit, or leave a revoked
    /// repository committed.
    #[test]
    fn ensure_adds_beside_until_a_commit() {
        let f = fixture();
        let auth = header(&f.east);
        let id = claim_id("pvc-1");
        let p = path("east", id);
        let users = || -> Vec<String> {
            [LoginKind::Writer, LoginKind::Producer]
                .into_iter()
                .flat_map(|kind| read_logins(&f.admin.root().login_file(&p, kind)).unwrap())
                .map(|(user, _)| user)
                .collect()
        };
        let commit = |logins: Option<&VolumeLogins>| {
            let request = CommitRequest {
                install: "east".into(),
                path: p.to_string(),
                logins: logins.map(|l| l.hashes().unwrap()).unwrap_or_default(),
                keep: vec![],
            };
            f.admin
                .commit(Some(&auth), &serde_json::to_vec(&request).unwrap())
        };
        let first = VolumeLogins::generate(id).unwrap();
        assert_eq!(
            f.admin
                .ensure(Some(&auth), &body(&request("east", id, &first))),
            EnsureResult::Created
        );
        let second = VolumeLogins::generate_at(id, 2).unwrap();
        assert_eq!(
            f.admin
                .ensure(Some(&auth), &body(&request("east", id, &second))),
            EnsureResult::Exists
        );
        assert_eq!(users().len(), 4, "beside: {:?}", users());
        assert_eq!(commit(Some(&second)), CommitResult::Committed);
        assert_eq!(
            users(),
            [
                second.writer.username.clone(),
                second.producer.username.clone()
            ],
            "the other attempt's removed"
        );
        let dir = f.admin.root().repo(&p);
        assert_eq!(
            f.admin.config(&dir, COMMITTED).unwrap().as_deref(),
            Some("true")
        );
        let third = VolumeLogins::generate_at(id, 3).unwrap();
        assert_eq!(
            f.admin
                .ensure(Some(&auth), &body(&request("east", id, &third))),
            EnsureResult::Committed
        );
        assert_eq!(
            f.admin
                .ensure(Some(&auth), &body(&request("east", id, &second))),
            EnsureResult::Exists,
            "the committed logins themselves are held"
        );
        assert_eq!(commit(None), CommitResult::Committed, "a seal");
        assert_eq!(users().len(), 2);
        assert_eq!(
            commit(Some(&third)),
            CommitResult::NotHeld {
                user: third.writer.username.clone()
            }
        );
        let revoke = RevokeRequest {
            install: "east".into(),
            path: p.to_string(),
        };
        assert_eq!(
            f.admin
                .revoke(Some(&auth), &serde_json::to_vec(&revoke).unwrap()),
            RevokeResult::Revoked
        );
        assert_eq!(f.admin.config(&dir, COMMITTED).unwrap(), None);
        assert_eq!(
            f.admin
                .ensure(Some(&auth), &body(&request("east", id, &second))),
            EnsureResult::Exists,
            "a revoked repository takes its kept Secret's logins back"
        );
        assert_eq!(users().len(), 2);
    }

    /// A commit that names only a writer removes every other login, of
    /// both kinds, unless it asks to keep the producers (`keep`, sent by a
    /// create that found the producer Secret an earlier attempt made): then
    /// it removes the other writers and keeps every producer, so the
    /// producer Secret's login stays valid. Which kinds the commit names
    /// decides nothing by itself.
    ///
    /// Mutation: ignore `keep`, or keep a kind the commit names no login of
    /// without it → red.
    #[test]
    fn a_commit_keeps_the_producers_only_when_it_says_so() {
        let f = fixture();
        let auth = header(&f.east);
        for (claim, keep) in [("pvc-1", vec![]), ("pvc-2", vec![KeptKind::Producer])] {
            let id = claim_id(claim);
            let p = path("east", id);
            let first = VolumeLogins::generate(id).unwrap();
            let second = VolumeLogins::generate_at(id, 2).unwrap();
            for (logins, answer) in [
                (&first, EnsureResult::Created),
                (&second, EnsureResult::Exists),
            ] {
                assert_eq!(
                    f.admin
                        .ensure(Some(&auth), &body(&request("east", id, logins))),
                    answer
                );
            }
            let writer_only = CommitRequest {
                install: "east".into(),
                path: p.to_string(),
                logins: second
                    .hashes()
                    .unwrap()
                    .into_iter()
                    .filter(|l| l.user == second.writer.username)
                    .collect(),
                keep: keep.clone(),
            };
            assert_eq!(
                f.admin
                    .commit(Some(&auth), &serde_json::to_vec(&writer_only).unwrap()),
                CommitResult::Committed
            );
            let held = |kind| -> Vec<String> {
                read_logins(&f.admin.root().login_file(&p, kind))
                    .unwrap()
                    .into_iter()
                    .map(|(user, _)| user)
                    .collect()
            };
            assert_eq!(
                held(LoginKind::Writer),
                std::slice::from_ref(&second.writer.username)
            );
            let producers: Vec<String> = if keep.is_empty() {
                vec![]
            } else {
                vec![
                    first.producer.username.clone(),
                    second.producer.username.clone(),
                ]
            };
            assert_eq!(held(LoginKind::Producer), producers, "keep {keep:?}");
        }
    }

    /// A commit that both names a login of a kind and asks to keep that
    /// kind is a contradiction, refused before anything changes.
    #[test]
    fn a_commit_naming_a_kind_it_keeps_is_refused() {
        let f = fixture();
        let auth = header(&f.east);
        let id = claim_id("pvc-1");
        let logins = VolumeLogins::generate(id).unwrap();
        assert_eq!(
            f.admin
                .ensure(Some(&auth), &body(&request("east", id, &logins))),
            EnsureResult::Created
        );
        let both = CommitRequest {
            install: "east".into(),
            path: path("east", id).to_string(),
            logins: logins.hashes().unwrap(),
            keep: vec![KeptKind::Producer],
        };
        assert!(matches!(
            f.admin
                .commit(Some(&auth), &serde_json::to_vec(&both).unwrap()),
            CommitResult::BadRequest { .. }
        ));
    }

    /// The skew guard: a commit with `keep` reaches a server of the release
    /// before it as a field it does not know, refused (400) by its
    /// `deny_unknown_fields`, never read as a writer-only commit that
    /// removes the producer Secret's login; every request without `keep`
    /// reads there as before.
    ///
    /// Mutation: always serialize `keep`, or drop `deny_unknown_fields` →
    /// red.
    #[test]
    fn an_older_server_refuses_keep_and_reads_the_rest() {
        /// `CommitRequest` as the release before `keep` reads it.
        #[derive(Debug, serde::Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        #[allow(dead_code)]
        struct Older {
            install: String,
            path: String,
            logins: Vec<EnsureLogin>,
        }
        let id = claim_id("pvc-1");
        let logins = VolumeLogins::generate(id).unwrap();
        let mut request = CommitRequest {
            install: "east".into(),
            path: path("east", id).to_string(),
            logins: logins.hashes().unwrap(),
            keep: vec![],
        };
        let plain = serde_json::to_vec(&request).unwrap();
        assert!(serde_json::from_slice::<Older>(&plain).is_ok());
        request.keep = vec![KeptKind::Producer];
        let kept = serde_json::to_vec(&request).unwrap();
        assert!(
            String::from_utf8_lossy(&kept).contains(r#""keep":["producer"]"#),
            "{}",
            String::from_utf8_lossy(&kept)
        );
        assert!(serde_json::from_slice::<Older>(&kept).is_err());
        // This release still refuses a field it does not know.
        let f = fixture();
        let mut unknown: serde_json::Value = serde_json::from_slice(&plain).unwrap();
        unknown["later"] = serde_json::json!(true);
        assert!(matches!(
            f.admin.commit(
                Some(&header(&f.east)),
                &serde_json::to_vec(&unknown).unwrap()
            ),
            CommitResult::BadRequest { .. }
        ));
    }

    /// A seal that comes before the Secret's own commit (two creates racing,
    /// the loser's seal first) refuses further ensures and removes nothing;
    /// the Secret's commit still removes the other attempt's logins; a
    /// commit after that removes nothing.
    ///
    /// Mutation: let a seal mark the logins pruned → red.
    #[test]
    fn a_seal_leaves_the_removal_to_the_secrets_commit() {
        let f = fixture();
        let auth = header(&f.east);
        let id = claim_id("pvc-1");
        let p = path("east", id);
        let dir = f.admin.root().repo(&p);
        let users = || -> Vec<String> {
            [LoginKind::Writer, LoginKind::Producer]
                .into_iter()
                .flat_map(|kind| read_logins(&f.admin.root().login_file(&p, kind)).unwrap())
                .map(|(user, _)| user)
                .collect()
        };
        let commit = |logins: Option<&VolumeLogins>| {
            let request = CommitRequest {
                install: "east".into(),
                path: p.to_string(),
                logins: logins.map(|l| l.hashes().unwrap()).unwrap_or_default(),
                keep: vec![],
            };
            f.admin
                .commit(Some(&auth), &serde_json::to_vec(&request).unwrap())
        };
        let secrets = VolumeLogins::generate(id).unwrap();
        let other = VolumeLogins::generate_at(id, 2).unwrap();
        for logins in [&secrets, &other] {
            assert!(matches!(
                f.admin
                    .ensure(Some(&auth), &body(&request("east", id, logins))),
                EnsureResult::Created | EnsureResult::Exists
            ));
        }
        assert_eq!(commit(None), CommitResult::Committed, "the loser's seal");
        assert_eq!(users().len(), 4, "a seal removes nothing");
        assert_eq!(
            f.admin.config(&dir, COMMITTED).unwrap().as_deref(),
            Some(SEALED)
        );
        let third = VolumeLogins::generate_at(id, 3).unwrap();
        assert_eq!(
            f.admin
                .ensure(Some(&auth), &body(&request("east", id, &third))),
            EnsureResult::Committed,
            "and adds none"
        );
        assert_eq!(commit(Some(&secrets)), CommitResult::Committed);
        assert_eq!(
            users(),
            [
                secrets.writer.username.clone(),
                secrets.producer.username.clone()
            ],
            "the Secret's commit removes the other attempt's"
        );
        assert_eq!(
            f.admin.config(&dir, COMMITTED).unwrap().as_deref(),
            Some(PRUNED)
        );
        assert_eq!(commit(None), CommitResult::Committed);
        assert_eq!(
            f.admin.config(&dir, COMMITTED).unwrap().as_deref(),
            Some(PRUNED),
            "a later seal leaves it pruned"
        );
    }

    /// An ensure that adds no login, with none named or only the held ones,
    /// finds the repository and writes nothing.
    /// Mutation: refuse every held login the request does not name.
    #[test]
    fn ensure_naming_no_login_finds_the_repository() {
        let f = fixture();
        let auth = header(&f.east);
        let id = claim_id("pvc-1");
        let first = VolumeLogins::generate(id).unwrap();
        let held = request("east", id, &first);
        assert_eq!(
            f.admin.ensure(Some(&auth), &body(&held)),
            EnsureResult::Created
        );
        let p = path("east", id);
        let files = || {
            [LoginKind::Writer, LoginKind::Producer]
                .map(|kind| fs::read_to_string(f.admin.root().login_file(&p, kind)).unwrap())
        };
        let before = files();
        let mut none = held.clone();
        none.logins.clear();
        assert_eq!(
            f.admin.ensure(Some(&auth), &body(&none)),
            EnsureResult::Exists
        );
        let mut writer_only = held.clone();
        writer_only.logins.truncate(1);
        assert_eq!(
            f.admin.ensure(Some(&auth), &body(&writer_only)),
            EnsureResult::Exists
        );
        assert_eq!(files(), before, "nothing written");
    }

    /// Mutation: remove the repository with its logins.
    #[test]
    fn revoke_keeps_the_repository() {
        let f = fixture();
        let auth = header(&f.east);
        let id = claim_id("pvc-1");
        let logins = VolumeLogins::generate(id).unwrap();
        f.admin
            .ensure(Some(&auth), &body(&request("east", id, &logins)));
        let p = path("east", id);
        let revoke = |install: &str, path: &str| {
            serde_json::to_vec(&RevokeRequest {
                install: install.into(),
                path: path.into(),
            })
            .unwrap()
        };
        assert_eq!(
            f.admin.revoke(Some(&auth), &revoke("east", &p.to_string())),
            RevokeResult::Revoked
        );
        assert!(f.admin.root().repo(&p).join("HEAD").exists(), "kept");
        for kind in [LoginKind::Writer, LoginKind::Producer] {
            assert!(!f.admin.root().login_file(&p, kind).exists(), "{kind:?}");
        }
        assert_eq!(
            f.admin
                .git_ok(
                    &f.admin.root().repo(&p),
                    &["config", "--get", "agentfs.changedBy"]
                )
                .unwrap(),
            "east"
        );
        assert_eq!(
            f.admin.revoke(Some(&auth), &revoke("east", &p.to_string())),
            RevokeResult::Revoked,
            "again: still kept, nothing to remove"
        );
        let absent = path("east", claim_id("pvc-2"));
        assert_eq!(
            f.admin
                .revoke(Some(&auth), &revoke("east", &absent.to_string())),
            RevokeResult::Absent
        );
        assert_eq!(
            f.admin
                .revoke(Some(&auth), &revoke("west", &path("west", id).to_string())),
            RevokeResult::Forbidden
        );
        assert_eq!(
            f.admin.revoke(Some(&auth), &revoke("east", "east/v.git")),
            RevokeResult::BadRequest {
                why: "\"east/v.git\" is not a repository of the chart's git server \
                      (<install>/<volume id>.git)"
                    .into()
            }
        );
        assert_eq!(
            f.admin.revoke(None, &revoke("east", &p.to_string())),
            RevokeResult::Unauthorized
        );
    }

    /// An install login creates only under its own install, a wrong one
    /// is unauthorized, and a request whose names do not parse never
    /// reaches a path.
    #[test]
    fn the_install_login_reaches_only_its_install() {
        let f = fixture();
        let west = f
            .admin
            .install_add(&InstallId::parse("west").unwrap())
            .unwrap();
        let id = claim_id("pvc-1");
        let logins = VolumeLogins::generate(id).unwrap();
        assert_eq!(
            f.admin
                .ensure(Some(&header(&f.east)), &body(&request("west", id, &logins))),
            EnsureResult::Forbidden
        );
        let mut crossed = request("east", id, &logins);
        crossed.path = path("west", id).to_string();
        assert_eq!(
            f.admin.ensure(Some(&header(&f.east)), &body(&crossed)),
            EnsureResult::Forbidden
        );
        assert_eq!(
            f.admin
                .ensure(Some(&header(&west)), &body(&request("west", id, &logins))),
            EnsureResult::Created
        );
        let wrong = Login {
            username: "east".into(),
            password: west.password.clone(),
        };
        assert_eq!(
            f.admin
                .ensure(Some(&header(&wrong)), &body(&request("east", id, &logins))),
            EnsureResult::Unauthorized
        );
        assert_eq!(
            f.admin.ensure(None, &body(&request("east", id, &logins))),
            EnsureResult::Unauthorized
        );
        let other = VolumeLogins::generate(claim_id("pvc-2")).unwrap();
        for bad in [
            EnsureRequest {
                path: "east/../x.git".into(),
                ..request("east", id, &logins)
            },
            EnsureRequest {
                volume_id: claim_id("pvc-2").0.hyphenated().to_string(),
                ..request("east", id, &logins)
            },
            EnsureRequest {
                role: "owner".into(),
                ..request("east", id, &logins)
            },
            EnsureRequest {
                logins: other.hashes().unwrap(),
                ..request("east", id, &logins)
            },
            EnsureRequest {
                logins: vec![EnsureLogin {
                    user: logins.writer.username.clone(),
                    hash: "plain".into(),
                }],
                ..request("east", id, &logins)
            },
        ] {
            assert!(
                matches!(
                    f.admin.ensure(Some(&header(&f.east)), &body(&bad)),
                    EnsureResult::BadRequest { .. }
                ),
                "{bad:?}"
            );
        }
        let made: Vec<String> = fs::read_dir(f.admin.root().repos())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            made,
            ["west"],
            "nothing made outside an install's own directory"
        );
        assert!(
            f.admin
                .install_add(&InstallId::parse("east").unwrap())
                .is_err()
        );
    }

    /// Another volume's id under the same path is refused, never adopted.
    #[test]
    fn another_volumes_repository_is_never_adopted() {
        let f = fixture();
        let auth = header(&f.east);
        let id = claim_id("pvc-1");
        let logins = VolumeLogins::generate(id).unwrap();
        f.admin
            .ensure(Some(&auth), &body(&request("east", id, &logins)));
        let dir = f.admin.root().repo(&path("east", id));
        f.admin
            .git_ok(&dir, &["config", "agentfs.volumeId", "x"])
            .unwrap();
        assert_eq!(
            f.admin
                .ensure(Some(&auth), &body(&request("east", id, &logins))),
            EnsureResult::OtherVolume { held: "x".into() }
        );
    }

    /// A fault on the server's side (here its locks' directory is a
    /// file) is a server error, 500, never a bad request.
    #[test]
    fn a_server_fault_is_a_server_error() {
        let f = fixture();
        fs::write(f.admin.root().locks().join("east"), b"").unwrap();
        let id = claim_id("pvc-1");
        let logins = VolumeLogins::generate(id).unwrap();
        let answer = f
            .admin
            .ensure(Some(&header(&f.east)), &body(&request("east", id, &logins)));
        assert!(matches!(answer, EnsureResult::Failed { .. }), "{answer:?}");
        assert_eq!(answer.status(), 500);
    }

    /// `install rotate` makes a new random login: its old one is refused at
    /// once; an install never added is refused.
    #[test]
    fn an_install_rotation_refuses_the_old_login() {
        let f = fixture();
        let east = InstallId::parse("east").unwrap();
        let rotated = f.admin.install_rotate(&east).unwrap();
        assert_ne!(rotated.password, f.east.password);
        let id = claim_id("pvc-1");
        let logins = VolumeLogins::generate(id).unwrap();
        assert_eq!(
            f.admin
                .ensure(Some(&header(&f.east)), &body(&request("east", id, &logins))),
            EnsureResult::Unauthorized
        );
        assert_eq!(
            f.admin.ensure(
                Some(&header(&rotated)),
                &body(&request("east", id, &logins))
            ),
            EnsureResult::Created
        );
        assert!(
            f.admin
                .install_rotate(&InstallId::parse("west").unwrap())
                .is_err()
        );
        let stored = fs::read_to_string(f.admin.root().installs().join("east")).unwrap();
        assert!(!stored.contains(&rotated.password), "a hash only");
    }

    /// The setup's own install: added by the setup when missing, its
    /// Secret's login kept while the server holds its hash, a new one made
    /// when the Secret is lost; an install `install add` made (another
    /// cluster's) is never taken over by a setup.
    #[test]
    fn the_setup_takes_only_its_own_install() {
        let f = fixture();
        let own = InstallId::parse("own").unwrap();
        let first = f.admin.setup_install_login(&own, None).unwrap();
        assert_eq!(
            f.admin.setup_install_login(&own, Some(&first)).unwrap(),
            first
        );
        let lost = f.admin.setup_install_login(&own, None).unwrap();
        assert_ne!(lost, first, "a lost Secret: a new login");
        assert_ne!(
            f.admin.setup_install_login(&own, Some(&first)).unwrap(),
            first,
            "a stale Secret's login is never taken back"
        );
        let east = InstallId::parse("east").unwrap();
        assert!(matches!(
            f.admin.setup_install_login(&east, Some(&f.east)),
            Err(AdminError::Refused(why)) if why.contains("install add")
        ));
    }

    #[test]
    fn the_logins_are_private_to_their_readers() {
        let f = fixture();
        let mode = |p: PathBuf| fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode(f.admin.root().admin()), 0o700);
        assert_eq!(mode(f.admin.root().installs().join("east")), 0o600);
        let id = claim_id("pvc-1");
        let logins = VolumeLogins::generate(id).unwrap();
        let _ = f
            .admin
            .ensure(Some(&header(&f.east)), &body(&request("east", id, &logins)));
        let p = path("east", id);
        assert_eq!(
            mode(f.admin.root().login_file(&p, LoginKind::Writer)),
            0o640
        );
        assert_eq!(
            mode(f.admin.root().login_file(&p, LoginKind::Producer)),
            0o640
        );
        let listed = f.admin.list(&InstallId::parse("east").unwrap()).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].path, p);
        assert_eq!(listed[0].role.as_deref(), Some("home"));
        assert_eq!(
            listed[0].users,
            [
                logins.writer.username.clone(),
                logins.producer.username.clone()
            ]
        );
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

    /// A repository made through `ensure` with generation 1 of each login,
    /// reflogs on, and git run in it as `who`.
    struct Home {
        f: Fixture,
        path: ServerPath,
        dir: PathBuf,
        logins: VolumeLogins,
    }

    fn home() -> Home {
        let f = fixture();
        let id = claim_id("pvc-1");
        let logins = VolumeLogins::generate(id).unwrap();
        assert_eq!(
            f.admin
                .ensure(Some(&header(&f.east)), &body(&request("east", id, &logins))),
            EnsureResult::Created
        );
        let path = path("east", id);
        let dir = f.admin.root().repo(&path);
        f.admin
            .git_ok(&dir, &["config", "core.logAllRefUpdates", "always"])
            .unwrap();
        Home {
            f,
            path,
            dir,
            logins,
        }
    }

    impl Home {
        fn git(&self, who: &str, args: &[&str]) -> String {
            let out = std::process::Command::new("git")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", who)
                .env("GIT_AUTHOR_EMAIL", "a@example.invalid")
                .env("GIT_COMMITTER_NAME", who)
                .env("GIT_COMMITTER_EMAIL", "a@example.invalid")
                .arg("--git-dir")
                .arg(&self.dir)
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        }

        fn prefix(&self) -> Prefix {
            Prefix::of(&VolumeName::parse("apps.data.pvc-1").unwrap())
        }

        fn commit(&self, message: &str) -> CommitId {
            let tree = self.git("t", &["mktree"]);
            self.git("t", &["commit-tree", &tree, "-m", message])
                .parse()
                .unwrap()
        }

        /// `line` moved by the login `who` to a new line commit, held or
        /// released.
        fn move_line(&self, who: &LoginUser, held: bool) {
            use agentfs_contracts::name::Label;
            use agentfs_contracts::replication::line::{LineCommit, LineValue, encode};
            use agentfs_contracts::replication::{BuiltPoint, Carried};
            let tips = Carried {
                at: BuiltPoint(1),
                root: self.commit("root"),
                collisions: Vec::new(),
                rows: Vec::new(),
                verify: None,
                evidence: None,
            };
            let created = LineCommit::create(self.path.volume(), tips.clone());
            let previous = LineValue::decoded(self.commit(&encode(&created)), &encode(&created))
                .unwrap()
                .0;
            let hold = Label::parse("pod-a").unwrap();
            let line = if held {
                LineCommit::stage(self.path.volume(), hold, previous, tips)
            } else {
                LineCommit::release(self.path.volume(), hold, previous, tips)
            };
            let value = self.commit(&encode(&line));
            self.git(
                &who.to_string(),
                &[
                    "update-ref",
                    self.prefix().line().as_str(),
                    &value.to_string(),
                ],
            );
        }
    }

    /// Mutation: skip `packed-refs.lock` → red.
    #[test]
    fn stale_locks_cleared_at_start() {
        let h = home();
        let lock = h.dir.join("refs/agentfs/apps.data.pvc-1/v0/line.lock");
        fs::create_dir_all(lock.parent().unwrap()).unwrap();
        fs::write(&lock, "").unwrap();
        let packed = h.dir.join("packed-refs.lock");
        fs::write(&packed, "").unwrap();
        let root = h.commit("root");
        h.git("t", &["update-ref", "refs/heads/main", &root.to_string()]);
        let mut cleared = h.f.admin.root().clear_stale_locks().unwrap();
        cleared.sort();
        let mut expected = vec![lock.clone(), packed.clone()];
        expected.sort();
        assert_eq!(cleared, expected);
        assert!(!lock.exists() && !packed.exists());
        assert!(h.dir.join("refs/heads/main").exists(), "refs are kept");
        assert!(h.f.admin.root().clear_stale_locks().unwrap().is_empty());
    }

    /// A writer rotation finishes only once the home needs nothing the old
    /// login may still write: pending while `line` was last moved by
    /// generation 1 and while a `fenced/*` save remains; done after a
    /// release by generation 2, which alone is kept.
    /// Mutation: finish at once → red.
    #[test]
    fn rotation_finishes_only_on_the_new_generation() {
        let h = home();
        let admin = &h.f.admin;
        let first = h.logins.writer.user().unwrap();
        let new = admin.rotate_begin(&h.path, LoginKind::Writer).unwrap();
        let second = new.user().unwrap();
        assert_eq!(second, first.next());
        let file = fs::read_to_string(admin.root().login_file(&h.path, LoginKind::Writer)).unwrap();
        assert!(file.contains(&first.to_string()) && file.contains(&second.to_string()));
        assert!(file.contains(LoginHash::of(&new).as_str()));
        h.move_line(&first, true);
        assert!(matches!(
            admin.rotate_finish(&h.path, LoginKind::Writer),
            Err(AdminError::RotationPending { .. })
        ));
        h.move_line(&second, true);
        let fenced = h.prefix().fenced(
            &agentfs_contracts::name::Label::parse("pod-a").unwrap(),
            agentfs_contracts::replication::CarriedRef::Root,
        );
        let save = h.commit("save");
        h.git("t", &["update-ref", fenced.as_str(), &save.to_string()]);
        assert!(matches!(
            admin.rotate_finish(&h.path, LoginKind::Writer),
            Err(AdminError::RotationPending { .. })
        ));
        admin.resolve(&h.path, fenced.as_str()).unwrap();
        h.move_line(&second, false);
        let rotated = admin.rotate_finish(&h.path, LoginKind::Writer).unwrap();
        assert_eq!(
            rotated,
            Rotated {
                user: second,
                removed: vec![first]
            }
        );
        let file = fs::read_to_string(admin.root().login_file(&h.path, LoginKind::Writer)).unwrap();
        assert!(!file.contains(&first.to_string()) && file.contains(&second.to_string()));
        // Run again: nothing older is left.
        assert_eq!(
            admin
                .rotate_finish(&h.path, LoginKind::Writer)
                .unwrap()
                .removed,
            Vec::<LoginUser>::new()
        );
    }

    /// Only a `fenced/*` or `diverged/*` save of the volume's prefix is
    /// deleted, its value returned.
    /// Mutation: delete any ref named → red.
    #[test]
    fn resolve_takes_only_saves() {
        use agentfs_contracts::replication::CarriedRef;
        let h = home();
        let admin = &h.f.admin;
        let value = h.commit("save");
        let prefix = h.prefix();
        let hold = agentfs_contracts::name::Label::parse("pod-a").unwrap();
        let fenced = prefix.fenced(&hold, CarriedRef::Root);
        let diverged = prefix.diverged(CarriedRef::Verify, value);
        let root = prefix.carried(CarriedRef::Root);
        let other = Prefix::of(&VolumeName::parse("apps.other.pvc-2").unwrap())
            .fenced(&hold, CarriedRef::Root);
        for name in [&fenced, &diverged, &root, &other] {
            h.git("t", &["update-ref", name.as_str(), &value.to_string()]);
        }
        assert_eq!(admin.resolve(&h.path, fenced.as_str()).unwrap(), value);
        assert_eq!(admin.resolve(&h.path, diverged.as_str()).unwrap(), value);
        for name in [&root, &other, &fenced] {
            assert!(
                matches!(
                    admin.resolve(&h.path, name.as_str()),
                    Err(AdminError::NotResolvable { .. })
                ),
                "{name:?}"
            );
        }
        assert_eq!(
            h.git("t", &["rev-parse", root.as_str()]),
            value.to_string(),
            "the root is kept"
        );
    }
}
