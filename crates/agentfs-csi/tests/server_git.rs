//! The chart's git server's acceptance (fact F14): every push is checked
//! with `receive.fsckObjects`, and the image's list
//! (examples/docker/git-server/fsck.gitconfig) ignores every fsck id of its
//! git but `hasDotgit`, so the names agentfs's tree history writes land and
//! a `.git` entry stays refused. The list names the git release it was
//! taken from, which must be the one CI and the image run.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn fsck_list() -> PathBuf {
    root().join("examples/docker/git-server/fsck.gitconfig")
}

fn git(dir: &Path, args: &[&str], stdin: Option<&str>) -> Output {
    use std::io::Write as _;
    let mut child = Command::new("git")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .arg("--git-dir")
        .arg(dir)
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input
        .write_all(stdin.unwrap_or_default().as_bytes())
        .unwrap();
    drop(input);
    child.wait_with_output().unwrap()
}

fn ok(dir: &Path, args: &[&str], stdin: Option<&str>) -> String {
    let out = git(dir, args, stdin);
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn bare(dir: &Path) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    ok(dir, &["init", "--quiet", "--bare"], None);
    dir.to_owned()
}

/// The three trees: a `lines/` leaf named `.gitattributes` whose line is
/// longer than git parses, a directory named `.gitattributes`, and an entry
/// named `.git`; each as a commit.
fn commits(work: &Path) -> [String; 3] {
    let long = "a".repeat(3000);
    let blob = ok(work, &["hash-object", "-w", "--stdin"], Some(&long));
    let mktree = |text: String| ok(work, &["mktree"], Some(&text));
    let leaf = mktree(format!("100644 blob {blob}\t.gitattributes\n"));
    let fanout = mktree(format!("040000 tree {leaf}\tab\n"));
    let lines = mktree(format!("040000 tree {fanout}\tlines\n"));
    let inner = mktree(format!("100644 blob {blob}\tx\n"));
    let directory = mktree(format!("040000 tree {inner}\t.gitattributes\n"));
    let dotgit = mktree(format!("100644 blob {blob}\t.git\n"));
    [lines, directory, dotgit].map(|tree| ok(work, &["commit-tree", &tree, "-m", "t"], None))
}

fn lands(work: &Path, server: &Path, commit: &str, name: &str) -> bool {
    git(
        work,
        &[
            "push",
            server.to_str().unwrap(),
            &format!("{commit}:refs/heads/{name}"),
        ],
        None,
    )
    .status
    .success()
}

/// Mutation: ignore `hasDotgit` too → red.
#[test]
fn tree_history_names_land() {
    let dir = tempfile::tempdir().unwrap();
    let work = bare(&dir.path().join("work.git"));
    let [lines, directory, dotgit] = commits(&work);
    // git's default fsck refuses all three: the list is what lands them.
    let strict = bare(&dir.path().join("strict.git"));
    ok(&strict, &["config", "receive.fsckObjects", "true"], None);
    for (n, commit) in [&lines, &directory, &dotgit].into_iter().enumerate() {
        assert!(
            !lands(&work, &strict, commit, &format!("t{n}")),
            "default fsck: {n}"
        );
    }
    let server = bare(&dir.path().join("server.git"));
    ok(
        &server,
        &["config", "include.path", fsck_list().to_str().unwrap()],
        None,
    );
    assert!(
        lands(&work, &server, &lines, "lines"),
        "a lines/ leaf of a .gitattributes"
    );
    assert!(
        lands(&work, &server, &directory, "directory"),
        "a directory .gitattributes"
    );
    assert!(!lands(&work, &server, &dotgit, "dotgit"), ".git is refused");
}

