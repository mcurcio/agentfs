//! Pushes larger than their home takes in one: the home here refuses a
//! larger pack itself (`receive.maxInputSize`), as a forge does.

use agentfs_contracts::name::{Label, VolumeName};

use agentfs_test_home::random;

use super::*;

/// What the home takes in one push, and what the program is told.
const LARGEST: u64 = 100_000;
/// One file's size: random, so git makes it no smaller.
const FILE: usize = 29_000;

fn prefix() -> Prefix {
    Prefix::of(&VolumeName::parse("vol").unwrap())
}

fn root() -> RemoteRef {
    prefix().carried(agentfs_contracts::replication::CarriedRef::Root)
}

/// A home that refuses a pack over [`LARGEST`] and lists each push it took,
/// the names it moved, in `pushes`.
fn home() -> TestHome {
    let home = TestHome::new().unwrap();
    let largest = LARGEST.to_string();
    agentfs_test_home::git(home.path(), &["config", "receive.maxInputSize", &largest]).unwrap();
    home.pre_receive("cut -d' ' -f3 | sort | tr '\\n' ' ' >>pushes\necho >>pushes\n")
        .unwrap();
    home
}

/// The names each push the home took moved, past the volume's prefix.
fn pushes(home: &TestHome) -> Vec<String> {
    std::fs::read_to_string(home.path().join("pushes"))
        .unwrap_or_default()
        .lines()
        .map(|line| line.trim().replace(&prefix().refs(), ""))
        .collect()
}

/// `node`'s program for `home`, told what it takes.
fn open(node: &Node, home: &TestHome) -> GitProgram {
    let mut spec = spec(&home.url(), None);
    spec.max_push = Some(LARGEST);
    GitProgram::open(
        &spec,
        &node.dir.path().join("remotes/home.git"),
        &node.dir.path().join("state"),
        Arc::new(PushStop::default()),
    )
    .unwrap()
    .with_steps(
        prefix().steps(agentfs_contracts::replication::StepWriter::Hold(
            &Label::parse("pod-a").unwrap(),
        )),
    )
}

/// A commit over `parent` in `node`'s state area, of the files `sizes`, each
/// a new one.
fn commit(node: &Node, parent: Option<CommitId>, seed: u64, sizes: &[usize]) -> CommitId {
    let state = node.dir.path().join("state");
    let git = |args: &[&str]| agentfs_test_home::git(&state, args).unwrap();
    let file = node.dir.path().join("content");
    git(&["read-tree", "--empty"]);
    for (n, size) in sizes.iter().enumerate() {
        std::fs::write(&file, random(seed * 1000 + n as u64 + 1, *size)).unwrap();
        let blob = git(&["hash-object", "-w", file.to_str().unwrap()]);
        let entry = format!("100644,{blob},dir/{n}");
        git(&["update-index", "--add", "--cacheinfo", &entry]);
    }
    let tree = git(&["write-tree"]);
    let parent = parent.map(|parent| parent.to_string());
    let mut args = vec!["commit-tree", &tree, "-m", "a save"];
    args.extend(parent.iter().flat_map(|parent| ["-p", parent.as_str()]));
    git(&args).parse().unwrap()
}

/// The home's `root`, and that it holds everything it names.
fn at_root(home: &TestHome) -> Option<String> {
    agentfs_test_home::git(
        home.path(),
        &["fsck", "--connectivity-only", "--no-dangling"],
    )
    .unwrap();
    home.refs().unwrap().get(root().as_str()).cloned()
}

/// A backlog four times what one push may be lands whole: its oldest commits
/// first, in pushes the home takes, then the push itself. The next small
/// push is one push. Mutations: send no step → refused; name no step before
/// in the next → the steps never end within the home's limit.
#[test]
fn a_long_history_lands_in_steps() {
    let (home, node) = (home(), Node::new());
    let mut program = open(&node, &home);
    let mut tip = commit(&node, None, 1, &[FILE]);
    for seed in 2..14 {
        tip = commit(&node, Some(tip), seed, &[FILE]);
    }
    let sent = program.push(&[RefUpdate::create(root(), tip)], true);
    assert_eq!(sent, Ok(Pushed::Landed));
    assert_eq!(at_root(&home), Some(tip.to_string()));
    let step = "steps/pod-a/history";
    assert_eq!(pushes(&home), [step, step, step, step, "root"]);

    let next = commit(&node, Some(tip), 20, &[10]);
    let sent = program.push(&[RefUpdate::forward(root(), next)], true);
    assert_eq!(sent, Ok(Pushed::Landed));
    assert_eq!(pushes(&home)[5..], ["root"]);
}

