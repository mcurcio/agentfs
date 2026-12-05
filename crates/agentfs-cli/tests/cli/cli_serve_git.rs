//! `agentfs serve-git` on a tree volume (docs/patches.md, "Serving the
//! queue over git"): the real binary serving the volume over git's smart
//! HTTP on 127.0.0.1, `git http-backend` behind it, and the real `git` as
//! pusher and fetcher. A fetch lists the root, the Patches row and the
//! inbox under the volume's prefix, as a plain git remote names them; a
//! push goes into `inbox.git` through the `pre-receive` hook, and lands only
//! at the next `patch apply`. The tree is written through the library, as `cli_restore`
//! writes it.
//!
//! Skipped, with a message, when `git` is not installed. The CI `test` job
//! runs them against the runner's git.

use std::collections::BTreeSet;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

use crate::cli_patch::{AGENT, MERGED, PRODUCER};
use crate::cli_restore::{A0, Volume};

pub(crate) fn have_git() -> bool {
    let found = Command::new("git").arg("--version").output().is_ok();
    if !found {
        eprintln!("skipping: git is not installed");
    }
    found
}

pub(crate) fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Patch `n`'s ref, as the volume `notes` names it.
pub(crate) fn inbox(n: u64) -> String {
    format!("refs/agentfs/notes/v0/inbox/{n:010}")
}

/// The root's head, as a remote carrying the volume `notes` names it.
pub(crate) const ROOT: &str = "refs/agentfs/notes/v0/root";

/// The Patches row, as a remote carrying the volume `notes` names it.
pub(crate) const ROW: &str = "refs/agentfs/notes/v0/rows/patches";

/// A tree volume `notes` (no remote, so no patch remote) with `saves`
/// written on the root, and pusher `iac` (token `iac-token`, rights `offer`
/// and `barrier`).
pub(crate) struct Setup {
    pub(crate) v: Volume,
    pub(crate) heads: Vec<String>,
    dir: tempfile::TempDir,
}

impl Setup {
    pub(crate) fn new(saves: &[(&str, &str)]) -> Self {
        let v = Volume::new();
        let heads = v.written(saves);
        let s = Self {
            v,
            heads,
            dir: tempfile::tempdir().unwrap(),
        };
        fs::create_dir_all(s.dir.path().join("home")).unwrap();
        s.pusher("iac", &["offer", "barrier"]);
        s
    }

    pub(crate) fn state(&self) -> PathBuf {
        self.v.dir.path().join("state")
    }

    /// A path in the test's own directory, outside the volume.
    pub(crate) fn dir_for(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// Adds pusher `name` with `rights` and token `<name>-token` to the
    /// operator settings.
    pub(crate) fn pusher(&self, name: &str, rights: &[&str]) {
        let token = self.dir.path().join(format!("{name}.token"));
        fs::write(&token, format!("{name}-token\n")).unwrap();
        let mut config = format!(
            "[agentfsPusher \"{name}\"]\n\ttokenFile = {}\n",
            token.display()
        );
        for right in rights {
            config.push_str(&format!("\tright = {right}\n"));
        }
        let path = self.state().join("config");
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        file.write_all(config.as_bytes()).unwrap();
    }

    fn hermetic(&self, cmd: &mut Command) {
        let home = self.dir.path().join("home");
        cmd.env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "producer")
            .env("GIT_AUTHOR_EMAIL", "producer@example.invalid")
            .env("GIT_COMMITTER_NAME", "producer")
            .env("GIT_COMMITTER_EMAIL", "producer@example.invalid")
            .env("GIT_TERMINAL_PROMPT", "0");
    }

    /// `agentfs patch submit --volume notes --remote <url> <args>` run in
    /// the producer repository `producer`.
    pub(crate) fn submit(&self, producer: &Path, url: &str, args: &[&str]) -> Output {
        let mut cmd = self.v.command();
        self.hermetic(&mut cmd);
        cmd.current_dir(producer)
            .args(["patch", "submit", "--volume", "notes", "--remote", url])
            .args(args)
            .output()
            .unwrap()
    }

