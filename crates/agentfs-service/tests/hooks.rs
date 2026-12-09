//! The chart's git server's hook (`agentfs_service::server_pre_receive`)
//! run by the real `git` program: receive-pack runs this test program as a
//! repository's `pre-receive` (the test `hook_child`, which judges and
//! exits when `AGENTFS_HOOK_CHILD` is set), so the pushed objects are read
//! in git's own quarantine. Each repository is made as the server's admin
//! makes it: its volume, id and role in its config.

#[path = "support/patch.rs"]
#[allow(
    dead_code,
    reason = "the patch tests' helpers, of which this program uses one"
)]
mod patch_support;

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use agentfs_contracts::identity::{LoginKind, LoginUser};
use agentfs_contracts::name::VolumeName;
use agentfs_contracts::patches::PatchNumber;
use agentfs_contracts::replication::line::{LineCommit, encode, parents};
use agentfs_contracts::replication::{BuiltPoint, Carried, CarriedRef, CommitId, Prefix};
use agentfs_contracts::volume::VolumeId;

/// The environment variable that makes [`hook_child`] the hook.
const CHILD: &str = "AGENTFS_HOOK_CHILD";

/// The hook, when receive-pack runs this program as `pre-receive`: the
/// push judged in the repository git names, exit 0 or 1. Run any other way,
/// it does nothing.
#[test]
fn hook_child() {
    if std::env::var_os(CHILD).is_none() {
        return;
    }
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input).unwrap();
    let git_dir = PathBuf::from(std::env::var_os("GIT_DIR").unwrap_or_else(|| ".".into()));
    let user = std::env::var("REMOTE_USER").ok();
    match agentfs_service::server_pre_receive(&git_dir, user.as_deref(), &input) {
        Ok(()) => std::process::exit(0),
        Err(why) => {
            eprintln!("refused: {why}");
            std::process::exit(1);
        }
    }
}

fn git(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut command = Command::new("git");
    command
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .env_remove("REMOTE_USER")
        .env_remove(CHILD)
        .arg("--git-dir")
        .arg(dir);
    for (key, value) in env {
        command.env(key, value);
    }
    command.args(args).output().unwrap()
}

