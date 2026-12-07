//! One remote reached through libgit2 for a tree volume's mirror: pushes of
//! explicit `<commit>:<ref>` refspecs from the volume's store, each push's
//! claim judged in the push negotiation, and the owner of a foreign commit
//! read from its trailer (docs/remotes.md). Each connection authenticates as
//! the recording engine's do ([`RemoteAuth`]): `agentfsCredentials` for the
//! push URL's host only, the SSH key or agent after the host key is checked,
//! and the remote's proxy. [`check`] is the transport's one verdict on
//! whether a configured remote can be bound. On a path or `file://` remote,
//! [`GitRemote::clear_stale_locks`] removes the ref locks a killed push of
//! the volume left under its own prefix (docs/remotes.md).

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agentfs_contracts::replication::{
    Applied, CommitId, Prefix, PushFailureKind, PushReport, RefPush, Remote, RemoteError,
    RemoteRef, RemoteSpec, Rule, TipOwner,
};
use agentfs_contracts::volume::{VOLUME_ID_TRAILER, VolumeId};
use git2::{Error as GitError, FetchOptions, Oid, PushOptions, Repository};

use crate::claim::{Claim, claim};
use crate::connection::{self, ConnectionError};
use crate::failure::{classify, scrub_userinfo};
use crate::proxy;
use crate::remote_auth::{AuthState, RemoteAuth};
use crate::remote_url::{self, Transport};
use crate::stop::PushStop;

/// Why a remote cannot be bound.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BindError {
    /// The URL, credential files and keys do not fit the transport.
    #[error(transparent)]
    Connection(#[from] ConnectionError),
    /// The URL carries a password, or any user on `http(s)` (a token): a
    /// secret belongs in `agentfsCredentials`, never in the configuration.
    #[error("remote {remote}: {}", USERINFO)]
    Userinfo { remote: String },
}

/// Why [`BindError::Userinfo`] refuses a remote.
const USERINFO: &str = "the URL carries a password or token; put it in agentfsCredentials";

impl BindError {
    /// Why the remote is refused, without the key or remote the message
    /// names ([`ConnectionError::reason`]).
    #[must_use]
    pub fn reason(&self) -> String {
        match self {
            Self::Connection(e) => e.reason(),
            Self::Userinfo { .. } => USERINFO.to_owned(),
        }
    }
}

/// Whether `spec` can be bound: no secret in its URL, then the
/// transport's rules ([`connection::check`]). The operator settings' read
/// of the remotes calls it, so every spec a launcher is handed binds.
///
/// # Errors
///
/// [`BindError::Userinfo`] for a password in any URL, or any user in an
/// `http(s)` URL; [`BindError::Connection`] for a remote whose files and
/// keys do not fit its transport.
pub fn check(spec: &RemoteSpec) -> Result<(), BindError> {
    check_keyed(spec, &format!("remote.{}.url", spec.name.as_str()))
}

/// [`check`], naming the push URL's key `url_key` (`remote.<name>.pushurl`
/// or `remote.<name>.url`) in the transport's messages
/// ([`connection::check_keyed`]).
///
/// # Errors
///
/// As [`check`].
pub fn check_keyed(spec: &RemoteSpec, url_key: &str) -> Result<(), BindError> {
    let url = spec.push_url.as_str();
    let http = matches!(
        remote_url::transport(url),
        Transport::Http | Transport::Https
    );
    if remote_url::has_password(url) || (http && remote_url::url_username(url).is_some()) {
        return Err(BindError::Userinfo {
            remote: spec.name.as_str().to_owned(),
        });
    }
    connection::check_keyed(spec, url_key)?;
    Ok(())
}

