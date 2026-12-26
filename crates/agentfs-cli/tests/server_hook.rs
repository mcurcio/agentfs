//! The chart's git server's hook as the image runs it: the real
//! `examples/docker/git-server/hooks/pre-receive`, which runs the real
//! `agentfs server-hook pre-receive`, in a bare repository with the
//! server's config and the admin's keys (`agentfs.volume`,
//! `agentfs.volumeId`, `agentfs.role`).

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const ID: &str = "01010101-0101-4101-8101-010101010101";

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

/// A home repository whose hooks are the image's, and the `PATH` that finds
/// this build's `agentfs` before any other, told of a shared directory of
/// the test's.
fn server(dir: &Path) -> (PathBuf, String) {
    let repo = dir.join("repo.git");
    std::fs::create_dir_all(&repo).unwrap();
    ok(&repo, &["init", "--quiet", "--bare"]);
    let hooks =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/docker/git-server/hooks");
    for (key, value) in [
        ("core.hooksPath", hooks.to_str().unwrap()),
        ("agentfs.volume", "apps.data.pvc-1"),
        ("agentfs.volumeId", ID),
        ("agentfs.role", "home"),
    ] {
        ok(&repo, &["config", key, value]);
    }
    // The hooks that sync the disk find the pod's shared directory here.
    let bin = dir.join("bin");
    let shared = dir.join("shared");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&shared).unwrap();
    let agentfs = bin.join("agentfs");
    std::fs::write(
        &agentfs,
        format!(
            "#!/bin/sh\ncase $2 in reference-transaction | receive-report) \
             set -- \"$@\" --shared '{}' ;; esac\nexec '{}' \"$@\"\n",
            shared.display(),
            env!("CARGO_BIN_EXE_agentfs")
        ),
    )
    .unwrap();
    std::fs::set_permissions(&agentfs, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    (repo, path)
}

/// A writer's tip pushed without `line` is refused through the real binary,
/// which git relays; the same login's published branch lands.
/// Mutation: exit 0 on a refusal → red.
#[test]
fn the_hook_is_the_binary() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, path) = server(dir.path());
    let work = dir.path().join("work.git");
    std::fs::create_dir_all(&work).unwrap();
    ok(&work, &["init", "--quiet", "--bare"]);
    let tree = ok(&work, &["mktree"]);
    let tip = ok(&work, &["commit-tree", &tree, "-m", "root"]);
    let writer = format!("{ID}-writer.1");
    let env = [("REMOTE_USER", writer.as_str()), ("PATH", path.as_str())];
    let root = "refs/agentfs/apps.data.pvc-1/v0/root";
    let out = git(
        &work,
        &["push", repo.to_str().unwrap(), &format!("{tip}:{root}")],
        &env,
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(
        stderr.contains("agentfs: push refused:") && stderr.contains("does not move the line"),
        "{stderr}"
    );
    assert!(
        !git(&repo, &["rev-parse", "--verify", "--quiet", root], &[])
            .status
            .success()
    );
    let out = git(
        &work,
        &[
            "push",
            repo.to_str().unwrap(),
            &format!("{tip}:refs/heads/main"),
        ],
        &env,
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Before a clean-up: an interrupted one's files go, and a clean-up runs
/// only with room for the packs git would merge, never counting a large
/// pack it would leave alone.
/// Mutations: drop the sweep; count every pack; compare nothing → red.
#[test]
fn a_clean_up_without_room_is_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, path) = server(dir.path());
    let store = repo.join("objects/pack");
    let pack = |name: &str, count: u32| {
        let blobs: String = (0..count)
            .map(|n| {
                let file = dir.path().join("blob");
                std::fs::write(&file, format!("{name} {n}")).unwrap();
                ok(&repo, &["hash-object", "-w", file.to_str().unwrap()]) + "\n"
            })
            .collect();
        let list = dir.path().join("list");
        std::fs::write(&list, blobs).unwrap();
        let out = Command::new("git")
            .arg("--git-dir")
            .arg(&repo)
            .args(["pack-objects", "-q"])
            .arg(store.join("pack"))
            .stdin(std::fs::File::open(&list).unwrap())
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let hash = String::from_utf8(out.stdout).unwrap();
        store.join(format!("pack-{}.pack", hash.trim()))
    };
    let hook = || {
        Command::new(env!("CARGO_BIN_EXE_agentfs"))
            .args(["server-hook", "pre-auto-gc", "--log"])
            .arg(dir.path().join("log"))
            .env("GIT_DIR", &repo)
            .env("PATH", &path)
            .status()
            .unwrap()
            .success()
    };
    // Sparse: larger than any disk these tests run on, and no space used.
    let huge = |pack: &Path| {
        std::fs::set_permissions(pack, std::fs::Permissions::from_mode(0o644)).unwrap();
        let file = std::fs::OpenOptions::new().write(true).open(pack).unwrap();
        file.set_len(1 << 43).unwrap();
    };
    let log = dir.path().join("log");
    std::fs::write(&log, "").unwrap();
    let logged = || std::fs::read_to_string(&log).unwrap();

    let large = pack("large", 20);
    let small = pack("small", 1);
    pack("smaller", 1);
    for left in ["tmp_pack_x", ".tmp-1-pack-x.pack", "multi-pack-index.lock"] {
        std::fs::write(store.join(left), "x").unwrap();
    }
    huge(&large);
    assert!(hook(), "{}", logged());
    for left in ["tmp_pack_x", ".tmp-1-pack-x.pack", "multi-pack-index.lock"] {
        assert!(!store.join(left).exists(), "{left}");
        assert!(
            logged().contains(&format!("removed {left}")),
            "{}",
            logged()
        );
    }
    assert!(large.exists() && small.exists());

    huge(&small);
    assert!(!hook(), "{}", logged());
    assert!(
        logged().contains("clean-up skipped: it needs"),
        "{}",
        logged()
    );
}
