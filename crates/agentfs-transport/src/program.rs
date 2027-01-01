//! The one transport of tree-volume remotes: the `git` program
//! (docs/library/transport.md).
//! [`GitProgram`] implements the network port [`Remote`] and the kept
//! repository's [`LineObjects`] for a remote-backed volume's home and for
//! every mirror alike. git runs as `agentfs_git::git_cli::command` runs it
//! (its own environment, no system or global configuration), with
//! `protocol.allow` for `file`, `https`, `http` and `ssh` only,
//! `http.followRedirects=false`, stall limits, the CA file and proxy per URL,
//! and the remote's login handed only to a credential helper scoped to the
//! remote's URL. A login over `http://` is refused at bind. Whether a write
//! landed is never read from git's text: the text sets an [`AlarmLabel`]
//! only. Every child runs through the remote's [`PushStop`]
//! ([`PushStop::run`]): in its own process group, refused once the stop is
//! cancelled, a network call killed with its group by the cancel, a path
//! remote's push run to its end.
//!
//! Two repositories serve one remote. The kept repository,
//! `remotes/<name>.git`, holds line commits only: each is written there
//! (`refs/keep/pending` names the last), a read of `line` at depth 1 lands
//! there (so it alone is ever shallow), and every push runs there. Its
//! objects borrow the state area's (`objects/info/alternates`). A fetch of
//! full history lands in the state area, its refs as remote-tracking refs
//! (`refs/remotes/<name>/...`), so a later fetch sends only the difference.
//! Ancestry is read in the state area, with the kept repository's objects
//! lent to it, so the kept repository's shallow cut never hides an
//! ancestor.
//!
//! A push checks each ref's new value against its old one, walking history.
//! The state area's commit-graph (the tree engine's repack writes it) keeps
//! that walk short, but git reads no commit-graph from a shallow
//! repository, and a home that lost a line refuses it from a repository
//! still shallow at it. So a push whose whole history is held here passes
//! over the shallow marks ([`GitProgram::marks_for`]).
//!
//! The login: `agentfsCredentials` is read (re-read when its file changes)
//! and written as one line of git's `credential-store` format, 0400, beside
//! the kept repository; `credential.<url>.helper` (`useHttpPath`) is a
//! wrapper that answers only `get` from that file, so git asks it only for
//! this remote's URL, and a `reject` never erases it.
//!
//! SSH is OpenSSH through `GIT_SSH_COMMAND`: `-F /dev/null` (no user or
//! system configuration), `agentfsKnownHosts` as the only known hosts with
//! strict host key checking (so the host is checked before any key is
//! offered; host certificates by the file's own `@cert-authority` lines),
//! `agentfsSshKey` as the only identity (copied 0600 beside the kept
//! repository, as OpenSSH refuses a key others can read) or
//! `agentfsSshAgent` as the only agent, no password or keyboard prompt, and
//! the connect and alive timeouts. A key's passphrase reaches `ssh` only
//! through `SSH_ASKPASS` (`SSH_ASKPASS_REQUIRE=force`), a wrapper that
//! prints a 0400 copy of `agentfsSshKeyPassphrase`.

use std::collections::{BTreeMap, HashSet};
use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::time::{Duration, Instant};

use agentfs_contracts::patches::PatchNumber;
use agentfs_contracts::remote::{
    AlarmLabel, Depth, Expect, LineObjects, LineReadError, LocalFailure, Pushed, RefUpdate, Remote,
    RemoteFailure,
};
use agentfs_contracts::replication::line::{self, LineCommit, LineValue};
use agentfs_contracts::replication::{CommitId, Prefix, RemoteRef, RemoteSpec, TipOwner};
use agentfs_contracts::volume::{VOLUME_ID_TRAILER, VolumeId};

use crate::connection::{self, ConnectionError};
use crate::credentials::{CredentialFile, DEFAULT_SSH_USERNAME, PassphraseFile, SshKeyFile};
use crate::failure::scrub_userinfo;
use crate::remote_url::{self, Transport};
use crate::stop::{ChildError, PushStop};

