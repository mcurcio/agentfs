//! A remote-backed volume's home reached through the `git` program
//! (docs/remotes.md, "Homes"): Replication's `Home` port. libgit2 never asks
//! a server for the `atomic` capability, so each push to a home runs
//! `git push --atomic --porcelain` with explicit `<commit>:<ref>` refspecs,
//! each ref leased at the value `git ls-remote` listed in the same attempt
//! (`--force-with-lease=<ref>:<expected>`, empty for a ref expected absent;
//! the listing holds the prefix's refs and the published branch)
//! after its claim is judged against the volume's history as
//! [`crate::claim`] judges a mirror's: the home applies every update or none,
//! and a lease that no longer holds lands nothing. A lease is only ever a
//! value the claim judged on the volume's history, so no push moves a ref off
//! it. The create is the same push with every ref expected absent, and a
//! home whose receive-pack does not advertise `atomic` refuses it
//! (`CreateError::NoAtomic`). A create that finds the prefix made by the
//! same volume id (a retry, on any node) sends nothing and adopts it; one
//! made by another id is refused (`CreateError::OtherVolume`). It adopts
//! only once a dry run of an atomic push (`git push --atomic --dry-run`,
//! which writes nothing) shows the home still advertises `atomic`. The tips are fetched at depth 1 (`git fetch
//! --depth=1`) into a bare repository the caller names.
//!
//! The program runs as `agentfs_git::git_cli::command` runs it (its own
//! environment, no system or global config), with the remote's credentials
//! for the push URL's host only, as an `http.<url>.extraHeader` handed in
//! `GIT_CONFIG_*` variables (never on the command line), its proxy as
//! `http.proxy`, `GIT_TERMINAL_PROMPT=0` and the `file` and `https`/`http`
//! protocols only. SSH homes are not built: [`HomeRemote::bind`] refuses
//! them ([`HomeBindError::SshNotBuilt`]). Its errors are classified from the
//! program's messages. A stop refuses a push before its child starts; a
//! started child is not killed by the stop, so a shutdown waits for it, at
//! most until it falls silent ([`PushStop::enter`] marks it updating).

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use agentfs_contracts::replication::{
    Applied, Carried, CarriedRef, CommitId, CreateError, Created, Floors, Home, HomeSeen, HomeTips,
    Prefix, PushFailureKind, PushReport, RefPush, Remote, RemoteError, RemoteRef, RemoteSpec,
    RowRef, Rule, TipOwner,
};
use agentfs_contracts::volume::VolumeId;
use base64::Engine as _;
use git2::{Oid, Repository};

use crate::credentials::CredentialFile;
use crate::failure::scrub_userinfo;
use crate::git_remote::{BindError, check, claim_holds, commit_id, oid, owner_in};
use crate::proxy;
use crate::remote_url::{self, Transport};
use crate::stop::PushStop;

/// The trailer every step's commit names its event in.
const EVENT_TRAILER: &str = "Agentfs-Event: ";
/// The trailer a root save names the open it closed in.
const OPEN_TRAILER: &str = "Agentfs-Open: ";
/// What `git push` says when the home does not advertise `atomic`.
const NO_ATOMIC: &str = "does not support --atomic";

/// Why a remote cannot be a home.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HomeBindError {
    #[error(transparent)]
    Bind(#[from] BindError),
    /// An `ssh://` or scp-like URL: the `git` program would need the
    /// remote's key, agent and known hosts handed to `ssh`, which is not
    /// built.
    #[error("remote {remote}: an SSH remote cannot be a home yet (homes over SSH are not built)")]
    SshNotBuilt { remote: String },
    /// No `git` program at the fixed `PATH` (`agentfs_git::git_cli::find_git`).
    #[error("a home is pushed by the git program, and none was found")]
    NoGit,
}

/// One home of one volume: the `git` program pushing from and fetching into
/// the volume's repositories.
pub struct HomeRemote {
    /// The `git` program (`agentfs_git::git_cli::find_git`).
    git: PathBuf,
    /// The volume's bare repository the pushes read; none before a lay-out
    /// (a home bound only to fetch tips).
    store: Option<PathBuf>,
    /// Where a foreign commit's owner is fetched alone, and where a home
    /// with no store lists from: `<scratch>/<remote>.git`.
    scratch: PathBuf,
    spec: RemoteSpec,
    prefix: Prefix,
    stop: Arc<PushStop>,
    bounds: Bounds,
}

