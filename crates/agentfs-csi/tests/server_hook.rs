//! The chart's git server's update hook (examples/docker/git-server/hooks/update)
//! run by the real `git` program on a bare repository named as the server
//! names it, with the refs [`Prefix`] builds: a volume's repository takes
//! only that volume's refs, `line` and `holder` moved as leased and every
//! other ref only created or moved forward, no `inbox/*` and no deletion.

use std::path::{Path, PathBuf};
use std::process::Command;

use agentfs_contracts::TreeId;
use agentfs_contracts::name::{Label, VolumeName};
use agentfs_contracts::replication::{CarriedRef, CommitId, Prefix, RowRef};

fn hooks() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/docker/git-server/hooks")
}

fn git(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap()
}

fn ok(dir: &Path, args: &[&str]) -> String {
    let out = git(dir, args);
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

struct Server {
    _dir: tempfile::TempDir,
    work: PathBuf,
    url: String,
}

impl Server {
    /// A bare repository `<volume>.git` under an install's directory with
    /// the server's settings, and a work repository to push from.
    fn new(volume: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("east").join(format!("{volume}.git"));
        std::fs::create_dir_all(&repo).unwrap();
        ok(&repo, &["init", "--quiet", "--bare"]);
        ok(
            &repo,
            &["config", "core.hooksPath", hooks().to_str().unwrap()],
        );
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        ok(&work, &["init", "--quiet"]);
        Self {
            url: repo.to_str().unwrap().to_owned(),
            work,
            _dir: dir,
        }
    }

    fn commit(&self, parent: Option<&str>, message: &str) -> String {
        let tree = ok(&self.work, &["write-tree"]);
        let mut args = vec!["commit-tree", tree.as_str(), "-m", message];
        if let Some(parent) = parent {
            args.extend(["-p", parent]);
        }
        ok(&self.work, &args)
    }

    fn push(&self, refspec: &str) -> bool {
        git(&self.work, &["push", "--quiet", &self.url, refspec])
            .status
            .success()
    }
}

#[test]
fn hook_patterns_match_prefix() {
    let name = VolumeName::parse("apps.data.pvc-1").unwrap();
    let prefix = Prefix::of(&name);
    let s = Server::new(name.as_str());
    let a = s.commit(None, "a");
    let b = s.commit(Some(&a), "b");
    let other = s.commit(None, "other");
    let root = prefix.carried(CarriedRef::Root);
    let row = prefix.carried(CarriedRef::Row(RowRef::Volume));
    let verify = prefix.carried(CarriedRef::Verify);
    let line = prefix.line();
    let holder = prefix.holder();
    let hold = Label::parse("hold-1").unwrap();
    let fenced = prefix.fenced(&hold, CarriedRef::Root);
    let fenced_notes = prefix.fenced(&hold, CarriedRef::Verify);
    let found = CommitId::from_bytes([7; 20]);
    let diverged = prefix.diverged(CarriedRef::Root, found);
    let diverged_notes = prefix.diverged(CarriedRef::Verify, found);
    let collision = prefix.collision(TreeId::Root, found);
    let fenced_collision = prefix.fenced_collision(&hold, TreeId::Root, found);

    // Every ref but `line` and `holder` is created, moved forward, and
    // never moved back or sideways, even forced.
    for name in [
        &root,
        &row,
        &verify,
        &fenced,
        &fenced_notes,
        &diverged,
        &diverged_notes,
        &collision,
        &fenced_collision,
    ] {
        assert!(s.push(&format!("{a}:{}", name.as_str())), "create {name:?}");
        assert!(
            s.push(&format!("{b}:{}", name.as_str())),
            "forward {name:?}"
        );
        assert!(
            !s.push(&format!("+{other}:{}", name.as_str())),
            "non-fast-forward {name:?}"
        );
        assert!(!s.push(&format!(":{}", name.as_str())), "delete {name:?}");
    }
    // `line` and `holder` move as their writers lease them.
    for name in [&line, &holder] {
        assert!(s.push(&format!("{a}:{}", name.as_str())), "create {name:?}");
        assert!(
            s.push(&format!("+{other}:{}", name.as_str())),
            "move {name:?}"
        );
    }
    // No deletion, no inbox, nothing outside the volume's prefix.
    assert!(!s.push(&format!(":{}", line.as_str())), "deletion");
    let inbox = format!("{}1", prefix.inbox_refs());
    assert!(!s.push(&format!("{a}:{inbox}")), "inbox");
    let another = Prefix::of(&VolumeName::parse("apps.other.pvc-2").unwrap());
    assert!(
        !s.push(&format!(
            "{a}:{}",
            another.carried(CarriedRef::Root).as_str()
        )),
        "another volume's prefix"
    );
    assert!(!s.push(&format!("{a}:refs/heads/main")), "a branch");
}
