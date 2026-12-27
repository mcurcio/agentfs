//! `agentfs patch` on a tree volume (docs/patches.md,
//! docs/runbooks/patch-queue.md): `patch submit` in a producer's git
//! repository against a `file://` bare remote that holds the volume's
//! published root, `patch apply` on the stopped volume (each patch a keyed
//! fork made at its parent, landed by the fork rules, or held), `patch
//! status` with no lock. The tree is written through the library between
//! commands, as `cli_restore` writes it; what the commands record is read
//! from the volume's `history.git`. No FUSE: a mount's boot run is CI's
//! (`ci/e2e-trees-tracer.sh` drives the commands a view needs).
//!
//! The interrupted run needs the `failpoints` feature: `cargo nextest run -p
//! agentfs-cli --features failpoints --test cli cli_patch::`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use agentfs_contracts::replication::CommitId;
use agentfs_engine::tree_actor::Recording;

use crate::cli_restore::{A0, Volume};

/// The producer's later edit of line 2.
pub(crate) const PRODUCER: &str = "a1\nP2\na3\na4\n";
/// A replacement writing line 1, which the agent did not change.
const LINE1: &str = "P1\na2\na3\na4\n";
/// The agent's line 4 kept beside the producer's line 2: A0 + both.
pub(crate) const MERGED: &str = "a1\nP2\na3\nA4\n";
/// The agent's later edit of line 4 alone.
pub(crate) const AGENT: &str = "a1\na2\na3\nA4\n";

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn ok(out: &Output) -> String {
    assert!(
        out.status.success(),
        "{:?}: {}{}",
        out.status,
        stdout(out),
        stderr(out)
    );
    stdout(out)
}

fn git_at(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "producer")
        .env("GIT_AUTHOR_EMAIL", "producer@example.invalid")
        .env("GIT_COMMITTER_NAME", "producer")
        .env("GIT_COMMITTER_EMAIL", "producer@example.invalid")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// A tree volume `notes`, its bare remote `origin` (the patch remote) and
/// a producer's repository whose `origin` is that remote.
pub(crate) struct Setup {
    pub(crate) v: Volume,
    dir: tempfile::TempDir,
}

impl Setup {
    /// `saves` written on the root in order; the remote then holds the
    /// root's head after the first save as the volume's published root,
    /// as a mirror's push leaves it before the agent's later saves.
    pub(crate) fn new(saves: &[(&str, &str)]) -> (Self, Vec<String>) {
        let v = Volume::new();
        let heads = v.written(saves);
        let dir = tempfile::tempdir().unwrap();
        let s = Self { v, dir };
        let cloned = Command::new("git")
            .args(["clone", "--quiet", "--bare"])
            .arg(s.history())
            .arg(s.remote())
            .output()
            .unwrap();
        assert!(cloned.status.success(), "{cloned:?}");
        s.publish(&heads[0]);
        git_at(s.dir.path(), &["init", "--quiet", "producer"]);
        git_at(
            &s.producer(),
            &[
                "remote",
                "add",
                "origin",
                &format!("file://{}", s.remote().display()),
            ],
        );
        std::fs::write(
            s.state().join("config"),
            format!(
                "[remote \"origin\"]\n\turl = file://{}\n\tagentfsRootBranch = main\n",
                s.remote().display()
            ),
        )
        .unwrap();
        (s, heads)
    }

    fn state(&self) -> PathBuf {
        self.v.dir.path().join("state")
    }

    fn history(&self) -> PathBuf {
        self.state().join("history.git")
    }

    pub(crate) fn remote(&self) -> PathBuf {
        self.dir.path().join("origin.git")
    }

    fn producer(&self) -> PathBuf {
        self.dir.path().join("producer")
    }

    /// The remote's published root set to `head`.
    fn publish(&self, head: &str) {
        git_at(
            &self.remote(),
            &["update-ref", "refs/agentfs/notes/v0/root", head],
        );
    }