/// How long the home's `git` program may wait on the home: no byte for
/// [`Bounds::stall`] over HTTP fails it (`http.lowSpeedTime`), and a call
/// that writes nothing on its output for [`Bounds::silence`] is killed.
/// Either is a failed attempt (`Unreachable`), which the mirror retries on
/// its schedule. Neither limits a transfer that keeps moving: pushes and
/// fetches run with `--progress`, so a moving transfer keeps writing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bounds {
    /// No byte for this long fails an HTTP transfer: libgit2's I/O timeout
    /// (`agentfs_git::SERVER_IO_TIMEOUT_MS`).
    pub stall: Duration,
    /// A call of the program that writes no byte on its stdout or stderr
    /// for this long is killed.
    pub silence: Duration,
}

impl Default for Bounds {
    fn default() -> Self {
        let io = Duration::from_millis(agentfs_git::SERVER_IO_TIMEOUT_MS.unsigned_abs().into());
        Self {
            stall: io,
            silence: io * 2,
        }
    }
}

/// One atomic push's result, as the program reported it.
enum Pushed {
    /// Every ref updated: each ref's porcelain flag.
    Applied(BTreeMap<String, char>),
    /// A lease no longer held, or the home refused a non-fast-forward:
    /// nothing landed.
    Moved,
    /// The home refused the whole push (a hook): each ref's reason.
    Refused(BTreeMap<String, String>),
    /// The home does not advertise `atomic`.
    NoAtomic,
}

impl HomeRemote {
    /// `spec` as a home of the volume whose prefix is `prefix`: checked as
    /// any remote is ([`check`]), then refused over SSH, then the `git`
    /// program found. `store` is the volume's `history.git`, none for a home
    /// bound only to read tips.
    ///
    /// # Errors
    ///
    /// [`HomeBindError`].
    pub fn bind(
        store: Option<&Path>,
        scratch: &Path,
        spec: &RemoteSpec,
        prefix: Prefix,
    ) -> Result<Self, HomeBindError> {
        check(spec)?;
        if remote_url::transport(&spec.push_url) == Transport::Ssh {
            return Err(HomeBindError::SshNotBuilt {
                remote: spec.name.as_str().to_owned(),
            });
        }
        let git = agentfs_git::git_cli::find_git().ok_or(HomeBindError::NoGit)?;
        Ok(Self {
            git,
            store: store.map(Path::to_path_buf),
            scratch: scratch.join(format!("{}.git", spec.name)),
            spec: spec.clone(),
            prefix,
            stop: Arc::new(PushStop::default()),
            bounds: Bounds::default(),
        })
    }

    /// This home with `bounds` in place of [`Bounds::default`].
    #[must_use]
    pub fn with_bounds(mut self, bounds: Bounds) -> Self {
        self.bounds = bounds;
        self
    }

    /// The remote this binds.
    pub fn spec(&self) -> &RemoteSpec {
        &self.spec
    }

    /// The stop that may cancel this home's calls.
    pub fn stop_handle(&self) -> Arc<PushStop> {
        Arc::clone(&self.stop)
    }

    /// The home's listing of every ref under the prefix (`git ls-remote`).
    ///
    /// # Errors
    ///
    /// [`RemoteError`]: no result reached, or cancelled.
    pub fn list(&mut self) -> Result<Vec<(RemoteRef, CommitId)>, RemoteError> {
        Ok(self
            .listed()?
            .into_iter()
            .filter_map(|(name, tip)| Some((self.prefix.under(&name)?, commit_id(tip))))
            .collect())
    }

    /// The published branch's full name, when the remote has one.
    fn published(&self) -> Option<RemoteRef> {
        self.spec.published.as_ref().map(RemoteRef::published)
    }

