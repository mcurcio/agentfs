//! A remote-backed volume's home reached through the `git` program
//! (docs/remotes.md, "Homes"): Replication's `Home` port. libgit2 never asks
//! a server for the `atomic` capability, so each push to a home runs
//! `git push --atomic --porcelain` with explicit `<commit>:<ref>` refspecs,
//! each ref leased at the value `git ls-remote` listed in the same attempt
//! (`--force-with-lease=<ref>:<expected>`, empty for a ref expected absent)
//! after its claim is judged against the volume's history as
//! [`crate::claim`] judges a mirror's: the home applies every update or none,
//! and a lease that no longer holds lands nothing. A lease is only ever a
//! value the claim judged on the volume's history, so no push moves a ref off
//! it. The create is the same push with every ref expected absent, and a
//! home whose receive-pack does not advertise `atomic` refuses it
//! (`CreateError::NoAtomic`). The tips are fetched at depth 1 (`git fetch
//! --depth=1`) into a bare repository the caller names.
//!
//! The program runs as `agentfs_git::git_cli::command` runs it (its own
//! environment, no system or global config), with the remote's credentials
//! for the push URL's host only, as an `http.<url>.extraHeader` handed in
//! `GIT_CONFIG_*` variables (never on the command line), its proxy as
//! `http.proxy`, `GIT_TERMINAL_PROMPT=0` and the `file` and `https`/`http`
//! protocols only. SSH homes are not built: [`HomeRemote::bind`] refuses
//! them ([`HomeBindError::SshNotBuilt`]). Its errors are classified as the
//! transport's are ([`crate::failure`]); a stop kills the child before its
//! push starts updating refs, and waits for one that has.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use agentfs_contracts::replication::{
    Carried, CommitId, CreateError, Created, Home, HomeSeen, Prefix, PushFailureKind, PushReport,
    RefPush, Remote, RemoteError, RemoteRef, RemoteSpec, TipOwner,
};
use agentfs_contracts::volume::VolumeId;

use crate::git_remote::{BindError, check};
use crate::remote_url::{self, Transport};
use crate::stop::PushStop;

/// What a stub answers until the home's push is built.
const NOT_BUILT: &str = "remote-backed volumes' homes are not built yet";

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
    /// Where a foreign commit's owner is fetched alone:
    /// `<scratch>/<remote>.git`.
    scratch: PathBuf,
    spec: RemoteSpec,
    prefix: Prefix,
    stop: Arc<PushStop>,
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
        })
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
        let _ = (&self.git, &self.store, &self.scratch, &self.prefix);
        Err(not_built())
    }
}

fn not_built() -> RemoteError {
    RemoteError::Failed {
        kind: PushFailureKind::Local,
        message: NOT_BUILT.to_owned(),
    }
}

impl Remote for HomeRemote {
    /// One `git push --atomic`: every update leased at the value listed in
    /// this attempt, after each claim holds by its rule; `Stopped` with
    /// nothing sent when one does not, or when a lease no longer holds at
    /// the home (the refs listed again). A refusal by the home (a hook)
    /// refuses every update: each is `Applied::Refused`.
    fn push(&mut self, _pushes: &[RefPush]) -> Result<PushReport, RemoteError> {
        Err(not_built())
    }

    /// As `GitRemote::owner_of`, through the `git` program.
    fn owner_of(&mut self, _at: &RemoteRef, _tip: CommitId) -> Result<TipOwner, RemoteError> {
        Err(not_built())
    }
}

impl Home for HomeRemote {
    fn create(&mut self, _carried: &Carried, _id: VolumeId) -> Result<Created, CreateError> {
        Err(CreateError::Remote(not_built()))
    }

    fn fetch_tips(&mut self, _into: &Path) -> Result<HomeSeen, RemoteError> {
        Err(not_built())
    }
}
