//! The one transport of tree-volume remotes: the `git` program
//! (docs/target-architecture/future/remote-backed-rework.md, "One transport").
//! [`GitProgram`] implements the network port [`Remote`] and the kept
//! repository's [`LineObjects`]. git runs as `agentfs_git::git_cli::command`
//! runs it (its own environment, no system or global configuration), with
//! `protocol.allow` for `file`, `https` and `http` only (SSH is slice S6's),
//! `http.followRedirects=false`, and the remote's login handed only to a
//! credential helper scoped to the remote's URL. A login over `http://` is
//! refused at bind. Whether a write landed is never read from git's text:
//! the text sets an [`AlarmLabel`] only.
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
//! The login: `agentfsCredentials` is read (re-read when its file changes)
//! and written as one line of git's `credential-store` format, 0400, beside
//! the kept repository; `credential.<url>.helper` (`useHttpPath`) is a
//! wrapper that answers only `get` from that file, so git asks it only for
//! this remote's URL, and a `reject` never erases it.

use std::collections::BTreeMap;
use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::Arc;

use agentfs_contracts::remote::{
    AlarmLabel, Depth, Expect, LineObjects, LineReadError, LocalFailure, Pushed, RefUpdate, Remote,
    RemoteFailure,
};
use agentfs_contracts::replication::line::{self, LineCommit, LineValue};
use agentfs_contracts::replication::{CommitId, RemoteRef, RemoteSpec};

use crate::credentials::CredentialFile;
use crate::failure::scrub_userinfo;
use crate::remote_url::{self, Transport};
use crate::stop::PushStop;

/// Why a remote cannot be bound.
#[derive(Debug, thiserror::Error)]
pub enum BindError {
    /// A login on an `http://` URL: it would cross the network in clear.
    #[error("remote {remote}: a login is never sent over http://; use https://")]
    LoginOverHttp { remote: String },
    /// A protocol other than `file`, `https` and `http` (SSH: slice S6).
    #[error("remote {remote}: the {protocol} protocol is not served by the git program yet")]
    Protocol { remote: String, protocol: String },
    /// The remote's credential file could not be read.
    #[error("remote {remote}: its credentials: {source}")]
    Credentials {
        remote: String,
        #[source]
        source: io::Error,
    },
    /// No `git` program at the fixed `PATH`.
    #[error("no git program was found")]
    NoGit,
    /// The kept repository could not be made.
    #[error("the kept repository {}: {source}", path.display())]
    Kept {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

/// Where a read of `line` at depth 1 is kept in the kept repository: each
/// fetched ref under it, by its name past `refs/`.
const FETCHED_ONE: &str = "refs/keep/fetched/";
/// The last line commit written.
const PENDING_REF: &str = "refs/keep/pending";
/// The credential-store file beside the kept repository's objects.
const LOGIN_FILE: &str = "agentfs-login";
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
        let login = spec.files.credentials.as_ref().map(|path| Login {
            file: CredentialFile::new(path, &spec.push_url),
            store: kept.join(LOGIN_FILE),
        });
        let program = Self {
            git,
            spec: spec.clone(),
            kept: kept.to_path_buf(),
            state: state.to_path_buf(),
            stop,
            login,
        };
        let kept_error = |source: io::Error| BindError::Kept {
            path: kept.to_path_buf(),
            source,
        };
        program.make_kept().map_err(kept_error)?;
        program
            .login_line()
            .map_err(|source| BindError::Credentials { remote, source })?;
        Ok(program)
    }

