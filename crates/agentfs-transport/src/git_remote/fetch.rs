//! The patch remote's inbox fetched into the volume's `inbox.git`
//! (docs/patches.md): every `<prefix>inbox/<n>` ref of the remote,
//! authenticated as a push is ([`super::RemoteAuth`]), each local ref set to
//! the remote's value (a producer's leased `--replace` moves one). It writes
//! only the inbox repository it is given, never the volume's `history.git`,
//! and deletes no ref.
//!
//! The remote's refs are listed first, so a ref whose name is no patch
//! number is never fetched; the patches' objects are downloaded with no ref
//! written; then every ref is set in one transaction. The fetch runs on its
//! own thread and the caller waits at most the timeout: past it the
//! transfer is told to stop at its next progress callback, and a fetch that
//! has not begun setting its refs never does, so a failed fetch leaves every
//! local ref as it was.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::Duration;

use agentfs_contracts::patches::PatchNumber;
use agentfs_contracts::replication::{CommitId, Prefix, PushFailureKind, RemoteError};
use git2::{AutotagOption, Direction, FetchOptions, FetchPrune, Oid, Repository};

use super::{GitRemote, RemoteAuth, commit_id};
use crate::proxy;
use crate::remote_auth::AuthState;

/// What one fetch of the inbox brought: each patch ref it created or moved,
/// with its new tip, in number order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FetchedInbox {
    pub updated: Vec<(PatchNumber, CommitId)>,
}

/// Where a fetch's thread is, as its caller and the thread agree under one
/// lock: the thread sets refs only from `Running`, the caller gives up only
/// before `Setting`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Running,
    /// The thread is setting the refs: the caller waits for its answer.
    Setting,
    /// The caller gave up at its timeout: the thread sets no ref.
    Abandoned,
}

impl GitRemote {
    /// Fetches `prefix`'s `inbox/*` from this remote into the bare
    /// repository at `inbox`, within `timeout` (the transfer is cancelled
    /// past it, as the remote's stop cancels it). A remote ref whose name is
    /// no patch number is not fetched.
    ///
    /// # Errors
    ///
    /// [`RemoteError::Failed`] (unreachable, refused credentials, the
    /// timeout: `PushFailureKind`'s kinds); [`RemoteError::Cancelled`] by
    /// the stop. A failed fetch leaves every local ref as it was.
    pub fn fetch_inbox(
        &self,
        inbox: &Path,
        prefix: &Prefix,
        timeout: Duration,
    ) -> Result<FetchedInbox, RemoteError> {
        let fetch = Fetch {
            remote: GitRemote {
                store: self.store.clone(),
                scratch: self.scratch.clone(),
                spec: self.spec.clone(),
                auth: RemoteAuth::new(&self.spec),
                stop: Arc::clone(&self.stop),
            },
            inbox: inbox.to_path_buf(),
            under: prefix.inbox_refs(),
            timed_out: Arc::new(AtomicBool::new(false)),
            phase: Arc::new(Mutex::new(Phase::Running)),
        };
        let timed_out = Arc::clone(&fetch.timed_out);
        let phase = Arc::clone(&fetch.phase);
        let (sent, answer) = mpsc::channel();
        std::thread::Builder::new()
            .name("agentfs-inbox-fetch".into())
            .spawn(move || {
                let _ = sent.send(fetch.run());
            })
            .map_err(|e| {
                self.failed(
                    PushFailureKind::Local,
                    &format!("starting the fetch thread: {e}"),
                )
            })?;
        match answer.recv_timeout(timeout) {
            Ok(fetched) => fetched,
            Err(_) => {
                let mut at = phase.lock().unwrap_or_else(PoisonError::into_inner);
                if *at == Phase::Setting {
                    drop(at);
                    return answer.recv().unwrap_or_else(|_| {
                        Err(self.failed(PushFailureKind::Local, "the fetch thread ended"))
                    });
                }
                *at = Phase::Abandoned;
                timed_out.store(true, Ordering::SeqCst);
                Err(self.failed(
                    PushFailureKind::Unreachable,
                    &format!(
                        "no answer from {} within agentfs.patchFetchTimeout ({timeout:?})",
                        crate::failure::redact_url(&self.spec.push_url)
                    ),
                ))
            }
        }
    }
}

/// One fetch, owned by its thread.
struct Fetch {
    remote: GitRemote,
    inbox: PathBuf,
    /// `refs/agentfs/<volume>/v<MAJOR>/inbox/`.
    under: String,
    timed_out: Arc<AtomicBool>,
    phase: Arc<Mutex<Phase>>,
}

impl Fetch {
    /// Whether the transfer should stop: the caller's timeout or the stop.
    fn cancelled(&self) -> bool {
        self.timed_out.load(Ordering::SeqCst) || self.remote.stop.cancelled()
    }

