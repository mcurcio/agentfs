//! The chart's git server's ref watch (docs/helm.md, "The git server";
//! docs/remotes.md, "Ref watch"), served by the admin service
//! (`crate::server_admin::serve`) behind nginx: `GET
//! /watch/git/<install>/<id>.git` for the volume's writers and `GET
//! /watch/inbox/<install>/<id>.git` for its producers, each checked by
//! nginx against the same login file as `/git/` and `/inbox/`, reach the
//! admin socket as `GET /admin/v1/watch/<install>/<id>.git`.
//!
//! The answer is the repository's ref list, one `<oid> <ref>` line each,
//! with an `ETag` of its SHA-256. A request whose `If-None-Match` is the
//! current tag is held until the refs change or its `Prefer: wait=<s>`
//! ends (at most [`MAX_WAIT`]), then answered `304`. The repository's
//! `post-receive` hook (`agentfs server-hook post-receive`) sends `POST
//! /admin/v1/notify` with the repository's path once git has moved the
//! refs: every request held on it reads the list again. Each read compares
//! the list itself, so a lost notice delays an answer by at most one wait.
//! A held request takes no git process and no fcgiwrap worker. At most
//! [`MAX_HELD`] requests are answered at once (nginx bounds each login and
//! repository too); another is answered `503` with `Retry-After`. The
//! requests a notice wakes share one read of the list.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use agentfs_contracts::identity::ServerPath;
use tokio::sync::{Semaphore, watch};

use crate::server_admin::Admin;

/// The admin socket's watch path: `<WATCH_PREFIX><install>/<id>.git`.
pub const WATCH_PREFIX: &str = "/admin/v1/watch/";
/// The admin socket's notice path: a body of `<install>/<id>.git`.
pub const NOTIFY_PATH: &str = "/admin/v1/notify";
/// The longest a request is held: under nginx's 300 s proxy timeout.
pub const MAX_WAIT: Duration = Duration::from_secs(240);
/// The most watch requests answered at once, held ones included.
pub const MAX_HELD: usize = 1024;
/// What a `503` asks a client to wait before it asks again, in seconds.
pub const RETRY_AFTER: u64 = 5;
/// How long one read of a repository's list serves the requests that ask
/// for it at the same notice.
const SHARED_READ: Duration = Duration::from_secs(1);

/// One repository's notices and its last read.
struct Repo {
    notices: watch::Sender<u64>,
    /// The last read: the notice it followed, when it was made, its list
    /// (`None`: no repository; `Err`: a failed read).
    read: Arc<tokio::sync::Mutex<Option<Read>>>,
}

type Listing = Result<Option<String>, String>;

struct Read {
    notice: u64,
    at: Instant,
    list: Listing,
}

/// The notices of every repository a request is held on, and the bound on
/// requests answered at once.
pub struct Watches {
    repos: Mutex<HashMap<String, Repo>>,
    held: Arc<Semaphore>,
    /// The reads of a list made, shared or not.
    reads: std::sync::atomic::AtomicU64,
}

impl Default for Watches {
    fn default() -> Self {
        Self::with_limit(MAX_HELD)
    }
}

/// One watch request's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchAnswer {
    pub status: u16,
    /// The list's tag; none for an absent repository or a failure.
    pub etag: Option<String>,
    pub body: Vec<u8>,
    /// For a `503`: the seconds to wait before asking again.
    pub retry_after: Option<u64>,
}

/// Unsubscribes a request's repository when it ends: a repository no
/// request is held on keeps no entry.
struct Held<'a> {
    watches: &'a Watches,
    path: String,
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        let mut repos = self
            .watches
            .repos
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if repos
            .get(&self.path)
            .is_some_and(|repo| repo.notices.receiver_count() == 0)
        {
            repos.remove(&self.path);
        }
    }
}