/// Why a stale ref lock on a local remote was not removed.
#[derive(Debug, thiserror::Error)]
pub enum LockNotRemoved {
    /// Listing a directory of the prefix, or removing a lock in it, failed.
    #[error("{}: {source}", .path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// What [`GitRemote::clear_stale_locks`] did.
#[derive(Debug, Default)]
pub struct StaleLocks {
    /// Each lock removed, named under the remote's git directory
    /// (`refs/agentfs/<volume>/v0/root.lock`).
    pub removed: Vec<String>,
    /// Each lock, or directory of the prefix, that could not be handled.
    pub not_removed: Vec<LockNotRemoved>,
}

/// One remote over libgit2, pushing from one volume's store.
pub struct GitRemote {
    /// The volume's bare repository, opened read-only at each call.
    store: PathBuf,
    /// Where `owner_of` fetches a foreign commit from a smart remote:
    /// `<scratch>/<remote>.git`, created and removed by each call.
    scratch: PathBuf,
    spec: RemoteSpec,
    /// The credentials, SSH key and known hosts of `spec`, bound to its
    /// push URL's host.
    auth: RemoteAuth,
    /// Shared with the stop that may cancel this remote's calls.
    stop: Arc<PushStop>,
}

impl GitRemote {
    /// A remote over `spec`, pushing from the bare repository `store`:
    /// [`check`], then nothing else can refuse.
    ///
    /// # Errors
    ///
    /// [`BindError`], as [`check`].
    pub fn bind(store: &Path, scratch: &Path, spec: &RemoteSpec) -> Result<Self, BindError> {
        check(spec)?;
        Ok(Self {
            store: store.to_path_buf(),
            scratch: scratch.join(format!("{}.git", spec.name)),
            spec: spec.clone(),
            auth: RemoteAuth::new(spec),
            stop: Arc::new(PushStop::default()),
        })
    }

    /// The remote this binds.
    pub fn spec(&self) -> &RemoteSpec {
        &self.spec
    }

    /// Cancels this remote's calls from another thread (`PushStop::cancel`'s
    /// rules); the driver's stop uses it.
    pub fn stop_handle(&self) -> Arc<PushStop> {
        Arc::clone(&self.stop)
    }

    fn local(&self) -> bool {
        remote_url::transport(&self.spec.push_url) == Transport::Local
    }

    /// A path or `file://` remote's path; none for a network remote.
    fn local_path(&self) -> Option<&str> {
        let url = &self.spec.push_url;
        self.local()
            .then(|| url.strip_prefix("file://").unwrap_or(url))
    }

    /// Removes every ref lock (`*.lock`) under `prefix`'s refs and notes
    /// refs (`refs/agentfs/<volume>/v<MAJOR>/`,
    /// `refs/notes/agentfs/<volume>/v<MAJOR>/`) in a path or `file://`
    /// remote. libgit2's local transport takes such a lock to move each ref,
    /// and a process killed inside that step leaves it, refusing every later
    /// push of the ref ([`crate::stop`]). Only the volume writes its prefix
    /// (another volume's push there is held) and its state lock admits one
    /// process, so a lock found there before this process's first push is
    /// stale. Other volumes' prefixes, the published branch and
    /// `packed-refs.lock` are never touched: other writers share them.
    ///
    /// A network remote has none: its server updates refs whole. A local
    /// remote libgit2 cannot open has none either; its first push says why.
    /// Call it only before the mirror's first push.
    pub fn clear_stale_locks(&self, prefix: &Prefix) -> StaleLocks {
        let mut found = StaleLocks::default();
        let Some(path) = self.local_path() else {
            return found;
        };
        crate::init();
        let Ok(remote) = Repository::open(path) else {
            return found;
        };
        let git_dir = remote.path().to_path_buf();
        drop(remote);
        for under in [prefix.refs(), prefix.notes()] {
            sweep_locks(&git_dir, &git_dir.join(under), &mut found);
        }
        found
    }

    /// `message` as a failure of `kind`, scrubbed of the URL's userinfo. An
    /// SSH URL's userinfo is only a user name ([`check`] refuses a
    /// password), kept: scrubbing `git` from `ssh://git@host/r.git` would
    /// also take it out of every `.git` in the message.
    fn failed(&self, kind: PushFailureKind, message: &str) -> RemoteError {
        let url = &self.spec.push_url;
        let message = if remote_url::transport(url) == Transport::Ssh {
            message.to_owned()
        } else {
            scrub_userinfo(message, url)
        };
        RemoteError::Failed { kind, message }
    }

