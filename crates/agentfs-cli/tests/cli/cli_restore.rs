//! `agentfs restore` and `agentfs revert` on a tree volume
//! (docs/runbooks/recovery-and-undo.md): each a thin call of the service on
//! a stopped volume. Its volume is shared with `cli_mount`'s boot test. The tree is written through the library between
//! commands (a staged volume's bound client, as a view writes it); what the
//! commands record is read from the volume's `history.git`. No FUSE.
//!
//! The killed revert needs the `failpoints` feature: `cargo nextest run -p
//! agentfs-cli --features failpoints --test cli cli_restore::`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use agentfs_contracts::TreeId;
use agentfs_contracts::caps::{LaunchCap, LaunchScope, Minter};
use agentfs_contracts::clients::{Access, FileOwner};
use agentfs_contracts::meta::{Attrs, Perm};
use agentfs_contracts::name::{ClientLabel, LauncherId};
use agentfs_contracts::pod::PodContext;
use agentfs_engine::operator_settings::OperatorSettings;
use agentfs_engine::session::TreeSession;
use agentfs_engine::tree_actor::Recording;
use agentfs_service::{Domains, Launcher, Unstaged};

pub(crate) const A0: &str = "a1\na2\na3\na4\n";
/// The commit a revert undoes: line 2 changed.
pub(crate) const A1: &str = "a1\nA2\na3\na4\n";
/// The agent's later line: line 4.
pub(crate) const LATER: &str = "a1\nA2\na3\nA4\n";
/// `LATER` with line 2 reverted.
pub(crate) const REVERTED: &str = "a1\na2\na3\nA4\n";

/// A tree volume made by `agentfs init`, in its own directory.
pub(crate) struct Volume {
    pub(crate) dir: tempfile::TempDir,
}

impl Volume {
    pub(crate) fn new() -> Self {
        let v = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        let out = v.run(&["init", "--volume", "notes"]);
        assert!(out.status.success(), "{}", stderr(&out));
        v
    }

    fn state(&self) -> PathBuf {
        self.dir.path().join("state")
    }