fn ok(dir: &Path, args: &[&str]) -> String {
    let out = git(dir, args, &[]);
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn volume() -> VolumeName {
    VolumeName::parse("apps.data.pvc-1").unwrap()
}

fn id(n: u8) -> VolumeId {
    format!("{n:08x}-0000-4000-8000-000000000000")
        .parse()
        .unwrap()
}

fn user(volume: VolumeId, kind: LoginKind) -> String {
    LoginUser::first(volume, kind).to_string()
}

/// A server repository of volume `id(1)` in `role`, whose `pre-receive` is
/// this program, and a work repository to build and push from.
struct Server {
    _dir: tempfile::TempDir,
    repo: PathBuf,
    work: PathBuf,
}

impl Server {
    fn new(role: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("east").join("repo.git");
        let work = dir.path().join("work.git");
        let hooks = dir.path().join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let exe = std::env::current_exe().unwrap();
        let hook = hooks.join("pre-receive");
        std::fs::write(
            &hook,
            format!(
                "#!/bin/sh\nexec env {CHILD}=1 '{}' --exact hook_child --nocapture --quiet\n",
                exe.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&hook).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(&hook, perms).unwrap();
        for bare in [&repo, &work] {
            std::fs::create_dir_all(bare).unwrap();
            ok(bare, &["init", "--quiet", "--bare"]);
        }
        for (key, value) in [
            ("core.hooksPath", hooks.to_str().unwrap()),
            ("agentfs.volume", volume().as_str()),
            ("agentfs.volumeId", &id(1).0.hyphenated().to_string()),
            ("agentfs.role", role),
        ] {
            ok(&repo, &["config", key, value]);
        }
        Self {
            _dir: dir,
            repo,
            work,
        }
    }

    /// A commit of the empty tree in the work repository.
    fn commit(&self, message: &str, parents: &[CommitId]) -> CommitId {
        let tree = ok(&self.work, &["mktree"]);
        let mut args = vec!["commit-tree".to_owned(), tree, "-m".into(), message.into()];
        for parent in parents {
            args.extend(["-p".into(), parent.to_string()]);
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        ok(&self.work, &args).parse().unwrap()
    }

    /// `line` written as its commit in the work repository.
    fn line(&self, line: &LineCommit) -> CommitId {
        self.commit(&encode(line), &parents(line))
    }

    /// One push of `refspecs` from the work repository as `user`.
    fn push(&self, user: Option<&str>, refspecs: &[String]) -> Output {
        let mut args = vec!["push", "--atomic", self.repo.to_str().unwrap()];
        args.extend(refspecs.iter().map(String::as_str));
        let env: Vec<(&str, &str)> = user.map(|u| ("REMOTE_USER", u)).into_iter().collect();
        git(&self.work, &args, &env)
    }

    fn has(&self, name: &str) -> bool {
        git(&self.repo, &["rev-parse", "--verify", "--quiet", name], &[])
            .status
            .success()
    }
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn prefix() -> Prefix {
    Prefix::of(&volume())
}

/// The volume's create: its root and the first line naming it.
fn create(s: &Server) -> Vec<String> {
    let root = s.commit("root", &[]);
    let tips = Carried {
        at: BuiltPoint(1),
        root,
        collisions: Vec::new(),
        rows: Vec::new(),
        verify: None,
        evidence: None,
    };
    let line = s.line(&LineCommit::create(id(1), tips));
    vec![
        format!("{root}:{}", prefix().carried(CarriedRef::Root).as_str()),
        format!("{line}:{}", prefix().line().as_str()),
    ]
}

/// A push with no login is refused before anything is read; the writer's
/// create lands.
/// Mutation: read the volume from the user, not the repository → red (in
/// the next test).
#[test]
fn no_user_is_refused() {
    let s = Server::new("home");
    let refspecs = create(&s);
    let out = s.push(None, &refspecs);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("no login"), "{}", stderr(&out));
    assert!(!s.has(prefix().line().as_str()));
    let out = s.push(Some(&user(id(1), LoginKind::Writer)), &refspecs);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(s.has(prefix().line().as_str()));
}

/// A login of another volume is refused, even for a push this volume's
/// writer may make.
/// Mutation: read the volume from the user, not the repository → red.
#[test]
fn another_volumes_user_is_refused() {
    let s = Server::new("home");
    let tip = s.commit("published", &[]);
    let branch = vec![format!("{tip}:refs/heads/main")];
    let out = s.push(Some(&user(id(2), LoginKind::Writer)), &branch);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("is not a login of this repository's volume"),
        "{}",
        stderr(&out)
    );
    assert!(!s.has("refs/heads/main"));
    let out = s.push(Some(&user(id(1), LoginKind::Writer)), &branch);
    assert!(out.status.success(), "{}", stderr(&out));
    // A user that is no login at all (a new tip: a ref pushed at the value
    // it holds sends no command, and no hook runs).
    let next = s.commit("next", &[tip]);
    let out = s.push(Some("someone"), &[format!("{next}:refs/heads/main")]);
    assert!(!out.status.success());
}

/// A producer writes only the inbox: a writer's whole create is refused
/// from it; its patch is admitted.
/// Mutation: judge a producer by the role → red.
#[test]
fn a_producer_writes_only_the_inbox() {
    let s = Server::new("home");
    let producer = user(id(1), LoginKind::Producer);
    let out = s.push(Some(&producer), &create(&s));
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("is not a ref producers write"),
        "{}",
        stderr(&out)
    );
    assert!(!s.has(prefix().line().as_str()));
    let base = s.commit("base", &[]);
    let tip = patch_support::patch(&s.work, base, &[("a.txt", b"one\n")], "one");
    let inbox = prefix().inbox(PatchNumber::FIRST);
    let out = s.push(Some(&producer), &[format!("{tip}:{}", inbox.as_str())]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(s.has(inbox.as_str()));
    // A tip that is no patch is refused, read in quarantine.
    let merge = s.commit("merge", &[base, tip]);
    let next = prefix().inbox(PatchNumber::new(2).unwrap());
    let out = s.push(Some(&producer), &[format!("{merge}:{}", next.as_str())]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("patch 0000000002"),
        "{}",
        stderr(&out)
    );
}

/// A volume's producer login offers patches but never a barrier: on the
/// chart's git server it holds the offer right only.
/// Mutation: give the server's producer the barrier right → red.
#[test]
fn a_producer_offers_no_barrier() {
    let s = Server::new("home");
    let producer = user(id(1), LoginKind::Producer);
    let base = s.commit("base", &[]);
    let tip = patch_support::patch(
        &s.work,
        base,
        &[("a.txt", b"one\n")],
        "one\n\nagentfs-barrier: yes",
    );
    let inbox = prefix().inbox(PatchNumber::FIRST);
    let out = s.push(Some(&producer), &[format!("{tip}:{}", inbox.as_str())]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("the barrier right is needed"),
        "{}",
        stderr(&out)
    );
    assert!(!s.has(inbox.as_str()));
}

/// A writer's push to a home keeps Rule L: a tip without the line is
/// refused, its objects read in quarantine; a plain repository takes the
/// root moved forward.
#[test]
fn a_writer_is_judged_by_the_role() {
    let home = Server::new("home");
    let writer = user(id(1), LoginKind::Writer);
    let root = home.commit("root", &[]);
    let alone = vec![format!(
        "{root}:{}",
        prefix().carried(CarriedRef::Root).as_str()
    )];
    let out = home.push(Some(&writer), &alone);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("does not move the line"),
        "{}",
        stderr(&out)
    );
    let plain = Server::new("plain");
    let root = plain.commit("root", &[]);
    let refspec = vec![format!(
        "{root}:{}",
        prefix().carried(CarriedRef::Root).as_str()
    )];
    let out = plain.push(Some(&writer), &refspec);
    assert!(out.status.success(), "{}", stderr(&out));
}