    /// A file `name` in the test's directory holding `content`, for
    /// `--put`.
    pub(crate) fn file(&self, name: &str, content: &str) -> PathBuf {
        let path = self.dir.path().join(name);
        fs::write(&path, content).unwrap();
        path
    }

    /// `agentfs` on the volume.
    pub(crate) fn agentfs(&self, args: &[&str]) -> Output {
        let mut cmd = self.v.command();
        self.hermetic(&mut cmd);
        cmd.args(args).output().unwrap()
    }

    /// Starts `serve-git` on a free port and waits for its address.
    pub(crate) fn serve(&self) -> Served {
        let mut cmd = self.v.command();
        self.hermetic(&mut cmd);
        let mut child = cmd
            .args(["serve-git", "--listen", "127.0.0.1:0"])
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let address = line
            .trim()
            .strip_prefix("serve-git: listening on http://")
            .and_then(|a| a.strip_suffix('/'))
            .unwrap_or_else(|| {
                let _ = child.kill();
                panic!("serve-git did not start: {line:?}")
            })
            .to_owned();
        Served { child, address }
    }

    /// A producer repository holding the root's head fetched from `url` as
    /// `refs/heads/base`, checked out.
    pub(crate) fn producer(&self, name: &str, url: &str) -> PathBuf {
        let dir = self.dir.path().join(name);
        self.git_ok(
            self.dir.path(),
            &["init", "--quiet", &dir.display().to_string()],
        );
        self.git_ok(
            &dir,
            &["fetch", "--quiet", url, &format!("{ROOT}:refs/heads/base")],
        );
        self.git_ok(&dir, &["checkout", "--quiet", "base"]);
        dir
    }

    pub(crate) fn git(&self, dir: &Path, args: &[&str]) -> Output {
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(dir).args(args);
        self.hermetic(&mut cmd);
        cmd.output().unwrap()
    }

    pub(crate) fn git_ok(&self, dir: &Path, args: &[&str]) -> String {
        let out = self.git(dir, args);
        assert!(
            out.status.success(),
            "git {args:?}: {}{}",
            text(&out.stdout),
            text(&out.stderr)
        );
        text(&out.stdout).trim().to_owned()
    }

    /// The layout path of the top-level file `name` in `producer`'s
    /// checkout (`files/<fan-out>/<name>`, docs/trees.md).
    pub(crate) fn layout_path(&self, producer: &Path, name: &str) -> String {
        self.git_ok(producer, &["ls-files", "files"])
            .lines()
            .find(|path| path.rsplit('/').next() == Some(name))
            .unwrap_or_else(|| panic!("no file {name} in the layout"))
            .to_owned()
    }

    /// Writes `content` at the layout path of the existing file `name` and
    /// commits it with `message`: a patch built by hand, in the layout.
    pub(crate) fn commit(
        &self,
        producer: &Path,
        name: &str,
        content: &str,
        message: &str,
    ) -> String {
        let path = self.layout_path(producer, name);
        fs::write(producer.join(&path), content).unwrap();
        self.git_ok(producer, &["commit", "--quiet", "-am", message]);
        self.git_ok(producer, &["rev-parse", "HEAD"])
    }

    /// `git` in one of the state area's repositories.
    pub(crate) fn in_repo(&self, repo: &str, args: &[&str]) -> Output {
        self.git(&self.state().join(repo), args)
    }

    /// The inbox's refs and the commits they name.
    pub(crate) fn inbox_refs(&self) -> String {
        text(
            &self
                .in_repo(
                    "inbox.git",
                    &["for-each-ref", "--format=%(refname) %(objectname)"],
                )
                .stdout,
        )
    }

    /// Whether `repo` in the state area can read object `oid`.
    pub(crate) fn has(&self, repo: &str, oid: &str) -> bool {
        self.in_repo(repo, &["cat-file", "-e", oid])
            .status
            .success()
    }
}