    /// The binary on this volume, its environment cleared of agentfs's and
    /// OTLP's variables.
    pub(crate) fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentfs"));
        for (name, _) in std::env::vars_os() {
            let n = name.to_string_lossy();
            if n.starts_with("OTEL_") || n.starts_with("AGENTFS_") {
                cmd.env_remove(name);
            }
        }
        cmd.arg("--state").arg(self.state());
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    /// The binary run with `args` and the failpoints `spec` until it dies,
    /// returned once every process it started has exited too. A killed
    /// command's git children share the volume's lease and die of their
    /// parent's death (`PR_SET_PDEATHSIG`, docs/library/core.md, "Locks
    /// and sockets"), but after it: until they have, the lease is held and
    /// the next command is rightly refused as busy (exit 75). The test
    /// process is a child subreaper (`PR_SET_CHILD_SUBREAPER`), so they
    /// become its children when the command dies, and the command runs in
    /// a process group of its own, so they are waited for by that group:
    /// the wait ends at their exit, with no other child of the test reaped.
    #[cfg(feature = "failpoints")]
    pub(crate) fn killed(&self, spec: &str, args: &[&str]) -> Output {
        use std::os::unix::process::CommandExt;
        // SAFETY: prctl with integer arguments only.
        let set = unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1 as libc::c_ulong) };
        assert_eq!(set, 0, "{}", std::io::Error::last_os_error());
        let child = self
            .command()
            .env(agentfs_failpoints::ENV_VAR, spec)
            .args(args)
            .process_group(0)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let group = child.id() as libc::pid_t;
        let out = child.wait_with_output().unwrap();
        loop {
            // SAFETY: waitpid of this process's children in `group`.
            if unsafe { libc::waitpid(-group, std::ptr::null_mut(), 0) } == -1 {
                let e = std::io::Error::last_os_error();
                match e.raw_os_error() {
                    Some(libc::EINTR) => {}
                    Some(libc::ECHILD) => break,
                    _ => panic!("waitpid: {e}"),
                }
            }
        }
        out
    }

    /// Each `(path, content)` saved whole on the root by the agent's client
    /// of a staged volume, in order, then the stop's drain and every record
    /// built: the root's head after each save.
    pub(crate) fn written(&self, saves: &[(&str, &str)]) -> Vec<String> {
        let settings = OperatorSettings::read(&self.state()).unwrap();
        let mut domains = Domains::stage(&self.state(), launcher(), &settings).unwrap();
        let binding = domains
            .bind(
                TreeId::Root,
                ClientLabel::parse("agent").unwrap(),
                Access::ReadWrite,
                PodContext::default(),
            )
            .unwrap();
        let agent = domains.sessions().session(binding.session).unwrap();
        let heads = saves
            .iter()
            .map(|(path, content)| {
                save(&agent, path, content.as_bytes());
                domains
                    .sessions()
                    .recording()
                    .head_commit(TreeId::Root)
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert_eq!(domains.unstage(&[binding.client]), Unstaged::Draining);
        // Every save built into `history.git`, so the commands find the
        // refs as they leave them.
        domains.sessions().recording().settle().unwrap();
        heads
    }

    /// `git` in the volume's store; its stdout, trimmed.
    fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .env("GIT_DIR", self.state().join("history.git"))
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    /// The content of the top-level file `name` at the root's head, read
    /// from the store's layout (`files/<fan-out>/<name>`, docs/trees.md);
    /// `None` when the head has no such file.
    pub(crate) fn at_head(&self, name: &str) -> Option<String> {
        let listed = self.git(&["ls-tree", "-r", "--name-only", "refs/heads/root", "files"]);
        let path = listed
            .lines()
            .find(|path| path.rsplit('/').next() == Some(name))?;
        let out = Command::new("git")
            .env("GIT_DIR", self.state().join("history.git"))
            .args(["show", &format!("refs/heads/root:{path}")])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        Some(String::from_utf8(out.stdout).unwrap())
    }

    fn head(&self) -> String {
        self.git(&["rev-parse", "refs/heads/root"])
    }

    /// Every ref and the commit it names: what a command that records
    /// nothing leaves as it was.
    fn refs(&self) -> String {
        self.git(&["for-each-ref", "--format=%(refname) %(objectname)"])
    }

    /// The commits of the whole store whose `Agentfs-Source` is a revert of
    /// `commit`.
    pub(crate) fn reverts_of(&self, commit: &str) -> usize {
        self.git(&["log", "--all", "--format=%B"])
            .matches(&format!("Agentfs-Source: revert {commit}"))
            .count()
    }
}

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

/// `path` written whole as `bytes` and closed.
fn save(session: &TreeSession, path: &str, bytes: &[u8]) {
    let file = Attrs {
        perm: Perm::from_mode(0o644),
        owner: FileOwner {
            uid: 1000,
            gid: 1000,
        },
    };
    let handle = {
        let mut guard = session.lock().unwrap();
        let handle = guard.write_open(path, Some(file)).unwrap();
        guard.truncate(handle, 0).unwrap();
        guard.write(handle, 0, bytes, false).unwrap();
        handle
    };
    session.close(handle).unwrap();
}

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

#[test]
fn restore_and_revert_on_a_tree_volume() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0), ("a", A1), ("a", LATER), ("b", "b\n")]);
    let c = &heads[1];

    // The revert lands: C's line undone, the agent's later line kept.
    let text = ok(&v.run(&["revert", c]));
    assert!(text.contains("  write a\n"), "{text}");
    assert!(
        text.contains(&format!("reverted {c}: commit {}", v.head())),
        "{text}"
    );
    assert_eq!(v.at_head("a").as_deref(), Some(REVERTED));
    assert_eq!(v.reverts_of(c), 1);

    // The whole tree as the first commit held it: `a` written, `b` removed,
    // as one commit at the root's head, by the integrator's client.
    let text = ok(&v.run(&["restore", ".", &heads[0]]));
    assert!(text.contains("  write a\n"), "{text}");
    assert!(text.contains("  remove b\n"), "{text}");
    assert!(
        text.contains(&format!(
            "restored 1 path(s), removed 1: commit {}",
            v.head()
        )),
        "{text}"
    );
    assert_eq!(v.at_head("a").as_deref(), Some(A0));
    assert_eq!(v.at_head("b"), None);
    let message = v.git(&["log", "-1", "--format=%B", "refs/heads/root"]);
    assert!(message.contains("Agentfs-Source: restore"), "{message}");
    assert!(message.contains("operator#"), "{message}");
    assert!(message.contains("@integrator/root"), "{message}");

    // Again: nothing to do, nothing recorded.
    let before = v.refs();
    let text = ok(&v.run(&["restore", "a", &heads[0]]));
    assert!(text.contains("already matches: nothing to do"), "{text}");
    assert_eq!(v.refs(), before);

    // Refusals, each exit 1 with nothing recorded.
    for (args, says) in [
        (
            &["restore", "a", "no-such-rev"][..],
            "restore refused: unknown commit",
        ),
        (
            &["revert", "no-such-rev"][..],
            "revert refused: unknown commit",
        ),
        (
            &["restore", "nothing-here", &heads[0]][..],
            "restore refused: nothing at",
        ),
        (&["restore", "/a", &heads[0]][..], "restore refused"),
    ] {
        let out = v.run(args);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {}", stderr(&out));
        assert!(stderr(&out).contains(says), "{args:?}: {}", stderr(&out));
    }
    // A tree command: --root is refused before anything is read.
    let out = v.run(&["--root", "/tmp", "restore", "a", &heads[0]]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("take --state only"),
        "{}",
        stderr(&out)
    );
    assert_eq!(v.refs(), before);
}

