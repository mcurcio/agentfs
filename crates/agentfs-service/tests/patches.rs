//! The patch queue's run through the service, on a real state area and no
//! FUSE (docs/patches.md; docs/library/service.md, "The patch queue"):
//! content written through a staged volume's bound client, patches built
//! in the volume's layout in its `inbox.git` (or a remote's), then the
//! volume opened with nothing serving it and `Domains::run_patches` run.
//! Each patch taken is a keyed fork made at its parent, landed by the fork
//! rules; each verdict a row step on `refs/agentfs/patches`.

#[path = "support/recover.rs"]
#[expect(
    dead_code,
    reason = "the restore tests' support: this program uses part of it"
)]
mod support;

#[path = "support/patch.rs"]
mod patch_support;

use std::path::Path;
use std::process::Command;

use agentfs_contracts::TreeId;
use agentfs_contracts::clients::Access;
use agentfs_contracts::name::VolumeName;
use agentfs_contracts::patches::{
    HoldReason, PatchAccept, PatchNumber, QueueCounts, QueueStop, StopReason, Verdict,
};
use agentfs_contracts::paths::TreeName;
use agentfs_contracts::pod::PodContext;
use agentfs_contracts::replication::{CommitId, Prefix};
use agentfs_contracts::trees::{ForkPhase, ForkSettings, Landing};
use agentfs_engine::inbox::InboxRepo;
use agentfs_engine::layout;
use agentfs_engine::operator_settings::{OperatorSettings, PatchSettings};
use agentfs_engine::patch_store::read_built;
use agentfs_patches::fork_key;
use agentfs_service::{Domains, Fetch, QueueRun};
use patch_support::{git_in, patch, patch_removing};
use support::{Volume, git, integrator, key, label, read, save};

const A0: &[u8] = b"a1\na2\na3\na4\n";
/// The agent's later line: line 4.
const AGENT: &[u8] = b"a1\na2\na3\nagent\n";
/// The producer's line: line 2.
const PATCHED: &[u8] = b"a1\nproducer\na3\na4\n";
/// The agent's later write of the producer's own line.
const OVER: &[u8] = b"a1\nagent\na3\na4\n";

fn number(n: u64) -> PatchNumber {
    PatchNumber::new(n).unwrap()
}

fn prefix() -> Prefix {
    Prefix::of(&VolumeName::parse("notes").unwrap())
}

/// No fetch, `cleanMerge`, live patches taken: what `patch apply
/// --no-fetch` runs on a volume whose settings set `agentfs.livePatches`.
fn no_fetch() -> PatchSettings {
    PatchSettings {
        remote: None,
        fetch_timeout: None,
        accept: PatchAccept::CleanMerge,
        live: true,
    }
}

/// Patch `n`'s ref in `repo` set to `tip`, as a producer's push sets it.
fn queue(repo: &Path, n: u64, tip: CommitId) {
    patch_support::queue(repo, &prefix(), number(n), tip);
}

/// The volume's inbox, made.
fn inbox(v: &Volume) -> std::path::PathBuf {
    InboxRepo::ensure(v.dir(), &prefix())
        .unwrap()
        .path()
        .to_path_buf()
}

/// One run on the volume opened with nothing serving it.
fn run(v: &Volume, settings: &PatchSettings) -> QueueRun {
    let mut domains = v.open();
    domains
        .run_patches(&integrator(), v.dir(), settings, &Default::default())
        .unwrap()
}

/// The commits anywhere in the store whose `Agentfs-Source` is patch `n`.
fn changes_of(v: &Volume, n: u64) -> usize {
    let log = git(v.dir(), &["log", "--all", "--format=%B"]);
    log.matches(&format!("Agentfs-Source: patch {} ", number(n)))
        .count()
}

fn root_file(v: &Volume, path: &str) -> Option<Vec<u8>> {
    read(&mut v.open(), path)
}

/// `path` on `tree` as a reader of `cli` reads it now.
fn read_on(domains: &mut Domains, tree: TreeId, path: &str) -> Option<Vec<u8>> {
    let binding = domains
        .bind(
            tree,
            label("reader"),
            Access::ReadOnly,
            PodContext::default(),
        )
        .unwrap();
    let session = domains.sessions().session(binding.session).unwrap();
    let bytes = session.lock().unwrap().read(path).ok();
    domains.detach_all(&[binding.client]);
    bytes
}

/// The volume opened with nothing serving it, a fork made of the root
/// holding `a` at `A0`, then `a` saved on the root as `AGENT` and no step
/// taken: the fork's queue holds the sync, and the fork still reads `A0`.
fn fork_behind_a_root_save(v: &Volume) -> (Domains, TreeId) {
    let mut domains = v.open();
    let fork = domains
        .fork(
            TreeId::Root,
            Some(key("pvc-1")),
            ForkSettings {
                landing: Landing::Automatic,
            },
        )
        .unwrap();
    let binding = domains
        .bind(
            TreeId::Root,
            label("agent"),
            Access::ReadWrite,
            PodContext::default(),
        )
        .unwrap();
    let agent = domains.sessions().session(binding.session).unwrap();
    save(&agent, "a", AGENT);
    domains.detach_all(&[binding.client]);
    domains.sessions().recording().settle().unwrap();
    assert!(queued(&domains, fork), "the root's save queued a sync");
    assert_eq!(read_on(&mut domains, fork, "a").unwrap(), A0);
    (domains, fork)
}

/// Whether `tree`'s queue holds an entry.
fn queued(domains: &Domains, tree: TreeId) -> bool {
    domains
        .sessions()
        .recording()
        .actor()
        .unwrap()
        .queued()
        .contains(&tree)
}

fn landed(run: &QueueRun) -> bool {
    run.verdicts
        .iter()
        .all(|(_, verdict)| matches!(verdict, Verdict::Landed { .. }))
}

#[test]
fn a_patch_keeps_the_agents_later_edit_and_lands() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0)]);
    v.written(&[("a", AGENT)]);
    let inbox = inbox(&v);
    let tip = patch(&inbox, heads[0], &[("a", PATCHED)], "iac's change");
    queue(&inbox, 1, tip);

    let run = run(&v, &no_fetch());
    assert_eq!(run.fetch, Fetch::Skipped);
    let [(n, Verdict::Landed { at })] = run.verdicts.as_slice() else {
        panic!("{run:?}");
    };
    assert_eq!(*n, number(1));
    assert_eq!(run.stopped, None);
    assert!(!run.held_or_stopped());
    assert_eq!(run.counts, QueueCounts::default());
    assert_eq!(root_file(&v, "a").unwrap(), b"a1\nproducer\na3\nagent\n");
    assert_eq!(*at, v.head(&v.open()));
    assert_eq!(changes_of(&v, 1), 1);
    // Recorded on the row, and the fork made for it gone.
    let row = read_built(v.dir()).unwrap().unwrap().value;
    assert_eq!(row.patches[&number(1)].tip, tip);
    let (_, phase) = v.open().keyed(&fork_key(number(1), tip)).unwrap();
    assert_eq!(phase, ForkPhase::Dropped);
}