    /// Every ref under the prefix, and the published branch, and its tip,
    /// by full name. The branch is listed so its lease carries the value
    /// the home holds.
    fn listed(&self) -> Result<BTreeMap<String, Oid>, RemoteError> {
        if self.stop.cancelled() {
            return Err(RemoteError::Cancelled);
        }
        let dir = self.work_dir()?;
        let refs = format!("{}*", self.prefix.refs());
        let notes = format!("{}*", self.prefix.notes());
        let published = self.published();
        let url = self.spec.push_url.clone();
        let mut args = vec![
            "ls-remote",
            "--",
            url.as_str(),
            refs.as_str(),
            notes.as_str(),
        ];
        if let Some(branch) = &published {
            args.push(branch.as_str());
        }
        let out = self.run(&dir, &args)?;
        if !out.status.success() {
            return Err(self.stderr_failure(&out));
        }
        let mut listed = BTreeMap::new();
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let Some((hex, name)) = line.split_once('\t') else {
                continue;
            };
            let Ok(tip) = Oid::from_str(hex) else {
                continue;
            };
            if self.prefix.under(name).is_some()
                || published.as_ref().is_some_and(|b| b.as_str() == name)
            {
                listed.insert(name.to_owned(), tip);
            }
        }
        Ok(listed)
    }

    /// The repository the program runs in: the store, else the scratch
    /// repository (made when absent).
    fn work_dir(&self) -> Result<PathBuf, RemoteError> {
        if let Some(store) = &self.store {
            return Ok(store.clone());
        }
        self.init_bare(&self.scratch)?;
        Ok(self.scratch.clone())
    }

    /// A bare repository at `dir`, made when absent.
    fn init_bare(&self, dir: &Path) -> Result<(), RemoteError> {
        if dir.join("HEAD").exists() {
            return Ok(());
        }
        std::fs::create_dir_all(dir).map_err(|e| self.local(&e.to_string()))?;
        let out = self.run(dir, &["init", "--quiet", "--bare"])?;
        if out.status.success() {
            Ok(())
        } else {
            Err(self.local(&String::from_utf8_lossy(&out.stderr)))
        }
    }

    /// The program run in `git_dir` with `args`, with the home's
    /// credentials, proxy and protocols handed in `GIT_CONFIG_*` variables.
    fn run(&self, git_dir: &Path, args: &[&str]) -> Result<Output, RemoteError> {
        let mut cmd = agentfs_git::git_cli::command(&self.git, git_dir);
        let url = self.spec.push_url.as_str();
        let mut config: Vec<(String, String)> = vec![
            // The credential is for the push URL's host: a redirect would
            // move every later request, header and all, to another host.
            ("http.followRedirects".into(), "false".into()),
            // A home that accepts and stalls fails as libgit2's remotes do.
            ("http.lowSpeedLimit".into(), "1".into()),
            (
                "http.lowSpeedTime".into(),
                self.bounds.stall.as_secs().max(1).to_string(),
            ),
            ("protocol.allow".into(), "never".into()),
            ("protocol.file.allow".into(), "always".into()),
            ("protocol.http.allow".into(), "always".into()),
            ("protocol.https.allow".into(), "always".into()),
        ];
        if let Some(path) = &self.spec.files.credentials {
            let credential = CredentialFile::new(path, url)
                .credential_for(url, remote_url::url_username(url))
                .map_err(|e| self.failed(PushFailureKind::Auth, &e.to_string()))?;
            let basic = base64::engine::general_purpose::STANDARD
                .encode(format!("{}:{}", credential.username, credential.password));
            config.push((
                format!("http.{url}.extraHeader"),
                format!("Authorization: Basic {basic}"),
            ));
        }
        if let Some(spec) = &self.spec.proxy
            && proxy::git_uses_proxy(url)
        {
            config.push(("http.proxy".into(), spec.url.clone()));
        }
        cmd.env("GIT_CONFIG_COUNT", config.len().to_string());
        for (i, (key, value)) in config.iter().enumerate() {
            cmd.env(format!("GIT_CONFIG_KEY_{i}"), key)
                .env(format!("GIT_CONFIG_VALUE_{i}"), value);
        }
        cmd.args(args);
        self.bounded(cmd)
    }

    /// `cmd` run to its end, killed when it writes nothing for the home's
    /// [`Bounds::silence`]: a killed child is a failed attempt
    /// (`Unreachable`), retried on the mirror's schedule. Its stderr comes
    /// back without the progress lines ([`without_progress`]).
    fn bounded(&self, mut cmd: Command) -> Result<Output, RemoteError> {
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|e| self.local(&format!("running git: {e}")))?;
        let started = Instant::now();
        // When the child last wrote a byte, in milliseconds since `started`.
        let heard = Arc::new(AtomicU64::new(0));
        let since_start = move || u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let read = |pipe: Option<Box<dyn Read + Send>>| {
            let heard = Arc::clone(&heard);
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 8192];
                if let Some(mut pipe) = pipe {
                    loop {
                        match pipe.read(&mut chunk) {
                            Ok(0) => break,
                            Ok(n) => {
                                buf.extend_from_slice(&chunk[..n]);
                                heard.store(since_start(), Ordering::Relaxed);
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                            Err(_) => break,
                        }
                    }
                }
                buf
            })
        };
        let stdout = read(
            child
                .stdout
                .take()
                .map(|p| Box::new(p) as Box<dyn Read + Send>),
        );
        let stderr = read(
            child
                .stderr
                .take()
                .map(|p| Box::new(p) as Box<dyn Read + Send>),
        );
        let silent =
            || Duration::from_millis(since_start().saturating_sub(heard.load(Ordering::Relaxed)));
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if silent() < self.bounds.silence => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    // The readers are left: a helper the program started
                    // may hold its pipes until its own stall limit ends it.
                    return Err(self.failed(
                        PushFailureKind::Unreachable,
                        &format!(
                            "the home sent nothing for {}s; the git program was killed",
                            self.bounds.silence.as_secs()
                        ),
                    ));
                }
                Err(e) => return Err(self.local(&format!("waiting for git: {e}"))),
            }
        };
        let joined = |reader: std::thread::JoinHandle<Vec<u8>>| reader.join().unwrap_or_default();
        Ok(Output {
            status,
            stdout: joined(stdout),
            stderr: without_progress(&joined(stderr)),
        })
    }

    /// `message` as a failure of `kind`, scrubbed of the URL's userinfo.
    fn failed(&self, kind: PushFailureKind, message: &str) -> RemoteError {
        RemoteError::Failed {
            kind,
            message: scrub_userinfo(message.trim(), &self.spec.push_url),
        }
    }

    fn local(&self, message: &str) -> RemoteError {
        self.failed(PushFailureKind::Local, message)
    }

    /// A failed run's error, classified from what the program said.
    fn stderr_failure(&self, out: &Output) -> RemoteError {
        let stderr = String::from_utf8_lossy(&out.stderr);
        if is_redirect(&stderr) {
            return self.failed(
                PushFailureKind::Unreachable,
                &format!(
                    "the home redirected to another URL, which is refused so the credential \
                     never reaches another host; set the remote's URL to the one it redirects \
                     to: {}",
                    stderr.trim()
                ),
            );
        }
        self.failed(classify(&stderr), &stderr)
    }

    /// The volume's store, opened for reads.
    fn open_store(&self) -> Result<Repository, RemoteError> {
        let store = self
            .store
            .as_deref()
            .ok_or_else(|| self.local("a home bound without the volume's store cannot push"))?;
        Repository::open_bare(store).map_err(|e| self.local(e.message()))
    }

    /// The pushes whose claims do not hold against `listed`: each with the
    /// value the home holds.
    fn judge(
        &self,
        pushes: &[RefPush],
        listed: &BTreeMap<String, Oid>,
    ) -> Result<Vec<(RemoteRef, CommitId)>, RemoteError> {
        let repo = self.open_store()?;
        Ok(pushes
            .iter()
            .filter_map(|push| {
                let old = listed.get(push.name.as_str()).copied();
                (!claim_holds(&repo, push, old))
                    .then_some(old)
                    .flatten()
                    .map(|found| (push.name.clone(), commit_id(found)))
            })
            .collect())
    }

    /// One `git push --atomic` of `pushes`, each leased at its value in
    /// `listed` (absent: expected absent). Refused before its child starts
    /// when the stop was cancelled.
    fn atomic_push(
        &self,
        pushes: &[RefPush],
        listed: &BTreeMap<String, Oid>,
    ) -> Result<Pushed, RemoteError> {
        let store = self
            .store
            .clone()
            .ok_or_else(|| self.local("a home bound without the volume's store cannot push"))?;
        let mut args: Vec<String> = vec![
            "push".into(),
            "--atomic".into(),
            "--porcelain".into(),
            "--no-verify".into(),
            "--progress".into(),
        ];
        for push in pushes {
            let expected = listed
                .get(push.name.as_str())
                .map(Oid::to_string)
                .unwrap_or_default();
            args.push(format!(
                "--force-with-lease={}:{expected}",
                push.name.as_str()
            ));
        }
        args.push("--".into());
        args.push(self.spec.push_url.clone());
        args.extend(
            pushes
                .iter()
                .map(|push| format!("{}:{}", push.new, push.name.as_str())),
        );
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        // The stop never kills the child: from here a shutdown waits for it,
        // at most until it falls silent.
        if self.stop.enter(true).is_err() {
            return Err(RemoteError::Cancelled);
        }
        let out = self.run(&store, &args);
        self.stop.leave();
        let out = out?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        if stderr.contains(NO_ATOMIC) {
            return Ok(Pushed::NoAtomic);
        }
        let lines = porcelain(&String::from_utf8_lossy(&out.stdout));
        if out.status.success() {
            return Ok(Pushed::Applied(
                lines
                    .into_iter()
                    .map(|(name, (flag, _))| (name, flag))
                    .collect(),
            ));
        }
        if lines
            .values()
            .any(|(flag, summary)| *flag == '!' && summary.starts_with("[remote rejected]"))
        {
            return Ok(Pushed::Refused(
                lines
                    .into_iter()
                    .map(|(name, (_, summary))| (name, summary))
                    .collect(),
            ));
        }
        if lines
            .values()
            .any(|(flag, summary)| *flag == '!' && summary.starts_with("[rejected]"))
        {
            return Ok(Pushed::Moved);
        }
        Err(self.stderr_failure(&out))
    }

    /// Whether the home advertises `atomic`: a dry run of an atomic push of
    /// `tip` to a ref under the prefix the volume never writes, which reads
    /// the home's capabilities and writes nothing.
    fn advertises_atomic(&self, tip: CommitId) -> Result<bool, RemoteError> {
        if self.stop.cancelled() {
            return Err(RemoteError::Cancelled);
        }
        let store = self
            .store
            .clone()
            .ok_or_else(|| self.local("a home bound without the volume's store cannot push"))?;
        let probe = format!("{tip}:{}atomic-probe", self.prefix.refs());
        let url = self.spec.push_url.clone();
        let out = self.run(
            &store,
            &[
                "push",
                "--atomic",
                "--dry-run",
                "--porcelain",
                "--no-verify",
                "--",
                &url,
                &probe,
            ],
        )?;
        if String::from_utf8_lossy(&out.stderr).contains(NO_ATOMIC) {
            return Ok(false);
        }
        if out.status.success() {
            Ok(true)
        } else {
            Err(self.stderr_failure(&out))
        }
    }

    /// `tip`'s owner, fetched alone at depth 1 into the scratch repository.
    fn fetch_owner(&self, at: &RemoteRef, tip: Oid) -> Result<TipOwner, RemoteError> {
        let _ = std::fs::remove_dir_all(&self.scratch);
        self.init_bare(&self.scratch)?;
        let url = self.spec.push_url.clone();
        let refspec = format!("{}:refs/owner", at.as_str());
        let out = self.run(
            &self.scratch,
            &[
                "fetch",
                "--progress",
                "--depth=1",
                "--no-tags",
                "--",
                &url,
                &refspec,
            ],
        )?;
        if !out.status.success() {
            return Err(self.stderr_failure(&out));
        }
        let scratch = Repository::open_bare(&self.scratch).map_err(|e| self.local(e.message()))?;
        let commit = scratch.find_commit(tip).map_err(|_| {
            self.failed(
                PushFailureKind::NonFastForward,
                &format!("{} moved again on the home", at.as_str()),
            )
        })?;
        Ok(owner_in(commit.message_bytes()))
    }
}

