//! A staged volume's mirrors through the service, on real state areas and
//! real bare remotes, a local path and smart HTTP (`git http-backend`
//! behind `tiny_http`), every assertion read with the `git` program
//! (docs/remotes.md).

#[path = "support/git_http.rs"]
mod git_http;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use agentfs_contracts::TreeId;
use agentfs_contracts::caps::{LaunchCap, LaunchScope, Minter};
use agentfs_contracts::clients::{Access, FileOwner, SessionId};
use agentfs_contracts::meta::{Attrs, Perm};
use agentfs_contracts::name::{ClientLabel, ForkKey, LauncherId, VolumeName};
use agentfs_contracts::pod::PodContext;
use agentfs_contracts::replication::{MAJOR, Outcome, PushFailureKind, RetrySchedule};
use agentfs_contracts::trees::{ForkSettings, Landing};
use agentfs_contracts::volume::{StartPoint, VolumeId, VolumeSpec};
use agentfs_engine::operator_settings::OperatorSettings;
use agentfs_engine::session::TreeSession;
use agentfs_engine::tree_actor::Recording;
use agentfs_service::{Domains, Launcher, MirrorStatus, TakeEvent, Unstaged, init};
use git_http::GitHttp;

const SETTLE: Duration = Duration::from_secs(20);

#[expect(
    clippy::disallowed_methods,
    reason = "a test is its own composition root"
)]
fn launcher() -> Launcher {
    let minter = Minter::new();
    let cap = LaunchCap::mint(
        &minter,
        LauncherId::parse("cli").unwrap(),
        LaunchScope::Root,
    );
    Launcher::new(minter, cap, PodContext::default())
}

/// `git` in `dir`'s repository (`GIT_DIR`), its output trimmed.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .env("GIT_DIR", dir)
        .env("GIT_AUTHOR_NAME", "outside")
        .env("GIT_AUTHOR_EMAIL", "outside@example.invalid")
        .env("GIT_COMMITTER_NAME", "outside")
        .env("GIT_COMMITTER_EMAIL", "outside@example.invalid")
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// A bare repository at `path`.
fn bare(path: &Path) -> PathBuf {
    let out = Command::new("git")
        .args(["init", "--quiet", "--bare"])
        .arg(path)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    path.to_path_buf()
}

/// Every ref of `repo` and its value.
fn refs(repo: &Path) -> BTreeMap<String, String> {
    git(repo, &["for-each-ref", "--format=%(refname) %(objectname)"])
        .lines()
        .filter_map(|line| line.split_once(' '))
        .map(|(name, oid)| (name.to_owned(), oid.to_owned()))
        .collect()
}

/// A commit in `repo` that no volume made: no trailers, no parent.
fn outside_commit(repo: &Path, message: &str) -> String {
    let tree = git(repo, &["mktree"]);
    git(repo, &["commit-tree", &tree, "-m", message])
}

/// `volume`'s prefix ref `path`.
fn prefixed(volume: &str, path: &str) -> String {
    format!("refs/agentfs/{volume}/v{MAJOR}/{path}")
}

/// `volume`'s notes ref `path`.
fn notes(volume: &str, path: &str) -> String {
    format!("refs/notes/agentfs/{volume}/v{MAJOR}/{path}")
}

/// `[remote "origin"]` at `url`, published as `branch` where given.
fn origin(url: &str, branch: Option<&str>) -> String {
    let mut text = format!("[remote \"origin\"]\n\turl = {url}\n");
    if let Some(branch) = branch {
        text.push_str(&format!("\tagentfsRootBranch = {branch}\n"));
    }
    text
}

/// One volume's state area and the include its operator settings name.
struct Volume {
    name: String,
    state: PathBuf,
    include: PathBuf,
    id: VolumeId,
}

impl Volume {
    /// A new volume `name` under `root`, its operator settings `settings`.
    fn create(root: &Path, dir: &str, name: &str, settings: &str) -> Self {
        let state = root.join(dir);
        let include = root.join(format!("{dir}.conf"));
        std::fs::write(&include, settings).unwrap();
        let spec = VolumeSpec {
            id: None,
            name: VolumeName::parse(name).unwrap(),
            start: StartPoint::Empty,
            root_owner: None,
        };
        let ensured = init(&state, spec, &launcher(), std::slice::from_ref(&include)).unwrap();
        Self {
            name: name.to_owned(),
            state,
            include,
            id: ensured.id,
        }
    }

    fn settings(&self, text: &str) {
        std::fs::write(&self.include, text).unwrap();
    }

    /// Staged, its take worker's landings and failed takes heard on
    /// [`Staged::took`].
    fn stage(&self, retry: RetrySchedule) -> Staged {
        let settings = OperatorSettings::read(&self.state).unwrap();
        let mut domains =
            Domains::stage(&self.state, launcher().with_retry(retry), &settings).unwrap();
        let (heard, took) = mpsc::channel();
        let heard = Mutex::new(heard);
        domains.observe_takes(Arc::new(move |event: TakeEvent<'_>| {
            if matches!(event, TakeEvent::Landed | TakeEvent::Failed) {
                let _ = heard.lock().unwrap().send(());
            }
        }));
        Staged {
            domains,
            sessions: BTreeMap::new(),
            took,
        }
    }

    fn store(&self) -> PathBuf {
        self.state.join("history.git")
    }
}

/// A staged volume, with one bound client per tree it wrote.
struct Staged {
    domains: Domains,
    sessions: BTreeMap<TreeId, (SessionId, agentfs_contracts::clients::ClientId)>,
    /// One message per landing or failed take of the volume's take worker.
    took: mpsc::Receiver<()>,
}

const FILE: Attrs = Attrs {
    perm: Perm::from_mode(0o644),
    owner: FileOwner {
        uid: 1000,
        gid: 1000,
    },
};

impl Staged {
    /// `name` written whole as `bytes` in `tree` and closed: one save.
    fn save_in(&mut self, tree: TreeId, name: &str, bytes: &[u8]) {
        let (session, handle) = self.open_in(tree, name, bytes);
        session.close(handle).unwrap();
    }

    /// `name` written whole as `bytes` in `tree`, left open: its session and
    /// handle, which the caller closes.
    fn open_in(&mut self, tree: TreeId, name: &str, bytes: &[u8]) -> (TreeSession, u64) {
        let (session, _) = *self.sessions.entry(tree).or_insert_with(|| {
            let binding = self
                .domains
                .bind(
                    tree,
                    ClientLabel::parse("docs").unwrap(),
                    Access::ReadWrite,
                    PodContext::default(),
                )
                .unwrap();
            (binding.session, binding.client)
        });
        let session = self.domains.sessions().session(session).unwrap();
        let handle = {
            let mut guard = session.lock().unwrap();
            let handle = guard.write_open(name, Some(FILE)).unwrap();
            guard.write(handle, 0, bytes, false).unwrap();
            handle
        };
        (session, handle)
    }

    fn recording(&self) -> Arc<Recording> {
        self.domains.sessions().recording().clone()
    }

    /// Waits on the take worker's events, the domains settled at each as the
    /// binary settles them, until `done` holds of history as built. The
    /// bound only fails a test whose worker never takes: nothing waits on it.
    fn until_taken(&mut self, done: impl Fn(&Recording) -> bool) {
        let recording = self.recording();
        loop {
            recording.settle().unwrap();
            if done(&recording) {
                return;
            }
            self.took
                .recv_timeout(SETTLE)
                .expect("the take worker took nothing more");
            self.domains.settle();
        }
    }

    fn save(&mut self, name: &str, bytes: &[u8]) {
        self.save_in(TreeId::Root, name, bytes);
    }

    /// The root's head and the volume row's tip, as built.
    fn built(&self) -> (String, String) {
        let recording = self.domains.sessions().recording();
        recording.settle().unwrap();
        let snapshot = recording.history().snapshot();
        let row = snapshot
            .refs()
            .into_iter()
            .find(|(name, _)| name == "refs/agentfs/volume")
            .map(|(_, oid)| oid.to_string())
            .unwrap_or_default();
        (snapshot.head(TreeId::Root).unwrap().to_string(), row)
    }

    fn head(&self) -> String {
        self.built().0
    }

    fn settle(&self) -> Vec<MirrorStatus> {
        self.domains.settle_mirrors(SETTLE)
    }

    fn outcome(&self) -> Outcome {
        let statuses = self.settle();
        assert_eq!(statuses.len(), 1, "{statuses:?}");
        statuses[0].last.clone().expect("an attempt").outcome
    }

    /// Unstages and drains; the release's row is appended.
    fn unstage(&mut self) {
        let clients: Vec<_> = self
            .sessions
            .values()
            .map(|(_, client)| client.clone())
            .collect();
        assert_eq!(self.domains.unstage(&clients), Unstaged::Draining);
        assert!(self.domains.released());
    }
}