/// A run with no patch to act on takes nothing: a fork's queued sync stays
/// queued and the fork reads what it read, so a boot with an empty inbox
/// changes no view.
#[test]
fn a_run_with_an_empty_inbox_takes_nothing() {
    let v = Volume::new();
    v.written(&[("a", A0)]);
    inbox(&v);
    let (mut domains, fork) = fork_behind_a_root_save(&v);

    let run = domains
        .run_patches(&integrator(), v.dir(), &no_fetch(), &Default::default())
        .unwrap();
    assert!(run.verdicts.is_empty() && run.stopped.is_none(), "{run:?}");
    assert!(queued(&domains, fork), "the fork's sync is still queued");
    assert_eq!(read_on(&mut domains, fork, "a").unwrap(), A0);
}

/// A run with a patch to take takes until quiet first: the fork's queued
/// sync is taken, and the patch lands on the settled root.
#[test]
fn a_run_with_a_queued_patch_takes_first_and_lands() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0)]);
    let inbox = inbox(&v);
    let tip = patch(&inbox, heads[0], &[("b", b"b\n")], "iac's change");
    queue(&inbox, 1, tip);
    let (mut domains, fork) = fork_behind_a_root_save(&v);

    let run = domains
        .run_patches(&integrator(), v.dir(), &no_fetch(), &Default::default())
        .unwrap();
    assert!(landed(&run) && run.verdicts.len() == 1, "{run:?}");
    assert_eq!(read_on(&mut domains, fork, "a").unwrap(), AGENT);
    assert_eq!(read(&mut domains, "b").unwrap(), b"b\n");
}

#[test]
fn a_conflicting_patch_is_held_and_the_next_lands() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0), ("b", b"b1\n")]);
    v.written(&[("a", OVER)]);
    let inbox = inbox(&v);
    let one = patch(&inbox, heads[1], &[("a", PATCHED)], "line 2");
    let two = patch(&inbox, heads[1], &[("b", b"b2\n")], "b");
    queue(&inbox, 1, one);
    queue(&inbox, 2, two);

    let run = run(&v, &no_fetch());
    let [(_, held), (_, next)] = run.verdicts.as_slice() else {
        panic!("{run:?}");
    };
    assert_eq!(
        *held,
        Verdict::Held {
            reason: HoldReason::Conflict,
            paths: vec![TreeName::new("a").unwrap()],
            head: None,
        }
    );
    assert!(matches!(next, Verdict::Landed { .. }), "{next:?}");
    assert!(run.held_or_stopped());
    assert_eq!(
        run.counts,
        QueueCounts {
            queued: 0,
            held: 1,
            blocked: false,
        }
    );
    assert_eq!(root_file(&v, "a").unwrap(), OVER, "the agent's line stays");
    assert_eq!(root_file(&v, "b").unwrap(), b"b2\n");
    // The held patch is in history, kept under a collision ref.
    let collisions = git(v.dir(), &["for-each-ref", "refs/collisions/"]);
    assert!(!collisions.is_empty());
}

#[test]
fn a_gap_stops_the_run_and_leaves_the_rest_queued() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0)]);
    let inbox = inbox(&v);
    let one = patch(&inbox, heads[0], &[("b", b"b\n")], "b");
    let three = patch(&inbox, heads[0], &[("c", b"c\n")], "c");
    queue(&inbox, 1, one);
    queue(&inbox, 3, three);

    let run = run(&v, &no_fetch());
    assert!(landed(&run) && run.verdicts.len() == 1, "{run:?}");
    let gap = QueueStop {
        at: number(2),
        reason: StopReason::Gap,
    };
    assert_eq!(run.stopped, Some(gap.clone()));
    assert!(run.held_or_stopped());
    assert_eq!(
        run.counts,
        QueueCounts {
            queued: 1,
            held: 0,
            blocked: true,
        }
    );
    assert_eq!(root_file(&v, "c"), None);
    assert_eq!(
        read_built(v.dir()).unwrap().unwrap().value.stopped,
        Some(gap)
    );
}

#[test]
fn a_second_run_with_the_same_inbox_records_nothing() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0), ("b", b"b1\n")]);
    v.written(&[("a", OVER)]);
    let inbox = inbox(&v);
    queue(
        &inbox,
        1,
        patch(&inbox, heads[1], &[("a", PATCHED)], "held"),
    );
    queue(
        &inbox,
        2,
        patch(&inbox, heads[1], &[("b", b"b2\n")], "lands"),
    );
    let first = run(&v, &no_fetch());
    assert_eq!(first.verdicts.len(), 2, "{first:?}");
    let before = git(
        v.dir(),
        &["for-each-ref", "--format=%(refname) %(objectname)"],
    );

    let again = run(&v, &no_fetch());
    assert!(again.verdicts.is_empty(), "{again:?}");
    assert_eq!(again.stopped, None);
    assert_eq!(again.counts, first.counts);
    let after = git(
        v.dir(),
        &["for-each-ref", "--format=%(refname) %(objectname)"],
    );
    assert_eq!(before, after, "no ref moved: nothing recorded");
}

/// Under `approval` every patch is held `not_judged` and judged again at
/// each run; a second run with the same inbox moves no ref, nor does one
/// with a patch waiting behind a held barrier.
#[test]
fn a_second_run_under_approval_records_nothing() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0)]);
    let inbox = inbox(&v);
    queue(
        &inbox,
        1,
        patch(&inbox, heads[0], &[("a", PATCHED)], "not judged"),
    );
    let approval = PatchSettings {
        accept: PatchAccept::Approval,
        ..no_fetch()
    };
    let first = run(&v, &approval);
    assert!(first.held_or_stopped(), "{first:?}");
    let refs = || {
        git(
            v.dir(),
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        )
    };
    let before = refs();
    let again = run(&v, &approval);
    assert!(again.held_or_stopped(), "{again:?}");
    assert_eq!(before, refs(), "no ref moved: nothing recorded");
}

