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
//! A held request takes no git process and no fcgiwrap worker.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use agentfs_contracts::identity::ServerPath;
use tokio::sync::watch;

use crate::server_admin::Admin;

/// The admin socket's watch path: `<WATCH_PREFIX><install>/<id>.git`.
pub const WATCH_PREFIX: &str = "/admin/v1/watch/";
/// The admin socket's notice path: a body of `<install>/<id>.git`.
pub const NOTIFY_PATH: &str = "/admin/v1/notify";
/// The longest a request is held: under nginx's 300 s proxy timeout.
pub const MAX_WAIT: Duration = Duration::from_secs(240);

/// The notices of every repository a request is held on.
#[derive(Default)]
pub struct Watches {
    repos: Mutex<HashMap<String, watch::Sender<u64>>>,
}

/// One watch request's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchAnswer {
    pub status: u16,
    /// The list's tag; none for an absent repository or a failure.
    pub etag: Option<String>,
    pub body: Vec<u8>,
}

impl Watches {
    fn sender(&self, path: &ServerPath) -> watch::Sender<u64> {
        self.repos
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(path.to_string())
            .or_insert_with(|| watch::channel(0).0)
            .clone()
    }

    /// `path`'s refs may have moved: every request held on it reads the
    /// list again.
    pub fn notify(&self, path: &ServerPath) {
        self.sender(path).send_modify(|n| *n = n.wrapping_add(1));
    }

    /// The answer to a watch of `path`: its list when its tag is not
    /// `if_none_match`, else held for up to `wait` (at most [`MAX_WAIT`])
    /// until it differs, then `304`. `404` for an absent repository.
    pub async fn answer(
        &self,
        admin: Arc<Admin>,
        path: ServerPath,
        if_none_match: Option<String>,
        wait: Duration,
    ) -> WatchAnswer {
        // Subscribed before the first read: a notice between the read and
        // the wait is seen.
        let mut notices = self.sender(&path).subscribe();
        let deadline = tokio::time::Instant::now() + wait.min(MAX_WAIT);
        loop {
            notices.borrow_and_update();
            let admin = Arc::clone(&admin);
            let at = path.clone();
            let read = tokio::task::spawn_blocking(move || admin.refs(&at)).await;
            let list = match read {
                Ok(Ok(Some(list))) => list,
                Ok(Ok(None)) => {
                    return WatchAnswer {
                        status: 404,
                        etag: None,
                        body: Vec::new(),
                    };
                }
                Ok(Err(e)) => {
                    eprintln!("server-admin: watch {path}: {e}");
                    return failed();
                }
                Err(e) => {
                    eprintln!("server-admin: watch {path}: the read's task: {e}");
                    return failed();
                }
            };
            let etag = etag(&list);
            if if_none_match.as_deref() != Some(etag.as_str()) {
                return WatchAnswer {
                    status: 200,
                    etag: Some(etag),
                    body: list.into_bytes(),
                };
            }
            match tokio::time::timeout_at(deadline, notices.changed()).await {
                Ok(Ok(())) => {}
                // The wait ended, or no sender is left (never: `self` holds it).
                Ok(Err(_)) | Err(_) => {
                    return WatchAnswer {
                        status: 304,
                        etag: Some(etag),
                        body: Vec::new(),
                    };
                }
            }
        }
    }
}

fn failed() -> WatchAnswer {
    WatchAnswer {
        status: 500,
        etag: None,
        body: Vec::new(),
    }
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
        let admin = Arc::new(Admin::open(root.clone(), std::path::PathBuf::from("git")).unwrap());
        let path = ServerPath::parse("east/0b3fa1c8-27a4-4b8e-9d55-5b6f1b2a9c01.git").unwrap();
        let repo = root.repo(&path);
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "--quiet", "--bare"]);
        let socket = dir.path().join("admin.sock");
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let served = tokio::spawn({
            let socket = socket.clone();
            async move {
                crate::server_admin::serve(admin, &socket, async {
                    let _ = stopped.await;
                })
                .await
            }
        });
        while !socket.exists() {
            tokio::task::yield_now().await;
        }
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

    #[test]
    fn a_tag_is_the_lists_digest() {
        assert_eq!(etag("a"), etag("a"));
        assert_ne!(etag("a"), etag("b"));
        assert!(etag("").starts_with('"') && etag("").ends_with('"'));
    }
}