/// Each porcelain line of a push: the remote ref, its flag and summary.
fn porcelain(stdout: &str) -> BTreeMap<String, (char, String)> {
    stdout
        .lines()
        .filter_map(|line| {
            let mut fields = line.splitn(3, '\t');
            let flag = fields.next()?.chars().next()?;
            let (_, to) = fields.next()?.split_once(':')?;
            let summary = fields.next().unwrap_or_default().to_owned();
            Some((to.to_owned(), (flag, summary)))
        })
        .collect()
}

/// `stderr` without the progress the program reports (`--progress`): each
/// line's `\r`-separated parts that show a count (`Receiving objects: 40%
/// (4/10)`) dropped, so a failure's message is the program's own words.
fn without_progress(stderr: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(stderr);
    let mut out = String::new();
    for line in text.split_inclusive('\n') {
        let kept: Vec<&str> = line
            .trim_end_matches('\n')
            .split('\r')
            .filter(|part| !part.is_empty() && !is_progress(part))
            .collect();
        if !kept.is_empty() {
            out.push_str(&kept.join("\n"));
            out.push('\n');
        }
    }
    out.into_bytes()
}

/// Whether `part` is a progress report: `<phase>: <n>% (<i>/<n>)...`,
/// `<phase>: <n>, done.` or `<phase>: <n>`, with `remote: ` before it when the home sent it.
fn is_progress(part: &str) -> bool {
    let part = part.strip_prefix("remote: ").unwrap_or(part).trim();
    let Some((phase, rest)) = part.split_once(": ") else {
        return false;
    };
    let rest = rest.trim();
    !phase.is_empty()
        && phase.chars().all(|c| c.is_ascii_alphabetic() || c == ' ')
        && rest.starts_with(|c: char| c.is_ascii_digit())
        && (rest.contains('%')
            || rest.ends_with("done.")
            || rest.chars().all(|c| c.is_ascii_digit()))
}

