//! Restores and reverts through the service, on a real state area and no
//! FUSE (docs/library/service.md, "Restores and reverts"): content written
//! through a staged volume's bound client, then the volume opened with
//! nothing serving it. A revert is a keyed fork made at its commit, holding
//! one Apply step, landed by the fork rules; a restore is one Apply step at
//! the root's head; what a kill leaves of either is finished from its key.

#[path = "support/recover.rs"]
mod support;

use agentfs_contracts::TreeId;
use agentfs_contracts::apply::RestoreScope;
use agentfs_contracts::paths::TreeName;
use agentfs_contracts::trees::{ForkPhase, ForkSettings, Landing};
use agentfs_service::{Domains, Integrated, RecoverError, Restored, revert_key};
use support::{Volume, clients_row_subjects, git, integrator, key, label, read, save, writer};

const A0: &[u8] = b"a1\na2\na3\na4\n";
/// C: line 2 changed.
const A1: &[u8] = b"a1\nA2\na3\na4\n";
/// The agent's later line: line 4.
const LATER: &[u8] = b"a1\nA2\na3\nA4\n";
/// The agent's later line rewrites C's own line.
const REWRITTEN: &[u8] = b"a1\nagain\na3\na4\n";

/// The commits of the root's history whose `Agentfs-Source` is a revert of
/// `commit`.
fn reverts_of(v: &Volume, commit: impl std::fmt::Display) -> usize {
    let log = git(v.dir(), &["log", "--format=%B", "refs/heads/root"]);
    log.matches(&format!("Agentfs-Source: revert {commit}"))
        .count()
}

#[test]
fn a_revert_lands_and_keeps_the_agents_later_line() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0), ("a", A1), ("a", LATER)]);
    let c = heads[1];
    let mut domains = v.open();
    let reverted = domains
        .revert(&integrator(), &label("operator"), c)
        .unwrap();
    let Integrated::Landed { at } = reverted else {
        panic!("{reverted:?}");
    };
    assert_eq!(read(&mut domains, "a").unwrap(), b"a1\na2\na3\nA4\n");
    assert_eq!(at, v.head(&domains));
    assert_eq!(reverts_of(&v, c), 1);
    // The fork ended and dropped: nothing is left attached or open.
    let (_, phase) = domains.keyed(&revert_key(c)).unwrap();
    assert_eq!(phase, ForkPhase::Dropped);
}

#[test]
fn a_revert_of_a_rewritten_line_is_lost_whole_and_kept() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0), ("a", A1), ("a", REWRITTEN)]);
    let c = heads[1];
    let mut domains = v.open();
    let reverted = domains
        .revert(&integrator(), &label("operator"), c)
        .unwrap();
    let Integrated::Lost { kept, paths } = reverted else {
        panic!("{reverted:?}");
    };
    assert_eq!(paths, [TreeName::new("a").unwrap()]);
    assert_eq!(read(&mut domains, "a").unwrap(), REWRITTEN);
    let kept_ref = git(
        v.dir(),
        &["rev-parse", &format!("refs/collisions/root/{kept}")],
    );
    assert_eq!(kept_ref, kept.to_string());
}

/// A kill after the Apply is recorded (the domains dropped: a drop ends no
/// client and no fork) is finished by the next revert, which writes no
/// second Apply.
#[cfg(feature = "failpoints")]
#[test]
fn a_revert_interrupted_after_its_apply_finishes_once() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0), ("a", A1), ("a", LATER)]);
    let c = heads[1];
    {
        let mut domains = v.open();
        let guard = agentfs_failpoints::configure("service.integrate_applied=error").unwrap();
        let failed = domains.revert(&integrator(), &label("operator"), c);
        drop(guard);
        assert!(
            matches!(
                failed,
                Err(RecoverError::Integrate(
                    agentfs_service::IntegrateError::Engine(_)
                ))
            ),
            "{failed:?}"
        );
        let (_, phase) = domains.keyed(&revert_key(c)).unwrap();
        assert_eq!(phase, ForkPhase::Open);
    }
    // A later write by the agent, which the fork syncs before the rerun.
    v.written(&[("b", b"b\n")]);
    let mut domains = v.open();
    let reverted = domains
        .revert(&integrator(), &label("operator"), c)
        .unwrap();
    assert!(
        matches!(reverted, Integrated::Landed { .. }),
        "{reverted:?}"
    );
    assert_eq!(read(&mut domains, "a").unwrap(), b"a1\na2\na3\nA4\n");
    let all = git(v.dir(), &["log", "--all", "--format=%B"]);
    assert_eq!(
        all.matches(&format!("Agentfs-Source: revert {c}")).count(),
        1,
        "{all}"
    );
    assert_eq!(reverts_of(&v, c), 1);
}