#[test]
fn a_replaced_held_patch_lands() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0)]);
    v.written(&[("a", OVER)]);
    let inbox = inbox(&v);
    queue(
        &inbox,
        1,
        patch(&inbox, heads[0], &[("a", PATCHED)], "held"),
    );
    let first = run(&v, &no_fetch());
    assert!(first.held_or_stopped(), "{first:?}");

    // The producer's `--replace 1`, built on the published head.
    let head = v.head(&v.open());
    let replaced = patch(&inbox, head, &[("a", b"a1\nagent\na3\niac\n")], "again");
    queue(&inbox, 1, replaced);
    let run = run(&v, &no_fetch());
    assert!(landed(&run) && run.verdicts.len() == 1, "{run:?}");
    assert_eq!(root_file(&v, "a").unwrap(), b"a1\nagent\na3\niac\n");
    assert_eq!(run.counts, QueueCounts::default());
}

#[test]
fn a_parent_off_the_roots_line_is_held() {
    let v = Volume::new();
    v.written(&[("a", A0)]);
    let inbox = inbox(&v);
    // A base the volume never recorded.
    let tree = git_in(&inbox, None, &["mktree"], b"");
    let foreign: CommitId = git_in(
        &inbox,
        None,
        &["commit-tree", &tree, "-m", "elsewhere"],
        b"",
    )
    .parse()
    .unwrap();
    queue(
        &inbox,
        1,
        patch(&inbox, foreign, &[("b", b"b\n")], "off line"),
    );
    let run = run(&v, &no_fetch());
    assert_eq!(
        run.verdicts,
        [(
            number(1),
            Verdict::Held {
                reason: HoldReason::ParentNotInHistory,
                paths: Vec::new(),
                head: None,
            }
        )]
    );
    assert_eq!(root_file(&v, "b"), None);
}

/// A patch writing a file in directories the tree lacks lands, each
/// directory made by the plan; one writing a file under a path the tree
/// holds as a file is held `unsupported` naming that path, and the next
/// patch still lands.
#[test]
fn a_patch_makes_its_new_directories_and_one_under_a_file_is_held() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0)]);
    let inbox = inbox(&v);
    queue(
        &inbox,
        1,
        patch(&inbox, heads[0], &[("x/y/z", b"z\n")], "nested"),
    );
    queue(
        &inbox,
        2,
        patch(&inbox, heads[0], &[("a/b", b"b\n")], "under a"),
    );
    queue(&inbox, 3, patch(&inbox, heads[0], &[("c", b"c\n")], "next"));
    let run = run(&v, &no_fetch());
    assert_eq!(run.stopped, None, "{run:?}");
    assert!(
        matches!(run.verdicts[0], (_, Verdict::Landed { .. })),
        "{run:?}"
    );
    assert_eq!(
        run.verdicts[1].1,
        Verdict::Held {
            reason: HoldReason::Unsupported,
            paths: vec![TreeName::new("a").unwrap()],
            head: None,
        }
    );
    assert!(
        matches!(run.verdicts[2], (_, Verdict::Landed { .. })),
        "{run:?}"
    );
    assert_eq!(root_file(&v, "x/y/z").unwrap(), b"z\n");
    assert_eq!(root_file(&v, "c").unwrap(), b"c\n");
}

/// A patch that removes the file `a` and writes `a/b` lands: the plan makes
/// the directory `a` where the file was. One that removes the directory
/// `d` and writes a file under it is held `unsupported` naming `d`.
#[test]
fn a_removed_file_makes_way_for_a_directory_and_a_removed_directory_takes_no_file() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0)]);
    let inbox = inbox(&v);
    queue(&inbox, 1, patch(&inbox, heads[0], &[("d/f", b"f\n")], "d"));
    let first = run(&v, &no_fetch());
    assert!(landed(&first), "{first:?}");
    let head: CommitId = git(v.dir(), &["rev-parse", "refs/heads/root"])
        .parse()
        .unwrap();
    let name = |path: &str| TreeName::new(path).unwrap();
    let file_a = layout::file_entry(&name("a")).unwrap();
    let file_df = layout::file_entry(&name("d/f")).unwrap();
    let dir_d = layout::dir_entry(&name("d"));
    queue(
        &inbox,
        2,
        patch_removing(&inbox, head, &[("a/b", b"b\n")], &[&file_a], "a to a/b"),
    );
    queue(
        &inbox,
        3,
        patch_removing(
            &inbox,
            head,
            &[("d/g", b"g\n")],
            &[&dir_d, &file_df],
            "under a removed d",
        ),
    );
    let second = run(&v, &no_fetch());
    assert_eq!(second.stopped, None, "{second:?}");
    assert!(
        matches!(second.verdicts[0], (_, Verdict::Landed { .. })),
        "{second:?}"
    );
    assert_eq!(root_file(&v, "a/b").unwrap(), b"b\n");
    assert_eq!(root_file(&v, "a"), None);
    assert_eq!(
        second.verdicts[1].1,
        Verdict::Held {
            reason: HoldReason::Unsupported,
            paths: vec![name("d")],
            head: None,
        }
    );
    assert_eq!(root_file(&v, "d/f").unwrap(), b"f\n");
}

/// A take that fails after its writer is attached leaves that writer for
/// the next take (a fork's writer claim outlives its client); the
/// producer then moves the patch's ref, and the next run ends the stale
/// fork with its writer: the moved patch lands and the stop's drain
/// releases with no integrator's client left.
#[cfg(feature = "failpoints")]
#[test]
fn a_moved_patch_ends_its_stale_fork_with_its_writer() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0)]);
    let inbox = inbox(&v);
    queue(&inbox, 1, patch(&inbox, heads[0], &[("b", b"b\n")], "b"));
    {
        let mut domains = v.open();
        let guard = agentfs_failpoints::configure("service.integrate_attached=error").unwrap();
        let stopped = domains
            .run_patches(&integrator(), v.dir(), &no_fetch(), &Default::default())
            .unwrap();
        drop(guard);
        assert!(stopped.stopped.is_some(), "{stopped:?}");
    }
    queue(
        &inbox,
        1,
        patch(&inbox, heads[0], &[("b", b"moved\n")], "moved"),
    );
    let mut domains = v.stage();
    let run = domains
        .run_patches(&integrator(), v.dir(), &no_fetch(), &Default::default())
        .unwrap();
    assert!(landed(&run), "{run:?}");
    // A fork's queue may still hold an entry the take worker lands after
    // the run returns: the drain releases at the `Landed` that follows, as
    // a launcher settles at each take (`Domains::observe_takes`). With the
    // stale fork's writer left attached it never would.
    let (heard, takes) = std::sync::mpsc::channel();
    let heard = std::sync::Mutex::new(heard);
    domains.observe_takes(std::sync::Arc::new(
        move |event: agentfs_service::TakeEvent<'_>| {
            if matches!(
                event,
                agentfs_service::TakeEvent::Landed | agentfs_service::TakeEvent::Failed
            ) {
                let _ = heard.lock().unwrap().send(());
            }
        },
    ));
    assert_eq!(domains.unstage(&[]), agentfs_service::Unstaged::Draining);
    // The bound only fails a drain that never releases: nothing waits on it.
    while !domains.released() {
        takes
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("no take released the drain");
        domains.settle();
    }
    drop(domains);
    assert_eq!(root_file(&v, "b").unwrap(), b"moved\n");
}