#[test]
fn a_second_revert_says_already_reverted() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0), ("a", A1), ("a", LATER)]);
    let c = &heads[1];
    ok(&v.run(&["revert", c]));
    let landed = v.head();
    let before = v.refs();
    let text = ok(&v.run(&["revert", c]));
    assert!(
        text.contains(&format!("already reverted at {landed}")),
        "{text}"
    );
    assert_eq!(v.refs(), before);
    assert_eq!(v.reverts_of(c), 1);
}

#[test]
fn exit_75_while_the_volume_is_held() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0), ("a", A1)]);
    let before = v.refs();
    let held = Recording::open(&v.state(), &PodContext::default()).unwrap();
    for args in [
        &["restore", "a", &heads[0]][..],
        &["restore", "--dry-run", "a", &heads[0]][..],
        &["revert", &heads[1]][..],
    ] {
        let out = v.run(args);
        assert_eq!(out.status.code(), Some(75), "{args:?}: {}", stderr(&out));
        assert!(stderr(&out).contains("busy"), "{args:?}: {}", stderr(&out));
    }
    drop(held);
    assert_eq!(v.refs(), before);
}

/// A recording state area is refused, pointing at the runbook that moves it
/// aside, and left as it was.
#[test]
fn a_recording_area_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let v = Volume { dir: tmp };
    agentfs_core::volume::init_with(
        &agentfs_core::volume::StateDir::new(v.state()),
        "demo",
        None,
        None,
    )
    .unwrap();
    let before = files(&v.state());
    for args in [&["restore", ".", "HEAD"][..], &["revert", "HEAD"][..]] {
        let out = v.run(args);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {}", stderr(&out));
        assert!(
            stderr(&out).contains("docs/runbooks/upgrading-the-sidecar.md"),
            "{args:?}: {}",
            stderr(&out)
        );
    }
    assert_eq!(files(&v.state()), before);
}

#[test]
fn dry_run_records_nothing() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0), ("a", A1), ("a", LATER)]);
    let before = v.refs();
    let text = ok(&v.run(&["restore", "--dry-run", "a", &heads[0]]));
    assert!(text.contains("  write a\n"), "{text}");
    assert!(
        text.contains("dry run: 1 change(s) planned, nothing recorded"),
        "{text}"
    );
    let text = ok(&v.run(&["revert", "--dry-run", &heads[1]]));
    assert!(text.contains("  write a\n"), "{text}");
    assert!(text.contains("whether the revert lands"), "{text}");
    assert_eq!(v.refs(), before);
    assert_eq!(v.at_head("a").as_deref(), Some(LATER));
}

#[test]
fn force_is_an_unknown_flag() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0), ("a", A1)]);
    let before = v.refs();
    for args in [
        &["restore", "--force", "a", &heads[0]][..],
        &["revert", "--force", &heads[1]][..],
    ] {
        let out = v.run(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {}", stderr(&out));
        assert!(
            stderr(&out).contains("unexpected argument '--force'"),
            "{args:?}: {}",
            stderr(&out)
        );
    }
    assert_eq!(v.refs(), before);
}

/// A revert killed after its Apply is recorded: the next run finds the fork
/// by its key and lands it, with no second Apply.
#[cfg(feature = "failpoints")]
#[test]
fn a_killed_revert_finishes_at_the_next_run() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0), ("a", A1), ("a", LATER)]);
    let c = &heads[1];
    let out = v.killed("service.integrate_applied=kill", &["revert", c]);
    assert_eq!(out.status.code(), None, "not killed: {}", stderr(&out));
    assert_eq!(v.at_head("a").as_deref(), Some(LATER));
    let text = ok(&v.run(&["revert", c]));
    assert!(
        text.contains(&format!("reverted {c}: commit {}", v.head())),
        "{text}"
    );
    assert_eq!(v.at_head("a").as_deref(), Some(REVERTED));
    assert_eq!(v.reverts_of(c), 1);
}

/// Every file under `dir` with its bytes.
fn files(dir: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    fn walk(dir: &Path, out: &mut std::collections::BTreeMap<PathBuf, Vec<u8>>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, out);
            } else {
                out.insert(path.clone(), std::fs::read(&path).unwrap_or_default());
            }
        }
    }
    let mut out = std::collections::BTreeMap::new();
    walk(dir, &mut out);
    out
}