#[test]
fn a_second_revert_answers_the_first_outcome_and_records_nothing() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0), ("a", A1), ("a", LATER)]);
    let c = heads[1];
    let mut domains = v.open();
    let first = domains
        .revert(&integrator(), &label("operator"), c)
        .unwrap();
    assert!(matches!(first, Integrated::Landed { .. }), "{first:?}");
    domains.sessions().recording().settle().unwrap();
    let before = git(v.dir(), &["rev-list", "--all", "--count"]);
    let second = domains
        .revert(&integrator(), &label("operator"), c)
        .unwrap();
    assert_eq!(second, first);
    domains.sessions().recording().settle().unwrap();
    assert_eq!(git(v.dir(), &["rev-list", "--all", "--count"]), before);
}

/// A kill after the writer's attach and before the Apply: the next start's
/// `finish_integrations` rebinds the left client and writes the Apply once.
#[cfg(feature = "failpoints")]
#[test]
fn a_revert_interrupted_before_its_apply_is_finished_by_finish_integrations() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0), ("a", A1), ("a", LATER)]);
    let c = heads[1];
    {
        let mut domains = v.open();
        let guard = agentfs_failpoints::configure("service.integrate_attached=error").unwrap();
        let failed = domains.revert(&integrator(), &label("operator"), c);
        drop(guard);
        assert!(failed.is_err(), "{failed:?}");
    }
    let mut domains = v.open();
    let finished = domains.finish_integrations(&integrator()).unwrap();
    let [(finished_key, Integrated::Landed { .. })] = finished.as_slice() else {
        panic!("{finished:?}");
    };
    assert_eq!(*finished_key, revert_key(c));
    assert_eq!(read(&mut domains, "a").unwrap(), b"a1\na2\na3\nA4\n");
    assert_eq!(reverts_of(&v, c), 1);
}

/// A fork made at C with no Apply and no client (a kill between its
/// create and its writer's attach) is left open by `finish_integrations`,
/// and the next `revert C` writes its Apply.
#[test]
fn an_unwritten_revert_fork_with_no_client_is_left_for_the_next_revert() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0), ("a", A1), ("a", LATER)]);
    let c = heads[1];
    v.fork_at(&revert_key(c), c);
    let mut domains = v.open();
    assert_eq!(domains.finish_integrations(&integrator()).unwrap(), []);
    let (_, phase) = domains.keyed(&revert_key(c)).unwrap();
    assert_eq!(phase, ForkPhase::Open);
    let reverted = domains
        .revert(&integrator(), &label("operator"), c)
        .unwrap();
    assert!(
        matches!(reverted, Integrated::Landed { .. }),
        "{reverted:?}"
    );
    assert_eq!(read(&mut domains, "a").unwrap(), b"a1\na2\na3\nA4\n");
}

/// A fork made at C with no Apply (a kill between its create and its
/// writer's attach) takes a sync of a later restore at the root: the next
/// `revert C` writes nothing over it and is refused, so the restore's line
/// stays (rules ledger, R18); the fork is left open and no client attached.
#[test]
fn an_unwritten_revert_fork_that_took_a_sync_is_never_written() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0), ("a", A1), ("a", REWRITTEN), ("a", LATER)]);
    let c = heads[1];
    v.fork_at(&revert_key(c), c);
    let mut domains = v.open();
    let restored = domains
        .restore(
            &integrator(),
            &label("operator"),
            &RestoreScope::Whole,
            heads[2],
        )
        .unwrap();
    assert!(
        matches!(restored, Restored::Recorded { .. }),
        "{restored:?}"
    );
    let refused = domains
        .revert(&integrator(), &label("operator"), c)
        .unwrap_err();
    assert!(
        matches!(
            refused,
            RecoverError::Integrate(agentfs_service::IntegrateError::Moved { .. })
        ),
        "{refused:?}"
    );
    assert_eq!(read(&mut domains, "a").unwrap(), REWRITTEN);
    assert_eq!(reverts_of(&v, c), 0);
    let (_, phase) = domains.keyed(&revert_key(c)).unwrap();
    assert_eq!(phase, ForkPhase::Open);
    assert_eq!(domains.finish_integrations(&integrator()).unwrap(), []);
}