/// A run interrupted after a patch's Apply is recorded (the failpoint, then
/// the domains dropped) is finished by the next run from the fork's key
/// alone, even after the producer moved the patch's ref: one change for the
/// patch, and no fork left open.
#[cfg(feature = "failpoints")]
#[test]
fn a_run_interrupted_mid_patch_converges_on_one_change() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0)]);
    let inbox = inbox(&v);
    let tip = patch(&inbox, heads[0], &[("a", PATCHED)], "first");
    queue(&inbox, 1, tip);
    {
        let mut domains = v.open();
        let guard = agentfs_failpoints::configure("service.integrate_applied=error").unwrap();
        let stopped = domains
            .run_patches(&integrator(), v.dir(), &no_fetch(), &Default::default())
            .unwrap();
        drop(guard);
        assert!(
            matches!(
                &stopped.stopped,
                Some(QueueStop {
                    reason: StopReason::Failed { .. },
                    ..
                })
            ),
            "{stopped:?}"
        );
        let (_, phase) = domains.keyed(&fork_key(number(1), tip)).unwrap();
        assert_eq!(phase, ForkPhase::Open);
    }
    // The producer moves patch 1 before the next run.
    let moved = patch(&inbox, heads[0], &[("a", PATCHED)], "moved");
    queue(&inbox, 1, moved);

    let run = run(&v, &no_fetch());
    assert_eq!(run.stopped, None, "{run:?}");
    assert_eq!(root_file(&v, "a").unwrap(), PATCHED);
    assert_eq!(changes_of(&v, 1), 1, "one change for patch 1");
    let domains = v.open();
    let (_, phase) = domains.keyed(&fork_key(number(1), tip)).unwrap();
    assert_ne!(phase, ForkPhase::Open);
    assert_eq!(domains.keyed(&fork_key(number(1), moved)), None);
}

/// A kill after a patch's fork ended and landed, before its verdict's row
/// step, then the producer's `--replace 1`: the next run judges the ended
/// fork from its outcome, so patch 1 lands once and the moved ref is
/// ignored.
#[cfg(feature = "failpoints")]
#[test]
fn a_kill_before_the_verdict_then_a_replace_lands_one_change() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0)]);
    let inbox = inbox(&v);
    let tip = patch(&inbox, heads[0], &[("a", PATCHED)], "first");
    queue(&inbox, 1, tip);
    {
        let mut domains = v.open();
        let guard = agentfs_failpoints::configure("service.patch_integrated=error").unwrap();
        let stopped = domains
            .run_patches(&integrator(), v.dir(), &no_fetch(), &Default::default())
            .unwrap();
        drop(guard);
        assert!(stopped.verdicts.is_empty(), "{stopped:?}");
        assert_ne!(
            domains.keyed(&fork_key(number(1), tip)).unwrap().1,
            ForkPhase::Open
        );
    }
    assert_eq!(root_file(&v, "a").unwrap(), PATCHED);
    let replaced = patch(&inbox, heads[0], &[("a", b"a1\nagain\na3\na4\n")], "again");
    queue(&inbox, 1, replaced);

    let run = run(&v, &no_fetch());
    assert_eq!(run.stopped, None, "{run:?}");
    let [(n, Verdict::Landed { .. })] = run.verdicts.as_slice() else {
        panic!("{run:?}");
    };
    assert_eq!(*n, number(1));
    assert_eq!(root_file(&v, "a").unwrap(), PATCHED);
    assert_eq!(changes_of(&v, 1), 1, "one change for patch 1");
    let row = read_built(v.dir()).unwrap().unwrap().value;
    assert_eq!(row.patches[&number(1)].tip, tip);
    assert_eq!(v.open().keyed(&fork_key(number(1), replaced)), None);
}

/// A patch fork made at its parent with no Apply (a kill after its create)
/// that took a sync of a later root save is never written: the patch is
/// held `conflict`, its key ended, and the agent's line stays (rules
/// ledger, R18).
#[test]
fn a_patch_fork_that_took_a_sync_before_its_apply_is_held() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0)]);
    let inbox = inbox(&v);
    let tip = patch(&inbox, heads[0], &[("a", PATCHED)], "iac's change");
    queue(&inbox, 1, tip);
    v.fork_at(&fork_key(number(1), tip), heads[0]);
    v.written(&[("a", OVER)]);

    let run = run(&v, &no_fetch());
    assert_eq!(
        run.verdicts,
        [(
            number(1),
            Verdict::Held {
                reason: HoldReason::Conflict,
                paths: Vec::new(),
                head: None,
            }
        )],
        "{run:?}"
    );
    assert_eq!(root_file(&v, "a").unwrap(), OVER);
    assert_eq!(changes_of(&v, 1), 0);
    let (_, phase) = v.open().keyed(&fork_key(number(1), tip)).unwrap();
    assert_ne!(phase, ForkPhase::Open);
}

/// A patch fork a kill left before its Apply has decided nothing: under
/// `approval` it is left open and the patch held `not_judged`, nothing
/// written; after the producer's `--replace 1` it is ended unwritten and
/// the new tip lands, once.
#[test]
fn an_unwritten_patch_fork_yields_to_the_gate_and_to_a_replace() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0)]);
    let inbox = inbox(&v);
    let tip = patch(&inbox, heads[0], &[("a", PATCHED)], "first");
    queue(&inbox, 1, tip);
    v.fork_at(&fork_key(number(1), tip), heads[0]);
    let approval = PatchSettings {
        accept: PatchAccept::Approval,
        ..no_fetch()
    };
    let gated = run(&v, &approval);
    assert!(
        matches!(
            gated.verdicts.as_slice(),
            [(
                _,
                Verdict::Held {
                    reason: HoldReason::NotJudged,
                    ..
                }
            )]
        ),
        "{gated:?}"
    );
    assert_eq!(root_file(&v, "a").unwrap(), A0);
    let (_, phase) = v.open().keyed(&fork_key(number(1), tip)).unwrap();
    assert_eq!(phase, ForkPhase::Open);

    let replaced = patch(&inbox, heads[0], &[("a", b"a1\na2\na3\niac\n")], "again");
    queue(&inbox, 1, replaced);
    let run = run(&v, &no_fetch());
    assert!(landed(&run) && run.verdicts.len() == 1, "{run:?}");
    assert_eq!(root_file(&v, "a").unwrap(), b"a1\na2\na3\niac\n");
    assert_eq!(changes_of(&v, 1), 1);
    let (_, phase) = v.open().keyed(&fork_key(number(1), tip)).unwrap();
    assert_ne!(phase, ForkPhase::Open);
}