    /// A connection's failure: the SSH transport's host key refusal first
    /// (libgit2 replaces its message), then a refused or unreadable
    /// credential, else as [`classify`] reads `e`.
    fn connection_failed(&self, e: &GitError, negotiated: bool, auth: &AuthState) -> RemoteError {
        if let Some(why) = auth.host_key_failure() {
            return self.failed(PushFailureKind::UntrustedHost, &why);
        }
        let kind = if auth.auth_failed() {
            PushFailureKind::Auth
        } else {
            classify(e, negotiated)
        };
        self.failed(kind, e.message())
    }

    /// The volume's store, opened for reads.
    fn open_store(&self) -> Result<Repository, RemoteError> {
        Repository::open_bare(&self.store)
            .map_err(|e| self.failed(PushFailureKind::Local, e.message()))
    }
}

/// Removes each `*.lock` file under `dir`, recursively, never following a
/// symbolic link; each named in `found` under `git_dir`. An absent `dir` has
/// none.
fn sweep_locks(git_dir: &Path, dir: &Path, found: &mut StaleLocks) {
    let io = |path: &Path, source| LockNotRemoved::Io {
        path: path.to_path_buf(),
        source,
    };
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => return found.not_removed.push(io(dir, e)),
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                found.not_removed.push(io(dir, e));
                continue;
            }
        };
        let path = entry.path();
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => sweep_locks(git_dir, &path, found),
            Ok(kind) if kind.is_file() && path.extension().is_some_and(|e| e == "lock") => {
                match std::fs::remove_file(&path) {
                    Ok(()) => found.removed.push(
                        path.strip_prefix(git_dir)
                            .unwrap_or(&path)
                            .to_string_lossy()
                            .into_owned(),
                    ),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => found.not_removed.push(io(&path, e)),
                }
            }
            Ok(_) => {}
            Err(e) => found.not_removed.push(io(&path, e)),
        }
    }
}

/// A push's one refspec: the commit, then the remote ref. Never `+` (force)
/// and never an empty source (delete): the only place a refspec is built.
fn refspec(push: &RefPush) -> String {
    format!("{}:{}", push.new, push.name.as_str())
}

pub(crate) fn oid(id: CommitId) -> Oid {
    Oid::from_bytes(id.as_bytes()).expect("a commit id is 20 bytes")
}

pub(crate) fn commit_id(oid: Oid) -> CommitId {
    let mut bytes = [0u8; 20];
    bytes.copy_from_slice(oid.as_bytes());
    CommitId::from_bytes(bytes)
}

/// Whether `old` is `new` or an ancestor of it in `repo`: false for an
/// object `repo` lacks. A shallow store (a remote-backed volume's cache,
/// docs/remotes.md, "Homes") lacks the parents of its boundary commits, on
/// which libgit2's merge-base walk fails: `new`'s parents are then walked
/// as far as the store holds them.
fn on_history(repo: &Repository, new: Oid, old: Oid) -> bool {
    if !repo.odb().is_ok_and(|odb| odb.exists(old)) {
        return false;
    }
    if old == new {
        return true;
    }
    match repo.graph_descendant_of(new, old) {
        Ok(found) => found,
        Err(_) => reaches(repo, new, old),
    }
}

/// Whether `old` is among `new`'s ancestors that `repo` holds.
fn reaches(repo: &Repository, new: Oid, old: Oid) -> bool {
    let mut seen = std::collections::BTreeSet::new();
    let mut next = vec![new];
    while let Some(at) = next.pop() {
        if at == old {
            return true;
        }
        if !seen.insert(at) {
            continue;
        }
        if let Ok(commit) = repo.find_commit(at) {
            next.extend(commit.parent_ids());
        }
    }
    false
}