/// One commit larger than a push may be lands whole too: its files first,
/// then it. Mutation: leave the tree before out of the next → red.
#[test]
fn a_large_commit_lands_in_steps() {
    let (home, node) = (home(), Node::new());
    let mut program = open(&node, &home);
    let small = commit(&node, None, 1, &[10]);
    let large = commit(&node, Some(small), 2, &[FILE; 10]);
    let tip = commit(&node, Some(large), 3, &[10]);
    let sent = program.push(&[RefUpdate::create(root(), tip)], true);
    assert_eq!(sent, Ok(Pushed::Landed));
    assert_eq!(at_root(&home), Some(tip.to_string()));
    let (history, files) = ("steps/pod-a/history", "steps/pod-a/files");
    assert_eq!(pushes(&home), [history, files, files, files, "root"]);
}

/// A push that fits is sent as ever: no step, whatever was measured.
#[test]
fn a_push_that_fits_is_one_push() {
    let (home, node) = (home(), Node::new());
    let mut program = open(&node, &home);
    let tip = commit(&node, None, 1, &[FILE; 3]);
    let sent = program.push(&[RefUpdate::create(root(), tip)], true);
    assert_eq!(sent, Ok(Pushed::Landed));
    assert_eq!(pushes(&home), ["root"]);
}

/// One file over what a push may be can go in no step: the push says so, and
/// what could go went.
#[test]
fn a_file_over_the_limit_is_too_large() {
    let (home, node) = (home(), Node::new());
    let mut program = open(&node, &home);
    let small = commit(&node, None, 1, &[FILE]);
    let tip = commit(&node, Some(small), 2, &[LARGEST as usize + 1000]);
    let sent = program.push(&[RefUpdate::create(root(), tip)], true);
    let Err(RemoteFailure::NotSent { label, message }) = sent else {
        panic!("{sent:?}");
    };
    assert_eq!(label, AlarmLabel::TooLarge);
    assert!(message.contains("101000 bytes"), "{message}");
    assert_eq!(at_root(&home), None);
}

/// A push cut short goes on from the steps that landed, in a program bound
/// anew too. Mutation: ask the home nothing at the start → its steps are
/// sent again, or their lease is lost.
#[test]
fn a_push_goes_on_from_its_steps() {
    let (home, node) = (home(), Node::new());
    let mut tip = commit(&node, None, 1, &[FILE]);
    for seed in 2..14 {
        tip = commit(&node, Some(tip), seed, &[FILE]);
    }
    let counted = "cut -d' ' -f3 | sort | tr '\\n' ' ' >>pushes\necho >>pushes\n";
    let two = format!("test $(cat pushes 2>/dev/null | wc -l) -lt 2 || exit 1\n{counted}");
    home.pre_receive(&two).unwrap();
    let update = [RefUpdate::create(root(), tip)];
    let sent = open(&node, &home).push(&update, true);
    assert!(matches!(sent, Ok(Pushed::NotLanded { .. })), "{sent:?}");
    assert_eq!(pushes(&home).len(), 2);

    home.pre_receive(counted).unwrap();
    let sent = open(&node, &home).push(&update, true);
    assert_eq!(sent, Ok(Pushed::Landed));
    assert_eq!(at_root(&home), Some(tip.to_string()));
    assert_eq!(pushes(&home).len(), 5, "{:?}", pushes(&home));
}

/// A home that lost what it held is sent it again, in steps: the push judged
/// by what it held before is refused, and the next asks it. Mutation: keep
/// what a refused push was judged by → refused for good.
#[test]
fn a_home_that_lost_its_refs_is_asked_again() {
    let (first, node) = (home(), Node::new());
    let mut program = open(&node, &first);
    let mut tip = commit(&node, None, 1, &[FILE]);
    for seed in 2..8 {
        tip = commit(&node, Some(tip), seed, &[FILE]);
    }
    let sent = program.push(&[RefUpdate::create(root(), tip)], true);
    assert_eq!(sent, Ok(Pushed::Landed));
    // The same address, an empty repository.
    let empty = home();
    std::fs::rename(first.path(), first.path().with_extension("lost")).unwrap();
    std::fs::rename(empty.path(), first.path()).unwrap();
    let next = commit(&node, Some(tip), 20, &[10]);
    let update = [RefUpdate::create(root(), next)];
    let refused = program.push(&update, true);
    assert_ne!(refused, Ok(Pushed::Landed));
    assert_eq!(program.push(&update, true), Ok(Pushed::Landed));
    assert_eq!(at_root(&first), Some(next.to_string()));
}