/// A running `serve-git`, stopped when dropped.
pub(crate) struct Served {
    child: Child,
    pub(crate) address: String,
}

impl Served {
    pub(crate) fn url(&self, user: &str) -> String {
        format!("http://{user}:{user}-token@{}/", self.address)
    }

    /// One HTTP/1.1 request; the status code and body.
    pub(crate) fn http(
        &self,
        method: &str,
        path: &str,
        authorization: Option<&str>,
    ) -> (u16, String) {
        let mut stream = TcpStream::connect(&self.address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(60)))
            .unwrap();
        let auth = authorization
            .map(|a| format!("Authorization: {a}\r\n"))
            .unwrap_or_default();
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: {}\r\n{auth}Content-Length: 0\r\nConnection: \
             close\r\n\r\n",
            self.address
        )
        .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        let status = response
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| panic!("{response:?}"));
        let body = response
            .split_once("\r\n\r\n")
            .map(|(_, b)| b.to_owned())
            .unwrap_or_default();
        (status, body)
    }
}

impl Served {
    /// Stops it with SIGTERM and waits for its exit: requests in progress
    /// finish first, each scratch repository removed with its request.
    pub(crate) fn stop(mut self) {
        // SAFETY: kill with the child's pid and a signal number.
        let sent = unsafe { libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM) };
        assert_eq!(sent, 0);
        let status = self.child.wait().unwrap();
        assert!(status.success(), "{status:?}");
    }
}

