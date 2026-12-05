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

    fn remote(&self) -> PathBuf {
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

    // The published head the skip is built on.
    s.publish(&heads[0]);
    git_at(
        &s.remote(),
        &[
            "update-ref",
            "refs/agentfs/notes/v0/inbox/0000000001",
            &heads[0],
        ],
    );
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
        (&["--replace", "7"][..], &[("a", "x\n")][..], "not queued"),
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