/// `node`'s state area.
fn state(node: &Node) -> PathBuf {
    node.dir.path().join("state")
}

/// A commit over `parents` in `node`'s state area, of `files` as given.
fn commit_of(node: &Node, parents: &[CommitId], files: &[(&str, &[u8])]) -> CommitId {
    let state = state(node);
    let git = |args: &[&str]| agentfs_test_home::git(&state, args).unwrap();
    let file = node.dir.path().join("content");
    git(&["read-tree", "--empty"]);
    for (name, content) in files {
        std::fs::write(&file, content).unwrap();
        let blob = git(&["hash-object", "-w", file.to_str().unwrap()]);
        let entry = format!("100644,{blob},{name}");
        git(&["update-index", "--add", "--cacheinfo", &entry]);
    }
    let tree = git(&["write-tree"]);
    let parents: Vec<String> = parents.iter().map(CommitId::to_string).collect();
    let mut args = vec!["commit-tree", &tree, "-m", "a save"];
    args.extend(parents.iter().flat_map(|parent| ["-p", parent.as_str()]));
    git(&args).parse().unwrap()
}

/// A side ref of the volume.
fn side(n: u8) -> RemoteRef {
    let fork = agentfs_contracts::ForkId(u64::from(n) + 1);
    prefix().carried(agentfs_contracts::replication::CarriedRef::Row(
        agentfs_contracts::replication::RowRef::Trees(fork),
    ))
}

/// Lines beside the root, each with history of its own, land in steps that
/// end: a step's commit is as new as what it holds, so git knows that the
/// remote has all of it. Mutation: date it 1970 → git sends the oldest again
/// and the push fails.
#[test]
fn many_lines_land_in_steps() {
    let (home, node) = (home(), Node::new());
    let mut program = open(&node, &home);
    let mut tip = commit(&node, None, 1, &[60_000]);
    let mut updates = Vec::new();
    for n in 0..8_u8 {
        tip = commit(&node, Some(tip), 100 + u64::from(n), &[60_000]);
        let beside = commit(&node, None, 200 + u64::from(n), &[60_000]);
        updates.push(RefUpdate::create(side(n), beside));
    }
    updates.push(RefUpdate::create(root(), tip));
    assert_eq!(program.push(&updates, true), Ok(Pushed::Landed));
    assert_eq!(at_root(&home), Some(tip.to_string()));
    assert_eq!(pushes(&home).len(), 17, "{:?}", pushes(&home));
}

/// A file larger than a push may be is sent as its difference from the
/// version the remote holds, what goes with it ahead of it. Mutation: give
/// up once no file fits → too large for good.
#[test]
fn a_large_files_change_is_sent_as_its_difference() {
    let (home, node) = (home(), Node::new());
    let mut program = open(&node, &home);
    let log = random(1, 150_000);
    let mut tip = commit_of(&node, &[], &[("log", &log[..60_000])]);
    let sent = program.push(&[RefUpdate::create(root(), tip)], true);
    assert_eq!(sent, Ok(Pushed::Landed));
    for end in [90_000, 120_000, 150_000] {
        let (a, b) = (random(end, 60_000), random(end + 1, 60_000));
        let files = [("a", &a[..]), ("b", &b), ("log", &log[..end as usize])];
        tip = commit_of(&node, &[tip], &files);
        let sent = program.push(&[RefUpdate::forward(root(), tip)], true);
        assert_eq!(sent, Ok(Pushed::Landed), "{end}");
        assert_eq!(at_root(&home), Some(tip.to_string()));
    }
}

