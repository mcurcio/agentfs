//! A volume's files branch through the service, on a real state area and a
//! real bare remote, a person working in an ordinary clone of it
//! (docs/branches.md): every assertion is read with the `git` program or
//! through a client's session.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use agentfs_contracts::TreeId;
use agentfs_contracts::caps::{LaunchCap, LaunchScope, Minter};
use agentfs_contracts::clients::{Access, FileOwner};
use agentfs_contracts::meta::{Attrs, Perm};
use agentfs_contracts::name::{ClientLabel, LauncherId, VolumeName};
use agentfs_contracts::pod::PodContext;
use agentfs_contracts::replication::RetrySchedule;
use agentfs_contracts::volume::{StartPoint, VolumeSpec};
use agentfs_engine::operator_settings::OperatorSettings;
use agentfs_engine::session::TreeSession;
use agentfs_service::{Domains, FilesBranchState, Launcher, init};

/// Fails a test whose branch never gets there; nothing waits this long.
const SETTLE: Duration = Duration::from_secs(30);

const FILE: Attrs = Attrs {
    perm: Perm::from_mode(0o644),
    owner: FileOwner {
        uid: 1000,
        gid: 1000,
    },
};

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
    Launcher::new(minter, cap, PodContext::default()).with_retry(RetrySchedule {
        base: Duration::from_millis(50),
        cap: Duration::from_millis(200),
    })
}

/// `git` in `dir` as a person, its output trimmed.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = git_out(dir, args);
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn git_out(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_AUTHOR_NAME", "A Person")
        .env("GIT_AUTHOR_EMAIL", "person@example.invalid")
        .env("GIT_COMMITTER_NAME", "A Person")
        .env("GIT_COMMITTER_EMAIL", "person@example.invalid")
        .args(args)
        .output()
        .unwrap()
}

/// A volume, its remote with a branch `main` holding a README, and a
/// person's clone.
struct Site {
    root: tempfile::TempDir,
    include: PathBuf,
}

impl Site {
    fn new() -> Self {
        Self::with(|_| {})
    }

    /// `seed` changes the first commit of `main` before the volume sees it.
    fn with(seed: impl FnOnce(&Path)) -> Self {
        let root = tempfile::tempdir().unwrap();
        let site = Self {
            include: root.path().join("remote.conf"),
            root,
        };
        let top = site.root.path();
        git(top, &["init", "-q", "--bare", "-b", "main", "remote.git"]);
        git(top, &["clone", "-q", "remote.git", "person"]);
        git(&site.person(), &["checkout", "-q", "-B", "main"]);
        std::fs::write(site.person().join("README"), "how to change it\n").unwrap();
        seed(&site.person());
        site.commit("start");
        git(&site.person(), &["push", "-q", "origin", "main"]);
        site.settings(FILES);
        let spec = VolumeSpec {
            id: None,
            name: VolumeName::parse("web").unwrap(),
            start: StartPoint::Empty,
            root_owner: None,
        };
        init(
            &site.state(),
            spec,
            &launcher(),
            std::slice::from_ref(&site.include),
        )
        .unwrap();
        site
    }

    fn settings(&self, keys: &str) {
        std::fs::write(
            &self.include,
            format!(
                "[remote \"origin\"]\n\turl = {}\n\t{keys}\n",
                self.remote().display()
            ),
        )
        .unwrap();
    }

    fn state(&self) -> PathBuf {
        self.root.path().join("state")
    }

    fn remote(&self) -> PathBuf {
        self.root.path().join("remote.git")
    }

    fn person(&self) -> PathBuf {
        self.root.path().join("person")
    }

    /// Everything in the person's clone committed: the commit.
    fn commit(&self, message: &str) -> String {
        git(&self.person(), &["add", "-A"]);
        git(&self.person(), &["commit", "-q", "-m", message]);
        git(&self.person(), &["rev-parse", "HEAD"])
    }

    /// A pull request merged: a branch from `main` as it is now with
    /// `change` made, merged into the remote's `main`, over whatever
    /// agentfs published meanwhile. The merge commit.
    fn merge(&self, change: impl FnOnce(&Path)) -> String {
        self.branch(change);
        self.merge_branch("change")
    }

    /// A pull request's branch, from `main` as it is now.
    fn branch(&self, change: impl FnOnce(&Path)) {
        let person = self.person();
        git(&person, &["fetch", "-q", "origin"]);
        git(&person, &["checkout", "-q", "-B", "change", "origin/main"]);
        change(&person);
        self.commit("change it");
    }

    fn merge_branch(&self, branch: &str) -> String {
        let person = self.person();
        loop {
            git(&person, &["fetch", "-q", "origin"]);
            git(&person, &["checkout", "-q", "-B", "main", "origin/main"]);
            git(
                &person,
                &["merge", "-q", "--no-ff", "-m", "Merge a change", branch],
            );
            let merged = git(&person, &["rev-parse", "HEAD"]);
            // agentfs may publish between the fetch and the push.
            if git_out(&person, &["push", "-q", "origin", "main"])
                .status
                .success()
            {
                return merged;
            }
        }
    }

    /// `path` as `main` shows it, none where it does not.
    fn shown(&self, path: &str) -> Option<String> {
        let out = git_out(&self.remote(), &["show", &format!("main:{path}")]);
        out.status
            .success()
            .then(|| String::from_utf8(out.stdout).unwrap())
    }

    /// Every publish's message on `main`, newest first.
    fn log(&self) -> String {
        git(
            &self.remote(),
            &["log", "--first-parent", "--format=%H %an%n%B", "main"],
        )
    }