    fn run(&self) -> Result<FetchedInbox, RemoteError> {
        crate::init();
        let local = |e: git2::Error| self.remote.failed(PushFailureKind::Local, e.message());
        let repo = Repository::open_bare(&self.inbox).map_err(local)?;
        let url = self.remote.spec.push_url.clone();
        let state = AuthState::new();
        let scope = self.remote.auth.ssh_scope(&state);
        let listed = self.list_and_download(&repo, &url, &state);
        drop(scope);
        let wanted = match listed {
            Ok(wanted) => wanted,
            Err(e) => {
                if self.remote.stop.cancelled() {
                    return Err(RemoteError::Cancelled);
                }
                return Err(self.remote.connection_failed(&e, false, &state));
            }
        };
        let mut updated = Vec::new();
        for (number, (name, tip)) in &wanted {
            if repo.refname_to_id(name).ok() != Some(*tip) {
                repo.find_commit(*tip).map_err(local)?;
                updated.push((*number, name.as_str(), *tip));
            }
        }
        {
            let mut at = self.phase.lock().unwrap_or_else(PoisonError::into_inner);
            if *at == Phase::Abandoned {
                return Err(RemoteError::Cancelled);
            }
            *at = Phase::Setting;
        }
        if !updated.is_empty() {
            let mut refs = repo.transaction().map_err(local)?;
            for (_, name, tip) in &updated {
                refs.lock_ref(name).map_err(local)?;
                refs.set_target(name, *tip, None, "agentfs: inbox fetched")
                    .map_err(local)?;
            }
            refs.commit().map_err(local)?;
        }
        Ok(FetchedInbox {
            updated: updated
                .into_iter()
                .map(|(number, _, tip)| (number, commit_id(tip)))
                .collect(),
        })
    }

    /// The remote's patch refs, each name and tip by number, with their
    /// objects downloaded into `repo` and no ref written.
    fn list_and_download(
        &self,
        repo: &Repository,
        url: &str,
        state: &AuthState,
    ) -> Result<BTreeMap<PatchNumber, (String, Oid)>, git2::Error> {
        #[expect(
            clippy::disallowed_methods,
            reason = "a tree volume's inbox fetch opens a remote, after agentfs_transport::init"
        )]
        let mut remote = repo.remote_anonymous(url)?;
        let wanted: BTreeMap<PatchNumber, (String, Oid)> = {
            let mut callbacks = self.remote.auth.callbacks(state);
            callbacks.sideband_progress(|_| !self.cancelled());
            let connection = remote.connect_auth(
                Direction::Fetch,
                Some(callbacks),
                Some(proxy::git_options(self.remote.spec.proxy.as_ref(), url)),
            )?;
            connection
                .list()?
                .iter()
                .filter_map(|head| {
                    let number = head.name().strip_prefix(self.under.as_str())?;
                    let number = number.parse::<PatchNumber>().ok()?;
                    Some((number, (head.name().to_owned(), head.oid())))
                })
                .collect()
        };
        if self.cancelled() {
            return Err(git2::Error::from_str("the fetch was cancelled"));
        }
        if wanted.is_empty() {
            return Ok(wanted);
        }
        let specs: Vec<&str> = wanted.values().map(|(name, _)| name.as_str()).collect();
        let mut callbacks = self.remote.auth.callbacks(state);
        callbacks.transfer_progress(|_| !self.cancelled());
        callbacks.sideband_progress(|_| !self.cancelled());
        let mut options = FetchOptions::new();
        options
            .remote_callbacks(callbacks)
            .proxy_options(proxy::git_options(self.remote.spec.proxy.as_ref(), url))
            .prune(FetchPrune::Off)
            .update_fetchhead(false)
            .download_tags(AutotagOption::None);
        remote.download(&specs, Some(&mut options))?;
        remote.disconnect()?;
        if self.cancelled() {
            return Err(git2::Error::from_str("the fetch was cancelled"));
        }
        Ok(wanted)
    }
}

#[cfg(test)]
mod tests {
    use agentfs_contracts::name::{RemoteName, VolumeName};
    use agentfs_contracts::replication::{CredentialFiles, RemoteSpec};
    use git2::Signature;

    use super::*;

    fn commit(repo: &Repository, parent: Option<Oid>, message: &str) -> Oid {
        let sig = Signature::new("t", "t@example.invalid", &git2::Time::new(0, 0)).unwrap();
        let tree = repo
            .find_tree(repo.treebuilder(None).unwrap().write().unwrap())
            .unwrap();
        let parents: Vec<git2::Commit<'_>> = parent
            .iter()
            .map(|p| repo.find_commit(*p).unwrap())
            .collect();
        let parents: Vec<&git2::Commit<'_>> = parents.iter().collect();
        repo.commit(None, &sig, &sig, message, &tree, &parents)
            .unwrap()
    }