/// A row left stopped `failed` with nothing left to judge: a run that
/// reaches its end with no stop clears it (`QueueCleared`), so the queue
/// no longer counts as blocked.
#[test]
fn a_run_with_no_stop_clears_a_left_stop() {
    use agentfs_contracts::ports::PatchStore as _;
    let v = Volume::new();
    v.written(&[("a", A0)]);
    {
        let domains = v.open();
        let recording = std::sync::Arc::clone(domains.sessions().recording());
        let mut store = agentfs_engine::store::TreeStore::new(recording);
        let stop = QueueStop {
            at: number(1),
            reason: StopReason::Failed {
                detail: "a full disk".to_owned(),
            },
        };
        store
            .record(
                &agentfs_contracts::patches::PatchesEvent::QueueStopped(stop),
                &agentfs_contracts::audit::Principal::Agentfs,
                &PodContext::default(),
            )
            .unwrap();
        domains.sessions().recording().settle().unwrap();
    }
    assert!(
        read_built(v.dir())
            .unwrap()
            .unwrap()
            .value
            .stopped
            .is_some()
    );
    let run = run(&v, &no_fetch());
    assert_eq!(run.stopped, None, "{run:?}");
    assert!(!run.counts.blocked, "{run:?}");
    assert_eq!(read_built(v.dir()).unwrap().unwrap().value.stopped, None);
    let log = git(
        v.dir(),
        &["log", "-1", "--format=%s", "refs/agentfs/patches"],
    );
    assert!(log.contains("QueueCleared"), "{log}");
}

/// A patch the rules refuse is held `unsupported` naming the path: one
/// writing a path the operator's `info/exclude` keeps untracked, one
/// writing a database group's member. The next patch still lands.
#[test]
fn patches_the_rules_refuse_are_held_unsupported_and_the_next_lands() {
    let v = Volume::new();
    let info = v.dir().join("history.git/info");
    std::fs::create_dir_all(&info).unwrap();
    std::fs::write(info.join("exclude"), "/scratch\n").unwrap();
    std::fs::write(
        info.join("attributes"),
        "*.db* agentfs.commit=fsync agentfs.group=sqlite\n",
    )
    .unwrap();
    let heads = v.written(&[("a", A0)]);
    let inbox = inbox(&v);
    let base = heads[0];
    queue(
        &inbox,
        1,
        patch(&inbox, base, &[("scratch", b"x\n")], "untracked"),
    );
    queue(
        &inbox,
        2,
        patch(&inbox, base, &[("app.db", b"db\n")], "member"),
    );
    queue(&inbox, 3, patch(&inbox, base, &[("b", b"b\n")], "lands"));
    let run = run(&v, &no_fetch());
    let held = |path: &str| Verdict::Held {
        reason: HoldReason::Unsupported,
        paths: vec![TreeName::new(path).unwrap()],
        head: None,
    };
    assert_eq!(run.verdicts.len(), 3, "{run:?}");
    assert_eq!(run.verdicts[0], (number(1), held("scratch")));
    assert_eq!(run.verdicts[1], (number(2), held("app.db")));
    assert!(
        matches!(run.verdicts[2], (_, Verdict::Landed { .. })),
        "{run:?}"
    );
    assert_eq!(root_file(&v, "b").unwrap(), b"b\n");
    assert_eq!(root_file(&v, "scratch"), None);
}

/// The inbox is fetched from the patch remote before the walk; an
/// unreachable remote is `Fetch::Failed` and the run goes on with what the
/// inbox holds.
#[test]
fn the_inbox_is_fetched_from_the_patch_remote_and_a_failed_fetch_goes_on() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0)]);
    let remote = tempfile::tempdir().unwrap();
    let published = remote.path().join("origin.git");
    let cloned = Command::new("git")
        .args(["clone", "--quiet", "--bare"])
        .arg(v.dir().join("history.git"))
        .arg(&published)
        .output()
        .unwrap();
    assert!(cloned.status.success(), "{cloned:?}");
    let tip = patch(&published, heads[0], &[("b", b"b\n")], "fetched");
    queue(&published, 1, tip);
    let settings_with = |url: &str| {
        std::fs::write(
            v.dir().join("config"),
            format!("[remote \"origin\"]\n\turl = {url}\n\tagentfsRootBranch = main\n"),
        )
        .unwrap();
        OperatorSettings::read(v.dir()).unwrap().patches().unwrap()
    };

    let gone = settings_with(&format!(
        "file://{}",
        remote.path().join("gone.git").display()
    ));
    let failed = run(&v, &gone);
    assert!(matches!(failed.fetch, Fetch::Failed(_)), "{failed:?}");
    assert!(failed.verdicts.is_empty());

    let settings = settings_with(&format!("file://{}", published.display()));
    let run = run(&v, &settings);
    let Fetch::Fetched(fetched) = &run.fetch else {
        panic!("{run:?}");
    };
    assert_eq!(fetched.updated, [(number(1), tip)]);
    assert!(landed(&run) && run.verdicts.len() == 1, "{run:?}");
    assert_eq!(root_file(&v, "b").unwrap(), b"b\n");
}