/// The list's first line names the release `ci/git-release` pins and the
/// `git` this test runs; every id it ignores is one that git knows.
/// Mutation: edit the list's first line → red.
#[test]
fn the_fsck_list_is_this_gits() {
    let list = std::fs::read_to_string(fsck_list()).unwrap();
    let named = list
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("# git "))
        .expect("the list's first line names its git release");
    let pinned = std::fs::read_to_string(root().join("ci/git-release")).unwrap();
    assert_eq!(Some(named), pinned.lines().next(), "ci/git-release");
    let version = Command::new("git").arg("--version").output().unwrap();
    assert_eq!(
        String::from_utf8_lossy(&version.stdout).trim(),
        format!("git version {named}"),
        "the git that runs the tests"
    );
    // git refuses to start on an id it does not know, or one it may not
    // ignore.
    let ids: Vec<&str> = list
        .lines()
        .filter_map(|line| line.trim().strip_suffix(" = ignore"))
        .collect();
    assert!(ids.len() > 50, "{ids:?}");
    assert!(!ids.contains(&"hasDotgit"), "hasDotgit stays an error");
    let dir = tempfile::tempdir().unwrap();
    let repo = bare(&dir.path().join("r.git"));
    let mut args: Vec<String> = Vec::new();
    for id in &ids {
        args.extend(["-c".to_owned(), format!("fsck.{id}=ignore")]);
    }
    args.push("fsck".to_owned());
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    ok(&repo, &args, None);
    assert!(list.contains("fsckObjects = true"));
}

/// The packs of `repo`, by file name.
fn packs(repo: &Path) -> Vec<String> {
    std::fs::read_dir(repo.join("objects/pack"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.ends_with(".pack"))
        .collect()
}

/// The server's clean-up (examples/docker/git-server/homes.gitconfig): a
/// push packs the loose objects, though the repository turns git's own gc
/// off; the packs already there are not rewritten and nothing unreachable
/// is dropped.
/// Mutations: drop the `loose-objects` section, or `maintenance.gc.enabled`
/// (the repository's `gc.auto` unset) → red.
#[test]
fn a_push_packs_loose_objects_and_rewrites_nothing() {
    for gc_off in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let work = bare(&dir.path().join("work.git"));
        let server = bare(&dir.path().join("server.git"));
        let config = root().join("examples/docker/git-server/homes.gitconfig");
        let settings = [
            ("include.path", config.to_str().unwrap()),
            // After the include, so these win: no hooks here, a clean-up
            // after every push, and the push waits for it.
            ("core.hooksPath", "/dev/null"),
            ("maintenance.loose-objects.auto", "1"),
            ("maintenance.autoDetach", "false"),
        ];
        for (name, value) in settings {
            ok(&server, &["config", name, value], None);
        }
        let base = server.join("objects/pack/pack");
        // Two packs, over the limit at which gc would make them one.
        for n in 0..2 {
            let blob = ok(
                &server,
                &["hash-object", "-w", "--stdin"],
                Some(&format!("packed {n}")),
            );
            ok(
                &server,
                &["pack-objects", "-q", base.to_str().unwrap()],
                Some(&format!("{blob}\n")),
            );
            ok(&server, &["prune-packed", "-q"], None);
        }
        let before = packs(&server);
        assert_eq!(before.len(), 2);
        ok(&server, &["config", "gc.autoPackLimit", "1"], None);
        if gc_off {
            ok(&server, &["config", "gc.auto", "0"], None);
        }
        let unreachable = ok(&server, &["hash-object", "-w", "--stdin"], Some("loose"));

        let [_, directory, _] = commits(&work);
        assert!(lands(&work, &server, &directory, "main"));

        let after = packs(&server);
        assert!(before.iter().all(|pack| after.contains(pack)), "{after:?}");
        assert!(
            after.iter().any(|pack| pack.starts_with("loose-")),
            "gc.auto=0 set: {gc_off}: {after:?}"
        );
        ok(&server, &["cat-file", "-e", &unreachable], None);
        ok(&server, &["fsck", "--strict", "--connectivity-only"], None);
    }
}
