//! A producer's patches, built with the `git` program in a volume's inbox
//! (docs/patches.md): the patch tests' and the remote-backed volume tests'.

use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

use agentfs_contracts::meta::{Kind, Meta, Perm};
use agentfs_contracts::patches::PatchNumber;
use agentfs_contracts::paths::TreeName;
use agentfs_contracts::replication::{CommitId, Prefix};
use agentfs_engine::layout;

/// `git` on the bare repository `repo` as the producer, `stdin` fed to it;
/// its stdout, trimmed.
pub fn git_in(repo: &Path, index: Option<&Path>, args: &[&str], stdin: &[u8]) -> String {
    let mut command = Command::new("git");
    command
        .env("GIT_DIR", repo)
        .env("GIT_AUTHOR_NAME", "producer")
        .env("GIT_AUTHOR_EMAIL", "producer@example.invalid")
        .env("GIT_COMMITTER_NAME", "producer")
        .env("GIT_COMMITTER_EMAIL", "producer@example.invalid");
    if let Some(index) = index {
        command.env("GIT_INDEX_FILE", index);
    }
    let mut child = command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// A patch in `repo` on `base`: each `(path, bytes)` written as a file in
/// the volume's layout, with `message`. Its tip.
pub fn patch(repo: &Path, base: CommitId, files: &[(&str, &[u8])], message: &str) -> CommitId {
    patch_removing(repo, base, files, &[], message)
}

/// [`patch`], each layout entry of `removed` (a `files/` or `dirs/`
/// entry) removed first.
pub fn patch_removing(
    repo: &Path,
    base: CommitId,
    files: &[(&str, &[u8])],
    removed: &[&str],
    message: &str,
) -> CommitId {
    let index = repo.join("test-index");
    let _ = std::fs::remove_file(&index);
    let index = Some(index.as_path());
    git_in(repo, index, &["read-tree", &base.to_string()], b"");
    let mode = layout::file_mode(&Meta::new(
        Kind::File,
        agentfs_contracts::meta::Attrs {
            perm: Perm::from_mode(0o644),
            owner: agentfs_contracts::clients::FileOwner {
                uid: 1000,
                gid: 1000,
            },
        },
    ));
    let mut info = String::new();
    for entry in removed {
        info.push_str(&format!("0 {}\t{entry}\n", "0".repeat(40)));
    }
    for (path, bytes) in files {
        let blob = git_in(repo, index, &["hash-object", "-w", "--stdin"], bytes);
        let entry = layout::file_entry(&TreeName::new(*path).unwrap()).unwrap();
        info.push_str(&format!("{mode:o} {blob}\t{entry}\n"));
    }
    git_in(
        repo,
        index,
        &["update-index", "--index-info"],
        info.as_bytes(),
    );
    let tree = git_in(repo, index, &["write-tree"], b"");
    let tip = git_in(
        repo,
        None,
        &["commit-tree", &tree, "-p", &base.to_string(), "-m", message],
        b"",
    );
    tip.parse().unwrap()
}

/// Patch `n`'s ref of `prefix` in `repo` set to `tip`, as a producer's push
/// sets it.
pub fn queue(repo: &Path, prefix: &Prefix, n: PatchNumber, tip: CommitId) {
    let name = prefix.inbox(n);
    git_in(
        repo,
        None,
        &["update-ref", name.as_str(), &tip.to_string()],
        b"",
    );
}