/// Whether the remote's `old` value (`None`: absent) lets `push` through.
pub(crate) fn claim_holds(repo: &Repository, push: &RefPush, old: Option<Oid>) -> bool {
    let new = oid(push.new);
    match push.rule {
        Rule::CreateOnly => old.is_none_or(|old| old == new),
        Rule::FastForward => claim(old, new, |o| on_history(repo, new, o)) != Claim::Diverged,
    }
}

/// The volume a commit's message names in its [`VOLUME_ID_TRAILER`]: the
/// last such line.
pub(crate) fn owner_in(message: &[u8]) -> TipOwner {
    let message = String::from_utf8_lossy(message);
    message
        .lines()
        .rev()
        .find_map(|line| {
            let value = line.strip_prefix(VOLUME_ID_TRAILER)?.strip_prefix(':')?;
            uuid::Uuid::parse_str(value.trim()).ok()
        })
        .map_or(TipOwner::Unmarked, |id| TipOwner::Volume(VolumeId(id)))
}

/// Refspecs only `"{new}:{dst}"`, the claim in the push negotiation, errors
/// classified and scrubbed of userinfo.
impl Remote for GitRemote {
    fn push(&mut self, pushes: &[RefPush]) -> Result<PushReport, RemoteError> {
        crate::init();
        let repo = self.open_store()?;
        let refspecs: Vec<String> = pushes.iter().map(refspec).collect();
        let local = self.local();
        let negotiated = Cell::new(false);
        let cancelled = Cell::new(false);
        // Each negotiated ref's old value on the remote, `None` absent.
        let olds: RefCell<BTreeMap<String, Option<Oid>>> = RefCell::new(BTreeMap::new());
        let stopped: RefCell<Vec<(RemoteRef, CommitId)>> = RefCell::new(Vec::new());
        let rejected: RefCell<BTreeMap<String, String>> = RefCell::new(BTreeMap::new());
        let auth = AuthState::new();
        let scope = self.auth.ssh_scope(&auth);
        let result = (|| {
            #[expect(
                clippy::disallowed_methods,
                reason = "a tree volume's mirror opens a remote, after agentfs_transport::init"
            )]
            let mut remote = repo.remote_anonymous(&self.spec.push_url)?;
            let mut callbacks = self.auth.callbacks(&auth);
            callbacks.push_negotiation(|updates| {
                negotiated.set(true);
                for update in updates {
                    let name = String::from_utf8_lossy(update.dst_refname_bytes()).into_owned();
                    let old = Some(update.src()).filter(|o| !o.is_zero());
                    olds.borrow_mut().insert(name.clone(), old);
                    let Some(push) = pushes.iter().find(|p| p.name.as_str() == name) else {
                        continue;
                    };
                    if !claim_holds(&repo, push, old)
                        && let Some(found) = old
                    {
                        stopped
                            .borrow_mut()
                            .push((push.name.clone(), commit_id(found)));
                    }
                }
                if !stopped.borrow().is_empty() {
                    return Err(GitError::from_str(
                        "a ref on the remote is not on this volume's history; nothing was sent",
                    ));
                }
                // The last point where libgit2 lets a push stop.
                self.stop.enter(local).inspect_err(|_| cancelled.set(true))
            });
            callbacks.push_update_reference(|name, status| {
                if let Some(status) = status {
                    rejected
                        .borrow_mut()
                        .insert(name.to_owned(), status.to_owned());
                }
                Ok(())
            });
            let mut options = PushOptions::new();
            options.remote_callbacks(callbacks);
            options.proxy_options(proxy::git_options(
                self.spec.proxy.as_ref(),
                &self.spec.push_url,
            ));
            remote.push(&refspecs, Some(&mut options))
        })();
        drop(scope);
        self.stop.leave();
        let stopped = stopped.into_inner();
        if !stopped.is_empty() {
            return Ok(PushReport::Stopped(stopped));
        }
        if let Err(e) = result {
            if cancelled.get() {
                return Err(RemoteError::Cancelled);
            }
            return Err(self.connection_failed(&e, negotiated.get(), &auth));
        }
        let olds = olds.into_inner();
        let mut rejected = rejected.into_inner();
        let sent = pushes
            .iter()
            .map(|push| {
                let new = oid(push.new);
                let applied = match rejected.remove(push.name.as_str()) {
                    Some(message) => Applied::Refused(message),
                    None => match olds.get(push.name.as_str()) {
                        None => Applied::UpToDate,
                        Some(None) => Applied::Created,
                        Some(Some(old)) if *old == new => Applied::UpToDate,
                        Some(Some(old)) => Applied::FastForwarded {
                            from: commit_id(*old),
                        },
                    },
                };
                (push.name.clone(), applied)
            })
            .collect();
        Ok(PushReport::Sent(sent))
    }

    fn owner_of(&mut self, at: &RemoteRef, tip: CommitId) -> Result<TipOwner, RemoteError> {
        crate::init();
        let tip = oid(tip);
        let store = self.open_store()?;
        if let Ok(commit) = store.find_commit(tip) {
            return Ok(owner_in(commit.message_bytes()));
        }
        drop(store);
        if let Some(path) = self.local_path() {
            let remote = Repository::open_bare(path)
                .map_err(|e| self.failed(PushFailureKind::Unreachable, e.message()))?;
            let commit = remote
                .find_commit(tip)
                .map_err(|e| self.failed(PushFailureKind::NonFastForward, e.message()))?;
            return Ok(owner_in(commit.message_bytes()));
        }
        let owner = self.fetch_owner(at, tip);
        let _ = std::fs::remove_dir_all(&self.scratch);
        owner
    }
}

