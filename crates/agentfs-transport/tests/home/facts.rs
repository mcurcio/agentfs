//! The facts of git a home's lease rests on, each checked on the real
//! `git` program (docs/library/transport.md). Each test's mutation is its own negation:
//! asserting the opposite turns it red. D7 is `program::tests`', where the
//! program's own credential helper is in reach; F9 (Kubernetes'), F14 and
//! F16 (the chart's git server's) are named in docs/library/transport.md.

use std::path::Path;
use std::process::Output;

use agentfs_contracts::remote::AlarmLabel;
use agentfs_test_home::{TestHome, git, git_command};
use agentfs_transport::program::label_of;

const LINE: &str = "refs/agentfs/vol/v1/line";
const ROOT: &str = "refs/agentfs/vol/v1/root";

/// A client repository: bare, with commits made by [`Client::commit`].
struct Client {
    dir: tempfile::TempDir,
}

impl Client {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "--quiet", "--bare", "c.git"]).unwrap();
        Self { dir }
    }

    fn path(&self) -> std::path::PathBuf {
        self.dir.path().join("c.git")
    }

    /// A commit with a file of `text`, after `parents`.
    fn commit(&self, parents: &[&str], text: &str) -> String {
        commit(&self.path(), parents, text)
    }

    /// `git push args` from this client.
    fn push(&self, args: &[&str]) -> Output {
        push_from(&self.path(), args)
    }
}

/// `git push args` from the repository at `dir`.
fn push_from(dir: &Path, args: &[&str]) -> Output {
    git_command(dir).arg("push").args(args).output().unwrap()
}

/// A commit in the repository at `dir`, its one file `text`.
fn commit(dir: &Path, parents: &[&str], text: &str) -> String {
    commit_files(dir, parents, &[("file", text)], text)
}