/// Why a remote cannot be bound.
#[derive(Debug, thiserror::Error)]
pub enum BindError {
    /// The URL, credential files and keys do not fit the transport's rules
    /// ([`connection::check_rules`]).
    #[error(transparent)]
    Connection(#[from] ConnectionError),
    /// The URL carries a password, or any user on `http(s)` (a token): a
    /// secret belongs in `agentfsCredentials`, never in the configuration.
    #[error("remote {remote}: {}", USERINFO)]
    Userinfo { remote: String },
    /// A login on an `http://` URL: it would cross the network in clear.
    #[error("remote {remote}: {}", LOGIN_OVER_HTTP)]
    LoginOverHttp { remote: String },
    /// A protocol other than `file`, `https`, `http` and `ssh`: `git://`
    /// and any other scheme.
    #[error("remote {remote}: the {protocol} protocol is not served by the git program")]
    Protocol { remote: String, protocol: String },
    /// The remote's credential file could not be read.
    #[error("remote {remote}: its credentials: {source}")]
    Credentials {
        remote: String,
        #[source]
        source: io::Error,
    },
    /// The SSH key or its passphrase could not be read, or their copies
    /// beside the kept repository written.
    #[error("remote {remote}: its SSH files: {why}")]
    SshFiles { remote: String, why: String },
    /// No `git` program at the fixed `PATH`.
    #[error("no git program was found")]
    NoGit,
    /// No `ssh` program (OpenSSH) at the fixed `PATH`, for an SSH remote.
    #[error("no ssh program (OpenSSH) was found for an ssh remote")]
    NoSsh,
    /// The kept repository could not be made.
    #[error("the kept repository {}: {source}", path.display())]
    Kept {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

/// Why [`BindError::Userinfo`] refuses a remote.
const USERINFO: &str = "the URL carries a password or token; put it in agentfsCredentials";
/// Why [`BindError::LoginOverHttp`] refuses a remote.
const LOGIN_OVER_HTTP: &str = "a login is never sent over http://; use https://";

impl BindError {
    /// Why the remote is refused, without the key or remote the message
    /// names ([`ConnectionError::reason`]).
    #[must_use]
    pub fn reason(&self) -> String {
        match self {
            Self::Connection(e) => e.reason(),
            Self::Userinfo { .. } => USERINFO.to_owned(),
            Self::LoginOverHttp { .. } => LOGIN_OVER_HTTP.to_owned(),
            Self::Protocol { protocol, .. } => {
                format!("the {protocol} protocol is not served by the git program")
            }
            other => other.to_string(),
        }
    }

    /// The key to change: a [`ConnectionError`]'s own, else `url_key`, the
    /// key that set the push URL.
    #[must_use]
    pub fn key<'a>(&'a self, url_key: &'a str) -> &'a str {
        match self {
            Self::Connection(e) => e.key(),
            _ => url_key,
        }
    }
}

/// Where a read of `line` at depth 1 is kept in the kept repository: each
/// fetched ref under it, by its name past `refs/`.
const FETCHED_ONE: &str = "refs/keep/fetched/";
/// git reads no shallow marks: its own switch for a child that must see a
/// repository whole (`git --shallow-file ""`, as fetch-pack starts one).
const NO_SHALLOW: (&str, &str) = ("GIT_SHALLOW_FILE", "");
/// The marks a push reads when it needs only some ([`Marks::Fewer`]), in the
/// kept repository.
const MARKS_LEFT: &str = "agentfs-marks";
/// Where [`GitProgram::fetch_branch`] keeps a published branch.
const FETCHED_BRANCH: &str = "refs/fetched/";
/// The last line commit written.
const PENDING_REF: &str = "refs/keep/pending";
/// The credential-store file beside the kept repository's objects.
const LOGIN_FILE: &str = "agentfs-login";
/// The directory of an SSH remote's files beside the kept repository's
/// objects: the key's copy, the passphrase's copy, the askpass wrapper and
/// `ssh`'s empty `HOME`.
const SSH_DIR: &str = "agentfs-ssh";
/// Who every line commit is written by.
const AUTHOR: (&str, &str) = ("agentfs", "agentfs@localhost");
/// Settings of the kept repository itself: objects and refs fsynced before
/// git returns, and no maintenance that could prune a line commit.
const KEPT_CONFIG: [(&str, &str); 4] = [
    ("core.fsync", "objects,reference"),
    ("gc.auto", "0"),
    ("maintenance.auto", "false"),
    ("core.logAllRefUpdates", "false"),
];

/// The login of one remote: its file, and the credential-store line made
/// from it.
struct Login {
    file: CredentialFile,
    store: PathBuf,
}

/// An SSH remote's program and files.
struct Ssh {
    /// `ssh`, found at the fixed `PATH`.
    program: PathBuf,
    key: Option<SshKeyFile>,
    passphrase: Option<PassphraseFile>,
    /// `<kept>/agentfs-ssh`.
    dir: PathBuf,
}

/// How long a call may stall: the connect (and, for SSH, the server's first
/// answer), and a transfer that moves nothing.
#[derive(Debug, Clone, Copy)]
struct Stall {
    connect: Duration,
    io: Duration,
}

impl Stall {
    /// The server limits of the process's one libgit2 setup.
    fn server() -> Self {
        let ms = |ms: std::ffi::c_int| Duration::from_millis(u64::from(ms.unsigned_abs()));
        Self {
            connect: ms(agentfs_git::SERVER_CONNECT_TIMEOUT_MS),
            io: ms(agentfs_git::SERVER_IO_TIMEOUT_MS),
        }
    }
}

/// How many listings of a home's inbox one fetch asks at most, each
/// started a third of `agentfs.patchFetchTimeout` after the one before
/// ([`GitProgram::fetch_inbox`]).
const LISTINGS: u32 = 3;

/// How often `ssh` asks a silent server for a sign of life.
const SSH_ALIVE_INTERVAL: Duration = Duration::from_secs(15);

/// What one fetch of the inbox brought: each patch ref it created or moved,
/// with its new tip, in number order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FetchedInbox {
    pub updated: Vec<(PatchNumber, CommitId)>,
}

/// One remote reached through the `git` program, with its kept repository.
pub struct GitProgram {
    git: PathBuf,
    spec: RemoteSpec,
    /// The kept repository, `remotes/<name>.git`: line commits only, its
    /// objects borrowing the state area's.
    kept: PathBuf,
    /// The state area's repository, where every fetch lands.
    state: PathBuf,
    stop: Arc<PushStop>,
    login: Option<Login>,
    ssh: Option<Ssh>,
    stall: Stall,
    /// Set by [`GitProgram::with_steps`]: how a push over the remote's
    /// largest is sent.
    steps: Option<steps::Steps>,
}

impl GitProgram {
    /// `spec` bound: its URL checked, its kept repository at `kept` made if
    /// absent (bare, borrowing `state`'s objects, `core.fsync=objects,reference`),
    /// its stop `stop`.
    ///
    /// # Errors
    ///
    /// [`BindError`].
    pub fn bind(
        spec: &RemoteSpec,
        kept: &Path,
        state: &Path,
        stop: Arc<PushStop>,
    ) -> Result<Self, BindError> {
        check(spec)?;
        Self::open(spec, kept, state, stop)
    }

    pub fn spec(&self) -> &RemoteSpec {
        &self.spec
    }

    /// [`GitProgram::bind`] past its check of the URL: the git program
    /// found, the login read, the kept repository made.
    fn open(
        spec: &RemoteSpec,
        kept: &Path,
        state: &Path,
        stop: Arc<PushStop>,
    ) -> Result<Self, BindError> {
        let git = agentfs_git::git_cli::find_git().ok_or(BindError::NoGit)?;
        let remote = spec.name.as_str().to_owned();
        let url = spec.push_url.as_str();
        let copies = copies_dir(spec, kept);
        let login = spec.files.credentials.as_ref().map(|path| Login {
            file: CredentialFile::new(path, url),
            store: copies.join(LOGIN_FILE),
        });
        let ssh = if remote_url::transport(url) == Transport::Ssh {
            Some(Ssh {
                program: find_program("ssh").ok_or(BindError::NoSsh)?,
                key: spec
                    .files
                    .ssh_key
                    .as_ref()
                    .map(|path| SshKeyFile::new(path, url)),
                passphrase: spec
                    .files
                    .ssh_key_passphrase
                    .as_ref()
                    .map(|path| PassphraseFile::new(path, url)),
                dir: copies.join(SSH_DIR),
            })
        } else {
            None
        };
        let program = Self {
            git,
            spec: spec.clone(),
            kept: kept.to_path_buf(),
            state: state.to_path_buf(),
            stop,
            login,
            ssh,
            stall: Stall::server(),
            steps: None,
        };
        let kept_error = |source: io::Error| BindError::Kept {
            path: kept.to_path_buf(),
            source,
        };
        program.make_kept().map_err(kept_error)?;
        program
            .login_line()
            .map_err(|source| BindError::Credentials {
                remote: remote.clone(),
                source,
            })?;
        program
            .ssh_files()
            .map_err(|why| BindError::SshFiles { remote, why })?;
        Ok(program)
    }

    /// The kept repository made when absent, its settings and its
    /// alternates written when they differ; one that is there first cleared
    /// of what a kill or a power cut left ([`GitProgram::settle_kept`],
    /// [`GitProgram::settle_marks`]).
    fn make_kept(&self) -> io::Result<()> {
        if !self.settle_kept()? {
            std::fs::create_dir_all(&self.kept)?;
            self.checked(&self.kept, &["init", "--quiet", "--bare"])?;
        }
        self.settle_marks()?;
        for (key, value) in KEPT_CONFIG {
            let now = self
                .run(&self.kept, &["config", "--get", key])
                .map_err(child_io)?;
            if String::from_utf8_lossy(&now.stdout).trim() != value {
                self.checked(&self.kept, &["config", key, value])?;
            }
        }
        let alternates = self.kept.join("objects/info/alternates");
        let wanted = format!("{}\n", self.state.join("objects").display());
        if std::fs::read_to_string(&alternates).ok().as_deref() != Some(wanted.as_str()) {
            std::fs::create_dir_all(self.kept.join("objects/info"))?;
            std::fs::write(&alternates, wanted)?;
        }
        Ok(())
    }

    /// Whether the kept repository is there, with what would stop every git
    /// command in it gone: the locks a killed git left, and a `HEAD` or a
    /// `config` that git renamed in without a sync, which a power cut can
    /// leave empty or their length and only zeros. Those two name nothing
    /// of this repository's own ([`KEPT_CONFIG`] is written again), so `git
    /// init` makes them anew over what is there. No object and no ref goes:
    /// a line commit recorded and not yet sent is only here.
    ///
    /// Only one program is bound to a kept repository at a time. A git a
    /// killed host left running can lose its lock to this, and fails or ends
    /// as it would have.
    fn settle_kept(&self) -> io::Result<bool> {
        if !self.kept.exists() {
            return Ok(false);
        }
        agentfs_git::stale_locks::remove_stale_locks(&self.kept)?;
        let bare = self
            .run_with(
                &self.kept,
                &["config", "--get", "core.bare"],
                &[NO_SHALLOW],
                true,
            )
            .map_err(child_io)?;
        if bare.status.success() && bare.stdout == b"true\n" {
            return Ok(true);
        }
        if self.kept.join("objects").exists() {
            eprintln!(
                "tree KeptRepaired: {}: its HEAD or config was damaged and is made again",
                self.kept.display()
            );
        }
        for name in ["HEAD", "config"] {
            remove_if_there(&self.kept.join(name))?;
        }
        Ok(false)
    }

    /// The kept repository's shallow marks made again when a power cut left
    /// them empty or full of zeros: git renames them in without a sync.
    /// They can't just go. A commit read at depth 1 has parents held
    /// nowhere here, and a push or a fetch that walks it without its mark
    /// fails, every time.
    ///
    /// The marks are what they were for: every commit of this repository's
    /// own with a parent it lacks and the state area does not hold whole. Its own
    /// objects are the ones git lists without the alternates, which
    /// [`GitProgram::make_kept`] writes next. The damaged file stays until
    /// the new one is whole on disk, so a kill in between starts over.
    fn settle_marks(&self) -> io::Result<()> {
        let path = self.kept.join("shallow");
        let marks = match std::fs::read(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            read => String::from_utf8(read?).unwrap_or_default(),
        };
        let mut ids = marks.lines().map(str::parse::<CommitId>);
        if !marks.is_empty() && ids.all(|id| id.is_ok()) {
            return Ok(());
        }
        remove_if_there(&self.kept.join("objects/info/alternates"))?;
        let listed = self.asked(
            &self.kept,
            &["cat-file", "--batch-all-objects", "--batch-check"],
            "",
        )?;
        let own: HashSet<&str> = listed
            .lines()
            .filter_map(|line| line.split_once(" commit ").map(|(id, _)| id))
            .collect();
        let ids: String = own.iter().flat_map(|id| [*id, "\n"]).collect();
        let shown = if own.is_empty() {
            String::new()
        } else {
            let show = ["rev-list", "--no-walk", "--parents", "--stdin"];
            self.asked(&self.kept, &show, &ids)?
        };
        let away: HashSet<&str> = shown
            .lines()
            .flat_map(|line| line.split(' ').skip(1))
            .filter(|parent| !own.contains(parent))
            .collect();
        let cut = self.cut_in_state(&away)?;
        let marks: String = shown
            .lines()
            .filter(|line| line.split(' ').skip(1).any(|p| cut.contains(p)))
            .filter_map(|line| line.split(' ').next())
            .flat_map(|id| [id, "\n"])
            .collect();
        eprintln!(
            "tree KeptRepaired: {}: its shallow marks were damaged and are made again ({})",
            self.kept.display(),
            marks.lines().count()
        );
        if marks.is_empty() {
            return remove_if_there(&path);
        }
        let tmp = self.kept.join("shallow.new");
        let mut file = std::fs::File::create(&tmp)?;
        io::Write::write_all(&mut file, marks.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&tmp, &path)
    }

    /// The `commits` the state area does not hold with their whole history:
    /// absent, or there with an ancestor missing, as a full fetch killed
    /// while it unpacked leaves them. One walk asks about all it has, to
    /// what its refs reach; each is asked alone only when that one fails.
    fn cut_in_state<'a>(&self, commits: &HashSet<&'a str>) -> io::Result<HashSet<&'a str>> {
        let asked: String = commits.iter().flat_map(|id| [*id, "\n"]).collect();
        let listed = self.asked(&self.state, &["cat-file", "--batch-check"], &asked)?;
        let absent: HashSet<&str> = listed
            .lines()
            .filter_map(|line| line.strip_suffix(" missing"))
            .collect();
        let (cut, there): (Vec<&str>, Vec<&str>) =
            commits.iter().copied().partition(|id| absent.contains(id));
        let mut cut: HashSet<&str> = cut.into_iter().collect();
        // `--not` turns back for the ids, which come after it.
        let walk = ["rev-list", "--quiet", "--not", "--all", "--not", "--stdin"];
        let whole = |ids: &[&str]| -> io::Result<bool> {
            let ids: String = ids.iter().flat_map(|id| [*id, "\n"]).collect();
            let out = self.answer(&self.state, &walk, &ids)?;
            Ok(out.status.success())
        };
        if there.is_empty() || whole(&there)? {
            return Ok(cut);
        }
        for id in there {
            if !whole(&[id])? {
                cut.insert(id);
            }
        }
        Ok(cut)
    }

