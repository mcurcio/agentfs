//! The chart's git server's acceptance (fact F14): every push is checked
//! with `receive.fsckObjects`, and the image's list
//! (examples/docker/git-server/fsck.gitconfig) ignores every fsck id of its
//! git but `hasDotgit`, so the names agentfs's tree history writes land and
//! a `.git` entry stays refused. The list names the git release it was
//! taken from, which must be the one the image runs. That release is the
//! server's own (examples/docker/git-server/git-release), built from source,
//! not the one the rest of agentfs runs: these tests run it.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn fsck_list() -> PathBuf {
    root().join("examples/docker/git-server/fsck.gitconfig")
}

/// The git the server's image runs, where CI builds it
/// (.github/actions/server-git); `AGENTFS_SERVER_GIT` names another place.
fn server_git() -> PathBuf {
    let git = std::env::var_os("AGENTFS_SERVER_GIT")
        .map_or_else(|| "/opt/agentfs-server-git/bin/git".into(), PathBuf::from);
    assert!(
        git.exists(),
        "no {}: build it with `ci/install-git.sh /opt/agentfs-server-git \
         examples/docker/git-server/git-release`, or set AGENTFS_SERVER_GIT",
        git.display()
    );
    git
}

fn git(dir: &Path, args: &[&str], stdin: Option<&str>) -> Output {
    run(
        &mut Command::new(server_git()),
        dir,
        args,
        stdin.unwrap_or_default().as_bytes(),
    )
}