/// A fork of another launcher under a revert's key is never read as the
/// revert's: `revert C` is refused and writes nothing.
#[test]
fn a_revert_key_held_by_another_launcher_is_refused() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0), ("a", A1)]);
    let c = heads[1];
    let mut domains = v.open();
    domains
        .fork(
            TreeId::Root,
            Some(revert_key(c)),
            ForkSettings {
                landing: Landing::Automatic,
            },
        )
        .unwrap();
    let refused = domains
        .revert(&integrator(), &label("operator"), c)
        .unwrap_err();
    assert!(
        matches!(
            refused,
            RecoverError::Integrate(agentfs_service::IntegrateError::KeyTaken { .. })
        ),
        "{refused:?}"
    );
    assert_eq!(read(&mut domains, "a").unwrap(), A1);
    assert_eq!(reverts_of(&v, c), 0);
}

/// A fork's save queued ahead of the restore lands first: the restore is
/// planned against the root as it then is, and writes C at the path over
/// it, with nothing left queued and no collision.
#[test]
fn a_restore_with_a_queued_fork_save_ahead_writes_c_at_path() {
    let v = Volume::new();
    let heads = v.written(&[("p", b"c\n"), ("p", b"later\n")]);
    let c = heads[0];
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
    let in_fork = writer(&mut domains, fork, "fork");
    save(&in_fork, "p", b"fork\n");
    let recording = std::sync::Arc::clone(domains.sessions().recording());
    recording.settle().unwrap();
    assert!(recording.actor().unwrap().queued().contains(&TreeId::Root));
    let scope = RestoreScope::Under(TreeName::new("p").unwrap());
    let restored = domains
        .restore(&integrator(), &label("operator"), &scope, c)
        .unwrap();
    let Restored::Recorded { commit, plan } = restored else {
        panic!("{restored:?}");
    };
    assert_eq!(plan.entries().len(), 1, "{plan:?}");
    assert_eq!(commit, v.head(&domains));
    assert!(
        !recording.actor().unwrap().queued().contains(&TreeId::Root),
        "the fork's save was taken before the restore"
    );
    assert_eq!(git(v.dir(), &["for-each-ref", "refs/collisions/"]), "");
    assert_eq!(read(&mut domains, "p").unwrap(), b"c\n");
    let log = git(v.dir(), &["log", "-1", "--format=%B", "refs/heads/root"]);
    assert!(
        log.contains(&format!("Agentfs-Source: restore {c}")),
        "{log}"
    );
}

#[test]
fn a_restore_already_matching_attaches_nothing() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0)]);
    let mut domains = v.open();
    let restored = domains
        .restore(
            &integrator(),
            &label("operator"),
            &RestoreScope::Whole,
            heads[0],
        )
        .unwrap();
    assert_eq!(restored, Restored::AlreadyMatches);
    domains.sessions().recording().settle().unwrap();
    let subjects = clients_row_subjects(v.dir(), TreeId::Root);
    assert!(
        subjects.iter().all(|s| !s.contains("integrator")),
        "{subjects:?}"
    );
}

/// An integrator's client left attached on the root (a restore killed) is
/// ended by `finish_integrations`, so the next stop's drain releases with
/// no `DrainBlocked`.
#[test]
fn finish_integrations_ends_a_left_integrator_client() {
    let v = Volume::new();
    v.written(&[("a", A0)]);
    let left = v.left_integrator_client();
    let mut domains = v.stage();
    assert_eq!(domains.finish_integrations(&integrator()).unwrap(), []);
    assert_eq!(domains.unstage(&[]), agentfs_service::Unstaged::Draining);
    assert!(domains.released());
    domains.sessions().recording().settle().unwrap();
    let subjects = clients_row_subjects(v.dir(), TreeId::Root);
    let ended = format!("AttachmentEnded {left} Detached");
    assert!(subjects.contains(&ended), "{subjects:?}");
}