/// Whether the program failed on an HTTP redirect (`http.followRedirects`
/// is false): `The requested URL returned error: 30x`.
fn is_redirect(stderr: &str) -> bool {
    ["301", "302", "303", "307", "308"]
        .iter()
        .any(|code| stderr.contains(&format!("returned error: {code}")))
}

/// A failure's kind read from the program's messages.
fn classify(stderr: &str) -> PushFailureKind {
    let has = |needle: &str| stderr.contains(needle);
    if has("Authentication failed") || has("could not read Username") || has(" 401") || has(" 403")
    {
        PushFailureKind::Auth
    } else if has("SSL certificate") || has("certificate verify") || has("server certificate") {
        PushFailureKind::UntrustedHost
    } else if has(" 413") || has("too large") {
        PushFailureKind::TooLarge
    } else {
        PushFailureKind::Unreachable
    }
}

/// The highest `trailer` number a message carries.
fn highest(message: &[u8], trailer: &str) -> u64 {
    String::from_utf8_lossy(message)
        .lines()
        .filter_map(|line| line.strip_prefix(trailer)?.trim().parse::<u64>().ok())
        .max()
        .unwrap_or(0)
}

impl Remote for HomeRemote {
    /// One `git push --atomic`: every update leased at the value listed in
    /// this attempt, after each claim holds by its rule; `Stopped` with
    /// nothing sent when one does not, or when a lease no longer holds at
    /// the home (the refs listed again). A refusal by the home (a hook)
    /// refuses every update: each is `Applied::Refused`.
    fn push(&mut self, pushes: &[RefPush]) -> Result<PushReport, RemoteError> {
        crate::init();
        let listed = self.listed()?;
        let stopped = self.judge(pushes, &listed)?;
        if !stopped.is_empty() {
            return Ok(PushReport::Stopped(stopped));
        }
        match self.atomic_push(pushes, &listed)? {
            Pushed::Applied(flags) => Ok(PushReport::Sent(
                pushes
                    .iter()
                    .map(|push| {
                        let applied = match (
                            flags.get(push.name.as_str()),
                            listed.get(push.name.as_str()),
                        ) {
                            (Some('='), _) | (None, _) => Applied::UpToDate,
                            (_, None) => Applied::Created,
                            (_, Some(old)) if *old == oid(push.new) => Applied::UpToDate,
                            (_, Some(old)) => Applied::FastForwarded {
                                from: commit_id(*old),
                            },
                        };
                        (push.name.clone(), applied)
                    })
                    .collect(),
            )),
            // A refusal may be a lease lost at the home itself (another
            // push moved a ref between this push's advertisement and its
            // update, "failed to update ref"): the refs listed again, a
            // lease that no longer holds stops the push as before it.
            Pushed::Refused(why) => {
                let stopped = self.judge(pushes, &self.listed()?)?;
                if !stopped.is_empty() {
                    return Ok(PushReport::Stopped(stopped));
                }
                Ok(PushReport::Sent(
                    pushes
                        .iter()
                        .map(|push| {
                            let reason = why
                                .get(push.name.as_str())
                                .cloned()
                                .unwrap_or_else(|| "the home refused the push".to_owned());
                            (push.name.clone(), Applied::Refused(reason))
                        })
                        .collect(),
                ))
            }
            Pushed::Moved => {
                let stopped = self.judge(pushes, &self.listed()?)?;
                if stopped.is_empty() {
                    Err(self.failed(
                        PushFailureKind::NonFastForward,
                        "a ref moved on the home during the push; nothing landed",
                    ))
                } else {
                    Ok(PushReport::Stopped(stopped))
                }
            }
            Pushed::NoAtomic => Err(self.failed(
                PushFailureKind::Refused,
                "the home does not advertise atomic pushes; nothing was sent",
            )),
        }
    }