impl GitRemote {
    /// `tip`'s owner from a smart remote: `at` fetched alone, depth 1, into
    /// the scratch repository. A stop cancels the transfer.
    fn fetch_owner(&self, at: &RemoteRef, tip: Oid) -> Result<TipOwner, RemoteError> {
        let local = |e: std::io::Error| self.failed(PushFailureKind::Local, &e.to_string());
        if self.scratch.exists() {
            std::fs::remove_dir_all(&self.scratch).map_err(local)?;
        }
        if let Some(parent) = self.scratch.parent() {
            std::fs::create_dir_all(parent).map_err(local)?;
        }
        let scratch = Repository::init_bare(&self.scratch)
            .map_err(|e| self.failed(PushFailureKind::Local, e.message()))?;
        let cancelled = Cell::new(false);
        let auth = AuthState::new();
        let scope = self.auth.ssh_scope(&auth);
        let fetched = (|| {
            #[expect(
                clippy::disallowed_methods,
                reason = "a tree volume's mirror opens a remote, after agentfs_transport::init"
            )]
            let mut remote = scratch.remote_anonymous(&self.spec.push_url)?;
            let mut callbacks = self.auth.callbacks(&auth);
            callbacks.transfer_progress(|_| {
                let go_on = !self.stop.cancelled();
                cancelled.set(!go_on);
                go_on
            });
            let mut options = FetchOptions::new();
            options
                .remote_callbacks(callbacks)
                .proxy_options(proxy::git_options(
                    self.spec.proxy.as_ref(),
                    &self.spec.push_url,
                ))
                .depth(1);
            remote.fetch(
                &[format!("{}:refs/owner", at.as_str())],
                Some(&mut options),
                None,
            )
        })();
        drop(scope);
        if let Err(e) = fetched {
            if cancelled.get() || self.stop.cancelled() {
                return Err(RemoteError::Cancelled);
            }
            return Err(self.connection_failed(&e, false, &auth));
        }
        let commit = scratch.find_commit(tip).map_err(|_| {
            self.failed(
                PushFailureKind::NonFastForward,
                &format!("{} moved again on the remote", at.as_str()),
            )
        })?;
        Ok(owner_in(commit.message_bytes()))
    }
}

mod fetch;
pub use fetch::FetchedInbox;

#[cfg(test)]
mod tests;