/// With the take worker running (boot runs integrations on staged
/// domains), the revert is made at C and keeps the agent's later line.
#[test]
fn integrate_on_a_staged_volume_keeps_the_agents_line() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0), ("a", A1), ("a", LATER)]);
    let c = heads[1];
    let mut domains = v.stage();
    let reverted = domains
        .revert(&integrator(), &label("operator"), c)
        .unwrap();
    assert!(
        matches!(reverted, Integrated::Landed { .. }),
        "{reverted:?}"
    );
    assert_eq!(read(&mut domains, "a").unwrap(), b"a1\na2\na3\nA4\n");
    assert_eq!(reverts_of(&v, c), 1);
}

/// A root entry whose take keeps failing refuses a revert before anything
/// is recorded; a restore goes on and writes at the head.
#[cfg(feature = "failpoints")]
#[test]
fn a_failing_root_take_refuses_a_revert_and_not_a_restore() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0), ("a", A1)]);
    let c = heads[1];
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
    let in_fork = writer(&mut domains, fork, "fork");
    save(&in_fork, "q", b"fork\n");
    let _guard = agentfs_failpoints::configure("tree.take_apply=error@*").unwrap();
    let refused = domains.revert(&integrator(), &label("operator"), c);
    let Err(RecoverError::TakeFailing(failing)) = refused else {
        panic!("{refused:?}");
    };
    assert_eq!(failing.tree, TreeId::Root);
    assert!(domains.keyed(&revert_key(c)).is_none(), "no fork made");
    let restored = domains
        .restore(
            &integrator(),
            &label("operator"),
            &RestoreScope::Under(TreeName::new("a").unwrap()),
            heads[0],
        )
        .unwrap();
    assert!(
        matches!(restored, Restored::Recorded { .. }),
        "{restored:?}"
    );
    assert_eq!(read(&mut domains, "a").unwrap(), A0);
}

/// A root entry that waits (a fork's landing held by the root's open write
/// of the file it writes: `Progress::Waiting`) ends `take_until_quiet`,
/// which never waits for an empty queue.
#[test]
fn take_until_quiet_returns_while_a_root_entry_waits() {
    let v = Volume::new();
    v.written(&[("a", b"base\n")]);
    let mut domains = v.open();
    let root = writer(&mut domains, TreeId::Root, "root");
    let held = root.lock().unwrap().write_open("a", None).unwrap();
    root.lock()
        .unwrap()
        .write(held, 0, b"root\n", false)
        .unwrap();
    let fork = domains
        .fork(
            TreeId::Root,
            Some(key("pvc-1")),
            ForkSettings {
                landing: Landing::Automatic,
            },
        )
        .unwrap();
    let in_fork = writer(&mut domains, fork, "fork");
    save(&in_fork, "b", b"fork\n");
    save(&in_fork, "a", b"fork\n");
    domains.take_until_quiet().unwrap();
    let recording = std::sync::Arc::clone(domains.sessions().recording());
    assert!(
        recording.actor().unwrap().queued().contains(&TreeId::Root),
        "the held landing stays queued"
    );
    root.close(held).unwrap();
    domains.take_until_quiet().unwrap();
}

/// `revert_key` is the one format: `revert/` and the commit's 40 hex digits.
#[test]
fn a_revert_key_names_its_commit() {
    let v = Volume::new();
    let heads = v.written(&[("a", A0)]);
    assert_eq!(
        revert_key(heads[0]).as_str(),
        format!("revert/{}", heads[0])
    );
    let domains: Domains = v.open();
    assert_eq!(domains.resolve(&heads[0].to_string()).unwrap(), heads[0]);
    assert!(matches!(
        domains.resolve("no-such-rev"),
        Err(RecoverError::Refused(_))
    ));
}