    /// The kept repository made when absent, its settings and its
    /// alternates written when they differ.
    fn make_kept(&self) -> io::Result<()> {
        if !self.kept.join("HEAD").exists() {
            std::fs::create_dir_all(&self.kept)?;
            self.checked(&self.kept, &["init", "--quiet", "--bare"])?;
        }
        for (key, value) in KEPT_CONFIG {
            let now = self.run(&self.kept, &["config", "--get", key])?;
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
        let tmp = login.store.with_extension("tmp");
        let _ = std::fs::remove_file(&tmp);
        std::fs::write(&tmp, &line)?;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o400))?;
        std::fs::rename(&tmp, &login.store)
    }

    /// The settings every call hands git in `GIT_CONFIG_*` variables.
    fn config(&self) -> Vec<(String, String)> {
        let url = self.spec.push_url.as_str();
        let stall = u64::from(agentfs_git::SERVER_IO_TIMEOUT_MS.unsigned_abs()) / 1000;
        let mut config: Vec<(String, String)> = [
            ("protocol.allow", "never"),
            ("protocol.file.allow", "always"),
            ("protocol.http.allow", "always"),
            ("protocol.https.allow", "always"),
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

    /// git run in `dir` with `args` and this remote's settings.
    fn run(&self, dir: &Path, args: &[&str]) -> io::Result<Output> {
        self.run_with(dir, args, &[])
    }

    fn run_with(&self, dir: &Path, args: &[&str], env: &[(&str, &str)]) -> io::Result<Output> {
        let mut cmd = agentfs_git::git_cli::command(&self.git, dir);
        let config = self.config();
        cmd.env("GIT_CONFIG_COUNT", config.len().to_string());
        for (i, (key, value)) in config.iter().enumerate() {
            cmd.env(format!("GIT_CONFIG_KEY_{i}"), key)
                .env(format!("GIT_CONFIG_VALUE_{i}"), value);
        }
        for (key, value) in env {
            cmd.env(key, value);
        }
        cmd.args(args).output()
    }

    /// git run in `dir`: its trimmed standard output, or its standard error
    /// as the error.
    fn checked(&self, dir: &Path, args: &[&str]) -> io::Result<String> {
        let out = self.run(dir, args)?;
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

    /// The login refreshed before a network call: a changed file is
    /// rewritten; an unreadable one fails the call.
    fn before_network(&self) -> Result<(), RemoteFailure> {
        if self.stop.cancelled() {
            return Err(RemoteFailure::Cancelled);
        }
        self.login_line().map_err(|e| RemoteFailure::NotSent {
            label: AlarmLabel::Auth,
            message: format!("the remote's login: {e}"),
        })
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

/// `spec`'s URL as the git program serves it: `file`, `https`, and `http`
/// without a login.
fn check(spec: &RemoteSpec) -> Result<(), BindError> {
    let remote = || spec.name.as_str().to_owned();
    let url = spec.push_url.as_str();
    match remote_url::transport(url) {
        Transport::Local | Transport::Https => Ok(()),
        Transport::Http if spec.files.credentials.is_some() => {
            Err(BindError::LoginOverHttp { remote: remote() })
        }
        Transport::Http => Ok(()),
        Transport::Ssh => Err(BindError::Protocol {
            remote: remote(),
            protocol: "ssh".to_owned(),
        }),
        Transport::Other => Err(BindError::Protocol {
            remote: remote(),
            protocol: url
                .split_once("://")
                .map_or(url, |(scheme, _)| scheme)
                .to_owned(),
        }),
    }
}

/// `text` with every byte but RFC 3986's unreserved ones percent-encoded,
/// as a URL's userinfo carries it.
fn percent_encode(text: &str) -> String {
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
        let out = self
            .run(&self.kept, &args)
            .map_err(|e| self.not_sent(e.to_string().as_bytes()))?;
        if !out.status.success() {
            return Err(self.not_sent(&out.stderr));
        }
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
        let out = self
            .run(&dir, &args)
            .map_err(|e| self.not_sent(e.to_string().as_bytes()))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(self.not_sent(&out.stderr))
        }
    }

    fn push(&mut self, updates: &[RefUpdate], atomic: bool) -> Result<Pushed, RemoteFailure> {
        self.before_network()?;
        if updates.is_empty() {
            return Ok(Pushed::Landed);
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
        let local = remote_url::transport(self.url()) == Transport::Local;
        if self.stop.enter(local).is_err() {
            return Err(RemoteFailure::Cancelled);
        }
        let out = self.run(&self.kept, &args);
        self.stop.leave();
        let out = out.map_err(|e| self.not_sent(e.to_string().as_bytes()))?;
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
            )
            .map_err(Self::local)?;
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
        let out = self
            .run(&self.kept, &["cat-file", "commit", &at.to_string()])
            .map_err(|e| LineReadError::Local(Self::local(e)))?;
        if !out.status.success() {
            return Err(LineReadError::Local(Self::local(format!(
                "reading line commit {at}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ))));
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let message = text.split_once("\n\n").map_or("", |(_, message)| message);
        Ok(LineValue::decoded(at, message)?)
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
            )
            .map_err(Self::local)?;
        match out.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ if !self.holds(tip) || !self.holds(of) => Ok(false),
            _ => Err(Self::local(format!(
                "reading whether {tip} reaches {of}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ))),
        }
    }
}

impl GitProgram {
    /// Whether the kept repository or the state area holds `commit`.
    fn holds(&self, commit: CommitId) -> bool {
        let hex = format!("{commit}^{{commit}}");
        self.run(&self.kept, &["cat-file", "-e", &hex])
            .is_ok_and(|out| out.status.success())
    }
}

/// The alarm label of one of git's refusal texts (`(stale info)`, `File
/// exists`, `but expected`, ...): for an alarm only.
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

#[cfg(test)]
mod tests;