    /// As `GitRemote::owner_of`, through the `git` program.
    fn owner_of(&mut self, at: &RemoteRef, tip: CommitId) -> Result<TipOwner, RemoteError> {
        crate::init();
        let tip = oid(tip);
        if let Some(store) = &self.store
            && let Ok(repo) = Repository::open_bare(store)
            && let Ok(commit) = repo.find_commit(tip)
        {
            return Ok(owner_in(commit.message_bytes()));
        }
        let owner = self.fetch_owner(at, tip);
        let _ = std::fs::remove_dir_all(&self.scratch);
        owner
    }
}

impl Home for HomeRemote {
    fn create(&mut self, carried: &Carried, id: VolumeId) -> Result<Created, CreateError> {
        crate::init();
        let root = self.prefix.carried(CarriedRef::Root);
        let mut pushes = vec![RefPush {
            name: root.clone(),
            new: carried.root,
            rule: Rule::CreateOnly,
        }];
        for (row, tip) in &carried.rows {
            pushes.push(RefPush {
                name: self.prefix.carried(CarriedRef::Row(*row)),
                new: *tip,
                rule: Rule::CreateOnly,
            });
        }
        for (tree, loser) in &carried.collisions {
            pushes.push(RefPush {
                name: self.prefix.collision(*tree, *loser),
                new: *loser,
                rule: Rule::CreateOnly,
            });
        }
        for (of, tip) in [
            (CarriedRef::Verify, carried.verify),
            (CarriedRef::Evidence, carried.evidence),
        ] {
            if let Some(tip) = tip {
                pushes.push(RefPush {
                    name: self.prefix.carried(of),
                    new: tip,
                    rule: Rule::CreateOnly,
                });
            }
        }
        let mut listed = self.listed()?;
        let published = self.published();
        let unmade = |listed: &BTreeMap<String, Oid>| {
            listed
                .keys()
                .all(|name| published.as_ref().is_some_and(|b| b.as_str() == name))
        };
        if !unmade(&listed) {
            // A retry that finds the prefix sends nothing: the home is asked
            // whether it still takes atomic pushes, as a create would.
            if !self.advertises_atomic(carried.root)? {
                return Err(CreateError::NoAtomic);
            }
        } else {
            match self.atomic_push(&pushes, &listed)? {
                Pushed::Applied(_) => return Ok(Created::New(id)),
                Pushed::NoAtomic => return Err(CreateError::NoAtomic),
                Pushed::Refused(why) => {
                    let reason = why.into_values().next().unwrap_or_default();
                    return Err(CreateError::Remote(self.failed(
                        PushFailureKind::Refused,
                        &format!("the home refused the volume's create: {reason}"),
                    )));
                }
                // Another create got there first: adopt what it made.
                Pushed::Moved => listed = self.listed()?,
            }
        }
        let Some(tip) = listed.get(root.as_str()).copied() else {
            return Err(CreateError::Unmarked);
        };
        match self.owner_of(&root, commit_id(tip))? {
            TipOwner::Volume(owner) if owner == id => Ok(Created::Adopted(owner)),
            TipOwner::Volume(found) => Err(CreateError::OtherVolume { found }),
            TipOwner::Unmarked => Err(CreateError::Unmarked),
        }
    }

