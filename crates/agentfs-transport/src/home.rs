//! A remote-backed volume's home reached through the `git` program
//! (docs/remotes.md, "Homes"): Replication's `Home` port. libgit2 never asks
//! a server for the `atomic` capability, so every write to a home runs
//! `git push --atomic --porcelain` with explicit `<commit>:<ref>` refspecs,
//! each ref leased at the value its writer read
//! (`--force-with-lease=<ref>:<expected>`, empty for a ref expected absent):
//! the home applies every update or none, and a lease that no longer holds
//! lands nothing.
//!
//! The home's `holder` and `line` are commits this module writes, each
//! with the empty tree, its fields in trailers: a `holder` is parentless
//! (`Agentfs-Holder-Pod`, `-State`, `-From`, `-Node`, `Agentfs-Volume-Id`);
//! a `line`'s parents are every carried ref's tip, each named by an
//! `Agentfs-Line-Ref: <ref> <commit>` trailer. They are written in the
//! home's own bare repository, `<scratch>/<remote>.git`, which borrows the
//! volume's store's objects (`objects/info/alternates`) and never writes
//! into the store. Every `git` call runs there. `line` is fetched by name
//! with full history (`+<line>:refs/agentfs-home/line`, no `--depth`), so a
//! lay-out reads one consistent snapshot. A create pushes every carried ref
//! and a `line` naming them, each expected absent, and a home whose
//! receive-pack does not advertise `atomic` refuses it
//! (`CreateError::NoAtomic`). A create that finds the prefix made by the
//! same volume id (a retry, on any node) sends nothing and adopts it; one
//! made by another id is refused (`CreateError::OtherVolume`). It adopts
//! only once a dry run of an atomic push (`git push --atomic --dry-run`,
//! which writes nothing) shows the home still advertises `atomic`.
//!
//! The program runs as `agentfs_git::git_cli::command` runs it (its own
//! environment, no system or global config), with the remote's credentials
//! for the push URL's host only, as an `http.<url>.extraHeader` handed in
//! `GIT_CONFIG_*` variables (never on the command line), its CA file
//! (`agentfsCAInfo`) as `http.<url>.sslCAInfo` the same way, its proxy as
//! `http.proxy`, `GIT_TERMINAL_PROMPT=0` and the `file` and `https`/`http`
//! protocols only. SSH homes are not built: [`HomeRemote::bind`] refuses
//! them ([`HomeBindError::SshNotBuilt`]). Its errors are classified from the
//! program's messages; a redirect, never followed, is `Redirected`. A stop
//! refuses a push before its child starts; a started child is not killed by
//! the stop, so a shutdown waits for it, at most until it falls silent
//! ([`PushStop::enter`] marks it updating).

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use agentfs_contracts::name::Label;
use agentfs_contracts::replication::{
    Applied, Carried, CarriedRef, CommitId, CreateError, Created, Floors, Holder, HolderRecord,
    HolderState, Home, HomeName, HomeSeen, HomeState, LinePushed, LineSnapshot, Prefix,
    PushFailureKind, PushReport, RefPush, Remote, RemoteError, RemoteRef, RemoteSpec, Rule, Taken,
    TipOwner,
};
use agentfs_contracts::volume::{VOLUME_ID_TRAILER, VolumeId};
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
/// The trailer a `line` names each carried ref's tip in: `<ref> <commit>`.
const LINE_REF_TRAILER: &str = "Agentfs-Line-Ref";
/// The trailers of a `holder`.
const HOLDER_POD: &str = "Agentfs-Holder-Pod";
const HOLDER_STATE: &str = "Agentfs-Holder-State";
const HOLDER_FROM: &str = "Agentfs-Holder-From";
const HOLDER_NODE: &str = "Agentfs-Holder-Node";
/// Where `line` and `holder` are fetched to in the home's own repository.
const FETCHED_LINE: &str = "refs/agentfs-home/line";
const FETCHED_HOLDER: &str = "refs/agentfs-home/holder";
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
/// the home's own repository, which borrows the volume's store's objects.
pub struct HomeRemote {
    /// The `git` program (`agentfs_git::git_cli::find_git`).
    git: PathBuf,
    /// The volume's bare repository whose objects the pushes send; none
    /// before a lay-out (a start's home, which takes and fetches only).
    store: Option<PathBuf>,
    /// The home's own bare repository, `<scratch>/<remote>.git`: where
    /// every call runs, `holder` and `line` commits are written and `line`
    /// is fetched. Its objects borrow the store's.
    work: PathBuf,
    /// Where a foreign commit's owner is fetched alone:
    /// `<scratch>/<remote>.owner.git`, removed after each read.
    owner_scratch: PathBuf,
    spec: RemoteSpec,
    prefix: Prefix,
    stop: Arc<PushStop>,
    bounds: Bounds,
    /// Each `holder` commit's record, read once: a commit never changes.
    holders: BTreeMap<CommitId, HolderRecord>,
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

/// One ref an atomic push writes: its name, the commit, and the value it
/// is leased at (none: expected absent).
struct Update {
    name: String,
    new: Oid,
    expected: Option<Oid>,
}

impl HomeRemote {
    /// `spec` as a home of the volume whose prefix is `prefix`: checked as
    /// any remote is ([`check`]), then refused over SSH, then the `git`
    /// program found. `store` is the volume's `history.git`, none for a
    /// start's home that takes and fetches only; `scratch` holds the home's
    /// own repository ([`HomeRemote::work`]).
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
            work: scratch.join(format!("{}.git", spec.name)),
            owner_scratch: scratch.join(format!("{}.owner.git", spec.name)),
            spec: spec.clone(),
            prefix,
            stop: Arc::new(PushStop::default()),
            bounds: Bounds::default(),
            holders: BTreeMap::new(),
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