impl Watches {
    /// At most `limit` requests answered at once.
    pub fn with_limit(limit: usize) -> Self {
        Self {
            repos: Mutex::new(HashMap::new()),
            held: Arc::new(Semaphore::new(limit)),
            reads: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// A receiver of `path`'s notices and its shared read, its entry made.
    fn subscribe(
        &self,
        path: &ServerPath,
    ) -> (watch::Receiver<u64>, Arc<tokio::sync::Mutex<Option<Read>>>) {
        let mut repos = self.repos.lock().unwrap_or_else(PoisonError::into_inner);
        let repo = repos.entry(path.to_string()).or_insert_with(|| Repo {
            notices: watch::channel(0).0,
            read: Arc::new(tokio::sync::Mutex::new(None)),
        });
        (repo.notices.subscribe(), Arc::clone(&repo.read))
    }

    /// `path`'s refs may have moved: every request held on it reads the
    /// list again. A repository no request is held on has no entry, and
    /// none is made.
    pub fn notify(&self, path: &ServerPath) {
        let mut repos = self.repos.lock().unwrap_or_else(PoisonError::into_inner);
        let key = path.to_string();
        match repos.get(&key) {
            Some(repo) if repo.notices.receiver_count() > 0 => {
                repo.notices.send_modify(|n| *n = n.wrapping_add(1));
            }
            Some(_) => {
                repos.remove(&key);
            }
            None => {}
        }
    }

    /// The repositories with an entry: the tests' view.
    #[cfg(test)]
    fn entries(&self) -> usize {
        self.repos
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// The answer to a watch of `path`: its list when its tag is not
    /// `if_none_match`, else held for up to `wait` (at most [`MAX_WAIT`])
    /// until it differs, then `304`. `404` for an absent repository; `503`
    /// with `Retry-After` while [`MAX_HELD`] requests are answered.
    pub async fn answer(
        &self,
        admin: Arc<Admin>,
        path: ServerPath,
        if_none_match: Option<String>,
        wait: Duration,
    ) -> WatchAnswer {
        let Ok(_permit) = Arc::clone(&self.held).try_acquire_owned() else {
            return WatchAnswer {
                status: 503,
                etag: None,
                body: Vec::new(),
                retry_after: Some(RETRY_AFTER),
            };
        };
        // Dropped after the receiver below (declared first).
        let _held = Held {
            watches: self,
            path: path.to_string(),
        };
        // Subscribed before the first read: a notice between the read and
        // the wait is seen.
        let (mut notices, shared) = self.subscribe(&path);
        let deadline = tokio::time::Instant::now() + wait.min(MAX_WAIT);
        loop {
            let notice = *notices.borrow_and_update();
            let list = match read_shared(&shared, &self.reads, &admin, &path, notice).await {
                Ok(Some(list)) => list,
                Ok(None) => return answered(404, None, Vec::new()),
                Err(e) => {
                    eprintln!("server-admin: watch {path}: {e}");
                    return failed();
                }
            };
            let etag = etag(&list);
            if if_none_match.as_deref() != Some(etag.as_str()) {
                return answered(200, Some(etag), list.into_bytes());
            }
            match tokio::time::timeout_at(deadline, notices.changed()).await {
                Ok(Ok(())) => {}
                // The wait ended, or no sender is left (never: the entry
                // stays while this request holds a receiver).
                Ok(Err(_)) | Err(_) => return answered(304, Some(etag), Vec::new()),
            }
        }
    }
}

/// `path`'s list for the requests at notice `notice`: one read shared by
/// every request that asks at that notice within [`SHARED_READ`]; any other
/// reads again.
async fn read_shared(
    shared: &tokio::sync::Mutex<Option<Read>>,
    reads: &std::sync::atomic::AtomicU64,
    admin: &Arc<Admin>,
    path: &ServerPath,
    notice: u64,
) -> Listing {
    let mut last = shared.lock().await;
    if let Some(read) = last.as_ref()
        && read.notice == notice
        && read.at.elapsed() < SHARED_READ
    {
        return read.list.clone();
    }
    reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let admin = Arc::clone(admin);
    let at = path.clone();
    let list = match tokio::task::spawn_blocking(move || admin.refs(&at)).await {
        Ok(Ok(list)) => Ok(list),
        Ok(Err(e)) => Err(e.to_string()),
        Err(e) => Err(format!("the read's task: {e}")),
    };
    *last = Some(Read {
        notice,
        at: Instant::now(),
        list: list.clone(),
    });
    list
}

fn answered(status: u16, etag: Option<String>, body: Vec<u8>) -> WatchAnswer {
    WatchAnswer {
        status,
        etag,
        body,
        retry_after: None,
    }
}

fn failed() -> WatchAnswer {
    answered(500, None, Vec::new())
}

/// The tag of a ref list: its SHA-256, quoted (RFC 9110's strong tag).
pub fn etag(list: &str) -> String {
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(list.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("\"{hex}\"")
}

/// The wait a `Prefer` header asks for (`wait=<s>`, RFC 7240), at most
/// [`MAX_WAIT`]; none asked, none.
pub fn prefer_wait(header: Option<&str>) -> Duration {
    header
        .into_iter()
        .flat_map(|h| h.split([',', ';']))
        .filter_map(|p| p.trim().strip_prefix("wait="))
        .find_map(|s| s.trim().parse::<u64>().ok())
        .map_or(Duration::ZERO, |s| Duration::from_secs(s).min(MAX_WAIT))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefer_asks_a_wait_capped_at_the_most() {
        assert_eq!(prefer_wait(None), Duration::ZERO);
        assert_eq!(prefer_wait(Some("wait=10")), Duration::from_secs(10));
        assert_eq!(prefer_wait(Some("respond-async, wait=99999")), MAX_WAIT);
        assert_eq!(prefer_wait(Some("handling=lenient")), Duration::ZERO);
    }

    /// One raw HTTP/1.1 request on the admin socket: the status line's
    /// code, the `ETag`, and the body.
    async fn request(
        socket: &std::path::Path,
        head: &str,
        headers: &[String],
        body: &str,
    ) -> (u16, Option<String>, String) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let mut stream = tokio::net::UnixStream::connect(socket).await.unwrap();
        let text = format!(
            "{head} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{}Content-Length: {}\r\n\r\n{body}",
            headers
                .iter()
                .map(|h| format!("{h}\r\n"))
                .collect::<String>(),
            body.len()
        );
        stream.write_all(text.as_bytes()).await.unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.unwrap();
        let (headers, body) = answer.split_once("\r\n\r\n").unwrap();
        let status = headers[9..12].parse().unwrap();
        let etag = headers
            .lines()
            .find_map(|l| l.strip_prefix("etag: ").map(str::to_owned));
        (status, etag, body.to_owned())
    }

    fn git(dir: &std::path::Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .arg("--git-dir")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    /// The watch answers the list and its tag, holds a request carrying
    /// that tag until a notice follows a ref's move, and answers `304` when
    /// the wait ends with the refs unchanged.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_held_watch_answers_when_a_notice_follows_a_push() {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::server_admin::ServerRoot(dir.path().join("srv"));
        let admin = Arc::new(
            Admin::open(
                root.clone(),
                std::path::PathBuf::from("git"),
                agentfs_os::durable::Durable::at(dir.path()),
            )
            .unwrap(),
        );
        let path = ServerPath::parse("east/0b3fa1c8-27a4-4b8e-9d55-5b6f1b2a9c01.git").unwrap();
        let repo = root.repo(&path);
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "--quiet", "--bare"]);
        let socket = dir.path().join("admin.sock");
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        // Listening once `bind` returns: the first connect never races the
        // listen.
        let listener = crate::server_admin::bind(&socket).unwrap();
        let served = tokio::spawn(crate::server_admin::serve_on(
            admin,
            listener,
            Watches::default(),
            async {
                let _ = stopped.await;
            },
        ));
        let watch = format!("GET {WATCH_PREFIX}{path}");
        let (status, etag, body) = request(&socket, &watch, &[], "").await;
        assert_eq!((status, body.as_str()), (200, ""));
        let etag = etag.unwrap();

        // Unchanged for the whole wait: 304.
        let (status, ..) = request(
            &socket,
            &watch,
            &[format!("If-None-Match: {etag}"), "Prefer: wait=1".into()],
            "",
        )
        .await;
        assert_eq!(status, 304);

        // Held, then a ref moves and the hook's notice wakes it.
        let held = tokio::spawn({
            let socket = socket.clone();
            let (watch, etag) = (watch.clone(), etag.clone());
            async move {
                let headers = [format!("If-None-Match: {etag}"), "Prefer: wait=200".into()];
                request(&socket, &watch, &headers, "").await
            }
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !held.is_finished(),
            "the watch is held while the refs stand"
        );
        let tree = {
            let out = std::process::Command::new("git")
                .args(["--git-dir"])
                .arg(&repo)
                .args(["mktree"])
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap();
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        let commit = {
            let out = std::process::Command::new("git")
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
                .args(["--git-dir"])
                .arg(&repo)
                .args(["commit-tree", &tree, "-m", "t"])
                .output()
                .unwrap();
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        git(&repo, &["update-ref", "refs/agentfs/v/v0/inbox/1", &commit]);
        let (notice, repo_path) = (format!("POST {NOTIFY_PATH}"), path.to_string());
        let status = request(&socket, &notice, &[], &repo_path).await.0;
        assert_eq!(status, 204);
        let (status, moved, body) = tokio::time::timeout(Duration::from_secs(30), held)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, format!("{commit} refs/agentfs/v/v0/inbox/1\n"));
        assert_ne!(moved.unwrap(), etag);

        // An absent repository, and a path that is none.
        let absent = format!("GET {WATCH_PREFIX}east/1b3fa1c8-27a4-4b8e-9d55-5b6f1b2a9c01.git");
        assert_eq!(request(&socket, &absent, &[], "").await.0, 404);
        assert_eq!(
            request(&socket, &format!("GET {WATCH_PREFIX}../x.git"), &[], "")
                .await
                .0,
            404
        );
        let _ = stop.send(());
        served.await.unwrap().unwrap();
    }

    /// An admin over a server root holding one bare repository at `path`.
    fn admin_with_repo(dir: &std::path::Path, path: &ServerPath) -> Arc<Admin> {
        let root = crate::server_admin::ServerRoot(dir.join("srv"));
        let admin = Arc::new(
            Admin::open(
                root.clone(),
                std::path::PathBuf::from("git"),
                agentfs_os::durable::Durable::at(dir),
            )
            .unwrap(),
        );
        let repo = root.repo(path);
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "--quiet", "--bare"]);
        admin
    }

    /// Mutation: answer a list without the sync → red.
    #[tokio::test(flavor = "multi_thread")]
    async fn no_list_is_answered_once_the_disk_lost_a_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = ServerPath::parse("east/0b3fa1c8-27a4-4b8e-9d55-5b6f1b2a9c01.git").unwrap();
        let admin = admin_with_repo(dir.path(), &path);
        std::fs::write(dir.path().join("closed"), "lost\n").unwrap();
        let watches = Watches::default();
        let answer = watches.answer(admin, path, None, Duration::ZERO).await;
        assert_eq!((answer.status, answer.body), (500, Vec::new()));
    }