/// A fetch that was killed leaves its ref locks and partial objects in the
/// inbox: the next fetch removes them, and brings the patch.
///
/// Mutation: fetch without clearing them → `cannot lock ref`, red.
#[test]
fn what_a_killed_fetch_left_does_not_stop_the_next() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0)]);
    let remote = tempfile::tempdir().unwrap();
    let published = remote.path().join("origin.git");
    let cloned = Command::new("git")
        .args(["clone", "--quiet", "--bare"])
        .arg(v.dir().join("history.git"))
        .arg(&published)
        .output()
        .unwrap();
    assert!(cloned.status.success(), "{cloned:?}");
    let tip = patch(&published, heads[0], &[("b", b"b\n")], "fetched");
    queue(&published, 1, tip);
    std::fs::write(
        v.dir().join("config"),
        format!(
            "[remote \"origin\"]\n\turl = file://{}\n\tagentfsRootBranch = main\n",
            published.display()
        ),
    )
    .unwrap();
    let settings = OperatorSettings::read(v.dir()).unwrap().patches().unwrap();

    let inbox = inbox(&v);
    let name = prefix().inbox(number(1));
    let left = [
        format!("{}.lock", name.as_str()),
        "packed-refs.lock".to_owned(),
        "objects/pack/tmp_pack_cut".to_owned(),
        "objects/tmp_obj_cut".to_owned(),
        "objects/ab/tmp_obj_cut".to_owned(),
    ]
    .map(|path| inbox.join(path));
    for path in &left {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"cut").unwrap();
    }

    let run = run(&v, &settings);
    assert!(matches!(run.fetch, Fetch::Fetched(_)), "{run:?}");
    assert!(landed(&run) && run.verdicts.len() == 1, "{run:?}");
    for path in &left {
        assert!(!path.exists(), "{} is left", path.display());
    }
}

/// A patch remote over HTTPS is fetched with the remote's
/// `agentfsCAInfo`, and without it the fetch fails: the CA reaches the
/// fetch, not only a mirror's push (mutation: pass `http.sslCAInfo` on
/// pushes only).
#[test]
fn a_patch_fetch_from_an_https_home_reads_its_ca() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0)]);
    let home = agentfs_test_home::TestHome::new().unwrap();
    let pushed = Command::new("git")
        .arg("-C")
        .arg(v.dir().join("history.git"))
        .args(["push", "--quiet", "--mirror"])
        .arg(home.path())
        .output()
        .unwrap();
    assert!(pushed.status.success(), "{pushed:?}");
    let tip = patch(home.path(), heads[0], &[("b", b"b\n")], "fetched");
    queue(home.path(), 1, tip);
    let https = home.https(None).unwrap();
    let settings_with = |ca: Option<&Path>| {
        let ca = ca.map_or(String::new(), |ca| {
            format!("\tagentfsCAInfo = {}\n", ca.display())
        });
        std::fs::write(
            v.dir().join("config"),
            format!(
                "[remote \"origin\"]\n\turl = {}\n\tagentfsRootBranch = main\n{ca}",
                https.url()
            ),
        )
        .unwrap();
        OperatorSettings::read(v.dir()).unwrap().patches().unwrap()
    };

    let untrusted = run(&v, &settings_with(None));
    assert!(matches!(untrusted.fetch, Fetch::Failed(_)), "{untrusted:?}");
    assert!(untrusted.verdicts.is_empty());

    let trusted = run(&v, &settings_with(Some(https.ca_file())));
    let Fetch::Fetched(fetched) = &trusted.fetch else {
        panic!("{trusted:?}");
    };
    assert_eq!(fetched.updated, [(number(1), tip)]);
    assert!(
        landed(&trusted) && trusted.verdicts.len() == 1,
        "{trusted:?}"
    );
    assert_eq!(root_file(&v, "b").unwrap(), b"b\n");
}

/// A live patch on `base`: `files` written, the trailer `Agentfs-Land: live`.
fn live(inbox: &Path, base: CommitId, files: &[(&str, &[u8])]) -> CommitId {
    patch(inbox, base, files, "a live change\n\nAgentfs-Land: live\n")
}

/// The staged volume (its take worker running) with the agent's client
/// bound to the root, as a served workload's.
fn served(v: &Volume) -> (Domains, agentfs_engine::session::TreeSession) {
    let mut domains = v.stage();
    let binding = domains
        .bind(
            TreeId::Root,
            label("agent"),
            Access::ReadWrite,
            PodContext::default(),
        )
        .unwrap();
    let agent = domains.sessions().session(binding.session).unwrap();
    (domains, agent)
}

fn live_run(domains: &mut Domains, v: &Volume) -> QueueRun {
    domains
        .run_patches_live(&integrator(), v.dir(), &no_fetch(), false)
        .unwrap()
}

fn moved_at(head: CommitId) -> Verdict {
    Verdict::Held {
        reason: HoldReason::Moved,
        paths: Vec::new(),
        head: Some(head),
    }
}

/// R19: while the workload's client is bound, a live patch on the root's
/// head lands as a fast-forward, its verdict `landed` naming the root's new
/// head; one on a parent the root has left is held `moved`, nothing written;
/// `--replace` of it on the new head lands.
#[test]
fn r19_a_live_patch_lands_while_the_volume_serves_or_is_held_moved() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0)]);
    let inbox = inbox(&v);
    let (mut domains, agent) = served(&v);
    let one = live(&inbox, heads[0], &[("a", PATCHED)]);
    queue(&inbox, 1, one);

    let run = live_run(&mut domains, &v);
    let head = v.head(&domains);
    assert_eq!(
        run.verdicts,
        vec![(number(1), Verdict::Landed { at: head })]
    );
    assert_eq!(read(&mut domains, "a").unwrap(), PATCHED);
    let row = read_built(v.dir()).unwrap().unwrap().value;
    assert_eq!(
        row.patches[&number(1)].verdict,
        Verdict::Landed { at: head }
    );

    // The agent saves; a patch written on the old head is held `moved`.
    save(&agent, "a", OVER);
    let moved_head = v.head(&domains);
    let two = live(&inbox, head, &[("b", b"b\n")]);
    queue(&inbox, 2, two);
    let run = live_run(&mut domains, &v);
    assert_eq!(run.verdicts, vec![(number(2), moved_at(moved_head))]);
    assert_eq!(read(&mut domains, "b"), None, "nothing of it written");
    assert_eq!(v.head(&domains), moved_head);
    assert_eq!(changes_of(&v, 2), 0, "no fork was made for it");

    // Replaced on the new head, it lands.
    let again = live(&inbox, moved_head, &[("b", b"b\n")]);
    queue(&inbox, 2, again);
    let run = live_run(&mut domains, &v);
    let [(n, Verdict::Landed { .. })] = run.verdicts.as_slice() else {
        panic!("{run:?}");
    };
    assert_eq!(*n, number(2));
    assert_eq!(read(&mut domains, "b").unwrap(), b"b\n");
    assert_eq!(
        read(&mut domains, "a").unwrap(),
        OVER,
        "the agent's save kept"
    );
}