    /// `agentfs` on the volume.
    pub(crate) fn run(&self, args: &[&str]) -> Output {
        self.v.command().args(args).output().unwrap()
    }

    /// `patch submit --volume notes` in the producer's repository, with
    /// each `(path, content)` put.
    pub(crate) fn submit(&self, extra: &[&str], puts: &[(&str, &str)]) -> Output {
        let mut cmd = self.v.command();
        cmd.current_dir(self.producer())
            .env("GIT_AUTHOR_NAME", "producer")
            .env("GIT_AUTHOR_EMAIL", "producer@example.invalid")
            .env("GIT_COMMITTER_NAME", "producer")
            .env("GIT_COMMITTER_EMAIL", "producer@example.invalid")
            .args(["patch", "submit", "--volume", "notes"])
            .args(extra);
        for (i, (path, content)) in puts.iter().enumerate() {
            let file = self
                .dir
                .path()
                .join(format!("put-{i}-{}", path.replace('/', "_")));
            std::fs::write(&file, content).unwrap();
            cmd.arg("--put").arg(format!("{path}={}", file.display()));
        }
        cmd.output().unwrap()
    }

    /// `git` in the volume's store.
    fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .env("GIT_DIR", self.history())
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    /// Every ref of the store and the commit it names.
    fn refs(&self) -> String {
        self.git(&["for-each-ref", "--format=%(refname) %(objectname)"])
    }

    /// `agentfs mount <dir>/mnt -- true` with `env`, to its exit: the boot
    /// runs the queue before binding any view. Without FUSE the view does
    /// not open and the mount exits 1 after its drain; with it, `true`
    /// exits and it drains.
    pub(crate) fn mount(&self, env: &[(&str, &str)]) -> Output {
        self.v
            .command()
            .arg("mount")
            .arg(self.dir.path().join("mnt"))
            .args(["--", "true"])
            .env("AGENTFS_REPLICA", "test-0")
            .envs(env.iter().copied())
            .output()
            .unwrap()
    }

    /// The commits of the whole store whose `Agentfs-Source` is patch `n`.
    pub(crate) fn changes_of(&self, n: u64) -> usize {
        self.git(&["log", "--all", "--format=%B"])
            .matches(&format!("Agentfs-Source: patch {n:010} "))
            .count()
    }
}

/// A submitted patch, built on the published head before the agent's
/// later edit, keeps that edit and lands; `patch status` says so with no
/// lock.
#[test]
fn a_submitted_patch_keeps_the_agents_edit_and_lands() {
    let (s, _) = Setup::new(&[("a", A0), ("a", AGENT)]);
    let text = ok(&s.submit(&[], &[("a", PRODUCER)]));
    assert_eq!(text.trim(), "queued 0000000001");
    let text = ok(&s.run(&["patch", "apply"]));
    assert!(text.contains("fetched patch 0000000001"), "{text}");
    assert!(text.contains("patch 0000000001 landed at"), "{text}");
    assert!(text.contains("patches: 0 queued, 0 held"), "{text}");
    assert_eq!(s.v.at_head("a").as_deref(), Some(MERGED));
    assert_eq!(s.changes_of(1), 1);
    let status = ok(&s.run(&["patch", "status"]));
    assert!(status.contains("patches:   0 queued, 0 held"), "{status}");
    assert!(status.contains("patch 0000000001 landed at"), "{status}");
    let json: serde_json::Value =
        serde_json::from_str(&ok(&s.run(&["patch", "status", "--json"]))).unwrap();
    assert_eq!(json["row"]["patches"]["1"]["verdict"]["kind"], "landed");
    assert_eq!(json["counts"]["queued"], 0);
}