/// Files kept here as differences from others the push leaves out are sent
/// whole: their size on disk says nothing of the push's. Mutation: go by the
/// size on disk → refused for good.
#[test]
fn what_is_small_on_disk_is_measured() {
    let (home, node) = (home(), Node::new());
    let mut program = open(&node, &home);
    let contents: Vec<Vec<u8>> = (0..5).map(|n| random(n + 1, FILE)).collect();
    let mut tip = None;
    let mut updates = Vec::new();
    for (n, content) in contents.iter().enumerate() {
        let next = commit_of(&node, &Vec::from_iter(tip), &[(&format!("f{n}"), content)]);
        updates.push(next);
        tip = Some(next);
    }
    for (n, next) in updates.iter().enumerate() {
        let update = match n {
            0 => RefUpdate::create(root(), *next),
            _ => RefUpdate::forward(root(), *next),
        };
        assert_eq!(program.push(&[update], true), Ok(Pushed::Landed));
    }
    // git tries names from the last to the first: `a0` as a difference of `f0`.
    let names: Vec<String> = (0..5).map(|n| format!("a{n}")).collect();
    let files: Vec<(&str, &[u8])> = names
        .iter()
        .zip(&contents)
        .map(|(name, content)| (name.as_str(), &content[..FILE - 100]))
        .collect();
    let back = commit_of(&node, &Vec::from_iter(tip), &files);
    let git = |args: &[&str]| agentfs_test_home::git(&state(&node), args).unwrap();
    git(&["update-ref", "refs/heads/root", &back.to_string()]);
    // With a bitmap git would send them as those differences.
    git(&["config", "repack.writeBitmaps", "false"]);
    git(&["repack", "-adfq", "--window=50"]);
    let file = git(&["rev-parse", &format!("{back}:a0")]);
    let sizes = git(&[
        "cat-file",
        "--batch-all-objects",
        "--batch-check=%(objectname) %(objectsize:disk)",
    ]);
    let size = sizes.lines().find_map(|line| line.strip_prefix(&file));
    let size: u64 = size.unwrap().trim().parse().unwrap();
    assert!(size < 1000, "a0 is {size} bytes on disk");
    let sent = program.push(&[RefUpdate::forward(root(), back)], true);
    assert_eq!(sent, Ok(Pushed::Landed));
    assert_eq!(at_root(&home), Some(back.to_string()));
}

/// Any history lands whole, in pushes the home takes: random lines that
/// fork and merge, files of every size new and changed, packed or not, by
/// programs bound anew.
#[test]
fn any_history_lands() {
    for seed in 1..=4_u64 {
        let mut state_of = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let mut next = |below: u64| {
            state_of ^= state_of << 13;
            state_of ^= state_of >> 7;
            state_of ^= state_of << 17;
            state_of % below
        };
        let (home, node) = (home(), Node::new());
        let mut commits: Vec<CommitId> = Vec::new();
        let mut landed: Vec<Option<CommitId>> = vec![None; 4];
        for round in 0..3 {
            for _ in 0..6 + next(10) {
                let mut parents: Vec<CommitId> = Vec::new();
                for _ in 0..next(3) {
                    if let Some(at) = commits.len().checked_sub(1 + next(6) as usize) {
                        parents.push(commits[at]);
                    }
                }
                parents.dedup();
                let contents: Vec<(String, Vec<u8>)> = (0..1 + next(6))
                    .map(|_| {
                        let size = [100, 5_000, 40_000, 95_000][next(4) as usize];
                        let mut content = random(1 + next(12), size);
                        content.extend(random(1 + next(1000), 50));
                        (format!("f{}", next(9)), content)
                    })
                    .collect();
                let files: Vec<(&str, &[u8])> =
                    contents.iter().map(|(n, c)| (n.as_str(), &c[..])).collect();
                commits.push(commit_of(&node, &parents, &files));
            }
            let mut updates = Vec::new();
            for (n, landed) in landed.iter_mut().enumerate() {
                // Each line moves forward: a merge of what it held.
                let at = commits[next(commits.len() as u64) as usize];
                let parents: Vec<CommitId> = landed.iter().copied().chain([at]).collect();
                let tip = commit_of(&node, &parents, &[("t", &random(next(99) + 1, 10))]);
                let name = if n == 0 { root() } else { side(n as u8) };
                updates.push(match landed {
                    None => RefUpdate::create(name, tip),
                    Some(_) => RefUpdate::forward(name, tip),
                });
                *landed = Some(tip);
                commits.push(tip);
            }
            if next(2) == 0 {
                let git = |args: &[&str]| agentfs_test_home::git(&state(&node), args).unwrap();
                for (n, commit) in commits.iter().enumerate() {
                    git(&[
                        "update-ref",
                        &format!("refs/heads/{n}"),
                        &commit.to_string(),
                    ]);
                }
                git(&["repack", "-adq"]);
            }
            let sent = open(&node, &home).push(&updates, true);
            assert_eq!(sent, Ok(Pushed::Landed), "seed {seed}, round {round}");
            assert_eq!(at_root(&home), landed[0].map(|tip| tip.to_string()));
        }
    }
}

/// A measuring child the stop killed is the stop, not a failure.
#[test]
fn a_stop_while_measuring_is_a_cancel() {
    use std::os::unix::process::ExitStatusExt as _;
    let (home, node) = (home(), Node::new());
    let program = open(&node, &home);
    let killed = Output {
        status: std::process::ExitStatus::from_raw(9),
        stdout: Vec::new(),
        stderr: Vec::new(),
    };
    assert_ne!(program.said(&killed), Err(RemoteFailure::Cancelled));
    program.stop.cancel();
    assert_eq!(program.said(&killed), Err(RemoteFailure::Cancelled));
}