/// R19.3: a live run stops at the first at-start patch it has not judged,
/// names the live patch waiting behind it, and records nothing; the start's
/// run then judges both, the live one by its own rule.
#[test]
fn r19_3_a_live_run_stops_at_an_at_start_patch() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0)]);
    let inbox = inbox(&v);
    let at_start = patch(&inbox, heads[0], &[("b", b"b\n")], "at start");
    queue(&inbox, 1, at_start);
    let live_one = live(&inbox, heads[0], &[("c", b"c\n")]);
    queue(&inbox, 2, live_one);
    {
        let (mut domains, _agent) = served(&v);
        let run = live_run(&mut domains, &v);
        assert!(run.verdicts.is_empty(), "{run:?}");
        assert_eq!(run.waiting, Some((number(2), number(1))));
        assert_eq!(read(&mut domains, "c"), None);
    }
    let run = run(&v, &no_fetch());
    let [(_, Verdict::Landed { at }), (_, second)] = run.verdicts.as_slice() else {
        panic!("{run:?}");
    };
    // Patch 1 landed first, so the root left patch 2's parent.
    assert_eq!(*second, moved_at(*at));
    assert_eq!(run.waiting, None);
}

/// R19.1, R9.1: a live patch whose file is open for writing waits, in
/// flight, with no verdict; the close saves, which moves the root, and the
/// take worker then holds it `moved`, its verdict in the take's own step.
#[test]
fn r19_a_write_open_holds_a_live_patch_then_its_close_moves_the_root() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0)]);
    let inbox = inbox(&v);
    let (mut domains, agent) = served(&v);
    let file = agentfs_contracts::meta::Attrs {
        perm: agentfs_contracts::meta::Perm::from_mode(0o644),
        owner: agentfs_contracts::clients::FileOwner {
            uid: 1000,
            gid: 1000,
        },
    };
    let handle = agent.lock().unwrap().write_open("a", Some(file)).unwrap();
    let one = live(&inbox, heads[0], &[("a", PATCHED)]);
    queue(&inbox, 1, one);
    let run = live_run(&mut domains, &v);
    assert!(run.verdicts.is_empty(), "{run:?}");
    assert_eq!(run.in_flight, Some(number(1)));
    {
        let mut guard = agent.lock().unwrap();
        guard.truncate(handle, 0).unwrap();
        guard.write(handle, 0, AGENT, false).unwrap();
    }
    agent.close(handle).unwrap();
    // The take worker decides it once the close's save is built.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let verdict = loop {
        domains.sessions().recording().settle().unwrap();
        domains.settle();
        if let Some(row) = read_built(v.dir()).unwrap()
            && let Some(record) = row.value.patches.get(&number(1))
        {
            break record.verdict.clone();
        }
        assert!(std::time::Instant::now() < deadline, "no verdict");
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let head = v.head(&domains);
    assert_eq!(verdict, moved_at(head));
    assert_eq!(read(&mut domains, "a").unwrap(), AGENT);
    let run = live_run(&mut domains, &v);
    assert!(
        run.verdicts.is_empty() && run.in_flight.is_none(),
        "{run:?}"
    );
}

/// A write-open of `path` by `session`, its file's attributes the agent's.
fn write_open(session: &agentfs_engine::session::TreeSession, path: &str) -> u64 {
    let file = agentfs_contracts::meta::Attrs {
        perm: agentfs_contracts::meta::Perm::from_mode(0o644),
        owner: agentfs_contracts::clients::FileOwner {
            uid: 1000,
            gid: 1000,
        },
    };
    session
        .lock()
        .unwrap()
        .write_open(path, Some(file))
        .unwrap()
}

/// Patch `n`'s record in the row as built, once the take worker wrote one
/// (`None` after a minute).
fn wait_for_record(
    domains: &mut Domains,
    v: &Volume,
    n: u64,
    done: impl Fn(&agentfs_contracts::patches::PatchRecord) -> bool,
) -> Option<agentfs_contracts::patches::PatchRecord> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        domains.sessions().recording().settle().unwrap();
        domains.settle();
        if let Some(row) = read_built(v.dir()).unwrap()
            && let Some(record) = row.value.patches.get(&number(n))
            && done(record)
        {
            return Some(record.clone());
        }
        if std::time::Instant::now() > deadline {
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// A live patch replaced while its take is in flight: the earlier tip is
/// decided first and the replacement waits (`in_flight`), so the number is
/// judged once. The earlier tip lands once its file closes; the replacement
/// is then passed over (a landed number), its `landed` record kept, and the
/// admission refuses another replacement of the number.
/// Mutation: drop the in-flight check of an earlier tip in `Domains::take`
/// → red (the replacement lands, and the earlier tip's hold overwrites it).
#[test]
fn a_live_patch_replaced_in_flight_is_judged_once() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0), ("b", b"b0\n")]);
    let inbox = inbox(&v);
    let (mut domains, agent) = served(&v);
    let a = write_open(&agent, "a");
    let b = write_open(&agent, "b");
    let one = live(&inbox, heads[1], &[("a", PATCHED)]);
    queue(&inbox, 1, one);
    let run = live_run(&mut domains, &v);
    assert_eq!(run.in_flight, Some(number(1)), "{run:?}");
    // Replaced, on the same head, touching `b`, which is open too.
    let two = live(&inbox, heads[1], &[("b", b"two\n")]);
    queue(&inbox, 1, two);
    let run = live_run(&mut domains, &v);
    assert!(run.verdicts.is_empty(), "{run:?}");
    assert_eq!(run.in_flight, Some(number(1)));
    assert_eq!(changes_of(&v, 1), 1, "no fork for the replacement yet");
    // `b` closes unwritten: nothing of the replacement is taken.
    agent.close(b).unwrap();
    let run = live_run(&mut domains, &v);
    assert_eq!(run.in_flight, Some(number(1)));
    assert_eq!(read(&mut domains, "b").unwrap(), b"b0\n");
    // `a` closes unwritten: the root has not moved, so the first tip lands.
    agent.close(a).unwrap();
    let record = wait_for_record(&mut domains, &v, 1, |_| true).expect("a verdict");
    assert_eq!(record.tip, one);
    assert!(
        matches!(record.verdict, Verdict::Landed { .. }),
        "{record:?}"
    );
    let run = live_run(&mut domains, &v);
    assert!(
        run.verdicts.is_empty() && run.in_flight.is_none(),
        "{run:?}"
    );
    assert_eq!(read(&mut domains, "a").unwrap(), PATCHED);
    assert_eq!(read(&mut domains, "b").unwrap(), b"b0\n", "never landed");
    let row = read_built(v.dir()).unwrap().unwrap().value;
    assert_eq!(row.patches[&number(1)].tip, one, "the landing kept");
    let counts = live_counts(&domains);
    assert_eq!((counts.landed, counts.moved), (1, 0));
}