    fn stage(&self) -> Live {
        let settings = OperatorSettings::read(&self.state()).unwrap();
        assert_eq!(settings.remotes().left_out, []);
        let mut domains = Domains::stage(&self.state(), launcher(), &settings).unwrap();
        let binding = domains
            .bind(
                TreeId::Root,
                ClientLabel::parse("app").unwrap(),
                Access::ReadWrite,
                PodContext::default(),
            )
            .unwrap();
        let session = domains.sessions().session(binding.session).unwrap();
        domains.follow_branches().unwrap();
        Live { domains, session }
    }
}

/// The volume served, and the workload's session in it.
struct Live {
    domains: Domains,
    session: TreeSession,
}

impl Live {
    fn save(&self, name: &str, bytes: &str) {
        let handle = {
            let mut guard = self.session.lock().unwrap();
            let handle = guard.write_open(name, Some(FILE)).unwrap();
            guard.write(handle, 0, bytes.as_bytes(), false).unwrap();
            handle
        };
        self.session.close(handle).unwrap();
    }

    fn mkdir(&self, name: &str) {
        let mut guard = self.session.lock().unwrap();
        guard
            .mkdir(
                name,
                Attrs {
                    perm: Perm::from_mode(0o755),
                    owner: FILE.owner,
                },
            )
            .unwrap();
    }

    fn state(&self) -> FilesBranchState {
        let statuses = self.domains.files_branches();
        assert_eq!(statuses.len(), 1);
        statuses[0].state.clone()
    }

    /// `path` as the workload reads it.
    fn read(&self, path: &str) -> Option<String> {
        let version = {
            let recording = self.domains.sessions().recording();
            recording.settle().unwrap();
            recording.head_commit(TreeId::Root).unwrap()
        };
        let recording = self.domains.sessions().recording();
        let file = recording
            .plain_files(version)
            .unwrap()
            .into_iter()
            .find(|file| file.path.as_str() == path)?;
        let out = git_out(
            &agentfs_engine::built_refs::BuiltRefs::new(recording).store(),
            &["cat-file", "blob", &file.blob.to_string()],
        );
        assert!(out.status.success(), "{out:?}");
        Some(String::from_utf8(out.stdout).unwrap())
    }

