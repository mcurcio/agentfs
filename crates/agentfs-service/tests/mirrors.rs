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
use agentfs_contracts::remote::AlarmLabel;
use agentfs_contracts::replication::{MAJOR, Outcome, RetrySchedule};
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

/// `[remote "origin"]` at `url`, published as `branch` where given, synced
/// after every change.
fn origin(url: &str, branch: Option<&str>) -> String {
    let mut text = format!("[remote \"origin\"]\n\turl = {url}\n\tagentfsPushInterval = 0\n");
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
    // The found commit was fetched alone into the mirror's kept
    // repository, never into the volume's store.
    let found = &before[&prefixed("vol-a", "root")];
    let holds = |repo: &Path| {
        Command::new("git")
            .args(["--git-dir", repo.to_str().unwrap(), "cat-file", "-e", found])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .unwrap()
            .success()
    };
    assert!(holds(&vols.join("again/replication/origin.git")));
    assert!(!holds(&again.store()), "the store never holds it");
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
    // The volume row moved the same way: a mirror that is no home saves it
    // apart as any row; the root still lands.
    let volume_row = prefixed("vol-a", "rows/volume");
    let elsewhere = outside_commit(&remote, "a volume row from elsewhere");
    git(&remote, &["update-ref", &volume_row, &elsewhere]);
    staged.save("a.txt", b"6\n");
    staged.settle();
    let on_remote = refs(&remote);
    assert_eq!(on_remote[&volume_row], elsewhere);
    assert_eq!(on_remote[&root], staged.head());
    assert!(
        on_remote.contains_key(&prefixed(
            "vol-a",
            &format!("diverged/rows/volume/{elsewhere}")
        )),
        "{on_remote:?}"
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
                label: AlarmLabel::Unreachable,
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

/// A volume whose remote, a bare repository that logs each value its refs
/// take, is synced every `interval`.
fn spaced(dir: &Path, interval: &str) -> (PathBuf, Volume) {
    let remote = bare(&dir.join("remote.git"));
    git(&remote, &["config", "core.logAllRefUpdates", "always"]);
    let settings = format!(
        "[remote \"origin\"]\n\turl = {}\n\tagentfsPushInterval = {interval}\n",
        remote.display()
    );
    let volume = Volume::create(dir, "v", "vol-a", &settings);
    (remote, volume)
}

/// The values `vol-a`'s root took on `remote`, newest first.
fn synced(remote: &Path) -> Vec<String> {
    git(
        remote,
        &[
            "reflog",
            "show",
            "--format=%H",
            &prefixed("vol-a", "root"),
            "--",
        ],
    )
    .lines()
    .map(str::to_owned)
    .collect()
}

/// A change after the first sync waits out the interval, saved and built
/// meanwhile; the stop sends it without waiting.
#[test]
fn a_stop_sends_what_waits_for_the_interval() {
    let dir = tempfile::tempdir().unwrap();
    let (remote, volume) = spaced(dir.path(), "1h");
    let mut staged = volume.stage(QUICK);
    let deadline = Instant::now() + SETTLE;
    while staged.domains.mirrors()[0].last.is_none() {
        assert!(Instant::now() < deadline, "the first sync goes at once");
        std::thread::sleep(Duration::from_millis(10));
    }
    let first = synced(&remote);
    assert_eq!(first.len(), 1);
    for n in 0..5 {
        staged.save("a.txt", format!("{n}\n").as_bytes());
    }
    let head = staged.head();
    let _ = staged.domains.settle_mirrors(Duration::from_millis(500));
    assert_eq!(synced(&remote), first, "nothing before the interval's end");
    let began = Instant::now();
    staged.domains.stop_mirrors(Duration::from_secs(10));
    assert!(
        began.elapsed() < Duration::from_secs(8),
        "{:?}",
        began.elapsed()
    );
    assert_eq!(synced(&remote), [head, first[0].clone()]);
}

/// A sync larger than the remote takes in one push goes in steps, the
/// mirror's own. Mutation: bind the mirror without steps → refused.
#[test]
fn a_sync_over_the_remotes_largest_push_goes_in_steps() {
    let dir = tempfile::tempdir().unwrap();
    let (remote, volume) = spaced(dir.path(), "1h\n\tagentfsMaxPushSize = 30000");
    git(&remote, &["config", "receive.maxInputSize", "30000"]);
    let mut staged = volume.stage(QUICK);
    let deadline = Instant::now() + SETTLE;
    while staged.domains.mirrors()[0].last.is_none() {
        assert!(Instant::now() < deadline, "the first sync goes at once");
        std::thread::sleep(Duration::from_millis(10));
    }
    for n in 0..5_u8 {
        staged.save(
            &format!("{n}.bin"),
            &agentfs_test_home::random(n.into(), 15_000),
        );
    }
    let head = staged.head();
    staged.domains.stop_mirrors(Duration::from_secs(10));
    assert_eq!(synced(&remote).first(), Some(&head));
    let step = prefixed("vol-a", "steps/mirror/history");
    git(&remote, &["rev-parse", "--verify", &step]);
}

/// A volume that never stops saving is synced once an interval, each sync
/// with every save made since the last.
#[test]
fn a_busy_volume_syncs_once_an_interval() {
    let dir = tempfile::tempdir().unwrap();
    let (remote, volume) = spaced(dir.path(), "1s");
    let began = Instant::now();
    let mut staged = volume.stage(QUICK);
    let mut saves = 0;
    while began.elapsed() < Duration::from_millis(3500) {
        staged.save("a.txt", format!("{saves}\n").as_bytes());
        saves += 1;
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(staged.outcome(), clean());
    let most = began.elapsed().as_secs() + 1;
    let syncs = synced(&remote);
    assert_eq!(syncs[0], staged.head(), "the last save arrives");
    assert!(syncs.len() >= 3, "{} syncs", syncs.len());
    assert!(
        syncs.len() as u64 <= most,
        "{} syncs of {saves} saves in {:?}",
        syncs.len(),
        began.elapsed()
    );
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

/// Another writer moves the root while the push runs: the attempt fails
/// as `NonFastForward` and is retried, and the retry saves this volume's
/// root beside the writer's, never over it.
#[test]
fn a_lost_race_on_a_smart_remote_is_retried_not_overwritten() {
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
    let once = Arc::new(Mutex::new(true));
    server.before_receive_pack(move || {
        if std::mem::replace(&mut *once.lock().unwrap(), false) {
            git(&moved, &["update-ref", &name, &moving]);
        }
    });
    staged.save("a.txt", b"2\n");
    let deadline = Instant::now() + SETTLE;
    loop {
        match staged.outcome() {
            Outcome::Failed {
                label: AlarmLabel::NonFastForward,
                ..
            } if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            Outcome::Pushed {
                root_held: false,
                diverged,
                refused,
            } => {
                assert!(refused.is_empty(), "{refused:?}");
                assert_eq!(diverged[0].at.as_str(), root, "{diverged:?}");
                break;
            }
            other => panic!("{other:?}"),
        }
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
    // The base reached the remote: `held` may name it there.
    staged.settle();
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

/// A ref lock in `remote` for `name`, as a receive-pack killed inside its
/// ref update leaves one.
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

/// A stale lock left in the remote refuses its ref, which is reported and
/// left for an operator (docs/runbooks/stuck-pushes.md): no mirror removes
/// a lock, its own or another writer's, and the rest still land.
/// Mutation: drop the relisting and take the push's report → the root
/// counted as held, red.
#[test]
fn a_stale_lock_refuses_its_ref_and_is_left() {
    let dir = tempfile::tempdir().unwrap();
    let remote = bare(&dir.path().join("remote.git"));
    let volume = pushed_once(dir.path(), &remote);
    let before = refs(&remote)[&prefixed("vol-a", "root")].clone();
    let locks = [
        plant_lock(&remote, &prefixed("vol-a", "root")),
        plant_lock(&remote, &prefixed("vol-b", "root")),
        plant_lock(&remote, "refs/heads/main"),
    ];
    let mut staged = volume.stage(QUICK);
    staged.save("a.txt", b"2\n");
    match staged.outcome() {
        Outcome::Pushed {
            root_held: false,
            refused,
            ..
        } => {
            assert_eq!(refused.len(), 1, "{refused:?}");
            assert_eq!(refused[0].0.as_str(), prefixed("vol-a", "root"));
            assert!(refused[0].1.contains("lock"), "{refused:?}");
        }
        other => panic!("{other:?}"),
    }
    let head = staged.head();
    drop(staged);
    assert_eq!(refs(&remote)[&prefixed("vol-a", "root")], before);
    assert_ne!(before, head);
    for lock in &locks {
        assert!(lock.exists(), "{lock:?} is left");
    }
}

/// A mirror over SSH (OpenSSH, through the `git` program) lands the
/// volume's refs. Mutation: drop `ssh` from `protocol.allow` → git refuses
/// the transport, red.
#[test]
fn a_mirror_over_ssh_lands() {
    use agentfs_test_home::TestHome;
    use agentfs_test_home::ssh::SshClient;
    let dir = tempfile::tempdir().unwrap();
    let home = TestHome::new().unwrap();
    let client = SshClient::new(None).unwrap();
    let front = home.ssh(&client).unwrap();
    let known_hosts = dir.path().join("known_hosts");
    std::fs::write(&known_hosts, format!("{}\n", front.known_hosts_line())).unwrap();
    let config = format!(
        "[remote \"origin\"]\n\turl = {}\n\tagentfsPushInterval = 0\n\tagentfsSshKey = {}\n\tagentfsKnownHosts = {}\n",
        front.url(),
        client.key_file().display(),
        known_hosts.display()
    );
    let volume = Volume::create(dir.path(), "v", "vol-a", &config);
    let mut staged = volume.stage(QUICK);
    staged.save("a.txt", b"over ssh\n");
    assert_eq!(staged.outcome(), clean());
    assert_eq!(refs(home.path())[&prefixed("vol-a", "root")], staged.head());
}