    /// What git says in `dir` to `input`, its shallow marks unread; an
    /// error when it fails.
    fn asked(&self, dir: &Path, args: &[&str], input: &str) -> io::Result<String> {
        let out = self.answer(dir, args, input)?;
        if !out.status.success() {
            return Err(io::Error::other(format!(
                "git {}: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        String::from_utf8(out.stdout).map_err(io::Error::other)
    }

    /// git run in `dir` with `input`, its shallow marks unread.
    fn answer(&self, dir: &Path, args: &[&str], input: &str) -> io::Result<Output> {
        let path = self.kept.join(steps::INPUT);
        std::fs::write(&path, input)?;
        let mut command = self.command(dir, args, &[NO_SHALLOW]);
        command.stdin(std::fs::File::open(&path)?);
        self.stop.run(command, true).map_err(child_io)
    }

    /// The credential-store line of the login, written to its 0400 file
    /// when it changed; nothing without a login.
    fn login_line(&self) -> io::Result<()> {
        let Some(login) = &self.login else {
            return Ok(());
        };
        let url = self.spec.push_url.as_str();
        let credential = login
            .file
            .credential_for(url, remote_url::url_username(url))
            .map_err(|e| io::Error::other(e.to_string()))?;
        let bare = remote_url::without_userinfo(url);
        let (scheme, rest) = bare.split_once("://").unwrap_or(("https", bare.as_str()));
        let line = format!(
            "{scheme}://{}:{}@{rest}\n",
            percent_encode(&credential.username),
            percent_encode(&credential.password)
        );
        if std::fs::read_to_string(&login.store).ok().as_deref() == Some(line.as_str()) {
            return Ok(());
        }
        if let Some(dir) = login.store.parent() {
            std::fs::create_dir_all(dir)?;
        }
        write_secret(&login.store, line.as_bytes(), 0o400)
    }

    /// An SSH remote's files beside the kept repository, each rewritten
    /// when its source changed: the key's copy (0600), and for an
    /// encrypted key the passphrase's copy (0400) and the askpass wrapper
    /// that prints it (0500); and `ssh`'s empty `HOME`. Nothing for any
    /// other remote.
    fn ssh_files(&self) -> Result<(), String> {
        let Some(ssh) = &self.ssh else {
            return Ok(());
        };
        let io = |e: io::Error| e.to_string();
        std::fs::create_dir_all(ssh.dir.join("home")).map_err(io)?;
        std::fs::set_permissions(&ssh.dir, std::fs::Permissions::from_mode(0o700)).map_err(io)?;
        let Some(key) = &ssh.key else {
            return Ok(());
        };
        let url = self.spec.push_url.as_str();
        let key = key
            .key_for(url, ssh.passphrase.as_ref())
            .map_err(|e| e.to_string())?;
        write_secret(&ssh.dir.join("key"), key.text.as_bytes(), 0o600).map_err(io)?;
        if let Some(passphrase) = &key.passphrase {
            let copy = ssh.dir.join("passphrase");
            write_secret(&copy, passphrase.expose().as_bytes(), 0o400).map_err(io)?;
            let askpass = format!("#!/bin/sh\nexec cat {}\n", shell_quoted(&copy));
            write_secret(&ssh.dir.join("askpass"), askpass.as_bytes(), 0o500).map_err(io)?;
        }
        Ok(())
    }

    /// `GIT_SSH_COMMAND` for this remote: OpenSSH with no configuration but
    /// these options.
    fn ssh_command(&self, ssh: &Ssh) -> String {
        let files = &self.spec.files;
        let path = |p: Option<&Path>| p.map_or_else(|| "none".to_owned(), shell_quoted);
        let known_hosts = path(files.known_hosts.as_deref());
        let agent = path(files.ssh_agent.as_deref());
        let (identity, only) = if ssh.key.is_some() {
            (shell_quoted(&ssh.dir.join("key")), "yes")
        } else {
            // The agent's keys only: an identity named keeps ssh from its
            // default key files, and `IdentitiesOnly` would filter the
            // agent's keys to it.
            ("/dev/null".to_owned(), "no")
        };
        let secs = |d: Duration| d.as_secs().max(1);
        let alive = SSH_ALIVE_INTERVAL.min(self.stall.io);
        let count = (self.stall.io.as_secs() / secs(alive)).max(1);
        let mut options = vec![
            "-F /dev/null".to_owned(),
            format!("-o UserKnownHostsFile={known_hosts}"),
            "-o GlobalKnownHostsFile=/dev/null".to_owned(),
            "-o StrictHostKeyChecking=yes".to_owned(),
            format!("-o IdentitiesOnly={only}"),
            format!("-o IdentityFile={identity}"),
            format!("-o IdentityAgent={agent}"),
            "-o PasswordAuthentication=no".to_owned(),
            "-o KbdInteractiveAuthentication=no".to_owned(),
            "-o UpdateHostKeys=no".to_owned(),
            "-o BatchMode=no".to_owned(),
            format!("-o ConnectTimeout={}", secs(self.stall.connect)),
            format!("-o ServerAliveInterval={}", secs(alive)),
            format!("-o ServerAliveCountMax={count}"),
        ];
        if remote_url::url_username(&self.spec.push_url).is_none() {
            options.push(format!("-o User={DEFAULT_SSH_USERNAME}"));
        }
        format!("{} {}", shell_quoted(&ssh.program), options.join(" "))
    }

    /// The settings every call hands git in `GIT_CONFIG_*` variables.
    fn config(&self) -> Vec<(String, String)> {
        let url = self.spec.push_url.as_str();
        let stall = self.stall.io.as_secs();
        let mut config: Vec<(String, String)> = [
            ("protocol.allow", "never"),
            ("protocol.file.allow", "always"),
            ("protocol.http.allow", "always"),
            ("protocol.https.allow", "always"),
            ("protocol.ssh.allow", "always"),
            // A redirect would carry every later request to another URL.
            ("http.followRedirects", "false"),
            ("http.lowSpeedLimit", "1"),
            ("gc.auto", "0"),
            ("maintenance.auto", "false"),
            ("core.fsync", "objects,reference"),
            // No helper but the one scoped to this URL below.
            ("credential.helper", ""),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
        config.push(("http.lowSpeedTime".into(), stall.max(1).to_string()));
        config.push((
            "http.connectTimeout".into(),
            self.stall.connect.as_secs().max(1).to_string(),
        ));
        if let Some(login) = &self.login {
            config.push((
                format!("credential.{url}.helper"),
                format!(
                    "!f() {{ test \"$1\" = get || exit 0; exec git credential-store --file={} get; }}; f",
                    shell_quoted(&login.store)
                ),
            ));
            config.push((format!("credential.{url}.useHttpPath"), "true".into()));
        }
        if let Some(ca) = &self.spec.files.ca_info {
            config.push((format!("http.{url}.sslCAInfo"), ca.display().to_string()));
        }
        if let Some(proxy) = &self.spec.proxy
            && crate::proxy::git_uses_proxy(url)
        {
            config.push((format!("http.{url}.proxy"), proxy.url.clone()));
        }
        config
    }

    /// git run in `dir` with `args` and this remote's settings, through
    /// the stop: a call that touches no remote, run to its end.
    fn run(&self, dir: &Path, args: &[&str]) -> Result<Output, ChildError> {
        self.run_with(dir, args, &[], true)
    }

    /// git run in `dir` with `args`, `env` and this remote's settings,
    /// through the stop ([`PushStop::run`]): `local` when it runs to its
    /// end whatever the stop does.
    fn run_with(
        &self,
        dir: &Path,
        args: &[&str],
        env: &[(&str, &str)],
        local: bool,
    ) -> Result<Output, ChildError> {
        self.stop.run(self.command(dir, args, env), local)
    }

    /// The command [`GitProgram::run_with`] runs.
    fn command(&self, dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Command {
        let mut cmd = agentfs_git::git_cli::command(&self.git, dir);
        let config = self.config();
        cmd.env("GIT_CONFIG_COUNT", config.len().to_string());
        for (i, (key, value)) in config.iter().enumerate() {
            cmd.env(format!("GIT_CONFIG_KEY_{i}"), key)
                .env(format!("GIT_CONFIG_VALUE_{i}"), value);
        }
        if let Some(ssh) = &self.ssh {
            cmd.env("GIT_SSH_COMMAND", self.ssh_command(ssh))
                .env("GIT_SSH_VARIANT", "ssh")
                .env("HOME", ssh.dir.join("home"));
            if ssh.passphrase.is_some() {
                cmd.env("SSH_ASKPASS", ssh.dir.join("askpass"))
                    .env("SSH_ASKPASS_REQUIRE", "force");
            }
        }
        for (key, value) in env {
            cmd.env(key, value);
        }
        cmd.args(args);
        cmd
    }

    /// A network call: git run in `dir`, killed with its group by the stop
    /// unless the remote is a path.
    fn network(&self, dir: &Path, args: &[&str]) -> Result<Output, RemoteFailure> {
        self.network_with(dir, args, &[])
    }

    /// [`GitProgram::network`] with `env` too.
    fn network_with(
        &self,
        dir: &Path,
        args: &[&str],
        env: &[(&str, &str)],
    ) -> Result<Output, RemoteFailure> {
        let local = remote_url::transport(self.url()) == Transport::Local;
        match self.run_with(dir, args, env, local) {
            Ok(out) => Ok(out),
            Err(ChildError::Cancelled) => Err(RemoteFailure::Cancelled),
            Err(ChildError::Io(e)) => Err(self.not_sent(e.to_string().as_bytes())),
        }
    }

    /// git run in `dir`: its trimmed standard output, or its standard error
    /// as the error.
    fn checked(&self, dir: &Path, args: &[&str]) -> io::Result<String> {
        let out = self.run(dir, args).map_err(child_io)?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
        } else {
            Err(io::Error::other(format!(
                "git {}: {}",
                args.first().copied().unwrap_or_default(),
                String::from_utf8_lossy(&out.stderr).trim()
            )))
        }
    }

    /// `message` scrubbed of the URL's userinfo.
    fn scrubbed(&self, message: &str) -> String {
        scrub_userinfo(message.trim(), &self.spec.push_url)
    }

    /// A call that reached no answer, before anything was sent.
    fn not_sent(&self, stderr: &[u8]) -> RemoteFailure {
        let text = String::from_utf8_lossy(stderr);
        RemoteFailure::NotSent {
            label: label_of(&text),
            message: self.scrubbed(&text),
        }
    }

    /// The login and SSH files refreshed before a network call: a changed
    /// file is rewritten; an unreadable one fails the call.
    fn before_network(&self) -> Result<(), RemoteFailure> {
        if self.stop.cancelled() {
            return Err(RemoteFailure::Cancelled);
        }
        self.login_line().map_err(|e| RemoteFailure::NotSent {
            label: AlarmLabel::Auth,
            message: format!("the remote's login: {e}"),
        })?;
        self.ssh_files().map_err(|e| RemoteFailure::NotSent {
            label: AlarmLabel::Auth,
            message: format!("the remote's SSH files: {e}"),
        })
    }

    /// A network call that ended: a signal after the stop's cancel is the
    /// cancel's, else what git said.
    fn ended(&self, out: &Output) -> Result<(), RemoteFailure> {
        if out.status.success() {
            Ok(())
        } else if out.status.code().is_none() && self.stop.cancelled() {
            Err(RemoteFailure::Cancelled)
        } else {
            Err(self.not_sent(&out.stderr))
        }
    }

    fn url(&self) -> &str {
        &self.spec.push_url
    }

    fn local(message: impl std::fmt::Display) -> LocalFailure {
        LocalFailure {
            message: message.to_string(),
        }
    }
}

/// Whether `spec` can be bound ([`check_keyed`], naming the push URL's key
/// `remote.<name>.url`). The operator settings' read of the remotes calls
/// it, so every spec a launcher is handed binds.
///
/// # Errors
///
/// As [`check_keyed`].
pub fn check(spec: &RemoteSpec) -> Result<(), BindError> {
    check_keyed(spec, &format!("remote.{}.url", spec.name.as_str()))
}

/// Whether `spec` can be bound, `url_key` naming the key that set its push
/// URL in the messages: no secret in its URL, the transport's rules for
/// its files and keys ([`connection::check_rules`]), then the URL as the
/// git program serves it: a path or `file://`, `https`, `ssh`, and `http`
/// without a login.
///
/// # Errors
///
/// [`BindError::Userinfo`], [`BindError::Connection`],
/// [`BindError::LoginOverHttp`] or [`BindError::Protocol`].
pub fn check_keyed(spec: &RemoteSpec, url_key: &str) -> Result<(), BindError> {
    let remote = || spec.name.as_str().to_owned();
    let url = spec.push_url.as_str();
    let transport = remote_url::transport(url);
    let http = matches!(transport, Transport::Http | Transport::Https);
    if remote_url::has_password(url) || (http && remote_url::url_username(url).is_some()) {
        return Err(BindError::Userinfo { remote: remote() });
    }
    connection::check_rules(spec, url_key)?;
    match transport {
        Transport::Local | Transport::Https | Transport::Ssh => Ok(()),
        Transport::Http if spec.files.credentials.is_some() => {
            Err(BindError::LoginOverHttp { remote: remote() })
        }
        Transport::Http => Ok(()),
        Transport::Other => Err(BindError::Protocol {
            remote: remote(),
            protocol: url
                .split_once("://")
                .map_or(url, |(scheme, _)| scheme)
                .to_owned(),
        }),
    }
}

/// `name` as found at the fixed `PATH` ([`agentfs_git::git_cli::GIT_PATH`]):
/// an executable file.
fn find_program(name: &str) -> Option<PathBuf> {
    agentfs_git::git_cli::GIT_PATH
        .split(':')
        .map(|dir| Path::new(dir).join(name))
        .find(|path| {
            std::fs::metadata(path)
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

/// `bytes` written to `path` with `mode`, through a temporary file renamed
/// over it, unless it already holds them.
fn write_secret(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    if std::fs::read(path).ok().as_deref() == Some(bytes) {
        return Ok(());
    }
    let tmp = path.with_extension("tmp");
    let _ = std::fs::remove_file(&tmp);
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        std::io::Write::write_all(&mut file, bytes)?;
    }
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode))?;
    std::fs::rename(&tmp, path)
}

/// `path` gone, whether or not it was there.
fn remove_if_there(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// A child that did not run, as an I/O error of a call that touches no
/// remote.
fn child_io(e: ChildError) -> io::Error {
    match e {
        ChildError::Cancelled => io::Error::other("cancelled by the stop"),
        ChildError::Io(e) => e,
    }
}

/// The volume a commit's message names in its last [`VOLUME_ID_TRAILER`].
fn owner_in(message: &str) -> TipOwner {
    message
        .lines()
        .rev()
        .find_map(|line| {
            let value = line.strip_prefix(VOLUME_ID_TRAILER)?.strip_prefix(':')?;
            value.trim().parse::<VolumeId>().ok()
        })
        .map_or(TipOwner::Unmarked, TipOwner::Volume)
}

/// `text` with every byte but RFC 3986's unreserved ones percent-encoded,
/// as a URL's userinfo and a query's value carry it.
pub(crate) fn percent_encode(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Where the copies of `spec`'s login and SSH key for the repository `kept`
/// go: `kept` itself, or, with [`CredentialFiles::copies`], a directory there
/// named after its last two parts (`remotes-origin.git`), since a volume may
/// keep several repositories of one remote.
///
/// [`CredentialFiles::copies`]: agentfs_contracts::replication::CredentialFiles::copies
fn copies_dir(spec: &RemoteSpec, kept: &Path) -> PathBuf {
    let Some(dir) = &spec.files.copies else {
        return kept.to_path_buf();
    };
    let part = |path: Option<&Path>| {
        path.and_then(Path::file_name)
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    dir.join(format!("{}-{}", part(kept.parent()), part(Some(kept))))
}

/// `path` single-quoted for the shell.
fn shell_quoted(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

/// Whether a listed `name` matches `pattern`: the name itself, or, for a
/// pattern ending in `*`, every name under what precedes it.
fn matches(pattern: &str, name: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(under) => name.starts_with(under),
        None => name == pattern,
    }
}

/// `name` past `refs/`.
fn past_refs(name: &str) -> &str {
    name.strip_prefix("refs/").unwrap_or(name)
}

/// The ref lines of `git push --porcelain`'s output: each ref's flag and
/// summary.
fn porcelain(stdout: &str) -> Vec<(char, String)> {
    stdout
        .lines()
        .filter_map(|line| {
            let mut parts = line.splitn(3, '\t');
            let flag = parts.next()?;
            let _refs = parts.next()?;
            let summary = parts.next().unwrap_or_default();
            let mut chars = flag.chars();
            let flag = chars.next()?;
            chars.next().is_none().then(|| (flag, summary.to_owned()))
        })
        .collect()
}

/// Whether a porcelain flag reports the ref landed: updated, forced, new,
/// deleted or already there.
fn landed_flag(flag: char) -> bool {
    matches!(flag, ' ' | '+' | '-' | '*' | '=')
}

impl Remote for GitProgram {
    fn list(&mut self, patterns: &[&str]) -> Result<BTreeMap<String, CommitId>, RemoteFailure> {
        self.before_network()?;
        let url = self.url().to_owned();
        let mut args = vec!["ls-remote", "--refs", "--", url.as_str()];
        args.extend_from_slice(patterns);
        let out = self.network(&self.kept, &args)?;
        self.ended(&out)?;
        let mut listed = BTreeMap::new();
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let Some((hex, name)) = line.split_once('\t') else {
                continue;
            };
            let Ok(commit) = hex.parse::<CommitId>() else {
                continue;
            };
            if patterns.iter().any(|pattern| matches(pattern, name)) {
                listed.insert(name.to_owned(), commit);
            }
        }
        Ok(listed)
    }

    fn fetch(&mut self, refs: &[RemoteRef], depth: Depth) -> Result<(), RemoteFailure> {
        self.before_network()?;
        if refs.is_empty() {
            return Ok(());
        }
        let url = self.url().to_owned();
        let (dir, depth_arg, into) = match depth {
            Depth::One => (self.kept.clone(), Some("--depth=1"), FETCHED_ONE.to_owned()),
            Depth::Full => (
                self.state.clone(),
                None,
                format!("refs/remotes/{}/", self.spec.name.as_str()),
            ),
        };
        let mut args: Vec<String> = ["fetch", "--quiet", "--atomic", "--no-tags"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        args.push("--no-write-fetch-head".into());
        args.extend(depth_arg.map(str::to_owned));
        args.push("--".into());
        args.push(url);
        args.extend(
            refs.iter()
                .map(|r| format!("+{}:{into}{}", r.as_str(), past_refs(r.as_str()))),
        );
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = self.network(&dir, &args)?;
        self.ended(&out)
    }

    fn push(&mut self, updates: &[RefUpdate], atomic: bool) -> Result<Pushed, RemoteFailure> {
        self.before_network()?;
        if updates.is_empty() {
            return Ok(Pushed::Landed);
        }
        let marks = self.marks_for(updates);
        // git measures nothing whole past a shallow mark: a take goes as it is.
        if marks == Marks::PassedOver
            && let Some(refused) = self.send_ahead(updates)?
        {
            return Ok(refused);
        }
        let url = self.url().to_owned();
        let mut args: Vec<String> = vec!["push".into(), "--porcelain".into(), "--no-verify".into()];
        if atomic {
            args.push("--atomic".into());
        }
        for update in updates {
            match update.expect() {
                Expect::Lease(was) => {
                    args.push(format!(
                        "--force-with-lease={}:{was}",
                        update.name().as_str()
                    ));
                }
                Expect::Absent => {
                    args.push(format!("--force-with-lease={}:", update.name().as_str()));
                }
                Expect::Forward => {}
            }
        }
        args.push("--".into());
        args.push(url);
        args.extend(
            updates
                .iter()
                .map(|u| format!("{}:{}", u.to(), u.name().as_str())),
        );
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let left;
        let env: &[(&str, &str)] = match &marks {
            Marks::PassedOver => &[NO_SHALLOW],
            Marks::Read => &[],
            Marks::Fewer(file) => {
                left = [(NO_SHALLOW.0, file.as_str())];
                &left
            }
        };
        let pushed = self
            .network_with(&self.kept, &args, env)
            .and_then(|out| self.pushed(&out));
        self.sent(updates, matches!(pushed, Ok(Pushed::Landed)));
        pushed
    }
}

impl GitProgram {
    /// What a push's child said.
    fn pushed(&self, out: &Output) -> Result<Pushed, RemoteFailure> {
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let refs = porcelain(&stdout);
        if out.status.code().is_none() {
            return Err(RemoteFailure::Unknown {
                label: AlarmLabel::Unreachable,
                message: self.scrubbed(&format!(
                    "the git program ended by a signal ({}); the push may have landed: {stderr}",
                    out.status
                )),
            });
        }
        if refs.is_empty() {
            if out.status.success() {
                return Ok(Pushed::Landed);
            }
            return Err(self.not_sent(&out.stderr));
        }
        if out.status.success() && refs.iter().all(|(flag, _)| landed_flag(*flag)) {
            return Ok(Pushed::Landed);
        }
        let summaries: Vec<&str> = refs.iter().map(|(_, s)| s.as_str()).collect();
        let said = format!("{}\n{}", stderr.trim(), summaries.join("\n"));
        Ok(Pushed::NotLanded {
            label: label_of(&said),
            message: self.scrubbed(&said),
        })
    }
}

impl GitProgram {
    /// Fetches `prefix`'s `inbox/*` from this remote into the bare
    /// repository at `inbox` (docs/patches.md): every numbered patch ref set
    /// to the remote's value (a producer's leased `--replace` moves one), in
    /// one atomic fetch. A remote ref whose name is no patch number is not
    /// fetched; no ref is deleted; the volume's own repositories are never
    /// written. The remote must answer, its listing of the inbox, within
    /// `timeout`, or the call is killed with its group, as the stop kills
    /// it. A listing that has not answered by a third of `timeout` is asked
    /// again beside it, each on a connection of its own, at most
    /// [`LISTINGS`] at once; the first answer wins ([`GitProgram::listing`]).
    /// The fetch of the patches listed has no time limit but the stall
    /// limits every call has, so a patch of any size is fetched whole,
    /// unless `within` bounds the whole call: a start that no remote may
    /// hold gives up the fetch there, and it is killed the same way.
    ///
    /// # Errors
    ///
    /// [`RemoteFailure`]: unreachable, a refused login, an untrusted host,
    /// the timeout; [`RemoteFailure::Cancelled`] by the stop. A failed fetch
    /// leaves every local ref as it was.
    pub fn fetch_inbox(
        &mut self,
        inbox: &Path,
        prefix: &Prefix,
        timeout: Duration,
        within: Option<Duration>,
    ) -> Result<FetchedInbox, RemoteFailure> {
        let started = Instant::now();
        let timeout = within.map_or(timeout, |within| within.min(timeout));
        let deadline = started + timeout;
        self.before_network()?;
        let under = prefix.inbox_refs();
        let url = self.url().to_owned();
        let pattern = format!("{under}*");
        let listed = self.listing(
            deadline,
            timeout,
            &["ls-remote", "--refs", "--", &url, &pattern],
        )?;
        let wanted: Vec<String> = String::from_utf8_lossy(&listed.stdout)
            .lines()
            .filter_map(|line| {
                let (_, name) = line.split_once('\t')?;
                name.strip_prefix(under.as_str())?
                    .parse::<PatchNumber>()
                    .ok()?;
                Some(name.to_owned())
            })
            .collect();
        let before = self.inbox_refs(inbox, &under)?;
        if !wanted.is_empty() {
            let mut args: Vec<String> = [
                "fetch",
                "--quiet",
                "--atomic",
                "--no-tags",
                "--no-prune",
                "--no-write-fetch-head",
                "--",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect();
            args.push(url);
            args.extend(wanted.iter().map(|name| format!("+{name}:{name}")));
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            match within {
                None => self.unbounded(inbox, &args)?,
                Some(within) => self.bounded(inbox, &args, started, within)?,
            };
        }
        let after = self.inbox_refs(inbox, &under)?;
        Ok(FetchedInbox {
            updated: after
                .into_iter()
                .filter(|(number, tip)| before.get(number) != Some(tip))
                .collect(),
        })
    }

    /// The published branch `name` fetched with its whole history into the
    /// kept repository, where it stays reachable: its newest commit there,
    /// or none where the remote has no such branch. Neither the state
    /// area's repository nor any other ref is written.
    ///
    /// # Errors
    ///
    /// As [`Remote::fetch`]'s; the kept repository then holds what it held.
    pub fn fetch_branch(&mut self, name: &RemoteRef) -> Result<Option<CommitId>, RemoteFailure> {
        if !self.list(&[name.as_str()])?.contains_key(name.as_str()) {
            return Ok(None);
        }
        let url = self.url().to_owned();
        let into = format!("{FETCHED_BRANCH}{}", past_refs(name.as_str()));
        let spec = format!("+{}:{into}", name.as_str());
        self.unbounded(
            &self.kept,
            &[
                "fetch",
                "--quiet",
                "--no-tags",
                "--no-write-fetch-head",
                "--",
                &url,
                &spec,
            ],
        )?;
        let local = |why: String| RemoteFailure::NotSent {
            label: AlarmLabel::Local,
            message: format!("reading {into}: {why}"),
        };
        self.checked(&self.kept, &["rev-parse", "--verify", &into])
            .map_err(|e| local(e.to_string()))?
            .trim()
            .parse::<CommitId>()
            .map(Some)
            .map_err(|e| local(e.to_string()))
    }

    /// The inbox's listing, `args` run in the kept repository, answered by
    /// `deadline`: one call at once, and another beside those still running
    /// at each third of `timeout` until [`LISTINGS`] were asked, each a
    /// process of its own, so a connection lost on the way (a dropped
    /// handshake, a lookup or a proxy that never answers) does not spend the
    /// whole timeout. The first that succeeds is the answer; a call the
    /// remote answered with a failure (a refused login, no such repository)
    /// is the failure at once, as asking again would get the same. Past
    /// `deadline` each call still running is killed with its group, and the
    /// listing fails as `Unreachable`. A call still running when another
    /// answered runs on, unread, until it ends or `deadline` kills it; the
    /// stop's cancel kills it as any other.
    fn listing(
        &self,
        deadline: Instant,
        timeout: Duration,
        args: &[&str],
    ) -> Result<Output, RemoteFailure> {
        let timed_out = || RemoteFailure::NotSent {
            label: AlarmLabel::Unreachable,
            message: format!(
                "no answer from {} within agentfs.patchFetchTimeout ({timeout:?})",
                crate::failure::redact_url(self.url())
            ),
        };
        let local = remote_url::transport(self.url()) == Transport::Local;
        let every = timeout / LISTINGS;
        let (answers, answered) = std::sync::mpsc::channel();
        let (mut asked, mut running) = (0, 0_u32);
        let mut next = Instant::now();
        let mut failed = None;
        loop {
            let now = Instant::now();
            let left = deadline.saturating_duration_since(now);
            if left.is_zero() {
                // Past `deadline` nothing more is asked.
                asked = LISTINGS;
            }
            if asked < LISTINGS && now >= next {
                let (command, stop, answers) = (
                    self.command(&self.kept, args, &[]),
                    Arc::clone(&self.stop),
                    answers.clone(),
                );
                let started = std::thread::Builder::new()
                    .name("inbox-listing".into())
                    .spawn(move || {
                        // The listing may have its answer already: no one
                        // reads this one.
                        let _ = answers.send(stop.run_within(command, local, Some(left)));
                    });
                asked += 1;
                next = now + every;
                match started {
                    Ok(_) => running += 1,
                    Err(e) => failed = Some(self.not_sent(e.to_string().as_bytes())),
                }
            }
            if running == 0 {
                return Err(failed.unwrap_or_else(timed_out));
            }
            let answer = if asked < LISTINGS {
                match answered.recv_timeout(next.saturating_duration_since(Instant::now())) {
                    Ok(answer) => answer,
                    Err(_) => continue,
                }
            } else {
                // Each call ends by `deadline`: its limit kills it.
                match answered.recv() {
                    Ok(answer) => answer,
                    Err(_) => return Err(failed.unwrap_or_else(timed_out)),
                }
            };
            running -= 1;
            let out = match answer {
                Ok(out) => out,
                Err(ChildError::Cancelled) => return Err(RemoteFailure::Cancelled),
                Err(ChildError::Io(e)) => {
                    failed = Some(self.not_sent(e.to_string().as_bytes()));
                    continue;
                }
            };
            if out.status.code().is_none() && !self.stop.cancelled() {
                // Killed at `deadline`.
                failed = Some(timed_out());
                continue;
            }
            self.ended(&out)?;
            return Ok(out);
        }
    }

    /// A network call in `dir` that only the stall limits and the stop end.
    fn unbounded(&self, dir: &Path, args: &[&str]) -> Result<Output, RemoteFailure> {
        let out = self.network(dir, args)?;
        self.ended(&out)?;
        Ok(out)
    }

    /// [`GitProgram::unbounded`], killed with its group once `within` has
    /// passed since `started`.
    fn bounded(
        &self,
        dir: &Path,
        args: &[&str],
        started: Instant,
        within: Duration,
    ) -> Result<Output, RemoteFailure> {
        let local = remote_url::transport(self.url()) == Transport::Local;
        let left = within.saturating_sub(started.elapsed());
        let out = match self
            .stop
            .run_within(self.command(dir, args, &[]), local, Some(left))
        {
            Ok(out) => out,
            Err(ChildError::Cancelled) => return Err(RemoteFailure::Cancelled),
            Err(ChildError::Io(e)) => return Err(self.not_sent(e.to_string().as_bytes())),
        };
        if out.status.code().is_none() && !self.stop.cancelled() && started.elapsed() >= within {
            return Err(RemoteFailure::NotSent {
                label: AlarmLabel::Unreachable,
                message: format!(
                    "{} did not send every patch within {within:?}",
                    crate::failure::redact_url(self.url())
                ),
            });
        }
        self.ended(&out)?;
        Ok(out)
    }

    /// The numbered patch refs under `under` in the repository `inbox`.
    fn inbox_refs(
        &self,
        inbox: &Path,
        under: &str,
    ) -> Result<BTreeMap<PatchNumber, CommitId>, RemoteFailure> {
        let local = |e: io::Error| RemoteFailure::NotSent {
            label: AlarmLabel::Local,
            message: format!("reading the inbox {}: {e}", inbox.display()),
        };
        let out = self
            .run(
                inbox,
                &["for-each-ref", "--format=%(objectname) %(refname)", under],
            )
            .map_err(|e| local(child_io(e)))?;
        if !out.status.success() {
            return Err(local(io::Error::other(
                String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            )));
        }
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|line| {
                let (hex, name) = line.split_once(' ')?;
                let number = name.strip_prefix(under)?.parse::<PatchNumber>().ok()?;
                Some((number, hex.parse::<CommitId>().ok()?))
            })
            .collect())
    }
}

impl LineObjects for GitProgram {
    fn write_line(&mut self, line: &LineCommit) -> Result<LineValue, LocalFailure> {
        // The empty tree, written as every object is (`core.fsync`).
        let tree = self
            .checked(&self.kept, &["hash-object", "-t", "tree", "-w", "--stdin"])
            .map_err(Self::local)?;
        let message = line::encode(line);
        let parents: Vec<String> = line::parents(line)
            .iter()
            .map(ToString::to_string)
            .collect();
        let mut args = vec!["commit-tree", tree.as_str()];
        for parent in &parents {
            args.push("-p");
            args.push(parent);
        }
        args.push("-m");
        args.push(&message);
        let out = self
            .run_with(
                &self.kept,
                &args,
                &[
                    ("GIT_AUTHOR_NAME", AUTHOR.0),
                    ("GIT_AUTHOR_EMAIL", AUTHOR.1),
                    ("GIT_COMMITTER_NAME", AUTHOR.0),
                    ("GIT_COMMITTER_EMAIL", AUTHOR.1),
                ],
                true,
            )
            .map_err(|e| Self::local(child_io(e)))?;
        if !out.status.success() {
            return Err(Self::local(format!(
                "writing a line commit: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        let hex = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        let commit: CommitId = hex
            .parse()
            .map_err(|_| Self::local(format!("git wrote no commit id: {hex:?}")))?;
        // The ref keeps the commit, fsynced with it (`core.fsync`).
        self.checked(&self.kept, &["update-ref", PENDING_REF, &hex])
            .map_err(Self::local)?;
        LineValue::decoded(commit, &message)
            .map(|(value, _)| value)
            .map_err(|e| Self::local(format!("the codec refused its own line: {e}")))
    }

    fn read_line(&mut self, at: CommitId) -> Result<(LineValue, LineCommit), LineReadError> {
        let message = self
            .message(at)
            .map_err(|e| LineReadError::Local(Self::local(format!("reading line commit {e}"))))?;
        Ok(LineValue::decoded(at, &message)?)
    }

    fn reaches(&mut self, tip: CommitId, of: CommitId) -> Result<bool, LocalFailure> {
        if tip == of {
            return Ok(self.holds(tip));
        }
        let kept_objects = self.kept.join("objects").display().to_string();
        let lent = [("GIT_ALTERNATE_OBJECT_DIRECTORIES", kept_objects.as_str())];
        let (of_hex, tip_hex) = (of.to_string(), tip.to_string());
        let out = self
            .run_with(
                &self.state,
                &["merge-base", "--is-ancestor", &of_hex, &tip_hex],
                &lent,
                true,
            )
            .map_err(|e| Self::local(child_io(e)))?;
        match out.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ if !self.holds(tip) || !self.holds(of) => Ok(false),
            // `of` fetched alone at depth 1 into the kept repository (an
            // owner read), its parents unknown: the state area holds the
            // whole history of what this side reaches, so a commit it lacks
            // is no ancestor.
            _ if !self.in_state(of) => Ok(false),
            _ => Err(Self::local(format!(
                "reading whether {tip} reaches {of}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ))),
        }
    }

    fn owner(&mut self, commit: CommitId) -> Result<TipOwner, LocalFailure> {
        self.message(commit)
            .map(|message| owner_in(&message))
            .map_err(|e| Self::local(format!("reading the owner of {e}")))
    }
}

/// Which of the kept repository's shallow marks a push reads.
#[derive(Debug, PartialEq, Eq)]
enum Marks {
    /// None: this side holds every history git walks.
    PassedOver,
    /// All of them.
    Read,
    /// The ones in this file: those git needs to walk what is here. Empty
    /// text when it needs none.
    Fewer(String),
}

impl GitProgram {
    /// The shallow marks a push of `updates` reads: none when it needs none
    /// ([`GitProgram::history_held`]), else only the needed ones: a mark is
    /// left out when its commit's history can be walked under the others.
    /// A home refuses what it is sent under a mark none of its refs reaches
    /// (`shallow update not allowed`), at every retry, and a mark outlives
    /// its use: a take or a release that was read back, lost by the home,
    /// then written again within its second is the same commit, still
    /// marked. A failure reads them all.
    fn marks_for(&self, updates: &[RefUpdate]) -> Marks {
        if self.history_held(updates) {
            return Marks::PassedOver;
        }
        self.marks_needed().map_or(Marks::Read, Marks::Fewer)
    }

    /// The file of the marks needed ([`MARKS_LEFT`]), empty text when none
    /// is; `None` when all are, or on a failure.
    fn marks_needed(&self) -> Option<String> {
        let marks = std::fs::read_to_string(self.kept.join("shallow")).ok()?;
        let all: Vec<&str> = marks.lines().collect();
        let path = self.kept.join(MARKS_LEFT);
        let file = |left: &[&str]| -> Option<String> {
            // git refuses a file with no mark in it.
            if left.is_empty() {
                return Some(String::new());
            }
            std::fs::write(&path, left.join("\n") + "\n").ok()?;
            path.to_str().map(str::to_owned)
        };
        let mut left = all.clone();
        for mark in &all {
            let others: Vec<&str> = left.iter().copied().filter(|m| m != mark).collect();
            if self.whole(&[(*mark).to_owned()], &file(&others)?) {
                left = others;
            }
        }
        if left.len() == all.len() {
            return None;
        }
        file(&left)
    }

    /// Whether the kept repository's shallow marks can be passed over for a
    /// push of `updates`: this side holds the whole history of every commit
    /// it sends and of every value it replaces, both of which git walks. A
    /// depth-1 read marks the commit it fetched as having no parents, for
    /// good; a full fetch into the state area, or a cache that already held
    /// them, makes that untrue. The marks stay for the push that needs them:
    /// a take, sent before the history it takes is fetched. A failure uses
    /// them.
    ///
    /// A replaced value held nowhere here is left out: git cannot walk it
    /// either.
    fn history_held(&self, updates: &[RefUpdate]) -> bool {
        if !self.kept.join("shallow").exists() {
            return true;
        }
        let mut walked: Vec<String> = Vec::new();
        for update in updates {
            walked.push(update.to().to_string());
            match update.expect() {
                Expect::Lease(was) => walked.push(was.to_string()),
                Expect::Absent => {}
                // No value is named: the last one read of that ref.
                Expect::Forward => {
                    let read = format!("{FETCHED_ONE}{}", past_refs(update.name().as_str()));
                    walked.extend(self.checked(&self.kept, &["rev-parse", "--verify", &read]));
                }
            }
        }
        self.whole(&walked, NO_SHALLOW.1)
    }

    /// Whether this side holds the whole history of each of `commits` that
    /// it has (`--ignore-missing`). One walk to what the state area's refs
    /// reach, as git checks what a fetch brought. It runs in the state area,
    /// which is never shallow, with the kept repository's objects lent to
    /// it, since a take's parent is a line only that one holds. A commit in
    /// the file `marks` counts as having no parents.
    fn whole(&self, commits: &[String], marks: &str) -> bool {
        let mut args = vec!["rev-list", "--quiet", "--ignore-missing"];
        args.extend(commits.iter().map(String::as_str));
        args.extend(["--not", "--all"]);
        let kept_objects = self.kept.join("objects").display().to_string();
        let lent = [
            ("GIT_ALTERNATE_OBJECT_DIRECTORIES", kept_objects.as_str()),
            (NO_SHALLOW.0, marks),
        ];
        self.run_with(&self.state, &args, &lent, true)
            .is_ok_and(|out| out.status.success())
    }

    /// Whether the kept repository or the state area holds `commit`.
    fn holds(&self, commit: CommitId) -> bool {
        let hex = format!("{commit}^{{commit}}");
        self.run(&self.kept, &["cat-file", "-e", &hex])
            .is_ok_and(|out| out.status.success())
    }

    /// Whether the state area's own objects hold `commit`, without the
    /// kept repository's.
    fn in_state(&self, commit: CommitId) -> bool {
        let hex = format!("{commit}^{{commit}}");
        self.run(&self.state, &["cat-file", "-e", &hex])
            .is_ok_and(|out| out.status.success())
    }

    /// The message of the commit `at`, from the kept repository or the
    /// state area; the error names `at`.
    fn message(&self, at: CommitId) -> Result<String, String> {
        let out = self
            .run(&self.kept, &["cat-file", "commit", &at.to_string()])
            .map_err(|e| format!("{at}: {}", child_io(e)))?;
        if !out.status.success() {
            return Err(format!(
                "{at}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        let text = String::from_utf8_lossy(&out.stdout);
        Ok(text
            .split_once("\n\n")
            .map_or("", |(_, message)| message)
            .to_owned())
    }
}

/// The alarm label of one of git's refusal texts (`(stale info)`, `File
/// exists`, `but expected`, ...): for an alarm, and for how soon a home is
/// asked again.
pub fn label_of(git_says: &str) -> AlarmLabel {
    let says = |needles: &[&str]| needles.iter().any(|n| git_says.contains(n));
    if says(&["File exists"]) {
        AlarmLabel::RefLocked
    } else if says(&["(stale info)", "but expected"]) {
        AlarmLabel::SwapLost
    } else if says(&["does not support --atomic"]) {
        AlarmLabel::NoAtomic
    } else if says(&["hook declined"]) {
        AlarmLabel::HookRefused
    } else if says(&["(non-fast-forward)", "(fetch first)"]) {
        AlarmLabel::NonFastForward
    } else if says(&["too large", "maxInputSize", "exceeds"]) {
        AlarmLabel::TooLarge
    } else if says(&[
        "returned error: 301",
        "returned error: 302",
        "returned error: 303",
        "returned error: 307",
        "returned error: 308",
        "redirect",
    ]) {
        AlarmLabel::Redirected
    } else if says(&[
        "Authentication failed",
        "could not read Username",
        "could not read Password",
        "Permission denied (",
        "returned error: 401",
        "returned error: 403",
    ]) {
        AlarmLabel::Auth
    } else if says(&[
        "SSL certificate",
        "server certificate",
        "Host key verification failed",
    ]) {
        AlarmLabel::UntrustedHost
    } else if says(&["atomic push failed", "atomic transaction failed"]) {
        AlarmLabel::AtomicFailed
    } else {
        AlarmLabel::Unreachable
    }
}

mod steps;
#[cfg(test)]
mod tests;