    fn fetch_tips(&mut self, into: &Path) -> Result<HomeSeen, RemoteError> {
        crate::init();
        let listed = self.listed()?;
        let refs = self.prefix.refs();
        let notes = self.prefix.notes();
        let root_name = self.prefix.carried(CarriedRef::Root);
        let Some(root) = listed.get(root_name.as_str()).copied() else {
            return Ok(HomeSeen::NoPrefix);
        };
        // The carried refs: root, rows, collisions and the notes refs;
        // never a save of a divergence or a queued patch.
        let carried: BTreeMap<&String, Oid> = listed
            .iter()
            .filter(|(name, _)| {
                name.strip_prefix(&refs).is_some_and(|rest| {
                    rest == "root" || rest.starts_with("rows/") || rest.starts_with("collisions/")
                }) || name
                    .strip_prefix(&notes)
                    .is_some_and(|rest| rest == "verify" || rest == "verify-evidence")
            })
            .map(|(name, tip)| (name, *tip))
            .collect();
        if into.exists() {
            std::fs::remove_dir_all(into).map_err(|e| self.local(&e.to_string()))?;
        }
        self.init_bare(into)?;
        let url = self.spec.push_url.clone();
        let mut args: Vec<String> = ["fetch", "--progress", "--depth=1", "--no-tags", "--"]
            .map(str::to_owned)
            .to_vec();
        args.push(url);
        args.extend(carried.keys().map(|name| format!("{name}:{name}")));
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        if self.stop.cancelled() {
            return Err(RemoteError::Cancelled);
        }
        let out = self.run(into, &args)?;
        if !out.status.success() {
            return Err(self.stderr_failure(&out));
        }
        let repo = Repository::open_bare(into).map_err(|e| self.local(e.message()))?;
        let message = |tip: Oid| -> Result<Vec<u8>, RemoteError> {
            repo.find_commit(tip)
                .map(|c| c.message_bytes().to_vec())
                .map_err(|_| {
                    self.failed(
                        PushFailureKind::NonFastForward,
                        "a tip moved on the home while it was fetched",
                    )
                })
        };
        let root_message = message(root)?;
        let mut floors = Floors {
            opens: highest(&root_message, OPEN_TRAILER),
            ..Floors::default()
        };
        let clients = format!("{refs}rows/clients/");
        let forks = format!("{refs}rows/trees/fork/");
        for (name, tip) in &carried {
            let text = message(*tip)?;
            let event = highest(&text, EVENT_TRAILER);
            floors.events = floors.events.max(event);
            if name.starts_with(&clients) {
                floors.clients = floors.clients.max(event);
            }
            if let Some(n) = name
                .strip_prefix(&forks)
                .and_then(|n| n.parse::<u64>().ok())
            {
                floors.forks = floors.forks.max(n);
            }
        }
        let saved_over = format!("{refs}diverged/root/");
        let root_saved_over = listed
            .keys()
            .filter_map(|name| name.strip_prefix(&saved_over)?.parse::<CommitId>().ok())
            .collect();
        let volume_row = listed
            .get(
                self.prefix
                    .carried(CarriedRef::Row(RowRef::Volume))
                    .as_str(),
            )
            .map(|tip| commit_id(*tip));
        Ok(HomeSeen::Tips(HomeTips {
            root: commit_id(root),
            owner: owner_in(&root_message),
            volume_row,
            carried: carried
                .iter()
                .filter_map(|(name, tip)| Some((self.prefix.under(name)?, commit_id(*tip))))
                .collect(),
            root_saved_over,
            floors,
        }))
    }
}

#[cfg(test)]
mod tests;