/// Member `path` of `session`'s tree written whole as `bytes` in its
/// untracked area, with the calls a view reports around SQLite's, and
/// synced: one point.
fn put_member(session: &agentfs_engine::session::TreeSession, path: &str, bytes: &[u8]) {
    use std::os::unix::fs::{FileExt, MetadataExt};
    let area = session.untracked_area().unwrap().path().to_owned();
    let file_at = area.join(path);
    let call = || {
        session
            .member(agentfs_engine::session::MemberAt::Name(path))
            .unwrap()
    };
    let handle = if file_at.exists() {
        call().opened().unwrap()
    } else {
        let me = std::fs::metadata(&area).unwrap();
        let owner = agentfs_contracts::clients::FileOwner {
            uid: me.uid(),
            gid: me.gid(),
        };
        call().create(0o644, owner).unwrap().1
    };
    call().truncating(handle, 0).unwrap();
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(&file_at)
        .unwrap();
    file.set_len(0).unwrap();
    call().truncated(handle, 0).unwrap();
    call().writing(handle, 0..bytes.len() as u64).unwrap();
    file.write_all_at(bytes, 0).unwrap();
    call().wrote(handle, false).unwrap();
    call().synced(handle).unwrap();
    call().closed(handle).unwrap();
}

/// `rows` more rows in the SQLite database at `file` (`journal_mode=DELETE`,
/// one file): its bytes.
fn sqlite(file: &std::path::Path, rows: usize) -> Vec<u8> {
    let script = "import sqlite3, sys\n\
        c = sqlite3.connect(sys.argv[1])\n\
        c.execute('pragma journal_mode=delete')\n\
        c.execute('create table if not exists t(x)')\n\
        c.executemany('insert into t values(randomblob(2000))', [()] * int(sys.argv[2]))\n\
        c.commit()\n\
        c.close()\n";
    let status = std::process::Command::new("python3")
        .args(["-c", script])
        .arg(file)
        .arg(rows.to_string())
        .status()
        .unwrap();
    assert!(status.success());
    std::fs::read(file).unwrap()
}

/// `restore . C` on a volume whose `state.db` is a database group writes
/// the group whole as C holds it, beside a file: the root's untracked area
/// holds C's database, which passes `integrity_check`, and the commit
/// names the restore.
#[test]
fn restore_dot_restores_a_database_whole() {
    let v = Volume::new();
    std::fs::write(
        v.dir().join("history.git/info/attributes"),
        "*.db* agentfs.commit=fsync agentfs.group=sqlite\n",
    )
    .unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let db = scratch.path().join("state.db");
    let (c, first) = {
        let mut domains = v.stage();
        let binding = domains
            .bind(
                TreeId::Root,
                label("agent"),
                agentfs_contracts::clients::Access::ReadWrite,
                agentfs_contracts::pod::PodContext::default(),
            )
            .unwrap();
        let agent = domains.sessions().session(binding.session).unwrap();
        let first = sqlite(&db, 10);
        put_member(&agent, "state.db", &first);
        save(&agent, "notes", b"before\n");
        let c = v.head(&domains);
        put_member(&agent, "state.db", &sqlite(&db, 100));
        save(&agent, "notes", b"after\n");
        assert_eq!(
            domains.unstage(&[binding.client]),
            agentfs_service::Unstaged::Draining
        );
        (c, first)
    };
    let mut domains = v.open();
    let restored = domains
        .restore(&integrator(), &label("operator"), &RestoreScope::Whole, c)
        .unwrap();
    let Restored::Recorded { commit, plan } = restored else {
        panic!("{restored:?}");
    };
    assert_eq!(plan.entries().len(), 2, "{plan:?}");
    assert_eq!(commit, v.head(&domains));
    assert_eq!(read(&mut domains, "notes").unwrap(), b"before\n");
    let session = writer(&mut domains, TreeId::Root, "look");
    let area = session.untracked_area().unwrap().path().join("state.db");
    let bytes = std::fs::read(&area).unwrap();
    assert!(bytes == first, "the area holds C's database whole");
    let check = std::process::Command::new("python3")
        .args([
            "-c",
            "import sqlite3, sys; c = sqlite3.connect(sys.argv[1]); \
             print(c.execute('pragma integrity_check').fetchone()[0], \
             c.execute('select count(*) from t').fetchone()[0])",
        ])
        .arg(&area)
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&check.stdout).trim(), "ok 10");
    let log = git(v.dir(), &["log", "-1", "--format=%B", "refs/heads/root"]);
    assert!(
        log.contains(&format!("Agentfs-Source: restore {c} .")),
        "{log}"
    );
}