/// `git show <rev>:files/<aa>/<bb>/<name>` in `repo`.
fn file_at(repo: &Path, rev: &str, name: &str) -> String {
    let hash = {
        let mut child = Command::new("git")
            .args(["hash-object", "--stdin"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        std::io::Write::write_all(&mut child.stdin.take().unwrap(), name.as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    git(
        repo,
        &[
            "show",
            &format!("{rev}:files/{}/{}/{name}", &hash[..2], &hash[2..4]),
        ],
    )
}

const QUICK: RetrySchedule = RetrySchedule {
    base: Duration::from_millis(50),
    cap: Duration::from_millis(200),
};

fn clean() -> Outcome {
    Outcome::Pushed {
        root_held: true,
        diverged: vec![],
        refused: vec![],
    }
}

/// This test run again in a child process, its stderr captured: `None` in
/// the child, which runs the scenario. The child must run exactly that one
/// test: a name that runs nothing (a rename, a typo) fails.
fn in_child(name: &str) -> Option<String> {
    const CHILD: &str = "AGENTFS_MIRRORS_CHILD";
    if std::env::var(CHILD).as_deref() == Ok(name) {
        return None;
    }
    let out = Command::new(std::env::current_exe().unwrap())
        .args([name, "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD, name)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "{stderr}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("test result: ok. 1 passed;"),
        "the child ran no test named {name}:\n{stdout}"
    );
    Some(stderr)
}

/// A child run under a name no test has fails, instead of passing having
/// run nothing.
#[test]
#[should_panic(expected = "the child ran no test named")]
fn a_child_run_of_no_test_fails() {
    in_child("no_test_has_this_name");
}

fn two_volumes_share_one_remote(remote: &Path, url: &str) {
    let root = remote.parent().unwrap();
    let a = Volume::create(root, "a", "vol-a", &origin(url, Some("main")));
    let b = Volume::create(root, "b", "vol-b", &origin(url, None));
    let mut a_staged = a.stage(QUICK);
    let mut b_staged = b.stage(QUICK);
    a_staged.save("a.txt", b"from a\n");
    b_staged.save("b.txt", b"from b\n");
    assert_eq!(a_staged.outcome(), clean());
    assert_eq!(b_staged.outcome(), clean());
    let on_remote = refs(remote);
    let a_head = a_staged.head();
    assert_eq!(on_remote[&prefixed("vol-a", "root")], a_head);
    assert_eq!(on_remote["refs/heads/main"], a_head);
    assert_eq!(on_remote[&prefixed("vol-b", "root")], b_staged.head());
    let heads: Vec<&String> = on_remote
        .keys()
        .filter(|n| n.starts_with("refs/heads/"))
        .collect();
    assert_eq!(heads, ["refs/heads/main"]);
    for volume in ["vol-a", "vol-b"] {
        for row in ["rows/volume", "rows/clients/root"] {
            assert!(
                on_remote.contains_key(&prefixed(volume, row)),
                "{volume} {row}: {on_remote:?}"
            );
        }
    }
    // Pushed as recorded: the files and the line maps.
    let a_root = prefixed("vol-a", "root");
    assert_eq!(file_at(remote, &a_root, "a.txt"), "from a");
    let top = git(remote, &["ls-tree", "--name-only", &a_root]);
    assert!(top.lines().any(|l| l == "lines"), "{top}");
    assert!(top.lines().any(|l| l == "names"), "{top}");
    assert_eq!(a_staged.domains.mirrors()[0].remote.as_str(), "origin");
}

#[test]
fn two_volumes_share_one_remote_on_a_local_path() {
    let dir = tempfile::tempdir().unwrap();
    let remote = bare(&dir.path().join("remote.git"));
    two_volumes_share_one_remote(&remote, remote.to_str().unwrap());
}

#[test]
fn two_volumes_share_one_remote_over_smart_http() {
    let dir = tempfile::tempdir().unwrap();
    let served = bare(&dir.path().join("served").join("remote.git"));
    let server = GitHttp::serve(&dir.path().join("served"));
    // The volumes live beside the served directory.
    let remote_dir = dir.path().join("vols");
    std::fs::create_dir_all(&remote_dir).unwrap();
    let a = Volume::create(
        &remote_dir,
        "a",
        "vol-a",
        &origin(&server.url("remote.git"), Some("main")),
    );
    let b = Volume::create(
        &remote_dir,
        "b",
        "vol-b",
        &origin(&server.url("remote.git"), None),
    );
    let mut a_staged = a.stage(QUICK);
    let mut b_staged = b.stage(QUICK);
    a_staged.save("a.txt", b"from a\n");
    b_staged.save("b.txt", b"from b\n");
    assert_eq!(a_staged.outcome(), clean());
    assert_eq!(b_staged.outcome(), clean());
    let on_remote = refs(&served);
    assert_eq!(on_remote[&prefixed("vol-a", "root")], a_staged.head());
    assert_eq!(on_remote["refs/heads/main"], a_staged.head());
    assert_eq!(on_remote[&prefixed("vol-b", "root")], b_staged.head());
    assert!(on_remote.contains_key(&prefixed("vol-b", "rows/clients/root")));
    assert_eq!(
        file_at(&served, &prefixed("vol-b", "root"), "b.txt"),
        "from b"
    );
    assert!(server.push_connections() >= 2);
}

fn held_by_its_first_volume(remote: &Path, url: &str) {
    let root = remote.parent().unwrap();
    let first = Volume::create(root, "first", "vol-a", &origin(url, None));
    let mut staged = first.stage(QUICK);
    staged.save("a.txt", b"first\n");
    assert_eq!(staged.outcome(), clean());
    drop(staged);
    let before = refs(remote);
    // Another state area, the same name: a new id.
    let again = Volume::create(root, "again", "vol-a", &origin(url, None));
    assert_ne!(again.id, first.id);
    eprintln!("first volume: {}", first.id.0);
    let mut staged = again.stage(QUICK);
    staged.save("b.txt", b"again\n");
    assert_eq!(staged.outcome(), Outcome::HeldBy { holder: first.id });
    assert_eq!(refs(remote), before, "nothing was sent");
    // An operator deletes the root, the rows stay: still held, nothing saved.
    git(remote, &["update-ref", "-d", &prefixed("vol-a", "root")]);
    let before = refs(remote);
    staged.save("c.txt", b"again\n");
    assert_eq!(staged.outcome(), Outcome::HeldBy { holder: first.id });
    assert_eq!(refs(remote), before);
    assert!(
        !before.keys().any(|name| name.contains("/diverged/")),
        "{before:?}"
    );
}

#[test]
fn a_reused_name_is_held_by_its_first_volume() {
    let Some(stderr) = in_child("a_reused_name_is_held_by_its_first_volume") else {
        let dir = tempfile::tempdir().unwrap();
        let remote = bare(&dir.path().join("remote.git"));
        held_by_its_first_volume(&remote, remote.to_str().unwrap());
        return;
    };
    let line = stderr
        .lines()
        .find(|line| line.starts_with("tree PushHeldBy: origin: "))
        .unwrap_or_else(|| panic!("no PushHeldBy line: {stderr}"));
    assert!(
        line.contains(&format!("refs/agentfs/vol-a/v{MAJOR}/root holds volume ")),
        "{line}"
    );
    assert!(
        line.ends_with("'s history; nothing is pushed there"),
        "{line}"
    );
    // The holder named is the first volume.
    let first = stderr
        .lines()
        .find_map(|line| line.strip_prefix("first volume: "))
        .unwrap();
    assert!(
        line.contains(&format!("holds volume {first}'s history")),
        "{line}"
    );
}

/// Over smart HTTP the owner is read by fetching the found commit alone.
#[test]
fn a_reused_name_is_held_over_smart_http() {
    let dir = tempfile::tempdir().unwrap();
    let served = bare(&dir.path().join("served").join("remote.git"));
    let server = GitHttp::serve(&dir.path().join("served"));
    let vols = dir.path().join("vols");
    std::fs::create_dir_all(&vols).unwrap();
    let url = server.url("remote.git");
    let first = Volume::create(&vols, "first", "vol-a", &origin(&url, None));
    let mut staged = first.stage(QUICK);
    staged.save("a.txt", b"first\n");
    assert_eq!(staged.outcome(), clean());
    drop(staged);
    let before = refs(&served);
    let again = Volume::create(&vols, "again", "vol-a", &origin(&url, None));
    let mut staged = again.stage(QUICK);
    staged.save("b.txt", b"again\n");
    assert_eq!(staged.outcome(), Outcome::HeldBy { holder: first.id });
    assert_eq!(refs(&served), before);
    assert!(
        !vols.join("again/replication/origin.git").exists(),
        "the fetch is removed"
    );
}

#[test]
fn a_rename_leaves_the_old_branch() {
    let dir = tempfile::tempdir().unwrap();
    let remote = bare(&dir.path().join("remote.git"));
    let url = remote.to_str().unwrap();
    let volume = Volume::create(dir.path(), "v", "vol-a", &origin(url, Some("main")));
    let mut staged = volume.stage(QUICK);
    staged.save("a.txt", b"1\n");
    assert_eq!(staged.outcome(), clean());
    let old = staged.head();
    drop(staged);
    volume.settings(&origin(url, Some("trunk")));
    let mut staged = volume.stage(QUICK);
    staged.save("a.txt", b"2\n");
    assert_eq!(staged.outcome(), clean());
    let on_remote = refs(&remote);
    assert_eq!(on_remote["refs/heads/trunk"], staged.head());
    assert_eq!(
        on_remote["refs/heads/main"], old,
        "the old branch is never deleted or moved"
    );
    staged.save("a.txt", b"3\n");
    assert_eq!(staged.outcome(), clean());
    assert_eq!(refs(&remote)["refs/heads/main"], old);
    assert_eq!(refs(&remote)["refs/heads/trunk"], staged.head());
    drop(staged);
    // Published under `main` again: it fast-forwards.
    volume.settings(&origin(url, Some("main")));
    let mut staged = volume.stage(QUICK);
    staged.save("a.txt", b"4\n");
    assert_eq!(staged.outcome(), clean());
    let on_remote = refs(&remote);
    assert_eq!(on_remote["refs/heads/main"], staged.head());
    assert_ne!(on_remote["refs/heads/trunk"], staged.head());
}

#[test]
fn a_moved_root_is_saved_not_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let remote = bare(&dir.path().join("remote.git"));
    let volume = Volume::create(
        dir.path(),
        "v",
        "vol-a",
        &origin(remote.to_str().unwrap(), None),
    );
    let mut staged = volume.stage(QUICK);
    staged.save("a.txt", b"1\n");
    assert_eq!(staged.outcome(), clean());
    let first = staged.head();
    let root = prefixed("vol-a", "root");
    // `git push --force` from elsewhere: an unrelated commit, no trailers.
    let outside = outside_commit(&remote, "someone else");
    git(&remote, &["update-ref", &root, &outside]);
    staged.save("a.txt", b"2\n");
    let save = prefixed("vol-a", &format!("diverged/root/{outside}"));
    match staged.outcome() {
        Outcome::Pushed {
            root_held: false,
            diverged,
            ..
        } => assert_eq!(diverged[0].saved_as.as_ref().unwrap().as_str(), save),
        other => panic!("{other:?}"),
    }
    assert_eq!(refs(&remote)[&root], outside, "left as it is");
    assert_eq!(refs(&remote)[&save], staged.head());
    // The attempt after moves the save forward.
    staged.save("a.txt", b"3\n");
    staged.settle();
    assert_eq!(refs(&remote)[&save], staged.head());
    assert_eq!(refs(&remote)[&root], outside);
    // The operator restores the root to an ancestor: held again.
    git(&remote, &["update-ref", &root, &first]);
    staged.save("a.txt", b"4\n");
    assert_eq!(staged.outcome(), clean());
    assert_eq!(refs(&remote)[&root], staged.head());
    // A row moved the same way is saved apart from the root's.
    let row = prefixed("vol-a", "rows/clients/root");
    let other = outside_commit(&remote, "a row from elsewhere");
    git(&remote, &["update-ref", &row, &other]);
    staged.save("a.txt", b"5\n");
    staged.settle();
    let on_remote = refs(&remote);
    let row_save = prefixed("vol-a", &format!("diverged/rows/clients/root/{other}"));
    assert_eq!(on_remote[&row], other);
    assert!(on_remote.contains_key(&row_save), "{on_remote:?}");
    assert_eq!(on_remote[&root], staged.head());
    // The volume row moved: another start holds the line, and the whole
    // attempt goes to saves named after its value; the root stays.
    let volume_row = prefixed("vol-a", "rows/volume");
    let line = outside_commit(&remote, "another start's row");
    git(&remote, &["update-ref", &volume_row, &line]);
    let held = staged.head();
    staged.save("a.txt", b"6\n");
    staged.settle();
    let on_remote = refs(&remote);
    assert_eq!(on_remote[&volume_row], line);
    assert_eq!(on_remote[&root], held, "nothing lands on the holder's line");
    assert_eq!(
        on_remote[&prefixed("vol-a", &format!("diverged/root/{line}"))],
        staged.head()
    );
    assert_eq!(
        on_remote[&prefixed("vol-a", &format!("diverged/rows/volume/{line}"))],
        staged.built().1
    );
}

#[test]
fn a_save_that_itself_diverged_is_left_and_the_rest_still_go() {
    let dir = tempfile::tempdir().unwrap();
    let remote = bare(&dir.path().join("remote.git"));
    let volume = Volume::create(
        dir.path(),
        "v",
        "vol-a",
        &origin(remote.to_str().unwrap(), Some("main")),
    );
    let mut staged = volume.stage(QUICK);
    staged.save("a.txt", b"1\n");
    assert_eq!(staged.outcome(), clean());
    let root = prefixed("vol-a", "root");
    let outside = outside_commit(&remote, "someone else");
    git(&remote, &["update-ref", &root, &outside]);
    staged.save("a.txt", b"2\n");
    staged.settle();
    let save = prefixed("vol-a", &format!("diverged/root/{outside}"));
    assert_eq!(refs(&remote)[&save], staged.head());
    // The save itself moved from elsewhere.
    let moved = outside_commit(&remote, "the save moved");
    git(&remote, &["update-ref", &save, &moved]);
    staged.save("a.txt", b"3\n");
    match staged.outcome() {
        Outcome::Pushed {
            root_held: false,
            diverged,
            refused,
        } => {
            assert_eq!(diverged.len(), 1, "{diverged:?}");
            assert_eq!(diverged[0].at.as_str(), root);
            assert_eq!(diverged[0].saved_as, None, "left as it is");
            assert!(refused.is_empty(), "{refused:?}");
        }
        other => panic!("{other:?}"),
    }
    let on_remote = refs(&remote);
    assert_eq!(on_remote[&root], outside);
    assert_eq!(on_remote[&save], moved);
    assert_eq!(on_remote["refs/heads/main"], staged.head());
    assert_eq!(
        on_remote[&prefixed("vol-a", "rows/volume")],
        staged.built().1
    );
}

#[test]
fn a_failed_read_of_the_built_values_is_retried_not_the_mirrors_end() {
    let dir = tempfile::tempdir().unwrap();
    let remote = bare(&dir.path().join("remote.git"));
    let volume = Volume::create(
        dir.path(),
        "v",
        "vol-a",
        &origin(remote.to_str().unwrap(), None),
    );
    let mut staged = volume.stage(QUICK);
    staged.save("a.txt", b"1\n");
    assert_eq!(staged.outcome(), clean());
    // A notes ref the store cannot read: every read of the built values
    // fails until it is repaired.
    let notes_ref = volume.store().join("refs/notes/agentfs-verify");
    std::fs::create_dir_all(notes_ref.parent().unwrap()).unwrap();
    std::fs::write(&notes_ref, "not a ref\n").unwrap();
    staged.save("a.txt", b"2\n");
    let statuses = staged.settle();
    let unread = statuses[0].unread.as_deref().expect("the read failed");
    assert!(unread.contains("the built values not read"), "{unread}");
    let root = prefixed("vol-a", "root");
    assert_ne!(refs(&remote)[&root], staged.head());
    std::fs::remove_file(&notes_ref).unwrap();
    // The next read, on the schedule, pushes what is built.
    // A settle ends at once while the failed read is still shown: once the
    // read succeeded, the next waits for the attempt.
    let deadline = Instant::now() + SETTLE;
    while staged.settle()[0].unread.is_some() {
        assert!(Instant::now() < deadline, "the read is never retried");
    }
    let statuses = staged.settle();
    assert_eq!(statuses[0].unread, None, "{statuses:?}");
    assert_eq!(statuses[0].last.as_ref().unwrap().outcome, clean());
    assert_eq!(refs(&remote)[&root], staged.head());
}

#[test]
fn a_diverged_published_branch_only_alarms() {
    let dir = tempfile::tempdir().unwrap();
    let remote = bare(&dir.path().join("remote.git"));
    let volume = Volume::create(
        dir.path(),
        "v",
        "vol-a",
        &origin(remote.to_str().unwrap(), Some("main")),
    );
    // Another writer's `main`, as an upgraded recording volume's old branch.
    let theirs = outside_commit(&remote, "a recording volume's history");
    git(&remote, &["update-ref", "refs/heads/main", &theirs]);
    let mut staged = volume.stage(QUICK);
    staged.save("a.txt", b"1\n");
    staged.settle();
    staged.save("a.txt", b"2\n");
    match staged.outcome() {
        Outcome::Pushed {
            root_held: true,
            diverged,
            ..
        } => {
            assert_eq!(diverged.len(), 1);
            assert_eq!(diverged[0].at.as_str(), "refs/heads/main");
            assert_eq!(diverged[0].saved_as, None);
        }
        other => panic!("{other:?}"),
    }
    let on_remote = refs(&remote);
    assert_eq!(on_remote["refs/heads/main"], theirs);
    assert_eq!(on_remote[&prefixed("vol-a", "root")], staged.head());
    assert!(
        !on_remote.keys().any(|name| name.contains("diverged")),
        "{on_remote:?}"
    );
}

/// The threads named `tree-mirror-*` in this process (15 bytes of a name
/// are kept).
fn mirror_threads() -> usize {
    std::fs::read_dir("/proc/self/task")
        .unwrap()
        .filter_map(|task| std::fs::read_to_string(task.unwrap().path().join("comm")).ok())
        .filter(|name| name.starts_with("tree-mirror"))
        .count()
}

#[test]
fn zero_remotes_is_a_volume() {
    let dir = tempfile::tempdir().unwrap();
    let volume = Volume::create(dir.path(), "v", "vol-a", "");
    let mut staged = volume.stage(QUICK);
    assert_eq!(mirror_threads(), 0);
    assert!(staged.domains.mirrors().is_empty());
    staged.save("a.txt", b"1\n");
    assert!(staged.settle().is_empty());
    // With no mirror, the settle still waits for the build: git reads the
    // save at once (docs/library/service.md).
    assert_eq!(file_at(&volume.store(), "refs/heads/root", "a.txt"), "1");
    staged.save("a.txt", b"2\n");
    assert!(staged.settle().is_empty());
    assert_eq!(file_at(&volume.store(), "refs/heads/root", "a.txt"), "2");
    staged.unstage();
    assert!(
        staged
            .domains
            .stop_mirrors(Duration::from_secs(5))
            .is_empty()
    );
}

#[test]
fn a_failing_remote_never_delays_a_save() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("later.git");
    let volume = Volume::create(
        dir.path(),
        "v",
        "vol-a",
        &origin(missing.to_str().unwrap(), None),
    );
    let mut staged = volume.stage(QUICK);
    let mut waits = Vec::new();
    for n in 0..8 {
        let began = Instant::now();
        staged.save("a.txt", format!("{n}\n").as_bytes());
        assert!(began.elapsed() < Duration::from_secs(2), "a save waited");
        // The attempt that carried this save: its retry offered the point.
        match staged.outcome() {
            Outcome::Failed {
                kind: PushFailureKind::Unreachable,
                retry_in,
                ..
            } => waits.push(retry_in),
            other => panic!("{other:?}"),
        }
    }
    // Failures in a row never shorten the wait, and it stays within the
    // schedule. How many retries fit between two saves is the scheduler's,
    // so the doubling itself is the mirror's unit test
    // (`a_failure_waits_for_the_schedule_and_its_success_resets_it`).
    assert!(
        waits.windows(2).all(|pair| pair[0] <= pair[1]),
        "the wait never shrinks: {waits:?}"
    );
    assert!(
        waits.iter().all(|w| (QUICK.base..=QUICK.cap).contains(w)),
        "{waits:?}"
    );
    // Once the repository exists, the next retry pushes what is built: the
    // settle waits for the attempt offered the last save's built point, not
    // for an earlier attempt that carried less.
    bare(&missing);
    staged.save("a.txt", b"pushed\n");
    assert_eq!(staged.outcome(), clean());
    assert_eq!(refs(&missing)[&prefixed("vol-a", "root")], staged.head());
    // Waiting for the next built event: the drop does not wait for it.
    let began = Instant::now();
    drop(staged);
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "{:?}",
        began.elapsed()
    );
    // Resting on an hour's schedule: the drop does not wait for it.
    let gone = dir.path().join("gone.git");
    let resting = Volume::create(
        dir.path(),
        "w",
        "vol-w",
        &origin(gone.to_str().unwrap(), None),
    );
    let staged = resting.stage(RetrySchedule {
        base: Duration::from_secs(3600),
        cap: Duration::from_secs(3600),
    });
    assert!(
        matches!(staged.outcome(), Outcome::Failed { .. }),
        "the first attempt failed"
    );
    let began = Instant::now();
    drop(staged);
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "{:?}",
        began.elapsed()
    );
    assert_eq!(mirror_threads(), 0);
}

/// A stalled push over the network: the stop returns, and nothing reached
/// the remote.
fn stalled(stop: impl FnOnce(Staged)) {
    let dir = tempfile::tempdir().unwrap();
    let served = bare(&dir.path().join("served").join("remote.git"));
    let server = GitHttp::serve(&dir.path().join("served"));
    let vols = dir.path().join("vols");
    std::fs::create_dir_all(&vols).unwrap();
    let volume = Volume::create(
        &vols,
        "v",
        "vol-a",
        &origin(&server.url("remote.git"), None),
    );
    let mut staged = volume.stage(QUICK);
    staged.save("a.txt", b"1\n");
    assert_eq!(staged.outcome(), clean());
    let before = refs(&served);
    server.stall_receive_pack();
    staged.save("a.txt", b"2\n");
    server.wait_stalled(Duration::from_secs(10));
    // A stop that waits on the stalled push never returns: the watchdog
    // fails the test instead of letting it hang.
    let (returned, watched) = std::sync::mpsc::channel::<()>();
    let watchdog = std::thread::spawn(move || {
        if watched.recv_timeout(Duration::from_secs(10)).is_err() {
            eprintln!("the stop waited on a stalled network push");
            std::process::abort();
        }
    });
    let began = Instant::now();
    stop(staged);
    returned.send(()).unwrap();
    watchdog.join().unwrap();
    assert!(
        began.elapsed() < Duration::from_secs(4),
        "{:?}",
        began.elapsed()
    );
    assert_eq!(refs(&served), before, "the stalled push sent nothing");
}

#[test]
fn a_stop_never_waits_on_a_stalled_network_push() {
    stalled(|mut staged| {
        let began = Instant::now();
        let statuses = staged.domains.stop_mirrors(Duration::from_millis(200));
        assert!(
            began.elapsed() < Duration::from_secs(2),
            "{:?}",
            began.elapsed()
        );
        assert_eq!(statuses.len(), 1);
        let began = Instant::now();
        drop(staged);
        assert!(
            began.elapsed() < Duration::from_secs(2),
            "{:?}",
            began.elapsed()
        );
    });
}

#[test]
fn an_abandon_never_waits_on_a_stalled_network_push() {
    stalled(|staged| {
        let began = Instant::now();
        staged.domains.abandon().unwrap();
        assert!(
            began.elapsed() < Duration::from_secs(2),
            "{:?}",
            began.elapsed()
        );
    });
}

#[test]
fn the_stop_pushes_the_last_records() {
    let dir = tempfile::tempdir().unwrap();
    let remote = bare(&dir.path().join("remote.git"));
    let volume = Volume::create(
        dir.path(),
        "v",
        "vol-a",
        &origin(remote.to_str().unwrap(), None),
    );
    let mut staged = volume.stage(RetrySchedule {
        base: Duration::from_secs(3600),
        cap: Duration::from_secs(3600),
    });
    staged.save("a.txt", b"last\n");
    staged.unstage();
    let statuses = staged.domains.stop_mirrors(Duration::from_secs(5));
    assert!(matches!(
        statuses[0].last.as_ref().unwrap().outcome,
        Outcome::Pushed { .. }
    ));
    drop(staged);
    let store = refs(&volume.store());
    let on_remote = refs(&remote);
    assert_eq!(
        on_remote[&prefixed("vol-a", "root")],
        store["refs/heads/root"]
    );
    assert_eq!(
        on_remote[&prefixed("vol-a", "rows/volume")],
        store["refs/agentfs/volume"],
        "the release's row included"
    );
    let released = git(
        &volume.store(),
        &["log", "-1", "--format=%s", "refs/agentfs/volume"],
    );
    assert!(released.contains("VolumeReleased"), "{released}");
}

#[test]
fn only_a_moved_root_or_collision_makes_an_attempt_due() {
    let dir = tempfile::tempdir().unwrap();
    bare(&dir.path().join("served").join("remote.git"));
    let server = GitHttp::serve(&dir.path().join("served"));
    let vols = dir.path().join("vols");
    std::fs::create_dir_all(&vols).unwrap();
    let volume = Volume::create(
        &vols,
        "v",
        "vol-a",
        &origin(&server.url("remote.git"), None),
    );
    let mut staged = volume.stage(QUICK);
    staged.save("a.txt", b"1\n");
    assert_eq!(staged.outcome(), clean());
    let connections = server.push_connections();
    let seen = staged.domains.mirrors()[0].seen;
    // A rows-only built event: a client attaches, nothing is saved.
    staged
        .domains
        .bind(
            TreeId::Root,
            ClientLabel::parse("reader").unwrap(),
            Access::ReadOnly,
            PodContext::default(),
        )
        .unwrap();
    let statuses = staged.settle();
    assert!(statuses[0].seen > seen, "the rows' built point was offered");
    assert_eq!(
        server.push_connections(),
        connections,
        "no connection for rows"
    );
    staged.save("a.txt", b"2\n");
    staged.settle();
    assert_eq!(server.push_connections(), connections + 1);
}

#[test]
fn a_lost_race_on_a_smart_remote_is_refused_not_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let served = bare(&dir.path().join("served").join("remote.git"));
    let server = GitHttp::serve(&dir.path().join("served"));
    let vols = dir.path().join("vols");
    std::fs::create_dir_all(&vols).unwrap();
    let volume = Volume::create(
        &vols,
        "v",
        "vol-a",
        &origin(&server.url("remote.git"), None),
    );
    let mut staged = volume.stage(QUICK);
    staged.save("a.txt", b"1\n");
    assert_eq!(staged.outcome(), clean());
    let root = prefixed("vol-a", "root");
    let outside = outside_commit(&served, "raced in");
    let moved = served.clone();
    let moving = outside.clone();
    let name = root.clone();
    server.before_receive_pack(move || {
        git(&moved, &["update-ref", &name, &moving]);
    });
    staged.save("a.txt", b"2\n");
    match staged.outcome() {
        Outcome::Pushed {
            root_held: false,
            refused,
            ..
        } => assert_eq!(refused[0].0.as_str(), root, "{refused:?}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(refs(&served)[&root], outside, "the outside commit is kept");
}

/// A landing that collides in the root, landed by the volume's take worker:
/// its losing commit and the root's head the fork started from. The root's
/// save of `a.txt` stays open across the fork's save, so the fork's landing,
/// which writes `a.txt`, waits for it (a take never lands where a write-open
/// holds a key it writes: docs/trees.md, "Takes"); `held` runs meanwhile,
/// with the loser and the base, before the collision ref exists. The fork
/// ends once its landing is taken.
fn collide(staged: &mut Staged, held: impl FnOnce(&str, &str)) -> (String, String) {
    staged.save("a.txt", b"base\n");
    let base = staged.head();
    let key = ForkKey::parse("pvc-1").unwrap();
    let fork = staged
        .domains
        .fork(
            TreeId::Root,
            Some(key.clone()),
            ForkSettings {
                landing: Landing::Automatic,
            },
        )
        .unwrap();
    let (root, open) = staged.open_in(TreeId::Root, "a.txt", b"parent\n");
    staged.save_in(fork, "a.txt", b"child\n");
    let recording = staged.recording();
    recording.settle().unwrap();
    let loser = recording
        .history()
        .snapshot()
        .head(fork)
        .unwrap()
        .to_string();
    held(&loser, &base);
    root.close(open).unwrap();
    let kept = format!("refs/collisions/root/{loser}");
    staged.until_taken(|recording| {
        let refs = recording.history().snapshot().refs();
        refs.iter().any(|(name, _)| *name == kept)
    });
    staged.domains.end_keyed(&key).unwrap();
    (loser, base)
}

#[test]
fn a_collision_ref_is_pushed_create_only() {
    let dir = tempfile::tempdir().unwrap();
    let remote = bare(&dir.path().join("remote.git"));
    let volume = Volume::create(
        dir.path(),
        "v",
        "vol-a",
        &origin(remote.to_str().unwrap(), None),
    );
    let mut staged = volume.stage(QUICK);
    let (loser, _) = collide(&mut staged, |_, _| {});
    let collision = prefixed("vol-a", &format!("collisions/root/{loser}"));
    assert!(refs(&volume.store()).contains_key(&format!("refs/collisions/root/{loser}")));
    staged.settle();
    assert_eq!(refs(&remote)[&collision], loser);

    // A collision ref another writer made first, at another commit: left,
    // and reported.
    let other_dir = dir.path().join("other");
    std::fs::create_dir_all(&other_dir).unwrap();
    let remote = bare(&other_dir.join("remote.git"));
    let volume = Volume::create(
        &other_dir,
        "v",
        "vol-a",
        &origin(remote.to_str().unwrap(), None),
    );
    let mut staged = volume.stage(QUICK);
    let store = volume.store();
    let mut first = None;
    let (loser, _) = collide(&mut staged, |loser, base| {
        // At the fork's start: an ancestor of the loser, which only a
        // fast-forward rule would move.
        git(&store, &["merge-base", "--is-ancestor", base, loser]);
        let collision = prefixed("vol-a", &format!("collisions/root/{loser}"));
        git(&remote, &["update-ref", &collision, base]);
        first = Some(base.to_owned());
    });
    let first = first.unwrap();
    let collision = prefixed("vol-a", &format!("collisions/root/{loser}"));
    match staged.outcome() {
        Outcome::Pushed {
            root_held: true,
            diverged,
            ..
        } => {
            assert_eq!(diverged.len(), 1, "{diverged:?}");
            assert_eq!(diverged[0].at.as_str(), collision);
            assert_eq!(diverged[0].saved_as, None);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(refs(&remote)[&collision], first, "never moved");
}

#[test]
fn notes_are_pushed_per_volume() {
    let dir = tempfile::tempdir().unwrap();
    let remote = bare(&dir.path().join("remote.git"));
    let url = remote.to_str().unwrap();
    let mut tips = Vec::new();
    for (dir_name, name) in [("a", "vol-a"), ("b", "vol-b")] {
        let volume = Volume::create(dir.path(), dir_name, name, &origin(url, None));
        let mut staged = volume.stage(QUICK);
        staged.save("a.txt", b"1\n");
        staged.settle();
        let head = staged.head();
        let store = volume.store();
        git(
            &store,
            &["notes", "--ref", "agentfs-verify", "add", "-m", name, &head],
        );
        git(
            &store,
            &[
                "notes",
                "--ref",
                "agentfs-verify-evidence",
                "add",
                "-m",
                name,
                &head,
            ],
        );
        staged.save("a.txt", b"2\n");
        assert_eq!(staged.outcome(), clean());
        let store_refs = refs(&store);
        tips.push((
            volume.name.clone(),
            store_refs["refs/notes/agentfs-verify"].clone(),
            store_refs["refs/notes/agentfs-verify-evidence"].clone(),
        ));
    }
    let on_remote = refs(&remote);
    for (name, verify, evidence) in &tips {
        assert_eq!(&on_remote[&notes(name, "verify")], verify);
        assert_eq!(&on_remote[&notes(name, "verify-evidence")], evidence);
    }
    assert_ne!(tips[0].1, tips[1].1);
    assert!(!on_remote.contains_key("refs/notes/agentfs-verify"));
}

/// A ref lock in `remote` for `name`, as libgit2's local transport leaves
/// one when its process is killed inside the ref update.
fn plant_lock(remote: &Path, name: &str) -> PathBuf {
    let lock = remote.join(format!("{name}.lock"));
    std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
    std::fs::write(&lock, "0000000000000000000000000000000000000000\n").unwrap();
    lock
}

/// A volume pushed once to a bare remote, then stopped.
fn pushed_once(root: &Path, remote: &Path) -> Volume {
    let volume = Volume::create(root, "v", "vol-a", &origin(remote.to_str().unwrap(), None));
    let mut staged = volume.stage(QUICK);
    staged.save("a.txt", b"1\n");
    assert_eq!(staged.outcome(), clean());
    drop(staged);
    volume
}

#[test]
fn a_stale_lock_under_the_prefix_is_removed_at_the_mirrors_start() {
    let name = "a_stale_lock_under_the_prefix_is_removed_at_the_mirrors_start";
    let Some(stderr) = in_child(name) else {
        let dir = tempfile::tempdir().unwrap();
        let remote = bare(&dir.path().join("remote.git"));
        let volume = pushed_once(dir.path(), &remote);
        let root = plant_lock(&remote, &prefixed("vol-a", "root"));
        let verify = plant_lock(&remote, &notes("vol-a", "verify"));
        let mut staged = volume.stage(QUICK);
        staged.save("a.txt", b"2\n");
        assert_eq!(staged.outcome(), clean(), "the root was pushed again");
        staged.unstage();
        staged.domains.stop_mirrors(Duration::from_secs(5));
        let head = staged.head();
        drop(staged);
        assert_eq!(refs(&remote)[&prefixed("vol-a", "root")], head);
        assert!(!root.exists(), "{root:?}");
        assert!(!verify.exists(), "{verify:?}");
        return;
    };
    for name in [prefixed("vol-a", "root"), notes("vol-a", "verify")] {
        let line = format!("tree RefLockRemoved: origin: {name}.lock");
        assert!(
            stderr.lines().any(|l| l.starts_with(&line)),
            "{line}: {stderr}"
        );
    }
    assert!(!stderr.contains("tree PushRefused"), "{stderr}");
}

#[test]
fn only_the_volumes_own_locks_are_removed() {
    let dir = tempfile::tempdir().unwrap();
    let remote = bare(&dir.path().join("remote.git"));
    let volume = pushed_once(dir.path(), &remote);
    let others = [
        plant_lock(&remote, &prefixed("vol-b", "root")),
        plant_lock(&remote, &notes("vol-b", "verify")),
        plant_lock(&remote, "refs/heads/main"),
        plant_lock(&remote, "packed-refs"),
    ];
    let mut staged = volume.stage(QUICK);
    staged.save("a.txt", b"2\n");
    assert_eq!(staged.outcome(), clean());
    assert_eq!(refs(&remote)[&prefixed("vol-a", "root")], staged.head());
    drop(staged);
    for lock in &others {
        assert!(lock.exists(), "{lock:?} is not this volume's");
    }
}

/// A remote-backed volume made on `home` (a bare repository) and started
/// from it on a fresh state area under `root`, staged for a pod, retried on
/// [`QUICK`]: the volume and its staged domains.
fn on_home(root: &Path, home: &Path) -> (Volume, Staged) {
    let made = HomeVolume::make(root, home);
    let state = root.join("cache");
    let domains = made.start(&state, "uid-1").unwrap();
    let (_heard, took) = mpsc::channel();
    let volume = Volume {
        name: "vol-h".to_owned(),
        state,
        include: made.include.clone(),
        id: made.id,
    };
    let staged = Staged {
        domains,
        sessions: BTreeMap::new(),
        took,
    };
    (volume, staged)
}

/// A remote-backed volume `vol-h` made on a home: what each node's start
/// of it needs.
struct HomeVolume {
    id: VolumeId,
    include: PathBuf,
    settings: OperatorSettings,
    root: PathBuf,
}

impl HomeVolume {
    /// `vol-h` made on `home` (a bare repository), its include and
    /// settings under `root`.
    fn make(root: &Path, home: &Path) -> Self {
        Self::make_with(root, home, "")
    }

    /// As [`HomeVolume::make`], the home's remote section given `extra`
    /// lines too.
    fn make_with(root: &Path, home: &Path, extra: &str) -> Self {
        let (id, include, settings) = made_on_home(root, home, extra);
        Self {
            id,
            include,
            settings,
            root: root.to_path_buf(),
        }
    }

    /// The start of `vol-h` at the cache `state` for the pod `uid`, retried
    /// on [`QUICK`].
    fn start(&self, state: &Path, uid: &str) -> Result<Domains, agentfs_service::ServiceError> {
        use agentfs_contracts::name::{Label, RemoteName};
        use agentfs_contracts::volume::StartFor;
        use agentfs_service::HomeStart;
        let start = HomeStart {
            name: VolumeName::parse("vol-h").unwrap(),
            id: self.id,
            home: RemoteName::parse("home").unwrap(),
            start_for: StartFor::Pod(PodContext {
                pod_uid: Some(Label::parse(uid).unwrap()),
                node: Some(Label::parse(&format!("node-{uid}")).unwrap()),
                ..PodContext::default()
            }),
            includes: vec![self.include.clone()],
            exclude: None,
            attributes: None,
            fetched: state.with_extension("fetch"),
        };
        let _ = &self.root;
        Domains::start_from_home(state, launcher().with_retry(QUICK), &self.settings, &start)
    }

    /// A start's domains as a [`Staged`].
    fn staged(domains: Domains) -> Staged {
        let (_heard, took) = mpsc::channel();
        Staged {
            domains,
            sessions: BTreeMap::new(),
            took,
        }
    }
}

/// `vol-h` made on `home`: its id, its include and the settings it gives.
fn made_on_home(root: &Path, home: &Path, extra: &str) -> (VolumeId, PathBuf, OperatorSettings) {
    use agentfs_contracts::name::RemoteName;
    use agentfs_contracts::replication::Created;
    use agentfs_service::init_on_home;
    let include = root.join("home.conf");
    std::fs::write(
        &include,
        format!("[remote \"home\"]\n\turl = {}\n{extra}", home.display()),
    )
    .unwrap();
    let name = RemoteName::parse("home").unwrap();
    let spec = VolumeSpec {
        id: None,
        name: VolumeName::parse("vol-h").unwrap(),
        start: StartPoint::Empty,
        root_owner: None,
    };
    let made = root.join("made");
    let Created::New(id) = init_on_home(
        &made,
        spec,
        &launcher(),
        std::slice::from_ref(&include),
        &name,
    )
    .unwrap() else {
        panic!("not created");
    };
    std::fs::remove_dir_all(&made).unwrap();
    let settings_at = root.join("settings");
    std::fs::create_dir_all(&settings_at).unwrap();
    agentfs_engine::operator_settings::write_includes(&settings_at, std::slice::from_ref(&include))
        .unwrap();
    let settings = OperatorSettings::read(&settings_at).unwrap();
    (id, include, settings)
}

/// A pre-receive hook in `home` that refuses every push while `home/closed`
/// exists; answers that marker.
fn closable(home: &Path) -> PathBuf {
    let hook = home.join("hooks/pre-receive");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    let marker = home.join("closed");
    std::fs::write(
        &hook,
        format!("#!/bin/sh\ntest ! -e '{}'\n", marker.display()),
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    marker
}

/// Every ref of `repo` under `vol-h`'s `diverged/`.
fn saves(repo: &Path) -> BTreeMap<String, String> {
    refs(repo)
        .into_iter()
        .filter(|(name, _)| name.starts_with(&prefixed("vol-h", "diverged/")))
        .collect()
}

/// Node death (docs/remotes.md, "Homes"): node A serves pod 1 and goes on
/// recording after node B laid the volume out for pod 2. A's attempts after
/// B's `VolumeStaged` land only as saves named after B's volume row (the
/// whole attempt diverges); the home's root stays B's line; A's stop
/// settles on its saves. A restarted for a new pod finds its line held:
/// `SaveTailThenLayOut` saves its tail, removes the cache and lays it out
/// at B's line.
#[test]
fn a_dead_nodes_pushes_land_only_as_saves() {
    let Some(stderr) = in_child("a_dead_nodes_pushes_land_only_as_saves") else {
        let dir = tempfile::tempdir().unwrap();
        let home = bare(&dir.path().join("home.git"));
        let made = HomeVolume::make(dir.path(), &home);
        let cache_a = dir.path().join("a/cache");
        let cache_b = dir.path().join("b/cache");
        std::fs::create_dir_all(cache_a.parent().unwrap()).unwrap();
        std::fs::create_dir_all(cache_b.parent().unwrap()).unwrap();
        let mut a = HomeVolume::staged(made.start(&cache_a, "uid-1").unwrap());
        a.save("a.txt", b"from a\n");
        assert_eq!(a.outcome(), clean());
        // A's node is gone from the cluster; B lays out at the home's line.
        let mut b = HomeVolume::staged(made.start(&cache_b, "uid-2").unwrap());
        b.settle();
        let row = prefixed("vol-h", "rows/volume");
        let root = prefixed("vol-h", "root");
        let line = refs(&home)[&row].clone();
        assert_eq!(line, b.built().1, "B's VolumeStaged holds the line");
        // A, a zombie, records on: its attempt diverges whole.
        a.save("tail.txt", b"a's tail\n");
        match a.outcome() {
            Outcome::Pushed {
                root_held: false,
                diverged,
                refused,
            } => {
                assert!(refused.is_empty(), "{refused:?}");
                assert!(
                    diverged.iter().all(|d| d.saved_as.is_some()),
                    "{diverged:?}"
                );
            }
            other => panic!("{other:?}"),
        }
        let on_home = refs(&home);
        assert_eq!(on_home[&row], line, "the line stays B's");
        assert_eq!(on_home[&root], b.head(), "the root stays B's");
        let root_save = prefixed("vol-h", &format!("diverged/root/{line}"));
        assert_eq!(on_home[&root_save], a.head(), "A's tail is saved");
        assert!(
            saves(&home).keys().all(|name| name.ends_with(&line)),
            "every save is named after B's line: {:?}",
            saves(&home)
        );
        assert_eq!(file_at(&home, &root_save, "tail.txt"), "a's tail");
        // B goes on writing its own line.
        b.save("b.txt", b"from b\n");
        assert_eq!(b.outcome(), clean());
        assert_eq!(file_at(&home, &root, "a.txt"), "from a");
        // A's planned stop settles on its saves.
        a.unstage();
        a.domains.stop_settled(Duration::from_millis(100)).unwrap();
        let after_stop = saves(&home);
        assert_eq!(after_stop[&root_save], a.head());
        drop(a);
        // A back for a new pod: its line is held, so its tail is saved and
        // the cache laid out again at B's line.
        let again = HomeVolume::staged(made.start(&cache_a, "uid-3").unwrap());
        assert!(!cache_a.with_extension("laying-out").exists());
        let (head, _) = again.built();
        assert_eq!(
            file_at(&cache_a.join("history.git"), &head, "b.txt"),
            "from b"
        );
        assert_eq!(again.outcome(), clean());
        let on_home = refs(&home);
        assert_eq!(on_home[&root], again.head(), "the line goes on from B's");
        assert_eq!(saves(&home), after_stop, "nothing more was saved");
        drop(again);
        drop(b);
        return;
    };
    assert!(stderr.contains("tree PushFenced: home: "), "{stderr}");
    assert!(stderr.contains("tree CacheTailSaved: vol-h: "), "{stderr}");
    assert_eq!(
        stderr.matches("tree CacheLaidOut: vol-h: ").count(),
        3,
        "{stderr}"
    );
}

/// A node back after a reboot (a new pod id) whose line no other start took:
/// `PushTailThenServe` pushes the tail the home lacks with the new
/// `VolumeStaged`, then serves the same cache, nothing saved.
#[test]
fn a_rebooted_node_pushes_its_tail_then_serves() {
    let Some(stderr) = in_child("a_rebooted_node_pushes_its_tail_then_serves") else {
        let dir = tempfile::tempdir().unwrap();
        let home = bare(&dir.path().join("home.git"));
        let made = HomeVolume::make(dir.path(), &home);
        let cache = dir.path().join("cache");
        let mut a = HomeVolume::staged(made.start(&cache, "uid-1").unwrap());
        a.save("a.txt", b"one\n");
        assert_eq!(a.outcome(), clean());
        // The home refuses while the tail is recorded: the node dies with
        // a tail the home lacks.
        let closed = closable(&home);
        std::fs::write(&closed, b"").unwrap();
        a.save("tail.txt", b"tail\n");
        assert!(matches!(a.outcome(), Outcome::Pushed { refused, .. } if !refused.is_empty()));
        let tail = a.head();
        drop(a);
        std::fs::remove_file(&closed).unwrap();
        let root = prefixed("vol-h", "root");
        assert_ne!(refs(&home)[&root], tail);
        let again = HomeVolume::staged(made.start(&cache, "uid-2").unwrap());
        let on_home = refs(&home);
        assert_eq!(on_home[&root], tail, "the tail is on the home's line");
        let row = prefixed("vol-h", "rows/volume");
        assert_eq!(on_home[&row], again.built().1);
        let staged = git(&home, &["log", "-1", "--format=%s %B", &row]);
        assert!(
            staged.starts_with("VolumeStaged") && staged.contains("Agentfs-Pod-Uid: uid-2"),
            "the home's volume row names the new pod: {staged}"
        );
        assert!(saves(&home).is_empty(), "{:?}", saves(&home));
        assert_eq!(file_at(&home, &root, "tail.txt"), "tail");
        drop(again);
        return;
    };
    assert!(stderr.contains("tree CacheTailPushed: vol-h: "), "{stderr}");
    assert_eq!(
        stderr.matches("tree CacheLaidOut: vol-h: ").count(),
        1,
        "{stderr}"
    );
}

/// A cache laid out and never staged (its `<state>.laying-out` marker
/// still there; here a lay-out cut short) holds nothing of its own: the
/// next start removes it and lays out again, and a staged cache carries no
/// marker.
#[test]
fn a_cache_never_staged_is_laid_out_again() {
    let dir = tempfile::tempdir().unwrap();
    let home = bare(&dir.path().join("home.git"));
    let made = HomeVolume::make(dir.path(), &home);
    let cache = dir.path().join("cache");
    let marker = cache.with_extension("laying-out");
    // A lay-out cut short: a partial state area and the marker.
    std::fs::create_dir_all(cache.join("history.git")).unwrap();
    std::fs::write(cache.join("history.git/HEAD"), b"half\n").unwrap();
    std::fs::write(&marker, b"").unwrap();
    let staged = HomeVolume::staged(made.start(&cache, "uid-1").unwrap());
    assert!(!marker.exists(), "staged: the marker is gone");
    assert_eq!(staged.outcome(), clean());
    assert_eq!(
        refs(&home)[&prefixed("vol-h", "rows/volume")],
        staged.built().1
    );
}

/// What unblocks a home a test blocked, run on another thread.
type Unblock = Box<dyn FnOnce(&Path) + Send>;

/// The owner's requirement (2026-12-07): a planned stop waits until the
/// home holds everything. `block` stops the home from taking the volume's
/// push and answers what lets the next attempt land, which runs two seconds
/// into the stop: the stop must not return before it. Answers what the
/// stop returned.
fn a_settling_stop_waits(
    block: impl FnOnce(&Path) -> Unblock,
) -> Result<Vec<MirrorStatus>, agentfs_service::ServiceError> {
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let home = bare(&dir.path().join("home.git"));
    let (volume, mut staged) = on_home(dir.path(), &home);
    staged.save("a.txt", b"last\n");
    staged.unstage();
    let unblock = block(&home);
    let unblocked = Arc::new(AtomicBool::new(false));
    let opener = {
        let (home, unblocked) = (home.clone(), Arc::clone(&unblocked));
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(2));
            unblocked.store(true, Ordering::SeqCst);
            unblock(&home);
        })
    };
    let started = Instant::now();
    let result = staged.domains.stop_settled(Duration::from_millis(100));
    assert!(
        unblocked.load(Ordering::SeqCst),
        "the stop returned after {:?}, while the home could not take the volume's changes: \
         {result:?}",
        started.elapsed()
    );
    opener.join().unwrap();
    drop(staged);
    let store = refs(&volume.store());
    let on_home = refs(&home);
    assert_eq!(
        on_home[&prefixed("vol-h", "root")],
        store["refs/heads/root"]
    );
    assert_eq!(
        on_home[&prefixed("vol-h", "rows/volume")],
        store["refs/agentfs/volume"],
        "the release's row on the home"
    );
    result
}

/// A home whose hook refuses every push until a marker exists: the stop
/// pushes again on its schedule until one lands.
#[test]
fn a_settling_stop_waits_for_a_refusing_home() {
    let statuses = a_settling_stop_waits(|home| {
        let hook = home.join("hooks/pre-receive");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        let marker = home.join("open");
        std::fs::write(
            &hook,
            format!("#!/bin/sh\ntest -e '{}'\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        Box::new(|home| std::fs::write(home.join("open"), b"").unwrap())
    })
    .unwrap();
    assert!(
        agentfs_replication::settles(&statuses[0].last.as_ref().unwrap().outcome),
        "{statuses:?}"
    );
}

/// A refusing pre-receive hook on `home`, open once the marker `open` exists.
fn refuse_until_open(home: &Path) {
    let hook = home.join("hooks/pre-receive");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(
        &hook,
        format!("#!/bin/sh\ntest -e '{}'\n", home.join("open").display()),
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
}

/// The home's watch (the `agentfs.home.unsettled_age` gauge's reading): zero
/// while the home holds every recorded change; from the attempt that left it
/// unsettled, a growing age that a later attempt that lands clears; and,
/// through a settling stop, kept while the home refuses and cleared once the
/// stop settles it. A node-homed volume has none.
#[test]
fn the_homes_unsettled_age_runs_from_the_first_unsettled_attempt() {
    let dir = tempfile::tempdir().unwrap();
    let home = bare(&dir.path().join("home.git"));
    let (_volume, mut staged) = on_home(dir.path(), &home);
    let watch = staged.domains.home_watch().expect("a remote-backed volume");
    assert_eq!(watch.remote().as_str(), "home");
    assert!(agentfs_replication::settles(&staged.outcome()));
    assert_eq!(watch.unsettled_for(), Duration::ZERO, "the stage settled");
    refuse_until_open(&home);
    let before = Instant::now();
    staged.save("a.txt", b"refused\n");
    assert!(!agentfs_replication::settles(&staged.outcome()));
    let first = watch.unsettled_for();
    assert!(
        first > Duration::ZERO,
        "the refused attempt left it unsettled"
    );
    assert!(
        first <= before.elapsed(),
        "{first:?} counts from the save's read"
    );
    std::thread::sleep(Duration::from_millis(50));
    assert!(
        watch.unsettled_for() >= first + Duration::from_millis(50),
        "it grows"
    );
    staged.save("a2.txt", b"refused again\n");
    assert!(!agentfs_replication::settles(&staged.outcome()));
    assert!(
        watch.unsettled_for() >= first + Duration::from_millis(50),
        "a second unsettled attempt keeps counting from the first"
    );
    std::fs::write(home.join("open"), b"").unwrap();
    staged.save("b.txt", b"lands\n");
    assert!(agentfs_replication::settles(&staged.outcome()));
    assert_eq!(
        watch.unsettled_for(),
        Duration::ZERO,
        "an attempt that lands clears it"
    );
    // The stop's push: refused, then let through.
    std::fs::remove_file(home.join("open")).unwrap();
    staged.unstage();
    let opener = {
        let (home, watch) = (home.clone(), watch.clone());
        std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(30);
            while watch.unsettled_for() < Duration::from_millis(200) {
                assert!(
                    Instant::now() < deadline,
                    "the stop never left the home unsettled"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            std::fs::write(home.join("open"), b"").unwrap();
        })
    };
    staged
        .domains
        .stop_settled(Duration::from_millis(100))
        .unwrap();
    opener.join().unwrap();
    assert_eq!(watch.unsettled_for(), Duration::ZERO, "the stop settled it");
    let plain = tempfile::tempdir().unwrap();
    let node = Volume::create(plain.path(), "plain", "p", "");
    assert!(node.stage(QUICK).domains.home_watch().is_none());
}

/// A home whose root another volume holds: the stop's attempts end
/// `HeldBy`, which is not settled, so the stop goes on until the root is
/// the volume's again.
#[test]
fn a_settling_stop_waits_while_another_volume_holds_the_root() {
    let statuses = a_settling_stop_waits(|home| {
        let root = prefixed("vol-h", "root");
        let held = git(home, &["rev-parse", &root]);
        let other = outside_commit(
            home,
            "another volume's root\n\nAgentfs-Volume-Id: 00000000-0000-0000-0000-000000000009",
        );
        git(home, &["update-ref", &root, &other]);
        Box::new(move |home| {
            git(home, &["update-ref", &root, &held]);
        })
    })
    .unwrap();
    assert!(
        agentfs_replication::settles(&statuses[0].last.as_ref().unwrap().outcome),
        "{statuses:?}"
    );
}

/// A planned move: A writes, its stop settles on the home, then B lays the
/// cache out, ends A's client at its reconcile, writes, and each of B's
/// attempts lands on the home's line, nothing saved.
#[test]
fn a_planned_move_continues_the_line() {
    let dir = tempfile::tempdir().unwrap();
    let home = bare(&dir.path().join("home.git"));
    let made = HomeVolume::make(dir.path(), &home);
    let cache_a = dir.path().join("a/cache");
    let cache_b = dir.path().join("b/cache");
    std::fs::create_dir_all(cache_a.parent().unwrap()).unwrap();
    std::fs::create_dir_all(cache_b.parent().unwrap()).unwrap();
    let mut a = HomeVolume::staged(made.start(&cache_a, "uid-1").unwrap());
    a.save("a.txt", b"from a\n");
    assert_eq!(a.outcome(), clean());
    a.unstage();
    a.domains.stop_settled(Duration::from_millis(100)).unwrap();
    drop(a);
    let row = prefixed("vol-h", "rows/volume");
    let released = refs(&home)[&row].clone();
    let mut b = HomeVolume::staged(made.start(&cache_b, "uid-2").unwrap());
    // A's stop ended its clients: B's reconcile has none of A's to end.
    assert_eq!(b.domains.reconcile(&Default::default()), 0);
    assert_eq!(b.outcome(), clean());
    b.save("b.txt", b"from b\n");
    assert_eq!(b.outcome(), clean());
    let on_home = refs(&home);
    assert_eq!(on_home[&row], b.built().1, "B holds the line");
    assert_ne!(on_home[&row], released);
    assert_eq!(on_home[&prefixed("vol-h", "root")], b.head());
    assert!(saves(&home).is_empty(), "{:?}", saves(&home));
}

/// A cache whose last row event never reached the home (its release
/// refused) holds a tail the home lacks, and the home's volume row, the
/// cache's own `VolumeStaged`, is on the cache's history. A start for a new
/// pod saves the tail, which lands on the line itself, so the new cache is
/// laid out at the home as it is after the save: the tail is in it, and its
/// own `VolumeStaged` takes the line, nothing saved or fenced.
#[test]
fn a_tail_saved_onto_the_line_is_in_the_new_cache() {
    let Some(stderr) = in_child("a_tail_saved_onto_the_line_is_in_the_new_cache") else {
        let dir = tempfile::tempdir().unwrap();
        let home = bare(&dir.path().join("home.git"));
        let made = HomeVolume::make(dir.path(), &home);
        let cache = dir.path().join("cache");
        let mut a = HomeVolume::staged(made.start(&cache, "uid-1").unwrap());
        a.save("a.txt", b"one\n");
        assert_eq!(a.outcome(), clean());
        let closed = closable(&home);
        std::fs::write(&closed, b"").unwrap();
        a.save("tail.txt", b"tail\n");
        a.unstage();
        assert!(!agentfs_replication::settles(&a.outcome()));
        drop(a);
        std::fs::remove_file(&closed).unwrap();
        let again = HomeVolume::staged(made.start(&cache, "uid-2").unwrap());
        let (head, row) = again.built();
        assert_eq!(
            file_at(&cache.join("history.git"), &head, "tail.txt"),
            "tail",
            "the new cache holds the saved tail"
        );
        assert_eq!(again.outcome(), clean());
        let on_home = refs(&home);
        assert_eq!(on_home[&prefixed("vol-h", "rows/volume")], row);
        assert_eq!(on_home[&prefixed("vol-h", "root")], again.head());
        assert!(saves(&home).is_empty(), "{:?}", saves(&home));
        drop(again);
        return;
    };
    assert!(stderr.contains("tree CacheTailSaved: vol-h: "), "{stderr}");
    assert!(!stderr.contains("tree PushFenced"), "{stderr}");
}

/// A pre-receive hook on `home` that, once, while `home/race` exists,
/// moves `vol-h`'s root and volume row to `root` and `row` (another start
/// that won the line between this start's read and its push) and refuses
/// the push it runs for.
fn race_on_next_push(home: &Path, root: &str, row: &str) {
    let hook = home.join("hooks/pre-receive");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    let race = home.join("race");
    let quarantine = "env -u GIT_QUARANTINE_PATH -u GIT_OBJECT_DIRECTORY \
                      -u GIT_ALTERNATE_OBJECT_DIRECTORIES";
    std::fs::write(
        &hook,
        format!(
            "#!/bin/sh\nif [ -e '{race}' ]; then\n  rm '{race}'\n  {quarantine} git update-ref \
             {root_ref} {root}\n  {quarantine} git update-ref {row_ref} {row}\n  exit 1\nfi\n",
            race = race.display(),
            root_ref = prefixed("vol-h", "root"),
            row_ref = prefixed("vol-h", "rows/volume"),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    std::fs::write(&race, b"").unwrap();
}

/// The planned move's race (docs/csi.md, "A planned move"): B reads the
/// home while A still holds the line, then A's release moves the volume row
/// before B's `VolumeStaged` lands. B's start is fenced: it removes its
/// cache, never served, and waits (`StartBlocked::Fenced`); asked again, it
/// lays out at A's last root and takes the line, nothing of B's off it.
#[test]
fn a_start_that_loses_the_line_waits_and_lays_out_again() {
    use agentfs_contracts::volume::StartBlocked;
    let Some(stderr) = in_child("a_start_that_loses_the_line_waits_and_lays_out_again") else {
        let dir = tempfile::tempdir().unwrap();
        let home = bare(&dir.path().join("home.git"));
        let made = HomeVolume::make(dir.path(), &home);
        let cache_a = dir.path().join("a/cache");
        let cache_b = dir.path().join("b/cache");
        std::fs::create_dir_all(cache_a.parent().unwrap()).unwrap();
        std::fs::create_dir_all(cache_b.parent().unwrap()).unwrap();
        let mut a = HomeVolume::staged(made.start(&cache_a, "uid-1").unwrap());
        a.save("a.txt", b"from a\n");
        assert_eq!(a.outcome(), clean());
        let root = prefixed("vol-h", "root");
        let row = prefixed("vol-h", "rows/volume");
        let held = refs(&home);
        a.save("last.txt", b"a's last\n");
        a.unstage();
        a.domains.stop_settled(Duration::from_millis(100)).unwrap();
        drop(a);
        let released = refs(&home);
        // B reads the home as it was before A's last push.
        git(&home, &["update-ref", &root, &held[&root]]);
        git(&home, &["update-ref", &row, &held[&row]]);
        race_on_next_push(&home, &released[&root], &released[&row]);
        match made.start(&cache_b, "uid-2") {
            Err(agentfs_service::ServiceError::StartWaits(StartBlocked::Fenced)) => {}
            Err(other) => panic!("{other:?}"),
            Ok(_) => panic!("a start whose VolumeStaged was fenced served"),
        }
        assert!(!cache_b.exists(), "the fenced cache is removed");
        assert!(!cache_b.with_extension("laying-out").exists());
        assert_eq!(
            refs(&home)[&row],
            released[&row],
            "the line stays A's release"
        );
        let b = HomeVolume::staged(made.start(&cache_b, "uid-2").unwrap());
        assert_eq!(b.outcome(), clean());
        let (head, b_row) = b.built();
        assert_eq!(
            file_at(&cache_b.join("history.git"), &head, "last.txt"),
            "a's last"
        );
        let on_home = refs(&home);
        assert_eq!(on_home[&row], b_row, "B holds the line");
        assert_eq!(on_home[&root], b.head());
        drop(b);
        return;
    };
    assert!(stderr.contains("tree StartFenced: vol-h: "), "{stderr}");
}

/// A fenced attempt settles a stop (every value is saved) but leaves the
/// home's line without the volume's changes: the home's watch counts it as
/// unsettled, so `AgentfsHomeUnsettled` fires for a zombie node.
#[test]
fn a_fenced_attempt_leaves_the_home_unsettled() {
    let Some(_stderr) = in_child("a_fenced_attempt_leaves_the_home_unsettled") else {
        let dir = tempfile::tempdir().unwrap();
        let home = bare(&dir.path().join("home.git"));
        let made = HomeVolume::make(dir.path(), &home);
        let cache_a = dir.path().join("a/cache");
        let cache_b = dir.path().join("b/cache");
        std::fs::create_dir_all(cache_a.parent().unwrap()).unwrap();
        std::fs::create_dir_all(cache_b.parent().unwrap()).unwrap();
        let mut a = HomeVolume::staged(made.start(&cache_a, "uid-1").unwrap());
        let watch = a.domains.home_watch().unwrap();
        a.save("a.txt", b"from a\n");
        assert_eq!(a.outcome(), clean());
        assert_eq!(watch.unsettled_for(), Duration::ZERO);
        let b = HomeVolume::staged(made.start(&cache_b, "uid-2").unwrap());
        a.save("tail.txt", b"a's tail\n");
        let outcome = a.outcome();
        assert!(agentfs_replication::settles(&outcome), "{outcome:?}");
        assert!(
            watch.unsettled_for() > Duration::ZERO,
            "a fenced attempt is not on the line"
        );
        drop(a);
        drop(b);
        return;
    };
}

/// A home whose remote sets `agentfsRootBranch`: a published branch someone
/// else moved never holds the home back (docs/remotes.md, "Settled"); the
/// home's watch reads zero and a settling stop ends.
#[test]
fn a_moved_published_branch_never_holds_a_home() {
    let dir = tempfile::tempdir().unwrap();
    let home = bare(&dir.path().join("home.git"));
    let made = HomeVolume::make_with(dir.path(), &home, "\tagentfsRootBranch = main\n");
    let cache = dir.path().join("cache");
    let mut staged = HomeVolume::staged(made.start(&cache, "uid-1").unwrap());
    let watch = staged.domains.home_watch().unwrap();
    staged.save("a.txt", b"1\n");
    assert_eq!(staged.outcome(), clean());
    assert_eq!(refs(&home)["refs/heads/main"], staged.head());
    let theirs = outside_commit(&home, "a merged pull request");
    git(&home, &["update-ref", "refs/heads/main", &theirs]);
    staged.save("a.txt", b"2\n");
    match staged.outcome() {
        Outcome::Pushed {
            root_held: true,
            diverged,
            refused,
        } => {
            assert!(refused.is_empty(), "{refused:?}");
            assert_eq!(diverged.len(), 1, "{diverged:?}");
            assert_eq!(diverged[0].at.as_str(), "refs/heads/main");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(watch.unsettled_for(), Duration::ZERO);
    staged.unstage();
    let started = Instant::now();
    staged
        .domains
        .stop_settled(Duration::from_millis(100))
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(20));
    assert_eq!(refs(&home)["refs/heads/main"], theirs);
}

/// An attempt that hangs (here a hook that waits for a marker) is counted
/// by the home's watch from the read of the values it carries, not only
/// once it fails: the gauge is never blind while the home lacks them.
#[test]
fn a_hung_attempt_counts_as_unsettled() {
    let dir = tempfile::tempdir().unwrap();
    let home = bare(&dir.path().join("home.git"));
    let (_volume, mut staged) = on_home(dir.path(), &home);
    let watch = staged.domains.home_watch().unwrap();
    assert_eq!(staged.outcome(), clean());
    let hook = home.join("hooks/pre-receive");
    let open = home.join("open");
    std::fs::write(
        &hook,
        format!(
            "#!/bin/sh\nwhile [ ! -e '{}' ]; do sleep 0.05; done\n",
            open.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    staged.save("a.txt", b"hangs\n");
    let deadline = Instant::now() + Duration::from_secs(30);
    while watch.unsettled_for() < Duration::from_millis(300) {
        assert!(
            Instant::now() < deadline,
            "the hung attempt was never counted"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    std::fs::write(&open, b"").unwrap();
    assert_eq!(staged.outcome(), clean());
    assert_eq!(watch.unsettled_for(), Duration::ZERO);
}

/// A remote-backed stop never settles with a fork that is not dropped
/// (forks do not move with their volume): it pushes what it has, then
/// refuses, naming the fork, so the cache and the fork's changes are kept.
/// Once the fork is ended (and dropped), the stop settles.
#[test]
fn a_settling_stop_refuses_while_a_fork_lives() {
    let dir = tempfile::tempdir().unwrap();
    let home = bare(&dir.path().join("home.git"));
    let (_volume, mut staged) = on_home(dir.path(), &home);
    let key = ForkKey::parse("k").unwrap();
    staged
        .domains
        .fork(
            TreeId::Root,
            Some(key.clone()),
            ForkSettings {
                landing: Landing::Automatic,
            },
        )
        .unwrap();
    staged.unstage();
    let refused = staged.domains.stop_settled(Duration::from_millis(100));
    assert!(
        matches!(&refused, Err(agentfs_service::ServiceError::ForksLive(forks)) if forks.len() == 1),
        "{refused:?}"
    );
    staged.domains.end_keyed(&key).unwrap();
    staged.domains.settle();
    staged
        .domains
        .stop_settled(Duration::from_millis(100))
        .unwrap();
}