impl Drop for Served {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// HTTP Basic credentials, base64 by hand: the test crate has no base64
/// dependency.
pub(crate) fn basic(user: &str, token: &str) -> String {
    use std::fmt::Write as _;
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let input = format!("{user}:{token}").into_bytes();
    let mut out = String::from("Basic ");
    for chunk in input.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                let _ = out.write_char(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// A `patch submit` against the server with no `--on`, as against any
/// remote, and a hand-built commit in the volume's layout pushed with plain
/// git, are both admitted into the inbox and both land at the next mount's
/// boot, the agent's later edit kept. The submit built on the root's head
/// the fetch listed; the hand-built tip's objects are new to the volume:
/// the hook read them from the push's quarantine.
#[test]
fn patch_submit_and_a_plain_push_both_land_at_the_next_mount() {
    if !have_git() {
        return;
    }
    let s = Setup::new(&[("a", A0), ("a", AGENT)]);
    let served = s.serve();
    let url = served.url("iac");
    let p = s.producer("producer", &url);

    let put = s.file("b.txt", "b\n");
    let out = s.submit(&p, &url, &["--put", &format!("b={}", put.display())]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout).trim(), "queued 0000000001");
    let queued = s.inbox_refs();
    let tip = queued
        .lines()
        .find_map(|l| l.strip_prefix(&format!("{} ", inbox(1))))
        .unwrap_or_else(|| panic!("no patch 1: {queued}"));
    let parent = s.git_ok(&p, &["rev-parse", &format!("{tip}^")]);
    assert_eq!(parent, s.heads[1], "built on the root's head");

    // Built on the head before the agent's edit, as a producer that read
    // the volume then would build it.
    s.git_ok(&p, &["reset", "--quiet", "--hard", &s.heads[0]]);
    let tip = s.commit(&p, "a", PRODUCER, "Raise line 2");
    assert!(!s.has("history.git", &tip) && !s.has("inbox.git", &tip));
    s.git_ok(
        &p,
        &["push", "--quiet", &url, &format!("{tip}:{}", inbox(2))],
    );
    assert!(s.inbox_refs().contains(&format!("{} {tip}", inbox(2))));
    drop(served);

    let mut mount = s.v.command();
    s.hermetic(&mut mount);
    let out = mount
        .arg("mount")
        .arg(s.dir_for("mnt"))
        .args(["--", "true"])
        .env("AGENTFS_REPLICA", "test-0")
        .output()
        .unwrap();
    let err = text(&out.stderr);
    assert!(err.contains("patch 0000000001 landed at"), "{err}");
    assert!(err.contains("patch 0000000002 landed at"), "{err}");
    assert_eq!(s.v.at_head("a").as_deref(), Some(MERGED));
    assert_eq!(s.v.at_head("b").as_deref(), Some("b\n"));
}

/// `patch submit --replace N` and `--skip N` find a queued patch in what
/// the server lists, as on any remote: patch 1 replaced lands as replaced,
/// and patch 2 skipped changes nothing.
#[test]
fn patch_submit_replaces_and_skips_a_queued_patch() {
    if !have_git() {
        return;
    }
    let s = Setup::new(&[("a", A0)]);
    let served = s.serve();
    let url = served.url("iac");
    let p = s.producer("producer", &url);
    let first = s.file("first.txt", "first\n");
    let second = s.file("second.txt", "second\n");
    for (put, queued) in [
        (&first, "queued 0000000001"),
        (&second, "queued 0000000002"),
    ] {
        let out = s.submit(&p, &url, &["--put", &format!("b={}", put.display())]);
        assert!(out.status.success(), "{}", text(&out.stderr));
        assert_eq!(text(&out.stdout).trim(), queued);
    }
    let before = s.inbox_refs();

    let replacement = s.file("replacement.txt", "replaced\n");
    let out = s.submit(
        &p,
        &url,
        &[
            "--replace",
            "1",
            "--put",
            &format!("b={}", replacement.display()),
        ],
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout).trim(), "queued 0000000001");
    let out = s.submit(&p, &url, &["--skip", "2"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout).trim(), "queued 0000000002");
    let after = s.inbox_refs();
    assert_eq!(after.lines().count(), 2, "{after}");
    assert!(
        after.lines().all(|l| !before.contains(l)),
        "both moved: {before} -> {after}"
    );
    drop(served);

    let out = s.agentfs(&["patch", "apply"]);
    let stdout = text(&out.stdout);
    assert!(out.status.success(), "{stdout}{}", text(&out.stderr));
    assert!(stdout.contains("patch 0000000001 landed at"), "{stdout}");
    assert!(stdout.contains("patch 0000000002 skipped"), "{stdout}");
    assert_eq!(s.v.at_head("b").as_deref(), Some("replaced\n"));
}

/// A push by a pusher without `offer` is refused whole: none of its refs
/// is kept, nor its objects; a wrong token is a 401 and git's own fetch
/// with it fails.
#[test]
fn a_pusher_without_offer_is_refused_whole() {
    if !have_git() {
        return;
    }
    let s = Setup::new(&[("a", A0)]);
    s.pusher("ops", &["barrier"]);
    let served = s.serve();
    let p = s.producer("producer", &served.url("iac"));
    let one = s.commit(&p, "a", PRODUCER, "one");
    let two = s.commit(&p, "a", A0, "two");
    let out = s.git(
        &p,
        &[
            "push",
            &served.url("ops"),
            &format!("{one}:{}", inbox(1)),
            &format!("{two}:{}", inbox(2)),
        ],
    );
    assert!(!out.status.success());
    let err = text(&out.stderr);
    assert!(
        err.contains("ops may not offer patch 0000000001 (the `offer` right is needed)"),
        "{err}"
    );
    assert_eq!(s.inbox_refs(), "");
    assert!(!s.has("inbox.git", &one) && !s.has("inbox.git", &two));

    let (status, _) = served.http(
        "GET",
        "/info/refs?service=git-upload-pack",
        Some(&basic("iac", "wrong")),
    );
    assert_eq!(status, 401);
    let (status, _) = served.http("GET", "/info/refs?service=git-upload-pack", None);
    assert_eq!(status, 401);
    let out = s.git(
        &p,
        &[
            "ls-remote",
            &format!("http://iac:wrong@{}/", served.address),
        ],
    );
    assert!(!out.status.success());
}

/// A merge commit is no patch: the hook refuses it with the queue's
/// reason, and nothing is kept.
#[test]
fn a_merge_commit_tip_is_refused() {
    if !have_git() {
        return;
    }
    let s = Setup::new(&[("a", A0)]);
    let served = s.serve();
    let url = served.url("iac");
    let p = s.producer("producer", &url);
    let side = s.commit(&p, "a", PRODUCER, "side");
    s.git_ok(&p, &["checkout", "--quiet", "-b", "other", &s.heads[0]]);
    let path = s.layout_path(&p, "a");
    fs::write(p.join(&path), "a1\na2\na3\nP4\n").unwrap();
    s.git_ok(&p, &["commit", "--quiet", "-am", "other"]);
    s.git_ok(&p, &["merge", "--quiet", "--no-edit", "-s", "ours", &side]);
    let merge = s.git_ok(&p, &["rev-parse", "HEAD"]);
    let out = s.git(&p, &["push", &url, &format!("{merge}:{}", inbox(1))]);
    assert!(!out.status.success());
    let err = text(&out.stderr);
    assert!(
        err.contains("patch 0000000001: merge_commit: a patch has one parent"),
        "{err}"
    );
    assert_eq!(s.inbox_refs(), "");
    assert!(!s.has("inbox.git", &merge));
}

/// serve-git is the patch source: a patch remote (here the only remote,
/// so the default) refuses it before it listens, naming the key; a state
/// area that holds no tree volume is refused too.
#[test]
fn a_patch_remote_and_a_recording_area_are_refused() {
    let s = Setup::new(&[("a", A0)]);
    let mut config = fs::OpenOptions::new()
        .append(true)
        .open(s.state().join("config"))
        .unwrap();
    config
        .write_all(b"[remote \"origin\"]\n\turl = file:///nowhere.git\n")
        .unwrap();
    drop(config);
    let out = s.agentfs(&["serve-git", "--listen", "127.0.0.1:0"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("set agentfs.patchRemote = none"),
        "{}",
        text(&out.stderr)
    );
    assert!(text(&out.stdout).is_empty());

    let other = tempfile::tempdir().unwrap();
    fs::write(other.path().join("journal"), b"").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_agentfs"))
        .arg("--state")
        .arg(other.path())
        .args(["serve-git", "--listen", "127.0.0.1:0"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("upgrading-the-sidecar.md"),
        "{}",
        text(&out.stderr)
    );
}

/// A fetch lists the root, the Patches row and every patch in the inbox,
/// landed or queued, under the volume's prefix and at the commits the
/// volume holds, never forks, queues or rows of other domains. Listing is
/// read only: a pusher without `offer` sees the inbox and still cannot push
/// to it. A push's advertisement is the inbox's.
#[test]
fn a_fetch_shows_the_root_the_row_and_the_inbox() {
    if !have_git() {
        return;
    }
    let s = Setup::new(&[("a", A0)]);
    s.pusher("ops", &["barrier"]);
    let served = s.serve();
    let url = served.url("iac");
    let p = s.producer("producer", &url);
    let one = s.commit(&p, "a", PRODUCER, "one");
    s.git_ok(
        &p,
        &["push", "--quiet", &url, &format!("{one}:{}", inbox(1))],
    );
    let out = s.agentfs(&["patch", "apply"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let two = s.commit(&p, "a", A0, "two");
    s.git_ok(
        &p,
        &["push", "--quiet", &url, &format!("{two}:{}", inbox(2))],
    );

    let held = |repo: &str, name: &str| text(&s.in_repo(repo, &["rev-parse", name]).stdout);
    let expected: BTreeSet<String> = [
        format!("{} {ROOT}", held("history.git", "refs/heads/root").trim()),
        format!(
            "{} {ROW}",
            held("history.git", "refs/agentfs/patches").trim()
        ),
        format!("{one} {}", inbox(1)),
        format!("{two} {}", inbox(2)),
    ]
    .into();
    for user in ["iac", "ops"] {
        let listed: BTreeSet<String> = s
            .git_ok(&p, &["ls-remote", &served.url(user)])
            .lines()
            .map(|l| l.replace('\t', " "))
            .collect();
        assert_eq!(listed, expected, "{user}");
    }
    let all = text(&s.in_repo("history.git", &["for-each-ref"]).stdout);
    assert!(all.lines().count() > 2, "{all}");

    let three = s.commit(&p, "a", PRODUCER, "three");
    let out = s.git(
        &p,
        &["push", &served.url("ops"), &format!("{three}:{}", inbox(3))],
    );
    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("ops may not offer patch 0000000003"),
        "{}",
        text(&out.stderr)
    );
    assert!(!s.inbox_refs().contains(&inbox(3)));

    let (status, body) = served.http(
        "GET",
        "/info/refs?service=git-receive-pack",
        Some(&basic("iac", "iac-token")),
    );
    assert_eq!(status, 200);
    assert!(body.contains(&inbox(1)), "{body}");
    assert!(!body.contains(ROOT), "{body}");
}

/// Each fetch is served from a scratch repository made new for it and
/// removed when it ends, over git's protocol v2 and v0 alike: a leftover a
/// killed process left (a repository listing a patch 99 the inbox never
/// held) is swept at the start and never listed; once the server stops,
/// `serve-git/` holds no scratch entry. A fetch whose refs cannot be read
/// answers 500 and leaves none either.
#[test]
fn each_fetch_has_a_new_scratch_repository_removed_after_it() {
    if !have_git() {
        return;
    }
    let s = Setup::new(&[("a", A0)]);
    let dead = Command::new("true").spawn().unwrap();
    let pid = dead.id();
    let _ = dead.wait_with_output();
    let scratch_dir = s.state().join("serve-git");
    for name in [format!("fetch-{pid}-left"), format!("admit-{pid}-left")] {
        let left = scratch_dir.join(&name);
        s.git_ok(
            s.v.dir.path(),
            &["init", "--quiet", "--bare", &left.display().to_string()],
        );
        fs::write(
            left.join("objects/info/alternates"),
            format!("{}\n", s.state().join("history.git/objects").display()),
        )
        .unwrap();
        s.git_ok(&left, &["update-ref", &inbox(99), &s.heads[0]]);
    }
    let served = s.serve();
    let url = served.url("iac");
    let p = s.producer("producer", &url);
    for version in ["2", "0"] {
        let listed = s.git_ok(
            &p,
            &[
                "-c",
                &format!("protocol.version={version}"),
                "ls-remote",
                &url,
            ],
        );
        assert!(listed.contains(ROOT), "v{version}: {listed}");
        assert!(!listed.contains(&inbox(99)), "v{version}: {listed}");
        s.git_ok(
            &p,
            &[
                "-c",
                &format!("protocol.version={version}"),
                "fetch",
                "--quiet",
                &url,
                ROOT,
            ],
        );
    }
    let one = s.commit(&p, "a", PRODUCER, "one");
    s.git_ok(
        &p,
        &["push", "--quiet", &url, &format!("{one}:{}", inbox(1))],
    );
    // The inbox unreadable: the fetch answers 500, and its scratch goes.
    let inbox_git = s.state().join("inbox.git");
    let kept = s.dir_for("inbox.git.kept");
    fs::rename(&inbox_git, &kept).unwrap();
    fs::write(&inbox_git, "not a repository\n").unwrap();
    let (status, body) = served.http(
        "GET",
        "/info/refs?service=git-upload-pack",
        Some(&basic("iac", "iac-token")),
    );
    assert_eq!(status, 500, "{body}");
    assert!(
        body.contains("the volume's refs could not be read"),
        "{body}"
    );
    fs::remove_file(&inbox_git).unwrap();
    fs::rename(&kept, &inbox_git).unwrap();
    served.stop();
    let left: Vec<String> = fs::read_dir(&scratch_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name != "hooks" && name != "sweep.lock")
        .collect();
    assert!(left.is_empty(), "{left:?}");
}