    fn refs(repo: &Repository) -> BTreeMap<String, Oid> {
        repo.references()
            .unwrap()
            .map(|r| {
                let r = r.unwrap();
                (r.name().unwrap().to_owned(), r.target().unwrap())
            })
            .collect()
    }

    /// Over a `file://` remote: the inbox gets each numbered `inbox/` ref
    /// and nothing else, `updated` names the refs that moved, a second
    /// fetch moves none, and `history.git` is never written.
    #[test]
    fn fetches_inbox_refs_into_the_inbox_only() {
        crate::init();
        let dir = tempfile::tempdir().unwrap();
        let history = Repository::init_bare(dir.path().join("history.git")).unwrap();
        let inbox_path = dir.path().join("inbox.git");
        Repository::init_bare(&inbox_path).unwrap();
        let remote_path = dir.path().join("remote.git");
        let remote = Repository::init_bare(&remote_path).unwrap();
        let prefix = Prefix::of(&VolumeName::parse("vol").unwrap());
        let one = commit(&remote, None, "one");
        let two = commit(&remote, Some(one), "two");
        let n1 = PatchNumber::new(1).unwrap();
        let n2 = PatchNumber::new(2).unwrap();
        for (name, tip) in [
            (prefix.inbox(n1).as_str().to_owned(), one),
            (prefix.inbox(n2).as_str().to_owned(), two),
            (format!("{}notanumber", prefix.inbox_refs()), two),
            (format!("{}0000000003/x", prefix.inbox_refs()), two),
            ("refs/heads/main".to_owned(), two),
        ] {
            remote.reference(&name, tip, true, "t").unwrap();
        }
        let history_refs = refs(&history);
        let spec = RemoteSpec {
            name: RemoteName::parse("origin").unwrap(),
            push_url: format!("file://{}", remote_path.display()),
            published: None,
            files: CredentialFiles::default(),
            proxy: None,
        };
        let git = GitRemote::bind(
            &dir.path().join("history.git"),
            &dir.path().join("scratch"),
            &spec,
        )
        .unwrap();
        let fetched = git
            .fetch_inbox(&inbox_path, &prefix, Duration::from_secs(30))
            .unwrap();
        assert_eq!(
            fetched.updated,
            [(n1, commit_id(one)), (n2, commit_id(two))]
        );
        let inbox = Repository::open_bare(&inbox_path).unwrap();
        assert_eq!(
            refs(&inbox),
            [
                (prefix.inbox(n1).as_str().to_owned(), one),
                (prefix.inbox(n2).as_str().to_owned(), two),
            ]
            .into_iter()
            .collect()
        );
        inbox.find_commit(two).unwrap();
        assert_eq!(refs(&history), history_refs, "history.git is not written");
        assert!(
            history.find_commit(one).is_err(),
            "no object reached history.git"
        );

        // Nothing moved: nothing updated. A replaced patch moves its ref.
        let again = git
            .fetch_inbox(&inbox_path, &prefix, Duration::from_secs(30))
            .unwrap();
        assert_eq!(again, FetchedInbox::default());
        let three = commit(&remote, Some(one), "replaced");
        remote
            .reference(prefix.inbox(n2).as_str(), three, true, "t")
            .unwrap();
        let moved = git
            .fetch_inbox(&inbox_path, &prefix, Duration::from_secs(30))
            .unwrap();
        assert_eq!(moved.updated, [(n2, commit_id(three))]);
    }

    /// An unreachable remote is a failure, and the inbox's refs stay.
    #[test]
    fn a_failed_fetch_leaves_the_inbox_as_it_was() {
        crate::init();
        let dir = tempfile::tempdir().unwrap();
        Repository::init_bare(dir.path().join("history.git")).unwrap();
        let inbox_path = dir.path().join("inbox.git");
        let inbox = Repository::init_bare(&inbox_path).unwrap();
        let tip = commit(&inbox, None, "kept");
        let prefix = Prefix::of(&VolumeName::parse("vol").unwrap());
        let name = prefix.inbox(PatchNumber::FIRST);
        inbox.reference(name.as_str(), tip, true, "t").unwrap();
        let spec = RemoteSpec {
            name: RemoteName::parse("origin").unwrap(),
            push_url: format!("file://{}", dir.path().join("missing.git").display()),
            published: None,
            files: CredentialFiles::default(),
            proxy: None,
        };
        let git = GitRemote::bind(
            &dir.path().join("history.git"),
            &dir.path().join("scratch"),
            &spec,
        )
        .unwrap();
        let failed = git.fetch_inbox(&inbox_path, &prefix, Duration::from_secs(30));
        assert!(
            matches!(failed, Err(RemoteError::Failed { .. })),
            "{failed:?}"
        );
        assert_eq!(inbox.refname_to_id(name.as_str()).unwrap(), tip);
    }
}