/// The output of `git args` in `dir` with `input` on its standard input.
fn piped(dir: &Path, args: &[&str], input: &str) -> String {
    let mut child = git_command(dir)
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::io::Write::write_all(child.stdin.as_mut().unwrap(), input.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// A commit in the repository at `dir` whose files are `files` (name,
/// text), after `parents`, its message `message`.
fn commit_files(dir: &Path, parents: &[&str], files: &[(&str, &str)], message: &str) -> String {
    let mut tree = String::new();
    for (name, text) in files {
        let blob = piped(dir, &["hash-object", "-w", "--stdin"], text);
        tree.push_str(&format!("100644 blob {blob}\t{name}\n"));
    }
    let tree = piped(dir, &["mktree"], &tree);
    let mut args = vec!["commit-tree".to_owned(), tree];
    for parent in parents {
        args.push("-p".into());
        args.push((*parent).to_owned());
    }
    args.extend(["-m".to_owned(), message.to_owned()]);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    git(dir, &args).unwrap()
}

/// `len` characters that do not compress much: a fixed pseudo-random
/// sequence from `seed`, six bits a character.
fn noise(seed: u64, len: usize) -> String {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut x = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
    (0..len)
        .map(|_| {
            x = x
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            char::from(CHARS[usize::try_from(x >> 58).unwrap()])
        })
        .collect()
}

/// A hook `name` of `body` (POSIX shell) in `home`.
fn hook(home: &TestHome, name: &str, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    let path = home.path().join("hooks").join(name);
    std::fs::create_dir_all(home.path().join("hooks")).unwrap();
    std::fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// What git said, both streams.
fn said(out: &Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    )
}

fn at(home: &TestHome, name: &str) -> Option<String> {
    home.refs().unwrap().get(name).cloned()
}

/// A home whose line and root are at one commit `a`, pushed from `client`.
fn started(home: &TestHome, client: &Client) -> String {
    let a = client.commit(&[], "a");
    let out = client.push(&[
        "--atomic",
        &home.url(),
        &format!("{a}:{LINE}"),
        &format!("{a}:{ROOT}"),
    ]);
    assert!(out.status.success(), "{}", said(&out));
    a
}

/// A `pre-receive` that logs every command it is sent to `log`.
fn logging_hook(home: &TestHome, log: &Path) {
    home.pre_receive(&format!("cat >> '{}'\nexit 0\n", log.display()))
        .unwrap();
}

/// F1: receive-pack checks each command's old value inside its ref
/// transaction: a push whose old value was advertised, held in
/// `pre-receive` while an operator moves the ref, is refused there.
#[test]
fn f1_the_old_value_is_checked_in_the_transaction() {
    let home = TestHome::new().unwrap();
    let client = Client::new();
    let a = started(&home, &client);
    let b = client.commit(&[&a], "b");
    let c = commit(home.path(), &[], "c");
    let pause = home.pause_in_pre_receive().unwrap();
    let url = home.url();
    let from = client.path();
    let push = std::thread::spawn(move || {
        push_from(
            &from,
            &[
                "--atomic",
                "--porcelain",
                &format!("--force-with-lease={LINE}:{a}"),
                &url,
                &format!("{b}:{LINE}"),
            ],
        )
    });
    pause.arrived().unwrap();
    home.operator_write(LINE, &c).unwrap();
    pause.release().unwrap();
    let out = push.join().unwrap();
    assert!(!out.status.success());
    assert!(said(&out).contains("but expected"), "{}", said(&out));
    assert_eq!(at(&home, LINE), Some(c));
}

/// F2: with `--atomic`, one failed command fails them all: a ref lock on
/// `line` refuses the root's update too. Without it, the root moves.
#[test]
fn f2_atomic_fails_every_command_with_one() {
    let home = TestHome::new().unwrap();
    let client = Client::new();
    let a = started(&home, &client);
    let b = client.commit(&[&a], "b");
    home.plant_ref_lock(LINE).unwrap();
    let refspecs = [format!("{b}:{LINE}"), format!("{b}:{ROOT}")];
    let out = client.push(&["--atomic", &home.url(), &refspecs[0], &refspecs[1]]);
    assert!(!out.status.success());
    assert_eq!(at(&home, ROOT), Some(a.clone()));
    let out = client.push(&[&home.url(), &refspecs[0], &refspecs[1]]);
    assert!(!out.status.success());
    assert_eq!(at(&home, ROOT), Some(b));
}

/// F3: a ref pushed at the value the home holds sends no command: no hook
/// sees it and no lock is taken, so a stale holder's unchanged ref lands
/// with the rest (the bug of the built protocol).
#[test]
fn f3_an_unchanged_ref_sends_no_command() {
    let home = TestHome::new().unwrap();
    let client = Client::new();
    let a = started(&home, &client);
    let b = client.commit(&[&a], "b");
    let log = home.path().join("commands");
    logging_hook(&home, &log);
    home.plant_ref_lock(LINE).unwrap();
    let out = client.push(&[
        "--atomic",
        &format!("--force-with-lease={LINE}:{a}"),
        &home.url(),
        &format!("{a}:{LINE}"),
        &format!("{b}:{ROOT}"),
    ]);
    assert!(out.status.success(), "{}", said(&out));
    let commands = std::fs::read_to_string(&log).unwrap();
    assert!(commands.contains(ROOT), "{commands}");
    assert!(!commands.contains(LINE), "{commands}");
}

/// F4: a lease is a force: a leased non-fast-forward lands.
#[test]
fn f4_a_lease_is_a_force() {
    let home = TestHome::new().unwrap();
    let client = Client::new();
    let a = started(&home, &client);
    let unrelated = client.commit(&[], "unrelated");
    let out = client.push(&[
        "--atomic",
        &format!("--force-with-lease={LINE}:{a}"),
        &home.url(),
        &format!("{unrelated}:{LINE}"),
    ]);
    assert!(out.status.success(), "{}", said(&out));
    assert_eq!(at(&home, LINE), Some(unrelated));
}

/// F5: a plain refspec in an atomic push: the client refuses a
/// non-fast-forward and sends nothing (no hook runs).
#[test]
fn f5_a_plain_non_fast_forward_sends_nothing() {
    let home = TestHome::new().unwrap();
    let client = Client::new();
    let a = started(&home, &client);
    let b = client.commit(&[&a], "b");
    let unrelated = client.commit(&[], "unrelated");
    let log = home.path().join("commands");
    logging_hook(&home, &log);
    let out = client.push(&[
        "--atomic",
        "--porcelain",
        &home.url(),
        &format!("{b}:{LINE}"),
        &format!("{unrelated}:{ROOT}"),
    ]);
    assert!(!out.status.success());
    assert!(said(&out).contains("(non-fast-forward)"), "{}", said(&out));
    assert!(!log.exists());
    assert_eq!(at(&home, LINE), Some(a));
}

/// F6: `receive.deny*` cover only `refs/heads/`: with `denyDeletes` and
/// `denyNonFastForwards` set, a branch's rewind and deletion are refused,
/// and a volume's `line` is rewound and deleted all the same. So the chart's
/// git server's own `pre-receive` refuses a volume's deletions.
#[test]
fn f6_receive_deny_covers_only_branches() {
    let home = TestHome::new().unwrap();
    let client = Client::new();
    let a = started(&home, &client);
    let branch = "refs/heads/main";
    let out = client.push(&[&home.url(), &format!("{a}:{branch}")]);
    assert!(out.status.success(), "{}", said(&out));
    git(home.path(), &["config", "receive.denyDeletes", "true"]).unwrap();
    git(
        home.path(),
        &["config", "receive.denyNonFastForwards", "true"],
    )
    .unwrap();
    let unrelated = client.commit(&[], "unrelated");
    for name in [branch, LINE] {
        let rewound = client.push(&["--force", &home.url(), &format!("{unrelated}:{name}")]);
        let deleted = client.push(&[&home.url(), &format!(":{name}")]);
        let guarded = name == branch;
        assert_eq!(
            rewound.status.success(),
            !guarded,
            "{name}: {}",
            said(&rewound)
        );
        assert_eq!(
            deleted.status.success(),
            !guarded,
            "{name}: {}",
            said(&deleted)
        );
    }
    assert_eq!(at(&home, branch), Some(a));
    assert_eq!(at(&home, LINE), None);
}

/// F7: only `pre-receive` sees every command of a push: it runs once with
/// all of them, while `update` runs once a ref, each run seeing one.
#[test]
fn f7_only_pre_receive_sees_every_command() {
    let home = TestHome::new().unwrap();
    let client = Client::new();
    let a = started(&home, &client);
    let b = client.commit(&[&a], "b");
    let (whole, each) = (home.path().join("whole"), home.path().join("each"));
    home.pre_receive(&format!(
        "{{ echo run; cat; }} >> '{}'\nexit 0\n",
        whole.display()
    ))
    .unwrap();
    hook(
        &home,
        "update",
        &format!("echo \"run $1\" >> '{}'\nexit 0\n", each.display()),
    );
    let out = client.push(&[
        "--atomic",
        &home.url(),
        &format!("{b}:{LINE}"),
        &format!("{b}:{ROOT}"),
    ]);
    assert!(out.status.success(), "{}", said(&out));
    let whole = std::fs::read_to_string(whole).unwrap();
    let runs = |text: &str| text.lines().filter(|l| l.starts_with("run")).count();
    assert_eq!(runs(&whole), 1, "{whole}");
    assert!(whole.contains(LINE) && whole.contains(ROOT), "{whole}");
    let each = std::fs::read_to_string(each).unwrap();
    assert_eq!(runs(&each), 2, "{each}");
    for run in each.lines() {
        assert_eq!(run.split(' ').count(), 2, "one ref a run: {each}");
    }
}

/// F10: a push whose reply the client lost lands; the same commit sent
/// again at the same lease lands it exactly once, in either order: after
/// it (up to date), or before it while it waits in `pre-receive` (it is
/// then refused).
#[test]
fn f10_a_lost_reply_lands_once_in_either_order() {
    let home = TestHome::new().unwrap();
    let client = Client::new();
    let a = started(&home, &client);
    let b = client.commit(&[&a], "b");
    let lease = format!("--force-with-lease={LINE}:{a}");
    let refspec = format!("{b}:{LINE}");
    home.kill_client_keep_server().unwrap();
    let out = client.push(&["--atomic", &lease, &home.url(), &refspec]);
    assert!(out.status.code().is_none(), "the client was killed");
    assert_eq!(at(&home, LINE), Some(b.clone()));
    let out = client.push(&["--atomic", "--porcelain", &lease, &home.url(), &refspec]);
    assert!(out.status.success(), "{}", said(&out));
    assert!(said(&out).contains("[up to date]"));
    let moves = git(home.path(), &["reflog", "show", "--format=%H", LINE]).unwrap();
    assert_eq!(moves.lines().filter(|l| *l == b).count(), 1);
    // The other order: the first send still waits when the second lands.
    let c = client.commit(&[&b], "c");
    let lease = format!("--force-with-lease={LINE}:{b}");
    let refspec = format!("{c}:{LINE}");
    let pause = home.pause_in_pre_receive().unwrap();
    let url = home.url();
    let (first_lease, first_refspec) = (lease.clone(), refspec.clone());
    let from = client.path();
    let first = std::thread::spawn(move || {
        push_from(&from, &["--atomic", &first_lease, &url, &first_refspec])
    });
    pause.arrived().unwrap();
    let out = client.push(&["--atomic", &lease, &home.url(), &refspec]);
    assert!(out.status.success(), "{}", said(&out));
    pause.release().unwrap();
    let out = first.join().unwrap();
    assert!(!out.status.success());
    let moves = git(home.path(), &["reflog", "show", "--format=%H", LINE]).unwrap();
    assert_eq!(moves.lines().filter(|l| *l == c).count(), 1);
}

/// F11: a commit whose one parent is a line value fetched at depth 1 is
/// pushed, leased, from the shallow repository.
#[test]
fn f11_a_take_is_pushed_from_depth_one() {
    let home = TestHome::new().unwrap();
    let client = Client::new();
    let a = started(&home, &client);
    let b = client.commit(&[&a], "b");
    let out = client.push(&[
        &format!("--force-with-lease={LINE}:{a}"),
        &home.url(),
        &format!("{b}:{LINE}"),
    ]);
    assert!(out.status.success());
    let shallow = Client::new();
    git(
        &shallow.path(),
        &["fetch", "--quiet", "--depth=1", &home.url(), LINE],
    )
    .unwrap();
    assert!(shallow.path().join("shallow").exists());
    assert!(git(&shallow.path(), &["cat-file", "-e", &a]).is_err());
    let take = shallow.commit(&[&b], "take");
    let out = shallow.push(&[
        "--atomic",
        &format!("--force-with-lease={LINE}:{b}"),
        &home.url(),
        &format!("{take}:{LINE}"),
    ]);
    assert!(out.status.success(), "{}", said(&out));
    assert_eq!(at(&home, LINE), Some(take));
}

/// F12: a save sent create-or-forward is forwarded by each later write;
/// sent create-only, it refuses the next write whole.
#[test]
fn f12_a_forwarded_save_converges_a_create_only_one_refuses() {
    let home = TestHome::new().unwrap();
    let client = Client::new();
    let a = started(&home, &client);
    let saved = "refs/agentfs/vol/v1/diverged/root/x";
    let s1 = client.commit(&[&a], "s1");
    let s2 = client.commit(&[&s1], "s2");
    let s3 = client.commit(&[&s2], "s3");
    for (s, line) in [(&s1, &s1), (&s2, &s2)] {
        let out = client.push(&[
            "--atomic",
            &home.url(),
            &format!("{s}:{saved}"),
            &format!("{line}:{LINE}"),
        ]);
        assert!(out.status.success(), "{}", said(&out));
    }
    let out = client.push(&[
        "--atomic",
        &format!("--force-with-lease={saved}:"),
        &home.url(),
        &format!("{s3}:{saved}"),
        &format!("{s3}:{LINE}"),
    ]);
    assert!(!out.status.success());
    assert_eq!(at(&home, LINE), Some(s2));
}

/// F13: `receive.maxInputSize` bounds a whole push, not each object: a
/// push of four blobs, each far under the bound, is refused together, and
/// a repository without the setting takes the same push.
#[test]
fn f13_max_input_size_bounds_the_whole_push() {
    let bounded = TestHome::new().unwrap();
    let unbounded = TestHome::new().unwrap();
    let client = Client::new();
    let a = started(&bounded, &client);
    git(bounded.path(), &["config", "receive.maxInputSize", "8000"]).unwrap();
    let small = client.commit(&[&a], &noise(0, 2000));
    let out = client.push(&[&bounded.url(), &format!("{small}:{LINE}")]);
    assert!(
        out.status.success(),
        "one blob under the bound: {}",
        said(&out)
    );
    let texts: Vec<String> = (1..=4).map(|n| noise(n, 3000)).collect();
    let files: Vec<(&str, &str)> = ["1", "2", "3", "4"]
        .into_iter()
        .zip(texts.iter().map(String::as_str))
        .collect();
    let many = commit_files(&client.path(), &[&small], &files, "many");
    let out = client.push(&[&bounded.url(), &format!("{many}:{LINE}")]);
    assert!(!out.status.success());
    assert!(
        said(&out).contains("maximum allowed size"),
        "{}",
        said(&out)
    );
    assert_eq!(at(&bounded, LINE), Some(small));
    let out = client.push(&[&unbounded.url(), &format!("{many}:{LINE}")]);
    assert!(out.status.success(), "{}", said(&out));
}

/// F15: a ref lock a killed receive-pack left refuses every write with
/// `File exists`, unlike a lost swap's `but expected`; once removed, the
/// same push lands.
#[test]
fn f15_a_stale_ref_lock_refuses_until_removed() {
    let home = TestHome::new().unwrap();
    let client = Client::new();
    let a = started(&home, &client);
    let b = client.commit(&[&a], "b");
    let args = [
        "--atomic".to_owned(),
        format!("--force-with-lease={LINE}:{a}"),
        home.url(),
        format!("{b}:{LINE}"),
    ];
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    home.plant_ref_lock(LINE).unwrap();
    for _ in 0..2 {
        let out = client.push(&args);
        assert!(!out.status.success());
        assert!(said(&out).contains("File exists"), "{}", said(&out));
        assert!(!said(&out).contains("but expected"));
    }
    std::fs::remove_file(home.path().join(format!("{LINE}.lock"))).unwrap();
    let out = client.push(&args);
    assert!(out.status.success(), "{}", said(&out));
    assert_eq!(at(&home, LINE), Some(b));
}

/// D1: a push held in `pre-receive` loses to one that lands meanwhile.
#[test]
fn d1_a_held_push_loses_to_one_that_lands() {
    let home = TestHome::new().unwrap();
    let client = Client::new();
    let a = started(&home, &client);
    let b = client.commit(&[&a], "b");
    let c = client.commit(&[&a], "c");
    let lease = format!("--force-with-lease={LINE}:{a}");
    let pause = home.pause_in_pre_receive().unwrap();
    let (url, held_lease, from) = (home.url(), lease.clone(), client.path());
    let held = std::thread::spawn(move || {
        push_from(
            &from,
            &["--atomic", &held_lease, &url, &format!("{b}:{LINE}")],
        )
    });
    pause.arrived().unwrap();
    let out = client.push(&["--atomic", &lease, &home.url(), &format!("{c}:{LINE}")]);
    assert!(out.status.success(), "{}", said(&out));
    pause.release().unwrap();
    let out = held.join().unwrap();
    assert!(!out.status.success());
    assert_eq!(at(&home, LINE), Some(c));
}

/// D3: a repository that fetched a ref fetches only the difference next.
#[test]
fn d3_a_kept_repository_fetches_only_the_difference() {
    let home = TestHome::new().unwrap();
    let client = Client::new();
    let mut tip = started(&home, &client);
    for n in 0..10 {
        tip = client.commit(&[&tip], &format!("history {n}"));
    }
    let push = |tip: &str| {
        let out = client.push(&["--force", &home.url(), &format!("{tip}:{LINE}")]);
        assert!(out.status.success(), "{}", said(&out));
    };
    push(&tip);
    let kept = Client::new();
    let fetch = || {
        let out = git_command(&kept.path())
            .args([
                "fetch",
                "--progress",
                &home.url(),
                &format!("+{LINE}:refs/remotes/home/line"),
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", said(&out));
        let text = said(&out);
        text.split("Total ")
            .nth(1)
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|n| n.parse::<u32>().ok())
            .unwrap_or_else(|| panic!("no total in {text}"))
    };
    let first = fetch();
    assert!(first >= 33, "{first}");
    push(&client.commit(&[&tip], "next"));
    let second = fetch();
    assert_eq!(second, 3, "a commit, its tree and its blob");
}

/// D5: the login an HTTP front passes to `git http-backend` as
/// `REMOTE_USER` reaches `pre-receive`, which judges the push by it.
#[test]
fn d5_remote_user_reaches_pre_receive() {
    let home = TestHome::new().unwrap();
    let client = Client::new();
    let a = started(&home, &client);
    let b = client.commit(&[&a], "b");
    let seen = home.path().join("user");
    home.pre_receive(&format!(
        "echo \"$REMOTE_USER\" > '{}'\nexit 0\n",
        seen.display()
    ))
    .unwrap();
    let front = home.http(Some(("writer-1", "s3cret"))).unwrap();
    let url = front
        .url()
        .replacen("http://", "http://writer-1:s3cret@", 1);
    let out = client.push(&[&url, &format!("{b}:{LINE}")]);
    assert!(out.status.success(), "{}", said(&out));
    assert_eq!(std::fs::read_to_string(seen).unwrap().trim(), "writer-1");
}

/// D6: receive-pack's automatic maintenance may prune an old `line`
/// commit once nothing names it; `git gc` in a repository with alternates
/// packs only its own objects. So the kept repository runs no automatic
/// maintenance (`program`'s settings) and borrows the state area's objects.
#[test]
fn d6_maintenance_prunes_an_old_line_and_gc_keeps_to_local_objects() {
    let home = TestHome::new().unwrap();
    let client = Client::new();
    // Maintenance after each push, which packs once two pushes are kept
    // as packs, and prunes at once what nothing names.
    for (key, value) in [
        ("receive.autogc", "true"),
        ("gc.auto", "6700"),
        ("receive.unpackLimit", "1"),
        ("gc.autoPackLimit", "1"),
        ("gc.autoDetach", "false"),
        ("maintenance.autoDetach", "false"),
        ("gc.pruneExpire", "now"),
        ("gc.reflogExpire", "now"),
        ("gc.reflogExpireUnreachable", "now"),
    ] {
        git(home.path(), &["config", key, value]).unwrap();
    }
    let a = started(&home, &client);
    git(home.path(), &["update-ref", "-d", ROOT]).unwrap();
    let unrelated = client.commit(&[], "unrelated");
    let out = client.push(&[
        &format!("--force-with-lease={LINE}:{a}"),
        &home.url(),
        &format!("{unrelated}:{LINE}"),
    ]);
    assert!(out.status.success(), "{}", said(&out));
    assert!(
        git(home.path(), &["cat-file", "-e", &a]).is_err(),
        "a is pruned"
    );

    let kept = Client::new();
    std::fs::write(
        kept.path().join("objects/info/alternates"),
        format!("{}\n", client.path().join("objects").display()),
    )
    .unwrap();
    let own = kept.commit(&[&unrelated], "own");
    git(&kept.path(), &["update-ref", "refs/own", &own]).unwrap();
    git(&kept.path(), &["gc", "--quiet", "--prune=now"]).unwrap();
    std::fs::remove_file(kept.path().join("objects/info/alternates")).unwrap();
    assert!(git(&kept.path(), &["cat-file", "-e", &own]).is_ok());
    assert!(git(&kept.path(), &["cat-file", "-e", &unrelated]).is_err());
}

/// E1: a `pre-receive` hook reads the pushed objects with `git cat-file`
/// while they are in quarantine.
#[test]
fn e1_a_hook_reads_quarantined_objects() {
    let home = TestHome::new().unwrap();
    let client = Client::new();
    let a = started(&home, &client);
    let b = client.commit(&[&a], "b");
    home.pre_receive(
        "test -n \"$GIT_QUARANTINE_PATH\" || exit 1\n\
         while read old new ref; do git cat-file -e \"$new\" || exit 1; done\nexit 0\n",
    )
    .unwrap();
    let out = client.push(&[&home.url(), &format!("{b}:{LINE}")]);
    assert!(out.status.success(), "{}", said(&out));
}

/// E2: git accepts `core.fsync=objects,reference` without a warning, and
/// warns of a component it does not know.
#[test]
fn e2_git_accepts_the_kept_repositorys_fsync() {
    let client = Client::new();
    let fsync = |value: &str| {
        let out = git_command(&client.path())
            .args(["-c", &format!("core.fsync={value}")])
            .args(["hash-object", "-t", "tree", "-w", "--stdin"])
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    assert_eq!(fsync("objects,reference"), "");
    assert!(fsync("objects,bogus").contains("bogus"));
}

/// E3: git's text marks each refusal, and `label_of` names each: stale
/// info, a non-fast-forward, the rest of an atomic push, a hook's refusal,
/// a ref lock, a swap lost in the home's transaction, no `atomic`.
#[test]
fn e3_each_refusal_has_its_label() {
    let home = TestHome::new().unwrap();
    let client = Client::new();
    let a = started(&home, &client);
    let b = client.commit(&[&a], "b");
    let unrelated = client.commit(&[], "unrelated");
    let url = home.url();
    let push = |args: &[&str]| {
        let mut all = vec!["--atomic", "--porcelain"];
        all.extend_from_slice(args);
        let out = client.push(&all);
        assert!(!out.status.success());
        said(&out)
    };
    let stale = push(&[
        &format!("--force-with-lease={LINE}:{b}"),
        &url,
        &format!("{b}:{LINE}"),
        &format!("{b}:{ROOT}"),
    ]);
    assert!(stale.contains("(stale info)") && stale.contains("(atomic push failed)"));
    assert_eq!(label_of(&stale), AlarmLabel::SwapLost);
    let non_ff = push(&[&url, &format!("{unrelated}:{ROOT}")]);
    assert!(non_ff.contains("(non-fast-forward)"));
    assert_eq!(label_of(&non_ff), AlarmLabel::NonFastForward);
    home.pre_receive("echo 'the home says no' >&2\nexit 1\n")
        .unwrap();
    let hook = push(&[&url, &format!("{b}:{ROOT}")]);
    assert!(hook.contains("the home says no"));
    assert_eq!(label_of(&hook), AlarmLabel::HookRefused);
    std::fs::remove_file(home.path().join("hooks/pre-receive")).unwrap();
    home.plant_ref_lock(LINE).unwrap();
    let locked = push(&[
        &format!("--force-with-lease={LINE}:{a}"),
        &url,
        &format!("{b}:{LINE}"),
    ]);
    assert_eq!(label_of(&locked), AlarmLabel::RefLocked);
    assert_eq!(
        label_of("cannot lock ref 'x': is at 1 but expected 2"),
        AlarmLabel::SwapLost
    );
    let without = TestHome::without_atomic().unwrap();
    let refused = push(&[&without.url(), &format!("{b}:{ROOT}")]);
    assert_eq!(label_of(&refused), AlarmLabel::NoAtomic);
    assert_eq!(
        label_of("git@home: Permission denied (publickey)."),
        AlarmLabel::Auth
    );
}