/// A mount's boot runs the queue after the stage and before any view is
/// bound: a queued patch lands, and the run's lines go to stderr.
#[test]
fn a_mount_lands_a_queued_patch_at_boot() {
    let (s, _) = Setup::new(&[("a", A0), ("a", AGENT)]);
    ok(&s.submit(&[], &[("a", PRODUCER)]));
    let out = s.mount(&[]);
    let err = stderr(&out);
    assert!(err.contains("patch 0000000001 landed at"), "{err}");
    assert!(!err.contains("not built: agentfs.patch"), "{err}");
    assert_eq!(s.v.at_head("a").as_deref(), Some(MERGED));
    assert_eq!(s.changes_of(1), 1);
    // A second boot with the same inbox records no patch and says nothing
    // of it (the mount itself writes the volume's and clients' rows).
    let queue = || s.git(&["rev-parse", "refs/heads/root", "refs/agentfs/patches"]);
    let before = queue();
    let err = stderr(&s.mount(&[]));
    assert!(!err.contains("patch 0000000001"), "{err}");
    assert_eq!(queue(), before);
    assert_eq!(s.changes_of(1), 1);
}

/// A patch writing the line the agent changed since is held `conflict`, and
/// the next patch still lands; `patch apply` exits 1. A `--replace` of the
/// held patch that no longer conflicts lands at the next run.
#[test]
fn a_conflicting_patch_is_held_the_next_lands_and_a_replacement_lands() {
    let (s, _) = Setup::new(&[("a", A0), ("a", AGENT)]);
    ok(&s.submit(&[], &[("a", "a1\na2\na3\nP4\n")]));
    ok(&s.submit(&[], &[("b", "b\n")]));
    let out = s.run(&["patch", "apply"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(
        text.contains("patch 0000000001 held (conflict): a"),
        "{text}"
    );
    assert!(text.contains("patch 0000000002 landed at"), "{text}");
    assert!(text.contains("patches: 0 queued, 1 held"), "{text}");
    assert!(stderr(&out).contains("tree PatchHeld: patch=0000000001"));
    assert_eq!(s.v.at_head("a").as_deref(), Some(AGENT));
    assert_eq!(s.v.at_head("b").as_deref(), Some("b\n"));
    let status = ok(&s.run(&["patch", "status"]));
    assert!(status.contains("0 queued, 1 held"), "{status}");

    let text = ok(&s.submit(&["--replace", "1"], &[("a", LINE1)]));
    assert_eq!(text.trim(), "queued 0000000001");
    let text = ok(&s.run(&["patch", "apply"]));
    assert!(text.contains("patch 0000000001 landed at"), "{text}");
    assert_eq!(s.v.at_head("a").as_deref(), Some("P1\na2\na3\nA4\n"));
}

/// A gap in the inbox's numbers stops the run there, exit 1; `--skip`
/// fills it and the queue moves on.
#[test]
fn a_gap_stops_the_run_until_it_is_filled() {
    let (s, heads) = Setup::new(&[("a", A0)]);
    ok(&s.submit(&[], &[("b", "b\n")]));
    // Patch 1 moved to number 2 by hand: number 1 is a gap.
    let tip = git_at(
        &s.remote(),
        &["rev-parse", "refs/agentfs/notes/v0/inbox/0000000001"],
    );
    git_at(
        &s.remote(),
        &["update-ref", "refs/agentfs/notes/v0/inbox/0000000002", &tip],
    );
    git_at(
        &s.remote(),
        &["update-ref", "-d", "refs/agentfs/notes/v0/inbox/0000000001"],
    );
    let out = s.run(&["patch", "apply"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(
        text.contains("patches: stopped at 0000000001: a gap"),
        "{text}"
    );
    assert!(stderr(&out).contains("tree PatchBlocked: patch=0000000001 reason=gap"));
    assert_eq!(s.v.at_head("b"), None);
    let status = ok(&s.run(&["patch", "status"]));
    assert!(
        status.contains("blocked:   stopped at 0000000001"),
        "{status}"
    );

    // The published head the skip is built on; number 1 is a gap the
    // remote does not list, which `--skip 1` fills.
    s.publish(&heads[0]);
    let text = ok(&s.submit(&["--skip", "1"], &[]));
    assert_eq!(text.trim(), "queued 0000000001");
    let text = ok(&s.run(&["patch", "apply"]));
    assert!(text.contains("patch 0000000001 skipped"), "{text}");
    assert!(text.contains("patch 0000000002 landed at"), "{text}");
    assert_eq!(s.v.at_head("b").as_deref(), Some("b\n"));
}

/// A second run with the same inbox records nothing: a decided patch is
/// never judged again, a held one included, and the run exits 0 (it held
/// nothing and did not stop).
#[test]
fn a_second_run_with_the_same_inbox_records_nothing() {
    let (s, _) = Setup::new(&[("a", A0), ("a", AGENT)]);
    ok(&s.submit(&[], &[("a", "a1\na2\na3\nP4\n")]));
    ok(&s.submit(&[], &[("b", "b\n")]));
    assert_eq!(s.run(&["patch", "apply"]).status.code(), Some(1));
    let before = s.refs();
    let out = s.run(&["patch", "apply", "--no-fetch"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(s.refs(), before);
    // The held patch's change, kept under refs/collisions, and the landed
    // one: once each.
    assert_eq!(s.changes_of(1), 1);
    assert_eq!(s.changes_of(2), 1);
}

/// `patch apply` and `patch status` refuse a state area that holds no tree
/// volume; `patch apply` exits 75 while another process holds the volume,
/// and `patch status` still reads it.
#[test]
fn apply_is_refused_while_the_volume_is_held_and_status_still_reads() {
    let (s, _) = Setup::new(&[("a", A0)]);
    ok(&s.submit(&[], &[("b", "b\n")]));
    let held = Recording::open(&s.state(), &Default::default()).unwrap();
    let out = s.run(&["patch", "apply"]);
    assert_eq!(out.status.code(), Some(75), "{}", stderr(&out));
    let status = ok(&s.run(&["patch", "status"]));
    assert!(status.contains("patches:   0 queued"), "{status}");
    drop(held);

    let other = tempfile::tempdir().unwrap();
    std::fs::write(other.path().join("journal"), b"").unwrap();
    for args in [&["patch", "apply"][..], &["patch", "status"][..]] {
        let out = Command::new(env!("CARGO_BIN_EXE_agentfs"))
            .arg("--state")
            .arg(other.path())
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "{args:?}: {}", stderr(&out));
    }
}

/// `patch submit` refuses what it cannot queue: nothing to submit, a TIP
/// beside `--put`, a path history keys, `--replace` of a number not queued.
#[test]
fn submit_refuses_what_it_cannot_queue() {
    let (s, _) = Setup::new(&[("a", A0)]);
    for (extra, puts, why) in [
        (&[][..], &[][..], "nothing to submit"),
        (&["HEAD"][..], &[("a", "x\n")][..], "not both"),
        (&[][..], &[("x/.git/config", "x\n")][..], "keyed entry"),
        (&["--replace", "7"][..], &[("a", "x\n")][..], "is no gap"),
    ] {
        let out = s.submit(extra, puts);
        assert_eq!(out.status.code(), Some(1), "{why}: {}", stderr(&out));
        assert!(stderr(&out).contains(why), "{why}: {}", stderr(&out));
    }
    assert_eq!(
        git_at(
            &s.remote(),
            &["for-each-ref", "refs/agentfs/notes/v0/inbox/"]
        ),
        ""
    );
}

/// A given TIP is squashed onto its merge base with the published head,
/// its author and message kept; `--barrier` adds the trailer.
#[test]
fn a_tip_is_squashed_onto_the_published_head() {
    let (s, heads) = Setup::new(&[("a", A0)]);
    git_at(
        &s.producer(),
        &["fetch", "--quiet", "origin", "refs/agentfs/notes/v0/root"],
    );
    // A producer's commit in the volume's layout, queued as patch 1 on
    // `--on` the head, then given as TIP.
    let first = s.submit(&["--on", &heads[0]], &[("b", "one\n")]);
    ok(&first);
    let one = git_at(
        &s.remote(),
        &["rev-parse", "refs/agentfs/notes/v0/inbox/0000000001"],
    );
    git_at(
        &s.producer(),
        &[
            "fetch",
            "--quiet",
            "origin",
            "refs/agentfs/notes/v0/inbox/0000000001",
        ],
    );
    let text = ok(&s.submit(&[&one, "--barrier"], &[]));
    assert_eq!(text.trim(), "queued 0000000002");
    let two = git_at(
        &s.remote(),
        &["rev-parse", "refs/agentfs/notes/v0/inbox/0000000002"],
    );
    let parent = git_at(&s.remote(), &["rev-parse", &format!("{two}^")]);
    assert_eq!(parent, heads[0]);
    let message = git_at(&s.remote(), &["log", "-1", "--format=%B", &two]);
    assert!(message.ends_with("Agentfs-Barrier: yes"), "{message}");
    let _: CommitId = two.parse().unwrap();
}

/// A run interrupted after a patch's Apply is recorded converges at the
/// next run on one change for the patch.
#[cfg(feature = "failpoints")]
#[test]
fn a_run_interrupted_mid_patch_converges_on_one_change() {
    let (s, _) = Setup::new(&[("a", A0), ("a", AGENT)]);
    ok(&s.submit(&[], &[("a", PRODUCER)]));
    let out =
        s.v.command()
            .env(
                agentfs_failpoints::ENV_VAR,
                "service.integrate_applied=error",
            )
            .args(["patch", "apply"])
            .output()
            .unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    // The producer replaces patch 1 before the next run: the run finishes
    // the fork the kill left, from its key, so the first tip lands.
    ok(&s.submit(&["--replace", "1"], &[("a", LINE1)]));
    let text = ok(&s.run(&["patch", "apply"]));
    assert!(text.contains("patch 0000000001 landed at"), "{text}");
    assert_eq!(s.v.at_head("a").as_deref(), Some(MERGED));
    assert_eq!(s.changes_of(1), 1);
}

/// `child` waited for up to a minute: its output, or a panic naming
/// `what` once it has been killed. A mount whose drain never ends would
/// otherwise hang the test program.
fn bounded(mut child: std::process::Child, what: &str) -> Output {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while child.try_wait().unwrap().is_none() {
        if std::time::Instant::now() > deadline {
            child.kill().unwrap();
            let out = child.wait_with_output().unwrap();
            panic!("{what} never exited: {}", stderr(&out));
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    child.wait_with_output().unwrap()
}

impl Setup {
    /// [`Setup::mount`], killed and failed after a minute.
    fn mount_bounded(&self) -> Output {
        let child = self
            .v
            .command()
            .arg("mount")
            .arg(self.dir.path().join("mnt"))
            .args(["--", "true"])
            .env("AGENTFS_REPLICA", "test-0")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        bounded(child, "mount -- true")
    }

    /// The content of `path` at the root's head, read at its own entry
    /// (`layout::file_entry`), so a nested path is checked whole.
    fn at_path(&self, path: &str) -> Option<String> {
        let entry = agentfs_engine::layout::file_entry(
            &agentfs_contracts::paths::TreeName::new(path).unwrap(),
        )
        .unwrap();
        let out = Command::new("git")
            .env("GIT_DIR", self.history())
            .args(["show", &format!("refs/heads/root:{entry}")])
            .output()
            .unwrap();
        out.status
            .success()
            .then(|| String::from_utf8(out.stdout).unwrap())
    }
}

/// A [`Setup::mount_bounded`] that drained and exited by itself, with no
/// drain blocked on a client (a drain that waits hangs, and [`bounded`]
/// fails it). With FUSE `true` ran and the mount exits 0; without it (the
/// test job's unprivileged runner) the view does not open and the mount
/// exits 1 after its drain, as [`Setup::mount`] says.
fn assert_drained(out: &Output) {
    let err = stderr(out);
    assert!(!err.contains("DrainBlocked"), "{err}");
    assert!(
        out.status.success()
            || (out.status.code() == Some(1) && err.contains("the view could not be mounted")),
        "{:?}: {err}",
        out.status
    );
}

/// A patch that writes a file in a directory the tree does not hold lands:
/// the plan makes each missing directory first, as the docs' own example
/// (`--put config/app.yaml=...`) needs. The next mount drains.
#[test]
fn a_patch_in_a_new_directory_lands() {
    let (s, _) = Setup::new(&[("a", A0)]);
    ok(&s.submit(&[], &[("config/deep/app.yaml", "k: v\n")]));
    let text = ok(&s.run(&["patch", "apply"]));
    assert!(text.contains("patch 0000000001 landed at"), "{text}");
    assert_eq!(s.at_path("config/deep/app.yaml").as_deref(), Some("k: v\n"));
    assert_drained(&s.mount_bounded());
}

/// A patch pushed with plain git (no `patch submit`) is a git tree, which
/// holds no directory records: a file at a nested path still lands.
#[test]
fn a_plain_git_patch_at_a_nested_path_lands() {
    let (s, heads) = Setup::new(&[("a", A0)]);
    let producer = s.producer();
    git_at(
        &producer,
        &["fetch", "--quiet", "origin", "refs/agentfs/notes/v0/root"],
    );
    let entry = agentfs_engine::layout::file_entry(
        &agentfs_contracts::paths::TreeName::new("etc/app/app.yaml").unwrap(),
    )
    .unwrap();
    std::fs::write(producer.join("app.yaml"), "plain\n").unwrap();
    let blob = git_at(&producer, &["hash-object", "-w", "app.yaml"]);
    let index = producer.join(".git/plain-index");
    let indexed = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(&producer)
            .args(args)
            .env("GIT_INDEX_FILE", &index)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    indexed(&["read-tree", &heads[0]]);
    indexed(&[
        "update-index",
        "--add",
        "--cacheinfo",
        &format!("100644,{blob},{entry}"),
    ]);
    let tree = indexed(&["write-tree"]);
    let commit = git_at(
        &producer,
        &["commit-tree", &tree, "-p", &heads[0], "-m", "plain"],
    );
    git_at(
        &producer,
        &[
            "push",
            "--quiet",
            "origin",
            &format!("{commit}:refs/agentfs/notes/v0/inbox/0000000001"),
        ],
    );
    let text = ok(&s.run(&["patch", "apply"]));
    assert!(text.contains("patch 0000000001 landed at"), "{text}");
    assert_eq!(s.at_path("etc/app/app.yaml").as_deref(), Some("plain\n"));
}

/// A take that fails after the integrator's writer is attached (the
/// failpoint), then the producer's `--skip 1`: no integrator's client is
/// left to block a drain, so the next mount drains and exits.
#[cfg(feature = "failpoints")]
#[test]
fn a_failed_take_leaves_no_client_and_the_next_mount_exits() {
    let (s, heads) = Setup::new(&[("a", A0)]);
    ok(&s.submit(&[], &[("b", "b\n")]));
    let out =
        s.v.command()
            .env(
                agentfs_failpoints::ENV_VAR,
                "service.integrate_attached=error",
            )
            .args(["patch", "apply"])
            .output()
            .unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    s.publish(&heads[0]);
    ok(&s.submit(&["--skip", "1"], &[]));
    assert_drained(&s.mount_bounded());
}

/// `agentfs fork end` of a patch's key, after a take failed with its
/// writer attached, ends that writer with the fork: the next mount drains.
#[cfg(feature = "failpoints")]
#[test]
fn fork_end_of_a_patch_key_ends_its_writer() {
    let (s, _) = Setup::new(&[("a", A0)]);
    ok(&s.submit(&[], &[("b", "b\n")]));
    let out =
        s.v.command()
            .env(
                agentfs_failpoints::ENV_VAR,
                "service.integrate_attached=error",
            )
            .args(["patch", "apply"])
            .output()
            .unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let tip = git_at(
        &s.remote(),
        &["rev-parse", "refs/agentfs/notes/v0/inbox/0000000001"],
    );
    ok(&s.run(&[
        "fork",
        "end",
        "--fork-key",
        &format!("patch/0000000001/{tip}"),
    ]));
    assert_drained(&s.mount_bounded());
}

/// A drain that waits on another launcher's client (`tree DrainBlocked`:
/// here the integrator's writer, left by a boot take that fails each time)
/// does not swallow signals: the first SIGTERM, the drain having begun
/// without one, leaves it going on; a second ends the mount at once, exit
/// 130, and the next start recovers the volume.
#[cfg(feature = "failpoints")]
#[test]
fn a_signal_during_a_blocked_drain_ends_the_mount() {
    use std::io::BufRead as _;
    let (s, _) = Setup::new(&[("a", A0)]);
    ok(&s.submit(&[], &[("b", "b\n")]));
    let mut child =
        s.v.command()
            .arg("mount")
            .arg(s.dir.path().join("mnt"))
            .args(["--", "true"])
            .env("AGENTFS_REPLICA", "test-0")
            .env(
                agentfs_failpoints::ENV_VAR,
                "service.integrate_attached=error",
            )
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
    let stderr_pipe = child.stderr.take().unwrap();
    let (sent, lines) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in std::io::BufReader::new(stderr_pipe).lines() {
            if sent.send(line.unwrap()).is_err() {
                break;
            }
        }
    });
    // The lines up to one holding `needle`, added to `seen`: failed when
    // the mount's stderr closed (or a minute passed) before it.
    fn until(lines: &std::sync::mpsc::Receiver<String>, seen: &mut String, needle: &str) {
        while let Ok(line) = lines.recv_timeout(std::time::Duration::from_secs(60)) {
            seen.push_str(&line);
            seen.push('\n');
            if line.contains(needle) {
                return;
            }
        }
        panic!("no line holding {needle:?}: {seen}");
    }
    let mut seen = String::new();
    let sigterm = |child: &std::process::Child| {
        // SAFETY: kill with the child's pid and a signal number.
        assert_eq!(
            unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) },
            0
        );
    };
    // The drain began without a signal (`true` exited, or no view opened).
    until(&lines, &mut seen, "tree DrainBlocked");
    // The first signal does not abandon it: the drain goes on.
    sigterm(&child);
    until(
        &lines,
        &mut seen,
        "stop signal during the drain: the drain goes on",
    );
    // The second ends the mount at once.
    sigterm(&child);
    until(&lines, &mut seen, "stopped by a second signal");
    let out = bounded(child, "mount after a second SIGTERM");
    reader.join().unwrap();
    assert_eq!(out.status.code(), Some(130), "{seen}");
    // The next start, with the take no longer failing, lands the patch and
    // drains.
    let out = s.mount_bounded();
    assert!(
        stderr(&out).contains("patch 0000000001 landed at"),
        "{}",
        stderr(&out)
    );
    assert_drained(&out);
    assert_eq!(s.v.at_head("b").as_deref(), Some("b\n"));
}

/// `--replace N` fills a gap too: a number below the next that the remote
/// does not list is pushed where none stands.
#[test]
fn a_replace_fills_a_gap() {
    let (s, _) = Setup::new(&[("a", A0)]);
    ok(&s.submit(&[], &[("b", "b\n")]));
    ok(&s.submit(&[], &[("c", "c\n")]));
    git_at(
        &s.remote(),
        &["update-ref", "-d", "refs/agentfs/notes/v0/inbox/0000000001"],
    );
    let text = ok(&s.submit(&["--replace", "1"], &[("d", "d\n")]));
    assert_eq!(text.trim(), "queued 0000000001");
    let text = ok(&s.run(&["patch", "apply"]));
    assert!(text.contains("patch 0000000001 landed at"), "{text}");
    assert!(text.contains("patch 0000000002 landed at"), "{text}");
    assert_eq!(s.v.at_head("d").as_deref(), Some("d\n"));
}

/// `patch submit`'s errors never print a remote URL's credentials: a
/// token in an unreachable remote's URL is dropped from every message.
#[test]
fn submit_errors_drop_a_urls_credentials() {
    let (s, _) = Setup::new(&[("a", A0)]);
    let out = s.submit(
        &["--remote", "http://bot:s3cr3t-token@127.0.0.1:9/r.git"],
        &[("b", "b\n")],
    );
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("http://127.0.0.1:9/r.git"), "{err}");
    assert!(!err.contains("s3cr3t"), "{err}");
}

/// `patch submit --dir` makes one patch that matches the tree to a
/// directory, by the volume's rules: it writes the directory's files and
/// links, removes the head's file the directory lacks, and leaves out what
/// `--exclude` names. It lands as one change. Submitted again after one
/// edit, the patch changes that one path alone.
#[test]
fn a_directory_patch_seeds_the_tree_and_a_second_sends_only_the_change() {
    let (s, _) = Setup::new(&[("a", A0)]);
    let dir = s.dir.path().join("seed");
    std::fs::create_dir_all(dir.join("notes")).unwrap();
    std::fs::create_dir_all(dir.join("cache")).unwrap();
    std::fs::write(dir.join("notes/x.md"), "x\n").unwrap();
    std::fs::write(dir.join("y.txt"), "y\n").unwrap();
    std::fs::write(dir.join("cache/z.bin"), "z").unwrap();
    std::os::unix::fs::symlink("notes/x.md", dir.join("w")).unwrap();
    let exclude = s.dir.path().join("exclude");
    std::fs::write(&exclude, "cache/\n").unwrap();
    let dir_arg = dir.to_str().unwrap();
    let exclude_arg = exclude.to_str().unwrap();
    let out = s.submit(&["--dir", dir_arg, "--exclude", exclude_arg], &[]);
    assert_eq!(ok(&out).trim(), "queued 0000000001");
    let err = stderr(&out);
    assert!(err.contains("left out cache/: untracked"), "{err}");
    assert!(
        err.contains("3 file(s) and link(s) written, 1 removed, 1 path(s) left out"),
        "{err}"
    );
    let text = ok(&s.run(&["patch", "apply"]));
    assert!(text.contains("patch 0000000001 landed at"), "{text}");
    assert_eq!(s.v.at_head("x.md").as_deref(), Some("x\n"));
    assert_eq!(s.v.at_head("y.txt").as_deref(), Some("y\n"));
    assert_eq!(s.v.at_head("w").as_deref(), Some("notes/x.md"));
    assert_eq!(s.v.at_head("a"), None);
    assert_eq!(s.v.at_head("z.bin"), None);
    assert_eq!(s.changes_of(1), 1);

    // The volume's new head published, as its mirror's push leaves it.
    s.git(&[
        "push",
        "--quiet",
        s.remote().to_str().unwrap(),
        "refs/heads/root:refs/agentfs/notes/v0/root",
    ]);
    std::fs::write(dir.join("y.txt"), "y2\n").unwrap();
    let out = s.submit(&["--dir", dir_arg, "--exclude", exclude_arg], &[]);
    assert_eq!(ok(&out).trim(), "queued 0000000002");
    let tip = git_at(
        &s.remote(),
        &["rev-parse", "refs/agentfs/notes/v0/inbox/0000000002"],
    );
    let changed = git_at(
        &s.remote(),
        &["diff-tree", "--no-commit-id", "--name-only", "-r", &tip],
    );
    assert_eq!(changed.lines().count(), 1, "{changed}");
    assert!(changed.ends_with("/y.txt"), "{changed}");
    let text = ok(&s.run(&["patch", "apply"]));
    assert!(text.contains("patch 0000000002 landed at"), "{text}");
    assert_eq!(s.v.at_head("y.txt").as_deref(), Some("y2\n"));
}