    /// The home's own bare repository: after [`Home::fetch_line`], it holds
    /// every object of the line's history (a lay-out copies them).
    pub fn work(&self) -> &Path {
        &self.work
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
    /// by full name.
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

    /// The home's own repository, made when absent, its objects borrowing
    /// the store's.
    fn work_dir(&self) -> Result<PathBuf, RemoteError> {
        self.init_bare(&self.work)?;
        if let Some(store) = &self.store {
            let alternates = self.work.join("objects/info/alternates");
            let line = format!("{}\n", store.join("objects").display());
            if std::fs::read_to_string(&alternates).ok().as_deref() != Some(line.as_str()) {
                std::fs::create_dir_all(self.work.join("objects/info"))
                    .and_then(|()| std::fs::write(&alternates, line))
                    .map_err(|e| self.local(&format!("borrowing the store's objects: {e}")))?;
            }
        }
        Ok(self.work.clone())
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
        let config = self.git_config()?;
        cmd.env("GIT_CONFIG_COUNT", config.len().to_string());
        for (i, (key, value)) in config.iter().enumerate() {
            cmd.env(format!("GIT_CONFIG_KEY_{i}"), key)
                .env(format!("GIT_CONFIG_VALUE_{i}"), value);
        }
        cmd.args(args);
        self.bounded(cmd)
    }

    /// The settings every call hands the program in `GIT_CONFIG_*`
    /// variables: no redirects, the stall bound, the protocols, the
    /// credential as an `http.<url>.extraHeader`, the CA file
    /// (`agentfsCAInfo`) as `http.<url>.sslCAInfo`, read by git at each
    /// connection, and the proxy.
    fn git_config(&self) -> Result<Vec<(String, String)>, RemoteError> {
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
        if let Some(ca) = &self.spec.files.ca_info {
            config.push((format!("http.{url}.sslCAInfo"), ca.display().to_string()));
        }
        if let Some(spec) = &self.spec.proxy
            && proxy::git_uses_proxy(url)
        {
            config.push(("http.proxy".into(), spec.url.clone()));
        }
        Ok(config)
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
                PushFailureKind::Redirected,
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

    /// The home's own repository, opened.
    fn open_work(&self) -> Result<Repository, RemoteError> {
        let dir = self.work_dir()?;
        Repository::open_bare(dir).map_err(|e| self.local(e.message()))
    }

    /// The pushes whose claims do not hold against `listed`: each with the
    /// value the home holds.
    fn judge(
        &self,
        pushes: &[RefPush],
        listed: &BTreeMap<String, Oid>,
    ) -> Result<Vec<(RemoteRef, CommitId)>, RemoteError> {
        let repo = self.open_work()?;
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

    /// One `git push --atomic` of `updates`, each leased at its expected
    /// value. Refused before its child starts when the stop was cancelled.
    fn atomic(&self, updates: &[Update]) -> Result<Pushed, RemoteError> {
        let work = self.work_dir()?;
        let mut args: Vec<String> = vec![
            "push".into(),
            "--atomic".into(),
            "--porcelain".into(),
            "--no-verify".into(),
            "--progress".into(),
        ];
        for update in updates {
            let expected = update.expected.map(|o| o.to_string()).unwrap_or_default();
            args.push(format!("--force-with-lease={}:{expected}", update.name));
        }
        args.push("--".into());
        args.push(self.spec.push_url.clone());
        args.extend(
            updates
                .iter()
                .map(|update| format!("{}:{}", update.new, update.name)),
        );
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        // The stop never kills the child: from here a shutdown waits for it,
        // at most until it falls silent.
        if self.stop.enter(true).is_err() {
            return Err(RemoteError::Cancelled);
        }
        let out = self.run(&work, &args);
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

    /// `pushes` as updates, each leased at its value in `listed`.
    fn leased(pushes: &[RefPush], listed: &BTreeMap<String, Oid>) -> Vec<Update> {
        pushes
            .iter()
            .map(|push| Update {
                name: push.name.as_str().to_owned(),
                new: oid(push.new),
                expected: listed.get(push.name.as_str()).copied(),
            })
            .collect()
    }

    /// `name` on the home fetched by name, with its full history, to
    /// `local` in the home's own repository: the commit it holds now.
    fn fetch_ref(&self, name: &str, local: &str) -> Result<Oid, RemoteError> {
        let work = self.work_dir()?;
        if self.stop.cancelled() {
            return Err(RemoteError::Cancelled);
        }
        let url = self.spec.push_url.clone();
        let refspec = format!("+{name}:{local}");
        let out = self.run(
            &work,
            &["fetch", "--progress", "--no-tags", "--", &url, &refspec],
        )?;
        if !out.status.success() {
            return Err(self.stderr_failure(&out));
        }
        let repo = self.open_work()?;
        repo.refname_to_id(local)
            .map_err(|e| self.local(&format!("reading {local}: {}", e.message())))
    }

    /// A commit with the empty tree, `parents` and `message`, written in
    /// the home's own repository by agentfs, now.
    fn write_commit(&self, parents: &[Oid], message: &str) -> Result<Oid, RemoteError> {
        let repo = self.open_work()?;
        let local = |e: git2::Error| self.local(e.message());
        let tree = repo
            .treebuilder(None)
            .and_then(|b| b.write())
            .map_err(local)?;
        let tree = repo.find_tree(tree).map_err(local)?;
        let parents: Vec<git2::Commit<'_>> = parents
            .iter()
            .map(|p| repo.find_commit(*p))
            .collect::<Result<_, _>>()
            .map_err(local)?;
        let parents: Vec<&git2::Commit<'_>> = parents.iter().collect();
        let signature = git2::Signature::now("agentfs", "agentfs@localhost").map_err(local)?;
        repo.commit(None, &signature, &signature, message, &tree, &parents)
            .map_err(local)
    }

    /// A `holder` commit holding `record`.
    fn write_holder(&self, record: &HolderRecord) -> Result<Oid, RemoteError> {
        let mut message = format!(
            "agentfs holder: {} {}\n\n{VOLUME_ID_TRAILER}: {}\n{HOLDER_POD}: {}\n{HOLDER_STATE}: {}\n",
            record.state.as_str(),
            record.pod,
            record.volume.0.hyphenated(),
            record.pod,
            record.state.as_str(),
        );
        if let Some((pod, state)) = &record.from {
            message.push_str(&format!("{HOLDER_FROM}: {pod} {}\n", state.as_str()));
        }
        if let Some(node) = &record.node {
            message.push_str(&format!("{HOLDER_NODE}: {node}\n"));
        }
        self.write_commit(&[], &message)
    }

    /// A `line` commit of volume `id` naming `refs`: its parents every
    /// distinct tip, each ref named by a trailer, in name order.
    fn write_line(
        &self,
        id: VolumeId,
        refs: &BTreeMap<String, CommitId>,
    ) -> Result<Oid, RemoteError> {
        let mut message = format!(
            "agentfs line\n\n{VOLUME_ID_TRAILER}: {}\n",
            id.0.hyphenated()
        );
        let mut parents = Vec::new();
        for (name, tip) in refs {
            message.push_str(&format!("{LINE_REF_TRAILER}: {name} {tip}\n"));
            let tip = oid(*tip);
            if !parents.contains(&tip) {
                parents.push(tip);
            }
        }
        self.write_commit(&parents, &message)
    }

    /// The record a `holder` commit holds; none for a commit that is not
    /// one (no pod, no state, no volume).
    fn holder_in(message: &str) -> Option<HolderRecord> {
        let field = |key: &str| {
            message
                .lines()
                .rev()
                .find_map(|line| line.strip_prefix(key)?.strip_prefix(':'))
                .map(str::trim)
        };
        let state = |text: &str| match text {
            "held" => Some(HolderState::Held),
            "released" => Some(HolderState::Released),
            _ => None,
        };
        let TipOwner::Volume(volume) = owner_in(message.as_bytes()) else {
            return None;
        };
        let from = field(HOLDER_FROM).and_then(|text| {
            let (pod, at) = text.split_once(' ')?;
            Some((Label::parse(pod).ok()?, state(at)?))
        });
        Some(HolderRecord {
            volume,
            pod: Label::parse(field(HOLDER_POD)?).ok()?,
            state: state(field(HOLDER_STATE)?)?,
            from,
            node: field(HOLDER_NODE).and_then(|node| Label::parse(node).ok()),
        })
    }

    /// The `holder` the home listed at `value`: its record, memoized, else
    /// fetched by name. The commit fetched is the one read, whatever was
    /// listed.
    fn holder(&mut self, value: Oid) -> Result<Holder, RemoteError> {
        if let Some(record) = self.holders.get(&commit_id(value)) {
            return Ok(Holder {
                value: commit_id(value),
                record: record.clone(),
            });
        }
        let fetched = self.fetch_ref(self.prefix.holder().as_str(), FETCHED_HOLDER)?;
        let repo = self.open_work()?;
        let commit = repo
            .find_commit(fetched)
            .map_err(|e| self.local(e.message()))?;
        let record =
            Self::holder_in(&String::from_utf8_lossy(commit.message_bytes())).ok_or_else(|| {
                self.failed(
                    PushFailureKind::Refused,
                    &format!("{} holds no holder record", self.prefix.holder().as_str()),
                )
            })?;
        self.holders.insert(commit_id(fetched), record.clone());
        Ok(Holder {
            value: commit_id(fetched),
            record,
        })
    }

    /// Every carried ref's tip and the floors, read from the line's tips in
    /// `repo`.
    fn floors(
        &self,
        repo: &Repository,
        carried: &BTreeMap<String, CommitId>,
        root: CommitId,
    ) -> Result<Floors, RemoteError> {
        let message = |tip: CommitId| -> Result<Vec<u8>, RemoteError> {
            repo.find_commit(oid(tip))
                .map(|c| c.message_bytes().to_vec())
                .map_err(|_| {
                    self.failed(
                        PushFailureKind::NonFastForward,
                        &format!("the home's line names {tip}, which it does not hold"),
                    )
                })
        };
        let mut floors = Floors {
            opens: highest(&message(root)?, OPEN_TRAILER),
            ..Floors::default()
        };
        let clients = self.prefix.client_rows();
        let forks = self.prefix.fork_rows();
        for (name, tip) in carried {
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
        Ok(floors)
    }

    /// Whether the home advertises `atomic`: a dry run of an atomic push of
    /// `tip` to a ref under the prefix the volume never writes, which reads
    /// the home's capabilities and writes nothing.
    fn advertises_atomic(&self, tip: CommitId) -> Result<bool, RemoteError> {
        if self.stop.cancelled() {
            return Err(RemoteError::Cancelled);
        }
        let store = self.work_dir()?;
        let probe = format!("{tip}:{}", self.prefix.atomic_probe().as_str());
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

    /// `tip`'s owner, fetched alone at depth 1 into the owner scratch
    /// repository.
    fn fetch_owner(&self, at: &RemoteRef, tip: Oid) -> Result<TipOwner, RemoteError> {
        let _ = std::fs::remove_dir_all(&self.owner_scratch);
        self.init_bare(&self.owner_scratch)?;
        let url = self.spec.push_url.clone();
        let refspec = format!("{}:refs/owner", at.as_str());
        let out = self.run(
            &self.owner_scratch,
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
        let scratch =
            Repository::open_bare(&self.owner_scratch).map_err(|e| self.local(e.message()))?;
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
    /// A fenced writer's saves: one `git push --atomic`, every update
    /// leased at the value listed in this call, after each claim holds by
    /// its rule; `Stopped` with nothing sent when one does not, or when a
    /// lease no longer holds at the home (the refs listed again). A refusal
    /// by the home (a hook) refuses every update: each is
    /// `Applied::Refused`.
    fn push(&mut self, pushes: &[RefPush]) -> Result<PushReport, RemoteError> {
        crate::init();
        let listed = self.listed()?;
        let stopped = self.judge(pushes, &listed)?;
        if !stopped.is_empty() {
            return Ok(PushReport::Stopped(stopped));
        }
        match self.atomic(&Self::leased(pushes, &listed))? {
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
            Pushed::NoAtomic => Err(self.no_atomic()),
        }
    }

    /// As `GitRemote::owner_of`, through the `git` program: read in the
    /// home's own repository when it holds the commit.
    fn owner_of(&mut self, at: &RemoteRef, tip: CommitId) -> Result<TipOwner, RemoteError> {
        crate::init();
        let tip = oid(tip);
        if let Ok(repo) = self.open_work()
            && let Ok(commit) = repo.find_commit(tip)
        {
            return Ok(owner_in(commit.message_bytes()));
        }
        let owner = self.fetch_owner(at, tip);
        let _ = std::fs::remove_dir_all(&self.owner_scratch);
        owner
    }
}

impl HomeRemote {
    fn no_atomic(&self) -> RemoteError {
        self.failed(
            PushFailureKind::Refused,
            "the home does not advertise atomic pushes; nothing was sent",
        )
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
            let names: BTreeMap<String, CommitId> = pushes
                .iter()
                .map(|push| (push.name.as_str().to_owned(), push.new))
                .collect();
            let line = self.write_line(id, &names)?;
            let mut updates = Self::leased(&pushes, &listed);
            updates.push(Update {
                name: self.prefix.line().as_str().to_owned(),
                new: line,
                expected: None,
            });
            match self.atomic(&updates)? {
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

    fn read(&mut self) -> Result<HomeSeen, RemoteError> {
        crate::init();
        let listed = self.listed()?;
        let Some(line) = listed.get(self.prefix.line().as_str()).copied() else {
            return Ok(HomeSeen::NoPrefix);
        };
        let holder = match listed.get(self.prefix.holder().as_str()) {
            Some(value) => Some(self.holder(*value)?),
            None => None,
        };
        let owner = match &holder {
            Some(holder) => TipOwner::Volume(holder.record.volume),
            None => self.owner_of(&self.prefix.line(), commit_id(line))?,
        };
        Ok(HomeSeen::Seen(HomeState {
            owner,
            holder,
            line: commit_id(line),
        }))
    }

    fn take(
        &mut self,
        expect: Option<CommitId>,
        record: &HolderRecord,
    ) -> Result<Taken, RemoteError> {
        crate::init();
        let commit = self.write_holder(record)?;
        let update = Update {
            name: self.prefix.holder().as_str().to_owned(),
            new: commit,
            expected: expect.map(oid),
        };
        match self.atomic(&[update])? {
            Pushed::Applied(_) => {
                self.holders.insert(commit_id(commit), record.clone());
                Ok(Taken::Taken(commit_id(commit)))
            }
            Pushed::Moved => Ok(Taken::LeaseLost),
            Pushed::Refused(why) => Err(self.failed(
                PushFailureKind::Refused,
                &format!(
                    "the home refused the take: {}",
                    why.into_values().next().unwrap_or_default()
                ),
            )),
            Pushed::NoAtomic => Err(self.no_atomic()),
        }
    }

    fn fetch_line(&mut self) -> Result<LineSnapshot, RemoteError> {
        crate::init();
        let line = self.fetch_ref(self.prefix.line().as_str(), FETCHED_LINE)?;
        let repo = self.open_work()?;
        let commit = repo
            .find_commit(line)
            .map_err(|e| self.local(e.message()))?;
        let message = String::from_utf8_lossy(commit.message_bytes()).into_owned();
        let mut carried = BTreeMap::new();
        for value in message
            .lines()
            .filter_map(|l| l.strip_prefix(LINE_REF_TRAILER)?.strip_prefix(':'))
        {
            let Some((name, tip)) = value.trim().split_once(' ') else {
                continue;
            };
            let Ok(tip) = tip.parse::<CommitId>() else {
                continue;
            };
            if self.prefix.classify(name) == Some(HomeName::Carried) {
                carried.insert(name.to_owned(), tip);
            }
        }
        let root_name = self.prefix.carried(CarriedRef::Root);
        let root = *carried.get(root_name.as_str()).ok_or_else(|| {
            self.failed(
                PushFailureKind::NonFastForward,
                "the home's line names no root",
            )
        })?;
        let floors = self.floors(&repo, &carried, root)?;
        let owner = owner_in(
            repo.find_commit(oid(root))
                .map_err(|e| self.local(e.message()))?
                .message_bytes(),
        );
        Ok(LineSnapshot {
            value: commit_id(line),
            root,
            owner,
            carried: carried
                .into_iter()
                .filter_map(|(name, tip)| Some((self.prefix.under(&name)?, tip)))
                .collect(),
            floors,
        })
    }

    fn holds(&mut self, tip: CommitId, of: CommitId) -> Result<bool, RemoteError> {
        crate::init();
        if tip == of {
            return Ok(true);
        }
        let repo = self.open_work()?;
        let odb = repo.odb().map_err(|e| self.local(e.message()))?;
        if !odb.exists(oid(tip)) || !odb.exists(oid(of)) {
            return Ok(false);
        }
        Ok(repo.graph_descendant_of(oid(tip), oid(of)).unwrap_or(false))
    }

    fn push_line(
        &mut self,
        pushes: &[RefPush],
        expect: &LineSnapshot,
        holder: CommitId,
        release: Option<&HolderRecord>,
    ) -> Result<LinePushed, RemoteError> {
        crate::init();
        let TipOwner::Volume(id) = expect.owner else {
            return Err(self.local("the home's line is no tree volume's"));
        };
        let mut refs: BTreeMap<String, CommitId> = expect
            .carried
            .iter()
            .map(|(name, tip)| (name.as_str().to_owned(), *tip))
            .collect();
        let mut updates = Vec::new();
        for push in pushes {
            let old = refs.insert(push.name.as_str().to_owned(), push.new);
            if old != Some(push.new) {
                updates.push(Update {
                    name: push.name.as_str().to_owned(),
                    new: oid(push.new),
                    expected: old.map(oid),
                });
            }
        }
        let line = self.write_line(id, &refs)?;
        updates.push(Update {
            name: self.prefix.line().as_str().to_owned(),
            new: line,
            expected: Some(oid(expect.value)),
        });
        // `holder` is leased in every push, written only by a release: a
        // push lands only while its writer holds the line, so an old
        // holder's attempt that read the home before a take never lands
        // after it.
        let new_holder = match release {
            Some(record) => {
                let written = self.write_holder(record)?;
                self.holders.insert(commit_id(written), record.clone());
                written
            }
            None => oid(holder),
        };
        updates.push(Update {
            name: self.prefix.holder().as_str().to_owned(),
            new: new_holder,
            expected: Some(oid(holder)),
        });
        match self.atomic(&updates)? {
            Pushed::Applied(_) => Ok(LinePushed::Landed(commit_id(line))),
            Pushed::Moved => Ok(LinePushed::LeaseLost),
            // A refusal may be a lease lost at the home itself ("failed to
            // update ref"): the line or the holder listed again.
            Pushed::Refused(why) => {
                let listed = self.listed()?;
                let moved = updates
                    .iter()
                    .any(|update| listed.get(&update.name).copied() != update.expected);
                if moved {
                    return Ok(LinePushed::LeaseLost);
                }
                Ok(LinePushed::Refused(
                    why.into_values()
                        .next()
                        .unwrap_or_else(|| "the home refused the push".to_owned()),
                ))
            }
            Pushed::NoAtomic => Err(self.no_atomic()),
        }
    }
}

#[cfg(test)]
mod tests;