    /// Waits until `done`; a failure says what the branch was doing.
    fn until(&self, what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + SETTLE;
        while !done() {
            assert!(
                Instant::now() < deadline,
                "{what}: never; the branch is {:?}",
                self.state()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Waits until the branch shows the live files and every verdict, its
    /// newest commit agentfs's own: a person's shows its files before they
    /// are live.
    fn until_shown(&self, site: &Site, path: &str, bytes: &str) {
        self.until(&format!("{path} shown as {bytes:?}"), || {
            site.shown(&format!("config/{path}")).as_deref() == Some(bytes)
                && git(&site.remote(), &["log", "-1", "--format=%an", "main"]) == "agentfs"
                && self.state() == FilesBranchState::UpToDate
        });
    }
}

const FILES: &str = "agentfsFilesBranch = main\n\tagentfsFilesFolder = config\n\tagentfsFilesCheck = 1s\n\t\
     agentfsPushInterval = 0";
const LINES: &str = "one\ntwo\nthree\nfour\nfive\nsix\nseven\n";

fn with_line(text: &str, from: &str, to: &str) -> String {
    assert!(text.contains(from), "{from:?} is not in {text:?}");
    text.replace(from, to)
}

fn edit(repo: &Path, path: &str, from: &str, to: &str) {
    let path = repo.join(path);
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(path, with_line(&text, from, to)).unwrap();
}

/// Step 1: a save reaches `main` as plain files, beside what the branch
/// holds outside the folder, and history is untouched by it.
#[test]
fn a_save_reaches_main_as_plain_files() {
    let site = Site::new();
    let live = site.stage();
    live.mkdir("site");
    live.save("app.conf", LINES);
    live.save("site/home.conf", "title\n");
    live.until_shown(&site, "site/home.conf", "title\n");
    live.until_shown(&site, "app.conf", LINES);
    assert_eq!(site.shown("README").unwrap(), "how to change it\n");
    assert_eq!(
        git(&site.remote(), &["ls-tree", "-r", "--name-only", "main"]),
        "README\nconfig/app.conf\nconfig/site/home.conf"
    );
    let log = site.log();
    assert!(log.contains("agentfs\nPublish the live files\n"), "{log}");
    git(&site.remote(), &["fsck", "--strict"]);
}

/// Step 2: a merge lands beside an edit the workload made meanwhile, and
/// the branch then shows both and says so.
#[test]
fn a_merge_lands_beside_a_live_edit() {
    let site = Site::new();
    let live = site.stage();
    live.save("app.conf", LINES);
    live.until_shown(&site, "app.conf", LINES);

    site.branch(|repo| edit(repo, "config/app.conf", "two", "TWO"));
    let ours = with_line(LINES, "six", "SIX");
    live.save("app.conf", &ours);
    let merged = site.merge_branch("change");

    let both = with_line(&ours, "two", "TWO");
    live.until("the merge is live", || {
        live.read("app.conf").as_deref() == Some(&both)
    });
    live.until_shown(&site, "app.conf", &both);
    let verdict = format!("Agentfs-Verdict: {merged} landed");
    live.until("its verdict", || site.log().contains(&verdict));
}

/// Step 3: after a restart, with a merge made while nothing served the
/// volume, merges land as before, one over the first's line included.
#[test]
fn after_a_restart_a_second_merge_lands_over_the_firsts_line() {
    let site = Site::new();
    let live = site.stage();
    live.save("app.conf", LINES);
    live.until_shown(&site, "app.conf", LINES);
    drop(live);

    site.merge(|repo| edit(repo, "config/app.conf", "two", "TWO"));
    let live = site.stage();
    let first = with_line(LINES, "two", "TWO");
    live.until_shown(&site, "app.conf", &first);
    drop(live);

    let live = site.stage();
    live.save("other.conf", "x\n");
    live.until_shown(&site, "other.conf", "x\n");
    site.merge(|repo| edit(repo, "config/app.conf", "TWO", "2"));
    let second = with_line(&first, "TWO", "2");
    live.until("the second merge is live", || {
        live.read("app.conf").as_deref() == Some(&second)
    });
    live.until_shown(&site, "app.conf", &second);
}

/// A save after a publish waits out the remote's interval; a merge is
/// answered at once, the save with it.
#[test]
fn a_publish_waits_out_the_interval_unless_it_answers_a_merge() {
    let site = Site::new();
    site.settings(&FILES.replace("agentfsPushInterval = 0", "agentfsPushInterval = 1h"));
    let live = site.stage();
    live.until("the first publish", || {
        live.state() == FilesBranchState::UpToDate
    });
    live.save("app.conf", LINES);
    live.until("the save waits", || {
        live.state() == FilesBranchState::Resting
    });
    // Past a check of the branch, which publishes nothing.
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(live.state(), FilesBranchState::Resting);
    assert_eq!(site.shown("config/app.conf"), None);

    let merged = site.merge(|repo| {
        std::fs::create_dir_all(repo.join("config")).unwrap();
        std::fs::write(repo.join("config/other.conf"), "theirs\n").unwrap();
    });
    live.until_shown(&site, "app.conf", LINES);
    assert_eq!(live.read("other.conf").as_deref(), Some("theirs\n"));
    assert!(
        site.log()
            .contains(&format!("Agentfs-Verdict: {merged} landed"))
    );
}

/// A check that finds the remote away is made again on the retry schedule,
/// so a merge made after it waits for no interval.
#[test]
fn a_failed_check_holds_no_merge_for_the_interval() {
    let site = Site::new();
    site.settings(&FILES.replace("agentfsPushInterval = 0", "agentfsPushInterval = 1h"));
    let live = site.stage();
    live.until("the first publish", || {
        live.state() == FilesBranchState::UpToDate
    });
    let away = site.root.path().join("away.git");
    std::fs::rename(site.remote(), &away).unwrap();
    live.until("a check fails", || {
        matches!(live.state(), FilesBranchState::Failed(_))
    });
    std::fs::rename(&away, site.remote()).unwrap();
    let merged = site.merge(|repo| {
        std::fs::create_dir_all(repo.join("config")).unwrap();
        std::fs::write(repo.join("config/other.conf"), "theirs\n").unwrap();
    });
    let verdict = format!("Agentfs-Verdict: {merged} landed");
    live.until("its verdict", || site.log().contains(&verdict));
}

/// The cache of the branch is one: a start without it goes on from the row.
#[test]
fn a_lost_cache_of_the_branch_loses_nothing() {
    let site = Site::new();
    let live = site.stage();
    live.save("app.conf", LINES);
    live.until_shown(&site, "app.conf", LINES);
    drop(live);
    std::fs::remove_dir_all(site.state().join("branches")).unwrap();
    site.merge(|repo| edit(repo, "config/app.conf", "two", "TWO"));
    let live = site.stage();
    live.until_shown(&site, "app.conf", &with_line(LINES, "two", "TWO"));
}

/// Step 4: a merge that changes a line the workload changed too lands
/// nothing, not even its other file; the branch goes back to the live files,
/// says why, and holds the change again on a retry branch, from which a
/// fixed one lands.
#[test]
fn a_clash_is_refused_whole_and_can_be_tried_again() {
    let site = Site::new();
    let live = site.stage();
    live.save("app.conf", LINES);
    live.save("other.conf", "x\n");
    live.until_shown(&site, "other.conf", "x\n");

    // Merged before agentfs shows the workload's edit: git sees no clash.
    drop(live);
    let merged = site.merge(|repo| {
        edit(repo, "config/app.conf", "two", "theirs");
        std::fs::write(repo.join("config/other.conf"), "y\n").unwrap();
    });
    let ours = with_line(LINES, "two", "ours");
    // The edit is recorded with no branch served, then the branch is.
    site.settings("agentfsPush = branch");
    let offline = Domains::stage(
        &site.state(),
        launcher(),
        &OperatorSettings::read(&site.state()).unwrap(),
    );
    save_offline(offline.unwrap(), "app.conf", &ours);
    site.settings(FILES);
    let live = site.stage();
    live.until_shown(&site, "app.conf", &ours);
    assert_eq!(live.read("app.conf").unwrap(), ours);
    assert_eq!(live.read("other.conf").unwrap(), "x\n");
    assert_eq!(site.shown("config/other.conf").unwrap(), "x\n");

    let retry = format!("agentfs-retry/{merged}");
    let log = site.log();
    for line in [
        format!("Agentfs-Verdict: {merged} held conflict"),
        format!("Try again: {retry}"),
    ] {
        assert!(log.contains(&line), "{line:?} in {log}");
    }
    assert!(log.contains("\"app.conf\""), "{log}");
    // The retry branch: the person's change, by them, on what it was made on.
    let show = |rev: &str, format: &str| {
        git(
            &site.remote(),
            &["show", "-s", &format!("--format={format}"), rev],
        )
    };
    assert_eq!(show(&retry, "%an"), "A Person");
    assert_eq!(
        git(
            &site.remote(),
            &["diff", "--name-only", &format!("{retry}^"), &retry]
        ),
        "config/app.conf\nconfig/other.conf"
    );

    // Tried again: main merged into it, the clash settled by the person.
    let person = site.person();
    git(&person, &["fetch", "-q", "origin"]);
    git(
        &person,
        &["checkout", "-q", "-B", "change", &format!("origin/{retry}")],
    );
    let clash = git_out(&person, &["merge", "-q", "origin/main"]);
    assert!(!clash.status.success(), "git shows the clash");
    let settled = with_line(LINES, "two", "agreed");
    std::fs::write(person.join("config/app.conf"), &settled).unwrap();
    site.commit("settle it");
    site.merge_branch("change");
    live.until_shown(&site, "app.conf", &settled);
    assert_eq!(live.read("other.conf").unwrap(), "y\n");
}

fn save_offline(domains: Domains, name: &str, bytes: &str) {
    let mut domains = domains;
    let binding = domains
        .bind(
            TreeId::Root,
            ClientLabel::parse("app").unwrap(),
            Access::ReadWrite,
            PodContext::default(),
        )
        .unwrap();
    let session = domains.sessions().session(binding.session).unwrap();
    Live { domains, session }.save(name, bytes);
}

/// Whole files come and go: a new folder, a link, an executable, a removal.
#[test]
fn a_merge_adds_removes_and_links_files() {
    let site = Site::new();
    let live = site.stage();
    live.save("app.conf", LINES);
    live.save("old.conf", "x\n");
    live.until_shown(&site, "old.conf", "x\n");
    site.merge(|repo| {
        let config = repo.join("config");
        std::fs::remove_file(config.join("old.conf")).unwrap();
        std::fs::create_dir_all(config.join("a/b")).unwrap();
        std::fs::write(config.join("a/b/new.conf"), "new\n").unwrap();
        std::os::unix::fs::symlink("app.conf", config.join("link")).unwrap();
        std::fs::write(config.join("run"), "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(
            config.join("run"),
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
    });
    live.until("it is live", || {
        live.read("a/b/new.conf").as_deref() == Some("new\n")
    });
    live.until_shown(&site, "a/b/new.conf", "new\n");
    assert_eq!(live.read("old.conf"), None);
    assert_eq!(live.read("link").unwrap(), "app.conf");
    let modes = git(
        &site.remote(),
        &["ls-tree", "--format=%(objectmode) %(path)", "main:config"],
    );
    assert_eq!(modes, "040000 a\n100644 app.conf\n120000 link\n100755 run");
}

/// A commit with a path no volume can hold lands nothing and says which; one
/// that touches nothing in the folder is no change at all.
#[test]
fn an_unsupported_path_refuses_the_whole_and_other_folders_are_not_ours() {
    let site = Site::new();
    let live = site.stage();
    live.save("app.conf", LINES);
    live.until_shown(&site, "app.conf", LINES);

    let person = site.person();
    let before = site.merge(|repo| std::fs::write(repo.join("README"), "new\n").unwrap());
    let refused = site.merge(|repo| {
        edit(repo, "config/app.conf", "two", "TWO");
        let head = git(repo, &["rev-parse", "HEAD"]);
        git(
            repo,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{head},config/module"),
            ],
        );
        std::fs::create_dir(repo.join("config/module")).unwrap();
        git(repo, &["add", "config/app.conf"]);
        git(repo, &["commit", "-q", "-m", "a submodule"]);
        std::fs::write(repo.join("note"), "x\n").unwrap();
    });
    let verdict = format!("Agentfs-Verdict: {refused} held unsupported");
    live.until("its verdict", || site.log().contains(&verdict));
    live.until_shown(&site, "app.conf", LINES);
    assert_eq!(live.read("app.conf").unwrap(), LINES);
    assert_eq!(site.shown("README").unwrap(), "new\n");
    assert_eq!(site.shown("config/module"), None);
    assert!(site.log().contains("\"module\""));
    assert!(!site.log().contains(&format!("Agentfs-Verdict: {before}")));
    drop(person);
}

/// A folder someone else filled is never written over; once it is removed
/// the branch goes on by itself.
#[test]
fn a_taken_folder_stops_until_it_is_freed() {
    let site = Site::with(|repo| {
        std::fs::create_dir(repo.join("config")).unwrap();
        std::fs::write(repo.join("config/theirs"), "x\n").unwrap();
    });
    let live = site.stage();
    live.save("app.conf", LINES);
    live.until("it stops", || {
        matches!(live.state(), FilesBranchState::Stopped(_))
    });
    assert_eq!(site.shown("config/theirs").unwrap(), "x\n");
    site.merge(|repo| std::fs::remove_file(repo.join("config/theirs")).unwrap());
    live.until_shown(&site, "app.conf", LINES);
}

/// Merges and saves with no pause between them: every merged file is live
/// and shown in the end, and so is every save.
#[test]
fn merges_and_saves_at_once_all_arrive() {
    let site = Site::new();
    let live = site.stage();
    live.save("app.conf", LINES);
    live.until_shown(&site, "app.conf", LINES);
    for n in 0..5 {
        live.save(&format!("ours{n}"), "x\n");
        site.merge(|repo| std::fs::write(repo.join(format!("config/theirs{n}")), "y\n").unwrap());
        live.save(&format!("ours{n}"), "z\n");
    }
    for n in 0..5 {
        live.until_shown(&site, &format!("theirs{n}"), "y\n");
        live.until_shown(&site, &format!("ours{n}"), "z\n");
        assert_eq!(live.read(&format!("theirs{n}")).unwrap(), "y\n");
    }
    assert!(!site.log().contains("held"), "{}", site.log());
}

/// Two merges waiting at once, the first refused for a line the workload
/// changed too: the second, over the first's own line, is judged on what it
/// was made on, as a fork made on a refused fork is: its own line lands and
/// the refused one, which its files hold too, does not.
#[test]
fn a_merge_over_a_refused_one_is_judged_on_it() {
    let site = Site::new();
    let live = site.stage();
    live.save("app.conf", LINES);
    live.until_shown(&site, "app.conf", LINES);
    drop(live);
    let first = site.merge(|repo| edit(repo, "config/app.conf", "two", "theirs"));
    let second = site.merge(|repo| {
        edit(repo, "config/app.conf", "six", "SIX");
        std::fs::write(repo.join("config/new.conf"), "new\n").unwrap();
    });
    let ours = with_line(LINES, "two", "ours");
    site.settings("agentfsPush = branch");
    let settings = OperatorSettings::read(&site.state()).unwrap();
    let offline = Domains::stage(&site.state(), launcher(), &settings).unwrap();
    save_offline(offline, "app.conf", &ours);
    site.settings(FILES);
    let live = site.stage();
    live.until_shown(&site, "new.conf", "new\n");
    live.until_shown(&site, "app.conf", &with_line(&ours, "six", "SIX"));
    let log = site.log();
    for line in [
        format!("Agentfs-Verdict: {first} held conflict"),
        format!("Agentfs-Verdict: {second} landed"),
    ] {
        assert!(log.contains(&line), "{line:?} in {log}");
    }
}

/// A branch that merged `main` and then took its place: what it brought is
/// judged as one change.
#[test]
fn a_branch_that_took_mains_place_is_judged_as_one() {
    let site = Site::new();
    let live = site.stage();
    live.save("app.conf", LINES);
    live.until_shown(&site, "app.conf", LINES);
    let person = site.person();
    // From before the last publish, merged with it, pushed as main itself.
    git(&person, &["fetch", "-q", "origin"]);
    git(&person, &["checkout", "-q", "-B", "side", "origin/main^"]);
    std::fs::write(person.join("note"), "x\n").unwrap();
    site.commit("a note");
    git(
        &person,
        &["merge", "-q", "-m", "take main in", "origin/main"],
    );
    edit(&person, "config/app.conf", "two", "TWO");
    let tip = site.commit("change it");
    git(&person, &["push", "-q", "origin", "side:main"]);
    live.until_shown(&site, "app.conf", &with_line(LINES, "two", "TWO"));
    assert_eq!(site.shown("note").unwrap(), "x\n");
    let verdict = format!("Agentfs-Verdict: {tip} landed");
    live.until("its verdict", || site.log().contains(&verdict));
}

/// A change that leaves the live files as they are is told as landed: one
/// that takes back a path that was refused, and a branch in `main`'s place
/// that made a change and undid it.
#[test]
fn a_change_that_undoes_another_has_its_verdict() {
    let site = Site::new();
    let live = site.stage();
    live.save("app.conf", LINES);
    live.until_shown(&site, "app.conf", LINES);
    drop(live);
    let person = site.person();
    let refused = site.merge(|repo| {
        let head = git(repo, &["rev-parse", "HEAD"]);
        let module = format!("160000,{head},config/module");
        std::fs::create_dir(repo.join("config/module")).unwrap();
        git(repo, &["update-index", "--add", "--cacheinfo", &module]);
    });
    let undone = site.merge(|repo| {
        git(repo, &["rm", "-q", "--cached", "config/module"]);
        std::fs::remove_dir(repo.join("config/module")).unwrap();
    });
    let live = site.stage();
    let verdict = format!("Agentfs-Verdict: {refused} held unsupported");
    live.until("the refusal", || site.log().contains(&verdict));
    let verdict = format!("Agentfs-Verdict: {undone} landed");
    live.until("its undoing", || site.log().contains(&verdict));

    git(&person, &["fetch", "-q", "origin"]);
    git(&person, &["checkout", "-q", "-B", "side", "origin/main^"]);
    edit(&person, "config/app.conf", "two", "TWO");
    let there = site.commit("there");
    edit(&person, "config/app.conf", "TWO", "two");
    site.commit("and back");
    git(
        &person,
        &["merge", "-q", "-m", "take main in", "origin/main"],
    );
    git(&person, &["push", "-q", "origin", "side:main"]);
    let verdict = format!("Agentfs-Verdict: {there} landed");
    live.until("the side's verdict", || site.log().contains(&verdict));
    live.until_shown(&site, "app.conf", LINES);
}

/// Whether this process runs a files branch's thread (a thread's name is cut
/// to 15 bytes).
fn following() -> bool {
    std::fs::read_dir("/proc/self/task")
        .unwrap()
        .filter_map(|task| std::fs::read_to_string(task.unwrap().path().join("comm")).ok())
        .any(|name| name.trim() == "tree-branch-ori")
}

/// The branch is followed only once the start's own changes are done, and no
/// longer once the stop's last push begins: nothing of it lands in between.
#[test]
fn it_is_followed_from_the_starts_end_to_the_last_push() {
    let site = Site::new();
    let settings = OperatorSettings::read(&site.state()).unwrap();
    let mut domains = Domains::stage(&site.state(), launcher(), &settings).unwrap();
    assert!(!following());
    assert_eq!(
        domains.files_branches()[0].state,
        FilesBranchState::Starting
    );
    domains.follow_branches().unwrap();
    // A thread names itself once it runs.
    let deadline = Instant::now() + SETTLE;
    while !following() {
        assert!(Instant::now() < deadline, "never followed");
        std::thread::sleep(Duration::from_millis(5));
    }
    domains.stop_mirrors(Duration::ZERO);
    // A joined thread's entry in /proc goes a moment after the join.
    let deadline = Instant::now() + SETTLE;
    while following() {
        assert!(Instant::now() < deadline, "still followed");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A remote that takes connections and never answers holds no stop, whether
/// the branch or the mirror asks it.
#[test]
fn a_silent_remote_never_holds_the_stop() {
    let site = Site::new();
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/remote.git", silent.local_addr().unwrap());
    std::fs::write(
        &site.include,
        format!("[remote \"origin\"]\n\turl = {url}\n\t{FILES}\n"),
    )
    .unwrap();
    let settings = OperatorSettings::read(&site.state()).unwrap();
    let mut domains = Domains::stage(&site.state(), launcher(), &settings).unwrap();
    domains.follow_branches().unwrap();
    // One call each, held open: the mirror's and the branch's.
    let _asking = [silent.accept().unwrap(), silent.accept().unwrap()];
    let began = Instant::now();
    domains.stop_mirrors(Duration::from_millis(200));
    drop(domains);
    let took = began.elapsed();
    assert!(took < Duration::from_secs(4), "{took:?}");
    assert!(!following());
}

/// A file someone puts in the folder's place while there is nothing to show
/// is taken away once, not again and again.
#[test]
fn a_file_in_the_place_of_an_empty_folder_is_removed_once() {
    let site = Site::new();
    let live = site.stage();
    live.until("the first publish", || {
        live.state() == FilesBranchState::UpToDate
    });
    let theirs = site.merge(|repo| std::fs::write(repo.join("config"), "x\n").unwrap());
    let verdict = format!("Agentfs-Verdict: {theirs} held unsupported");
    live.until("its verdict", || site.log().contains(&verdict));
    live.until("it is settled", || {
        live.state() == FilesBranchState::UpToDate
    });
    let tip = git(&site.remote(), &["rev-parse", "main"]);
    assert_eq!(site.shown("config"), None);
    // Two checks later nothing was added.
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(git(&site.remote(), &["rev-parse", "main"]), tip);
}

/// A hook on the remote that runs `script` before a branch moves to `$new`.
fn hook(site: &Site, script: &str) {
    let path = site.remote().join("hooks/pre-receive");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        format!(
            "#!/bin/sh\nwhile read old new ref; do\ncase $ref in refs/heads/*) ;; *) continue ;; esac\n\
             {script}\ndone\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
}

/// A publish is in the volume's record before the branch can hold it, so a
/// crash at any point of the push finds it again.
#[test]
fn a_publish_is_recorded_before_it_is_pushed() {
    use agentfs_contracts::ports::BranchStore as _;
    let site = Site::new();
    let top = site.root.path().display().to_string();
    hook(
        &site,
        &format!(
            "echo $new > {top}/pushed.tmp; mv {top}/pushed.tmp {top}/pushed
             while [ ! -e {top}/go ]; do sleep 0.05; done"
        ),
    );
    let live = site.stage();
    live.save("app.conf", LINES);
    let pushed = site.root.path().join("pushed");
    live.until("a push begins", || pushed.exists());
    let commit = std::fs::read_to_string(&pushed).unwrap();
    let store = agentfs_engine::store::TreeStore::new(live.domains.sessions().recording().clone());
    let sending = store.load().unwrap().unwrap().sending.unwrap();
    assert_eq!(sending.commit.to_string(), commit.trim());
    std::fs::write(site.root.path().join("go"), "").unwrap();
    live.until_shown(&site, "app.conf", LINES);
}

/// A refusal not told yet when the branch was started over and the cache
/// lost: it is told without its retry branch, whose commit is nowhere.
#[test]
fn a_refused_commit_that_is_nowhere_any_more_is_told_without_its_branch() {
    let site = Site::new();
    let start = git(&site.remote(), &["rev-parse", "main"]);
    let live = site.stage();
    live.save("app.conf", LINES);
    live.until_shown(&site, "app.conf", LINES);
    drop(live);
    let refused = site.merge(|repo| {
        std::fs::remove_dir_all(repo.join("config")).unwrap();
        std::fs::write(repo.join("config"), "x\n").unwrap();
    });
    hook(&site, "exit 1");
    let live = site.stage();
    live.until("the publish is refused", || {
        matches!(live.state(), FilesBranchState::Failed(_))
    });
    drop(live);
    std::fs::remove_file(site.remote().join("hooks/pre-receive")).unwrap();
    git(&site.remote(), &["update-ref", "refs/heads/main", &start]);
    std::fs::remove_dir_all(site.state().join("branches")).unwrap();
    let live = site.stage();
    live.until_shown(&site, "app.conf", LINES);
    let log = site.log();
    let verdict = format!("Agentfs-Verdict: {refused} held unsupported");
    assert!(log.contains(&verdict), "{log}");
    assert!(!log.contains("Try again"), "{log}");
}

/// A merge to a file the workload holds open for writing waits for its close,
/// and the branch says it waits.
#[test]
fn a_merge_waits_for_a_file_held_open() {
    let site = Site::new();
    let live = site.stage();
    live.save("app.conf", LINES);
    live.until_shown(&site, "app.conf", LINES);
    let handle = {
        let mut guard = live.session.lock().unwrap();
        let handle = guard.write_open("app.conf", Some(FILE)).unwrap();
        let ours = with_line(LINES, "six", "SIX");
        guard.write(handle, 0, ours.as_bytes(), false).unwrap();
        handle
    };
    site.merge(|repo| edit(repo, "config/app.conf", "two", "TWO"));
    live.until("it waits", || live.state() == FilesBranchState::Landing);
    live.session.close(handle).unwrap();
    let both = with_line(&with_line(LINES, "six", "SIX"), "two", "TWO");
    live.until_shown(&site, "app.conf", &both);
}

/// [`FILES`] with the patterns `patterns`.
fn choosing(patterns: &[&str]) -> String {
    patterns.iter().fold(FILES.to_owned(), |keys, pattern| {
        format!("{keys}\n\tagentfsFilesPattern = {pattern}")
    })
}

/// The branch shows the files its patterns choose and no others: a save of
/// another is recorded and makes no publish, and a merge that touches one
/// lands nothing, its other file included.
///
/// Mutations: choose every file → `app.log` is shown; publish when any file
/// changed → a second publish; admit every path → `new.log` lands.
#[test]
fn a_branch_shows_and_takes_only_what_its_patterns_choose() {
    let site = Site::new();
    site.settings(&choosing(&["*", "!*.log", "!cache/"]));
    let live = site.stage();
    live.mkdir("cache");
    live.save("cache/a", "x\n");
    live.save("app.log", "x\n");
    live.save("app.conf", LINES);
    live.until_shown(&site, "app.conf", LINES);
    let files = || git(&site.remote(), &["ls-tree", "-r", "--name-only", "main"]);
    assert_eq!(files(), "README\nconfig/app.conf");

    let tip = git(&site.remote(), &["rev-parse", "main"]);
    for n in 0..5 {
        live.save("app.log", &format!("{n}\n"));
    }
    // Past a check of the branch: nothing to publish.
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(live.state(), FilesBranchState::UpToDate);
    assert_eq!(git(&site.remote(), &["rev-parse", "main"]), tip);

    let refused = site.merge(|repo| {
        edit(repo, "config/app.conf", "two", "TWO");
        std::fs::write(repo.join("config/new.log"), "theirs\n").unwrap();
    });
    let verdict = format!("Agentfs-Verdict: {refused} held unsupported");
    live.until("its verdict", || site.log().contains(&verdict));
    live.until_shown(&site, "app.conf", LINES);
    assert!(site.log().contains("\"new.log\""), "{}", site.log());
    assert_eq!(live.read("new.log"), None);
    assert_eq!(live.read("app.conf").unwrap(), LINES);

    site.merge(|repo| edit(repo, "config/app.conf", "two", "TWO"));
    let edited = with_line(LINES, "two", "TWO");
    live.until("it is live", || {
        live.read("app.conf").as_ref() == Some(&edited)
    });
    assert_eq!(live.read("app.log").as_deref(), Some("4\n"));
}

/// Patterns changed between two starts: a file no longer chosen leaves the
/// branch and stays live, and one chosen now is shown.
#[test]
fn changed_patterns_change_the_branch_and_no_live_file() {
    let site = Site::new();
    site.settings(&choosing(&["a"]));
    let live = site.stage();
    live.save("a", "a\n");
    live.save("b", "b\n");
    live.until_shown(&site, "a", "a\n");
    assert_eq!(site.shown("config/b"), None);
    drop(live);
    site.settings(&choosing(&["b"]));
    let live = site.stage();
    live.until_shown(&site, "b", "b\n");
    assert_eq!(site.shown("config/a"), None);
    assert_eq!(live.read("a").as_deref(), Some("a\n"));
}

/// A file someone adds where the live files hold one the branch did not show
/// them is refused, never written over: its author could not see it.
///
/// Mutation: admit it → the live file holds theirs.
#[test]
fn a_new_file_over_one_the_branch_did_not_show_is_refused() {
    let site = Site::new();
    site.settings(&choosing(&["a"]));
    let live = site.stage();
    live.save("a", "a\n");
    live.save("b", "ours\n");
    live.until_shown(&site, "a", "a\n");
    drop(live);
    let refused = site.merge(|repo| std::fs::write(repo.join("config/b"), "theirs\n").unwrap());
    site.settings(&choosing(&["a", "b"]));
    let live = site.stage();
    live.until_shown(&site, "b", "ours\n");
    assert_eq!(live.read("b").as_deref(), Some("ours\n"));
    assert!(
        site.log()
            .contains(&format!("Agentfs-Verdict: {refused} held unsupported"))
    );
}

/// A second commit over one refused for writing over a file its author could
/// not see is refused too, an edit of that file or its removal: the live
/// file still holds what neither author saw.
///
/// Mutation: compare only files new in the commit → the live file is theirs,
/// or gone.
#[test]
fn a_file_the_branch_did_not_show_outlives_every_commit_over_it() {
    for second in [Some("theirs two\n"), None] {
        let site = Site::new();
        site.settings(&choosing(&["a"]));
        let live = site.stage();
        live.save("a", "a\n");
        live.save("b", "ours\n");
        live.until_shown(&site, "a", "a\n");
        drop(live);
        site.merge(|repo| std::fs::write(repo.join("config/b"), "theirs\n").unwrap());
        let last = site.merge(|repo| {
            let b = repo.join("config/b");
            match second {
                Some(bytes) => std::fs::write(b, bytes).unwrap(),
                None => std::fs::remove_file(b).unwrap(),
            }
        });
        site.settings(&choosing(&["a", "b"]));
        let live = site.stage();
        live.until_shown(&site, "b", "ours\n");
        assert_eq!(live.read("b").as_deref(), Some("ours\n"), "{second:?}");
        let verdict = format!("Agentfs-Verdict: {last} held unsupported");
        assert!(site.log().contains(&verdict), "{second:?}: {}", site.log());
    }
}

/// A commit that takes back a refused file lands, with the rest it changed.
///
/// Mutation: refuse every path no pattern chooses → it is refused as well.
#[test]
fn undoing_a_refused_file_lands_with_the_rest_of_its_commit() {
    let site = Site::new();
    site.settings(&choosing(&["*", "!*.log"]));
    let live = site.stage();
    live.save("app.conf", LINES);
    live.until_shown(&site, "app.conf", LINES);
    drop(live);
    let refused = site.merge(|repo| std::fs::write(repo.join("config/x.log"), "x\n").unwrap());
    let undone = site.merge(|repo| {
        std::fs::remove_file(repo.join("config/x.log")).unwrap();
        edit(repo, "config/app.conf", "two", "TWO");
    });
    let live = site.stage();
    let edited = with_line(LINES, "two", "TWO");
    live.until("its verdict", || {
        site.log()
            .contains(&format!("Agentfs-Verdict: {undone} landed"))
    });
    assert!(
        site.log()
            .contains(&format!("Agentfs-Verdict: {refused} held unsupported"))
    );
    assert_eq!(live.read("app.conf").as_ref(), Some(&edited));
}

/// A file turned into a link by a commit, and back, lands: git tells it as a
/// removal and an addition of one path.
///
/// Mutation: take that file for one its author did not see → refused.
#[test]
fn a_file_made_a_link_and_back_lands() {
    let site = Site::new();
    let live = site.stage();
    live.save("a", "a\n");
    live.save("b", "b\n");
    live.until("both are shown", || {
        site.shown("config/a").is_some() && site.shown("config/b").is_some()
    });
    let landed = |made: &str| {
        let verdict = format!("Agentfs-Verdict: {made} ");
        live.until("its verdict", || site.log().contains(&verdict));
        assert!(
            site.log().contains(&format!("{verdict}landed")),
            "{}",
            site.log()
        );
    };
    landed(&site.merge(|repo| {
        std::fs::remove_file(repo.join("config/a")).unwrap();
        std::os::unix::fs::symlink("b", repo.join("config/a")).unwrap();
    }));
    landed(&site.merge(|repo| {
        std::fs::remove_file(repo.join("config/a")).unwrap();
        std::fs::write(repo.join("config/a"), "again\n").unwrap();
    }));
    assert_eq!(live.read("a").as_deref(), Some("again\n"));
}

/// A publish recorded under other patterns and lost with the cache is made
/// again as it was, so one that arrives late is known for agentfs's own.
///
/// Mutation: make it with the patterns of now → another commit is sent.
#[test]
fn a_recorded_publish_is_made_again_by_the_patterns_it_was_made_by() {
    let site = Site::new();
    let pushed = site.root.path().join("pushed");
    let top = site.root.path().display().to_string();
    site.settings(&choosing(&["a"]));
    hook(
        &site,
        &format!("echo $new > {top}/pushed.tmp; mv {top}/pushed.tmp {top}/pushed; exit 1"),
    );
    let live = site.stage();
    live.save("a", "a\n");
    live.save("b", "b\n");
    live.until("a push is refused", || pushed.exists());
    drop(live);
    let first = std::fs::read_to_string(&pushed).unwrap();
    std::fs::remove_file(site.remote().join("hooks/pre-receive")).unwrap();
    std::fs::remove_dir_all(site.state().join("branches")).unwrap();
    site.settings(&choosing(&["b"]));
    let live = site.stage();
    live.until_shown(&site, "b", "b\n");
    let commits = git(&site.remote(), &["log", "--format=%H", "main"]);
    assert!(commits.lines().any(|c| c == first.trim()), "{commits}");
}

/// A remote that is no repository on GitHub costs the status alone: the
/// branch is followed as it is without the setting.
#[test]
fn a_status_that_cannot_be_shown_costs_the_branch_nothing() {
    let site = Site::new();
    site.settings(&format!("{FILES}\n\tagentfsGithubEnvironment = live"));
    let live = site.stage();
    live.save("app.conf", LINES);
    live.until_shown(&site, "app.conf", LINES);
    site.merge(|repo| edit(repo, "config/app.conf", "two", "TWO"));
    live.until_shown(&site, "app.conf", &with_line(LINES, "two", "TWO"));
}

/// The branch's thread hands each reading to the status: the host's API is
/// asked with the login's token alone, and a host that has no such API
/// answers for the status and holds up nothing.
#[cfg(feature = "https")]
#[test]
fn a_change_is_told_to_the_remotes_host() {
    let site = Site::new();
    let home = agentfs_test_home::TestHome::new().unwrap();
    let owner = home.path().parent().unwrap().join("o");
    std::fs::create_dir(&owner).unwrap();
    std::os::unix::fs::symlink(site.remote(), owner.join("r.git")).unwrap();
    let front = home.https(Some(("me", "tok"))).unwrap();
    let login = site.root.path().join("login");
    std::fs::write(&login, "username=me\npassword=tok\n").unwrap();
    let url = front.url().replace("home.git", "o/r.git");
    let keys = format!(
        "[remote \"origin\"]\n\turl = {url}\n\tagentfsCredentials = {}\n\tagentfsCAInfo = {}\n\t\
         {FILES}\n\tagentfsGithubEnvironment = live\n",
        login.display(),
        front.ca_file().display()
    );
    std::fs::write(&site.include, keys).unwrap();
    let live = site.stage();
    live.save("app.conf", LINES);
    live.until_shown(&site, "app.conf", LINES);
    site.merge(|repo| edit(repo, "config/app.conf", "two", "TWO"));
    live.until_shown(&site, "app.conf", &with_line(LINES, "two", "TWO"));
    let begun = Instant::now();
    while !front
        .logins_seen()
        .iter()
        .any(|login| login == "Bearer tok")
    {
        assert!(begun.elapsed() < SETTLE, "the host was never asked");
        std::thread::sleep(Duration::from_millis(50));
    }
}