    /// While [`MAX_HELD`] requests are answered, another is answered `503`
    /// with `Retry-After`; once one ends, the next is answered.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_full_watch_answers_503_with_retry_after() {
        let dir = tempfile::tempdir().unwrap();
        let path = ServerPath::parse("east/0b3fa1c8-27a4-4b8e-9d55-5b6f1b2a9c01.git").unwrap();
        let admin = admin_with_repo(dir.path(), &path);
        let watches = Arc::new(Watches::with_limit(1));
        let first = watches
            .answer(Arc::clone(&admin), path.clone(), None, Duration::ZERO)
            .await;
        assert_eq!(first.status, 200);
        let tag = first.etag.clone();
        let held = tokio::spawn({
            let (watches, admin, path) = (Arc::clone(&watches), Arc::clone(&admin), path.clone());
            async move {
                watches
                    .answer(admin, path, tag, Duration::from_secs(2))
                    .await
            }
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        let full = watches
            .answer(Arc::clone(&admin), path.clone(), None, Duration::ZERO)
            .await;
        assert_eq!(full.status, 503);
        assert_eq!(full.retry_after, Some(RETRY_AFTER));
        assert_eq!(held.await.unwrap().status, 304);
        let again = watches.answer(admin, path, None, Duration::ZERO).await;
        assert_eq!(again.status, 200);
        assert_eq!(watches.entries(), 0, "no request held: no entry");
    }

    /// The requests a notice wakes share one read of the list, and a notice
    /// to a repository no request is held on makes no entry.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_requests_a_notice_wakes_share_one_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = ServerPath::parse("east/0b3fa1c8-27a4-4b8e-9d55-5b6f1b2a9c01.git").unwrap();
        let admin = admin_with_repo(dir.path(), &path);
        let watches = Arc::new(Watches::default());
        watches.notify(&path);
        assert_eq!(watches.entries(), 0, "a notice makes no entry");
        let tag = watches
            .answer(Arc::clone(&admin), path.clone(), None, Duration::ZERO)
            .await
            .etag;
        let held: Vec<_> = (0..8)
            .map(|_| {
                let (watches, admin, path, tag) = (
                    Arc::clone(&watches),
                    Arc::clone(&admin),
                    path.clone(),
                    tag.clone(),
                );
                tokio::spawn(async move {
                    watches
                        .answer(admin, path, tag, Duration::from_millis(1500))
                        .await
                })
            })
            .collect();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let before = watches.reads.load(std::sync::atomic::Ordering::Relaxed);
        watches.notify(&path);
        for answer in held {
            assert_eq!(answer.await.unwrap().status, 304, "the refs stood");
        }
        let after = watches.reads.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            after - before,
            1,
            "one read for the eight requests the notice woke"
        );
        assert_eq!(watches.entries(), 0);
    }

    #[test]
    fn a_tag_is_the_lists_digest() {
        assert_eq!(etag("a"), etag("a"));
        assert_ne!(etag("a"), etag("b"));
        assert!(etag("").starts_with('"') && etag("").ends_with('"'));
    }
}