fn run(program: &mut Command, dir: &Path, args: &[&str], stdin: &[u8]) -> Output {
    use std::io::Write as _;
    let mut child = program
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
    child.stdin.take().unwrap().write_all(stdin).unwrap();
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

/// The list's first line names the release the image builds and this test
/// runs; every id it ignores is one that git knows.
/// Mutation: edit the list's first line → red.
#[test]
fn the_fsck_list_is_this_gits() {
    let list = std::fs::read_to_string(fsck_list()).unwrap();
    let named = list
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("# git "))
        .expect("the list's first line names its git release");
    let pin = "examples/docker/git-server/git-release";
    let pinned = std::fs::read_to_string(root().join(pin)).unwrap();
    assert_eq!(Some(named), pinned.lines().next(), "{pin}");
    let version = Command::new(server_git())
        .arg("--version")
        .output()
        .unwrap();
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

/// A server repository with the image's settings, less its hooks. The
/// repository's own settings come after them, as they do in the image, where
/// they are git's system config: `git config` would write `core` above the
/// include.
fn server(dir: &Path) -> PathBuf {
    use std::io::Write as _;
    let server = bare(dir);
    let settings = root().join("examples/docker/git-server/homes.gitconfig");
    let mut config = std::fs::OpenOptions::new()
        .append(true)
        .open(server.join("config"))
        .unwrap();
    write!(
        config,
        "[include]\n\tpath = {}\n[core]\n\thooksPath = /dev/null\n",
        settings.display()
    )
    .unwrap();
    server
}

/// Writes one blob per text as a pack of `repo`, and returns its name.
fn pack(repo: &Path, texts: impl Iterator<Item = String>) -> String {
    let blobs: String = texts
        .map(|text| ok(repo, &["hash-object", "-w", "--stdin"], Some(&text)) + "\n")
        .collect();
    let base = repo.join("objects/pack/pack");
    let args = ["pack-objects", "-q", base.to_str().unwrap()];
    let name = ok(repo, &args, Some(&blobs));
    ok(repo, &["prune-packed", "-q"], None);
    format!("pack-{name}.pack")
}

/// The server's clean-up (examples/docker/git-server/homes.gitconfig),
/// though the repository turns git's own gc off: a push packs the loose
/// objects and merges the small packs, and leaves a pack more than twice
/// their size as it is. Nothing unreachable is dropped, however old, not
/// even when every pack is merged into one; no reflog entry expires; the
/// git agentfs runs reads the result.
/// Mutations: drop `maintenance.auto`, the `geometric-repack` section,
/// `gc.pruneExpire` or `maintenance.strategy` → red.
#[test]
fn a_push_merges_small_packs_and_drops_nothing() {
    let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
    for (gc_off, large) in [(true, true), (true, false), (false, true), (false, false)] {
        let case = format!("gc.auto=0: {gc_off}, a large pack: {large}");
        let dir = tempfile::tempdir().unwrap();
        let work = bare(&dir.path().join("work.git"));
        let server = server(&dir.path().join("server.git"));
        // A clean-up after every push, which waits for it.
        for (name, value) in [
            ("maintenance.geometric-repack.auto", "1"),
            ("maintenance.reflog-expire.auto", "-1"),
            ("maintenance.autoDetach", "false"),
        ] {
            ok(&server, &["config", name, value], None);
        }
        if gc_off {
            ok(&server, &["config", "gc.auto", "0"], None);
        }
        let [_, first, _] = commits(&work);
        assert!(lands(&work, &server, &first, "main"), "{case}");
        let reflog = server.join("logs/refs/heads/main");
        let zero = "0".repeat(40);
        let entry = format!("{zero} {first} t <t@example.invalid> 1000000000 +0000\tpush\n");
        std::fs::write(&reflog, &entry).unwrap();

        let big = large.then(|| pack(&server, (0..100).map(|n| format!("large {n}"))));
        let small = [0, 1].map(|n| pack(&server, std::iter::once(format!("small {n}"))));
        let unreachable = ok(&server, &["hash-object", "-w", "--stdin"], Some("loose"));
        let loose = server
            .join("objects")
            .join(&unreachable[..2])
            .join(&unreachable[2..]);
        let file = std::fs::File::open(&loose).unwrap();
        file.set_modified(old).unwrap();
        for name in &small {
            let file = std::fs::File::open(server.join("objects/pack").join(name)).unwrap();
            file.set_modified(old).unwrap();
        }

        let next = ok(
            &work,
            &[
                "commit-tree",
                &format!("{first}^{{tree}}"),
                "-p",
                &first,
                "-m",
                "next",
            ],
            None,
        );
        assert!(lands(&work, &server, &next, "main"), "{case}");

        let after = packs(&server);
        if let Some(big) = big {
            assert!(after.contains(&big), "{case}: {after:?}");
        }
        assert!(
            small.iter().all(|pack| !after.contains(pack)),
            "{case}: {after:?}"
        );
        assert!(!loose.exists(), "{case}: a loose object is packed");
        ok(&server, &["cat-file", "-e", &unreachable], None);
        for n in 0..2 {
            let blob = ok(
                &work,
                &["hash-object", "--stdin"],
                Some(&format!("small {n}")),
            );
            ok(&server, &["cat-file", "-e", &blob], None);
        }
        let log = std::fs::read_to_string(&reflog).unwrap();
        assert!(log.starts_with(&entry), "{case}: {log}");
        // The admin container and the runbooks read it with agentfs's git.
        let fsck = ["fsck", "--strict", "--connectivity-only"];
        let read = run(&mut Command::new("git"), &server, &fsck, b"");
        assert!(read.status.success(), "{case}: {read:?}");
    }
}

/// A file's version record after `saves` saves, as history keeps it: an
/// entry per save, the versions of files saved together close to each other.
fn record(file: usize, saves: usize) -> String {
    let version = |n: usize| 1_000_000 + 97 * n + 7 * file;
    (1..saves)
        .map(|n| {
            format!(
                "{{\"version\":\"{}:1\",\"count\":1,\"over\":\"{}:1\"}},",
                version(n),
                version(n - 1)
            )
        })
        .collect()
}

/// Two files saved together, push after push, each push of over 100
/// objects: once cleaned up, every version of a file's record but the first
/// few is a delta of that record, never of the other file's.
/// Mutation: drop `receive.unpackLimit` → red.
#[test]
fn records_pushed_together_are_deltas_of_their_own() {
    const PUSHES: usize = 12;
    const FILES: [&str; 2] = ["ab/cd/state/a.heartbeat", "12/34/cron/b_heartbeat"];
    let dir = tempfile::tempdir().unwrap();
    let work = bare(&dir.path().join("work.git"));
    let server = server(&dir.path().join("server.git"));
    ok(&server, &["config", "maintenance.auto", "false"], None);
    let mut records: Vec<Vec<String>> = vec![Vec::new(); FILES.len()];
    for push in 0..PUSHES {
        let mut save = format!(
            "commit refs/heads/main\ncommitter t <t@example.invalid> {} +0000\ndata 0\n",
            1_000_000_000 + push
        );
        if push > 0 {
            save.push_str("from refs/heads/main^0\n");
        }
        let mut file = |path: &str, text: &str| {
            save.push_str(&format!(
                "M 100644 inline {path}\ndata {}\n{text}\n",
                text.len()
            ));
        };
        for (n, path) in FILES.iter().enumerate() {
            file(&format!("files/{path}"), &format!("{push}"));
            file(&format!("lines/{path}"), &record(n, 2000 + push));
        }
        for name in 0..100 {
            file(&format!("names/{push}/{name}"), &format!("{push} {name}"));
        }
        ok(&work, &["fast-import", "--quiet"], Some(&save));
        assert!(lands(&work, &server, "main", "main"));
        for (n, path) in FILES.iter().enumerate() {
            let record = format!("main:lines/{path}");
            records[n].push(ok(&work, &["rev-parse", &record], None));
        }
        if push % 4 == 3 {
            let task = ["maintenance", "run", "--task=geometric-repack", "--quiet"];
            ok(&server, &task, None);
        }
    }
    for own in &records {
        let format = "--batch-check=%(deltabase)";
        let bases = ok(&server, &["cat-file", format], Some(&own.join("\n")));
        let deltas = bases
            .lines()
            .filter(|base| own.iter().any(|o| o == base))
            .count();
        // One each clean-up may start a chain anew.
        assert!(deltas >= PUSHES - 3, "{deltas} of {PUSHES}: {bases}");
    }
}

/// The server's `pre-auto-gc` hook decides on every clean-up: git asks it
/// before a merge, and runs none it refuses (the hook itself:
/// agentfs-cli's tests/server_hook.rs).
#[test]
fn a_refused_clean_up_does_not_run() {
    use std::os::unix::fs::PermissionsExt as _;
    for refuse in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let work = bare(&dir.path().join("work.git"));
        let server = server(&dir.path().join("server.git"));
        let hooks = dir.path().join("hooks");
        std::fs::create_dir(&hooks).unwrap();
        let hook = hooks.join("pre-auto-gc");
        std::fs::write(&hook, format!("#!/bin/sh\nexit {}\n", u8::from(refuse))).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        let hooks = hooks.to_str().unwrap();
        ok(&server, &["config", "core.hooksPath", hooks], None);
        ok(
            &server,
            &["config", "maintenance.autoDetach", "false"],
            None,
        );
        let small = [0, 1].map(|n| pack(&server, std::iter::once(format!("small {n}"))));
        let [_, commit, _] = commits(&work);
        assert!(lands(&work, &server, &commit, "main"));
        let after = packs(&server);
        let kept = small.iter().all(|pack| after.contains(pack));
        assert_eq!(kept, refuse, "{after:?}");
    }
}

