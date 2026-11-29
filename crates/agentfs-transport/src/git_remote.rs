//! One remote reached through libgit2 for a tree volume's mirror: pushes of
//! explicit `<commit>:<ref>` refspecs from the volume's store, each push's
//! claim judged in the push negotiation, and the owner of a foreign commit
//! read from its trailer (docs/remotes.md). [`check`] is the transport's one
//! verdict on whether a configured remote can be bound.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agentfs_contracts::replication::{
    Applied, CommitId, PushFailureKind, PushReport, RefPush, Remote, RemoteError, RemoteRef,
    RemoteSpec, Rule, TipOwner,
};
use agentfs_contracts::volume::{VOLUME_ID_TRAILER, VolumeId};
use git2::{Error as GitError, FetchOptions, Oid, PushOptions, RemoteCallbacks, Repository};

use crate::claim::{Claim, claim};
use crate::failure::{classify, scrub_userinfo};
use crate::stop::PushStop;

/// Why a remote cannot be bound.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BindError {
    /// S1 only, removed by S2: the spec names credentials, an SSH or HTTPS
    /// URL or a proxy, which S2 moves here from the recording engine.
    #[error("remote {remote}: {what} is not built yet")]
    NotBuilt { remote: String, what: &'static str },
    /// The URL carries a password, or any user on `http(s)` (a token): a
    /// secret belongs in `agentfsCredentials`, never in the configuration.
    #[error(
        "remote {remote}: the URL carries a password or token; put it in \
         agentfsCredentials"
    )]
    Userinfo { remote: String },
}

/// How a URL is reached: what [`check`] admits and what a push waits for at
/// a stop (a local update is waited for, a network one never).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reach {
    /// A path or a `file://` URL: libgit2's local transport, in this process.
    Local,
    Http,
    Https,
    /// `ssh://`, `ssh+git://`, `git+ssh://` or scp-like `[user@]host:path`.
    Ssh,
    /// `git://` and any other scheme.
    Other,
}

/// The transport `url` selects, as the recording engine's
/// `remote_url::transport` judges it.
fn reach(url: &str) -> Reach {
    if let Some((scheme, _)) = url.split_once("://")
        && is_scheme(scheme)
    {
        return match scheme.to_ascii_lowercase().as_str() {
            "file" => Reach::Local,
            "http" => Reach::Http,
            "https" => Reach::Https,
            "ssh" | "ssh+git" | "git+ssh" => Reach::Ssh,
            _ => Reach::Other,
        };
    }
    // scp-like: a `:` with no `/` before it and something before it.
    match url.find(':') {
        Some(colon) if colon > 0 && !url[..colon].contains('/') => Reach::Ssh,
        _ => Reach::Local,
    }
}

/// Letters, digits, `+`, `-` and `.`, starting with a letter.
fn is_scheme(s: &str) -> bool {
    s.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

/// The userinfo of a `scheme://userinfo@host/...` URL.
fn userinfo(url: &str) -> Option<&str> {
    let (_, rest) = url.split_once("://")?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let at = rest[..end].rfind('@')?;
    Some(&rest[..at])
}

/// Whether `spec` can be bound: the transport's rules for one remote, their
/// one home. The operator settings' read of the remotes calls it, so every
/// spec a launcher is handed binds.
///
/// # Errors
///
/// [`BindError::Userinfo`] for a password in any URL, or any user in an
/// `http(s)` URL; [`BindError::NotBuilt`] for credential files, a proxy, or
/// a URL that is not a local path, `file://` or plain `http://`.
pub fn check(spec: &RemoteSpec) -> Result<(), BindError> {
    let remote = spec.name.as_str().to_owned();
    let url = spec.push_url.as_str();
    let how = reach(url);
    if let Some(info) = userinfo(url)
        && (info.contains(':') || matches!(how, Reach::Http | Reach::Https))
    {
        return Err(BindError::Userinfo { remote });
    }
    let not_built = |what| {
        Err(BindError::NotBuilt {
            remote: remote.clone(),
            what,
        })
    };
    if !spec.files.paths().is_empty() {
        return not_built("a remote's credentials");
    }
    if spec.proxy.is_some() {
        return not_built("a proxy");
    }
    match how {
        Reach::Local | Reach::Http => Ok(()),
        Reach::Https => not_built("an HTTPS remote"),
        Reach::Ssh => not_built("an SSH remote"),
        Reach::Other => not_built("this URL's transport"),
    }
}

/// One remote over libgit2, pushing from one volume's store.
pub struct GitRemote {
    /// The volume's bare repository, opened read-only at each call.
    store: PathBuf,
    /// Where `owner_of` fetches a foreign commit from a smart remote:
    /// `<scratch>/<remote>.git`, created and removed by each call.
    scratch: PathBuf,
    spec: RemoteSpec,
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
        reach(&self.spec.push_url) == Reach::Local
    }

    /// `message` as a failure of `kind`, scrubbed of the URL's userinfo.
    fn failed(&self, kind: PushFailureKind, message: &str) -> RemoteError {
        RemoteError::Failed {
            kind,
            message: scrub_userinfo(message, &self.spec.push_url),
        }
    }

    /// The volume's store, opened for reads.
    fn open_store(&self) -> Result<Repository, RemoteError> {
        Repository::open_bare(&self.store)
            .map_err(|e| self.failed(PushFailureKind::Local, e.message()))
    }
}