/// R19.4: a live patch's fork that its take ended in its own step (the
/// take worker's, after the open file closed) drops at the next settle,
/// with no live run between: the settle adopts the end the store holds.
/// Mutation: drop `adopt_ended()` from `Domains::settle_trees` → red (the
/// fork stays open in the Trees domain until a live run adopts it).
#[test]
fn a_live_patch_fork_ended_by_the_take_worker_drops_at_the_next_settle() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0)]);
    let inbox = inbox(&v);
    let (mut domains, agent) = served(&v);
    let a = write_open(&agent, "a");
    let one = live(&inbox, heads[0], &[("a", PATCHED)]);
    queue(&inbox, 1, one);
    let run = live_run(&mut domains, &v);
    assert_eq!(run.in_flight, Some(number(1)), "{run:?}");
    let key = fork_key(number(1), one);
    assert_eq!(domains.keyed(&key).unwrap().1, ForkPhase::Open);
    agent.close(a).unwrap();
    let record = wait_for_record(&mut domains, &v, 1, |_| true).expect("a verdict");
    assert!(
        matches!(record.verdict, Verdict::Landed { .. }),
        "{record:?}"
    );
    domains.settle();
    assert_eq!(domains.keyed(&key).unwrap().1, ForkPhase::Dropped);
}

/// The live verdicts the take worker and the run counted.
fn live_counts(domains: &Domains) -> agentfs_engine::tree_actor::LiveVerdictCounts {
    domains
        .sessions()
        .recording()
        .actor()
        .unwrap()
        .live_verdicts()
        .counts()
}

/// R19.1: a live patch in flight on an open file stays in flight when
/// another save moves the root and a live run comes meanwhile: no verdict
/// before the close, and one `moved` hold after it, recorded once.
/// Mutation: let `Domains::take` hold a live patch `moved` whose keyed fork
/// exists → red (two holds, one before the close).
#[test]
fn a_live_patch_in_flight_is_held_moved_once_after_its_close() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0), ("c", b"c0\n")]);
    let inbox = inbox(&v);
    let (mut domains, agent) = served(&v);
    let a = write_open(&agent, "a");
    let one = live(&inbox, heads[1], &[("a", PATCHED)]);
    queue(&inbox, 1, one);
    let run = live_run(&mut domains, &v);
    assert_eq!(run.in_flight, Some(number(1)), "{run:?}");
    save(&agent, "c", b"c1\n");
    let run = live_run(&mut domains, &v);
    assert!(run.verdicts.is_empty(), "{run:?}");
    assert_eq!(run.in_flight, Some(number(1)));
    domains.sessions().recording().settle().unwrap();
    assert!(
        read_built(v.dir())
            .unwrap()
            .is_none_or(|row| !row.value.patches.contains_key(&number(1)))
    );
    assert_eq!(
        live_counts(&domains).moved,
        0,
        "no verdict before the close"
    );
    {
        let mut guard = agent.lock().unwrap();
        guard.truncate(a, 0).unwrap();
        guard.write(a, 0, AGENT, false).unwrap();
    }
    agent.close(a).unwrap();
    let record = wait_for_record(&mut domains, &v, 1, |_| true).expect("a verdict");
    assert_eq!(record.verdict, moved_at(v.head(&domains)));
    let run = live_run(&mut domains, &v);
    assert!(
        run.verdicts.is_empty() && run.in_flight.is_none(),
        "{run:?}"
    );
    let counts = live_counts(&domains);
    assert_eq!((counts.landed, counts.moved), (0, 1));
}

/// A volume whose operator settings take no live patch
/// (`agentfs.livePatches` unset) holds one `not_live`, at a live run and at
/// a start alike, nothing written and no fork made: whatever its producer's
/// remote let through, the host's own setting decides. An at-start patch
/// lands as before.
/// Mutation: ignore `PatchSettings::live` → red (the patch lands).
#[test]
fn a_live_patch_on_a_volume_that_takes_none_is_held_not_live() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0)]);
    let inbox = inbox(&v);
    let off = PatchSettings {
        live: false,
        ..no_fetch()
    };
    let one = live(&inbox, heads[0], &[("a", PATCHED)]);
    queue(&inbox, 1, one);
    let not_live = Verdict::Held {
        reason: HoldReason::NotLive,
        paths: Vec::new(),
        head: None,
    };
    {
        let (mut domains, _agent) = served(&v);
        let run = domains
            .run_patches_live(&integrator(), v.dir(), &off, false)
            .unwrap();
        assert_eq!(run.verdicts, vec![(number(1), not_live.clone())]);
        assert_eq!(read(&mut domains, "a").unwrap(), A0);
    }
    assert_eq!(changes_of(&v, 1), 0, "no fork made");
    let two = live(&inbox, heads[0], &[("b", b"b\n")]);
    queue(&inbox, 2, two);
    let three = patch(&inbox, heads[0], &[("c", b"c\n")], "at start");
    queue(&inbox, 3, three);
    let run = run(&v, &off);
    assert_eq!(run.verdicts[0], (number(2), not_live));
    assert!(
        matches!(run.verdicts[1], (_, Verdict::Landed { .. })),
        "{run:?}"
    );
    assert_eq!(root_file(&v, "b"), None);
    assert_eq!(root_file(&v, "c").unwrap(), b"c\n");
}

/// A patch that writes a file over the largest the volume records is held
/// `too_large`, naming it, and the next lands.
#[test]
fn a_patch_with_a_file_over_the_largest_is_held_too_large() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0)]);
    let inbox = inbox(&v);
    let base = heads[0];
    let large = [("big", &[b'x'; 101][..]), ("b", b"b\n")];
    queue(&inbox, 1, patch(&inbox, base, &large, "over"));
    queue(&inbox, 2, patch(&inbox, base, &[("c", b"c\n")], "lands"));
    let run = {
        let mut domains = v.open();
        let recording = domains.sessions().recording();
        recording.set_largest_file(Some(100)).unwrap();
        domains
            .run_patches(&integrator(), v.dir(), &no_fetch(), &Default::default())
            .unwrap()
    };
    let too_large = Verdict::Held {
        reason: HoldReason::TooLarge,
        paths: vec![TreeName::new("big").unwrap()],
        head: None,
    };
    assert_eq!(run.verdicts[0], (number(1), too_large));
    assert!(
        matches!(run.verdicts[1], (_, Verdict::Landed { .. })),
        "{run:?}"
    );
    assert_eq!(root_file(&v, "b"), None, "nothing of it is written");
    assert_eq!(root_file(&v, "c").unwrap(), b"c\n");
}