/// What `git receive-pack` answers a push of `new` over `old` on
/// `refs/heads/main` that sends only `objects`, and its trace2 events.
fn push_of(work: &Path, server: &Path, old: &str, new: &str, objects: &[&str]) -> [String; 2] {
    let list = objects.join("\n") + "\n";
    let packed = git(work, &["pack-objects", "-q", "--stdout"], Some(&list));
    assert!(packed.status.success(), "{packed:?}");
    let command = format!("{old} {new} refs/heads/main\0report-status");
    let mut input = format!("{:04x}{command}0000", command.len() + 4).into_bytes();
    input.extend(packed.stdout);
    let out = run(
        Command::new(server_git()).env("GIT_TRACE2_EVENT", "2"),
        server,
        &["receive-pack", server.to_str().unwrap()],
        &input,
    );
    [out.stdout, out.stderr].map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

/// The server checks a push against its parents' trees, not by walking
/// every file, and still refuses one that names an object neither side has.
/// Mutation: drop `transfer.connectivityCheck` → red.
#[test]
fn the_connectivity_check_is_incremental_and_refuses_a_hole() {
    let dir = tempfile::tempdir().unwrap();
    let work = bare(&dir.path().join("work.git"));
    let blob = |text: &str| ok(&work, &["hash-object", "-w", "--stdin"], Some(text));
    let (kept, added) = (blob("kept"), blob("added"));
    let base_tree = ok(
        &work,
        &["mktree"],
        Some(&format!("100644 blob {kept}\tkept\n")),
    );
    let base = ok(&work, &["commit-tree", &base_tree, "-m", "base"], None);
    let entries = format!("100644 blob {added}\tadded\n100644 blob {kept}\tkept\n");
    let tree = ok(&work, &["mktree"], Some(&entries));
    let args = ["commit-tree", &tree, "-p", &base, "-m", "next"];
    let next = ok(&work, &args, None);
    for whole in [false, true] {
        let server = server(&dir.path().join(format!("server-{whole}.git")));
        // Unpacking a strict push finds the hole first: this is the check
        // of its own.
        ok(&server, &["config", "receive.fsckObjects", "false"], None);
        assert!(lands(&work, &server, &base, "main"));
        let mut objects = vec![next.as_str(), &tree];
        if whole {
            objects.push(&added);
        }
        let [answer, trace] = push_of(&work, &server, &base, &next, &objects);
        // git falls back to the full walk where it finds no parent to
        // compare with; only the incremental check counts its trees.
        assert!(trace.contains("tree-verify"), "{trace}");
        assert_eq!(answer.contains("ok refs/heads/main"), whole, "{answer}");
        let landed = ok(&server, &["rev-parse", "main"], None);
        assert_eq!(landed == next, whole);
    }
}