/// A push's one refspec: the commit, then the remote ref. Never `+` (force)
/// and never an empty source (delete): the only place a refspec is built.
fn refspec(push: &RefPush) -> String {
    format!("{}:{}", push.new, push.name.as_str())
}

fn oid(id: CommitId) -> Oid {
    Oid::from_bytes(id.as_bytes()).expect("a commit id is 20 bytes")
}

fn commit_id(oid: Oid) -> CommitId {
    let mut bytes = [0u8; 20];
    bytes.copy_from_slice(oid.as_bytes());
    CommitId::from_bytes(bytes)
}

/// Whether `old` is `new` or an ancestor of it in `repo`: false for an
/// object `repo` lacks.
fn on_history(repo: &Repository, new: Oid, old: Oid) -> bool {
    repo.odb().is_ok_and(|odb| odb.exists(old))
        && (old == new || repo.graph_descendant_of(new, old).unwrap_or(false))
}

/// Whether the remote's `old` value (`None`: absent) lets `push` through.
fn claim_holds(repo: &Repository, push: &RefPush, old: Option<Oid>) -> bool {
    let new = oid(push.new);
    match push.rule {
        Rule::CreateOnly => old.is_none_or(|old| old == new),
        Rule::FastForward => claim(old, new, |o| on_history(repo, new, o)) != Claim::Diverged,
    }
}

/// The volume a commit's message names in its [`VOLUME_ID_TRAILER`]: the
/// last such line.
fn owner_in(message: &[u8]) -> TipOwner {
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
        let result = (|| {
            #[expect(
                clippy::disallowed_methods,
                reason = "a tree volume's mirror opens a remote, after agentfs_transport::init"
            )]
            let mut remote = repo.remote_anonymous(&self.spec.push_url)?;
            let mut callbacks = RemoteCallbacks::new();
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
            remote.push(&refspecs, Some(&mut options))
        })();
        self.stop.leave();
        let stopped = stopped.into_inner();
        if !stopped.is_empty() {
            return Ok(PushReport::Stopped(stopped));
        }
        if let Err(e) = result {
            if cancelled.get() {
                return Err(RemoteError::Cancelled);
            }
            return Err(self.failed(classify(&e, negotiated.get()), e.message()));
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
        if self.local() {
            let path = self
                .spec
                .push_url
                .strip_prefix("file://")
                .unwrap_or(&self.spec.push_url);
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
        let fetched = (|| {
            #[expect(
                clippy::disallowed_methods,
                reason = "a tree volume's mirror opens a remote, after agentfs_transport::init"
            )]
            let mut remote = scratch.remote_anonymous(&self.spec.push_url)?;
            let mut callbacks = RemoteCallbacks::new();
            callbacks.transfer_progress(|_| {
                let go_on = !self.stop.cancelled();
                cancelled.set(!go_on);
                go_on
            });
            let mut options = FetchOptions::new();
            options.remote_callbacks(callbacks).depth(1);
            remote.fetch(
                &[format!("{}:refs/owner", at.as_str())],
                Some(&mut options),
                None,
            )
        })();
        if let Err(e) = fetched {
            if cancelled.get() || self.stop.cancelled() {
                return Err(RemoteError::Cancelled);
            }
            return Err(self.failed(classify(&e, false), e.message()));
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

#[cfg(test)]
mod tests;
