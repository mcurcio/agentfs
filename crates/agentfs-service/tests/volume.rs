//! One volume composed through the service, on a real state area and no
//! FUSE (docs/library/service.md): a bound client writes through its
//! session, a stop drains and releases, a keyed fork is found again and
//! ends, and the state area's lock refuses a second opener.

use std::path::Path;

use agentfs_contracts::TreeId;
use agentfs_contracts::caps::{LaunchCap, LaunchScope, Minter};
use agentfs_contracts::clients::{Access, FileOwner};
use agentfs_contracts::meta::{Attrs, Perm};
use agentfs_contracts::name::{ClientLabel, ForkKey, LauncherId, VolumeName};
use agentfs_contracts::pod::PodContext;
use agentfs_contracts::trees::{ForkPhase, ForkSettings, Landing, TreeError};
use agentfs_contracts::volume::{EnsureOutcome, StartPoint, VolumeError, VolumeSpec};
use agentfs_engine::operator_settings::OperatorSettings;
use agentfs_service::{Domains, Launcher, ServiceError, Unstaged, end_fork, init};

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

fn spec() -> VolumeSpec {
    VolumeSpec {
        name: VolumeName::parse("notes").unwrap(),
        start: StartPoint::Empty,
        root_owner: None,
    }
}

/// A new volume in a fresh directory.
fn volume() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let ensured = init(dir.path(), spec(), &launcher(), &[]).unwrap();
    assert_eq!(ensured.outcome, EnsureOutcome::Created);
    dir
}

fn stage(state: &Path) -> Result<Domains, ServiceError> {
    let settings = OperatorSettings::read(state).unwrap();
    Domains::stage(state, launcher(), &settings)
}

fn label(text: &str) -> ClientLabel {
    ClientLabel::parse(text).unwrap()
}

fn key(text: &str) -> ForkKey {
    ForkKey::parse(text).unwrap()
}

#[test]
fn a_bound_client_writes_through_its_session() {
    let dir = volume();
    let mut domains = stage(dir.path()).unwrap();
    let binding = domains
        .bind(
            TreeId::Root,
            label("docs"),
            Access::ReadWrite,
            PodContext::default(),
        )
        .unwrap();
    let session = domains.sessions().session(binding.session).unwrap();
    let file = Attrs {
        perm: Perm::from_mode(0o644),
        owner: FileOwner {
            uid: 1000,
            gid: 1000,
        },
    };
    let handle = {
        let mut guard = session.lock().unwrap();
        let handle = guard.write_open("hello.txt", Some(file)).unwrap();
        guard.write(handle, 0, b"hello\n", false).unwrap();
        handle
    };
    session.close(handle).unwrap();
    assert_eq!(
        session.lock().unwrap().read("hello.txt").unwrap(),
        b"hello\n"
    );
}

#[test]
fn unstage_drains_and_releases() {
    let dir = volume();
    let mut domains = stage(dir.path()).unwrap();
    let binding = domains
        .bind(
            TreeId::Root,
            label("docs"),
            Access::ReadWrite,
            PodContext::default(),
        )
        .unwrap();
    assert!(!domains.released());
    assert_eq!(
        domains.unstage(std::slice::from_ref(&binding.client)),
        Unstaged::Draining
    );
    assert!(domains.released());
    assert!(!domains.stopped());
    // The view's client was detached, not left to the reconcile that
    // follows: its end is recorded as `Detached` on its tree's clients row.
    domains.sessions().recording().settle().unwrap();
    let ends = clients_row_subjects(dir.path(), TreeId::Root);
    let detached = format!("AttachmentEnded {} Detached", binding.client);
    assert!(ends.contains(&detached), "{ends:?}");
}

/// The subjects of `tree`'s clients row in the volume's history, newest
/// first.
fn clients_row_subjects(state: &Path, tree: TreeId) -> Vec<String> {
    let output = std::process::Command::new("git")
        .env("GIT_DIR", state.join("history.git"))
        .args([
            "log",
            "--format=%s",
            &format!("refs/agentfs/clients/{tree}"),
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn a_second_unstage_is_unchanged() {
    let dir = volume();
    let mut domains = stage(dir.path()).unwrap();
    assert_eq!(domains.unstage(&[]), Unstaged::Draining);
    assert!(domains.released());
    assert_eq!(domains.unstage(&[]), Unstaged::Unchanged);
}

#[test]
fn a_keyed_fork_is_found_again_then_ends() {
    let dir = volume();
    let mut domains = stage(dir.path()).unwrap();
    let automatic = ForkSettings {
        landing: Landing::Automatic,
    };
    let fork = domains
        .fork(TreeId::Root, Some(key("pvc-1")), automatic)
        .unwrap();
    assert_ne!(fork, TreeId::Root);
    assert_eq!(domains.keyed(&key("pvc-1")), Some((fork, ForkPhase::Open)));
    assert_eq!(
        domains
            .fork(TreeId::Root, Some(key("pvc-1")), automatic)
            .unwrap(),
        fork
    );
    domains.end_keyed(&key("pvc-1")).unwrap();
    let (ended, phase) = domains.keyed(&key("pvc-1")).unwrap();
    assert_eq!(ended, fork);
    assert_ne!(phase, ForkPhase::Open);
    assert_eq!(domains.end_keyed(&key("pvc-2")), Err(TreeError::KeyUnknown));
}

#[test]
fn a_second_stage_is_busy() {
    let dir = volume();
    let _domains = stage(dir.path()).unwrap();
    assert!(matches!(
        stage(dir.path()),
        Err(ServiceError::Volume(VolumeError::Busy))
    ));
    assert!(matches!(
        init(dir.path(), spec(), &launcher(), &[]),
        Err(ServiceError::Volume(VolumeError::Busy))
    ));
}

#[test]
fn end_fork_while_staged_is_busy() {
    let dir = volume();
    let _domains = stage(dir.path()).unwrap();
    assert!(matches!(
        end_fork(dir.path(), launcher(), &key("pvc-1")),
        Err(ServiceError::Volume(VolumeError::Busy))
    ));
}

#[test]
fn init_writes_the_includes() {
    let dir = volume();
    let include = dir.path().join("operator.conf");
    std::fs::write(&include, "[agentfs]\n\toverlayLimit = 1m\n").unwrap();
    let found = init(
        dir.path(),
        spec(),
        &launcher(),
        std::slice::from_ref(&include),
    )
    .unwrap();
    assert_eq!(found.outcome, EnsureOutcome::Found);
    let settings = OperatorSettings::read(dir.path()).unwrap();
    assert_eq!(settings.includes(), [include]);
    assert_eq!(settings.overlay_limit().unwrap(), 1 << 20);
    // The lock is released once init returns.
    drop(stage(dir.path()).unwrap());
}

#[test]
fn end_fork_refuses_an_unknown_key() {
    let dir = volume();
    assert!(matches!(
        end_fork(dir.path(), launcher(), &key("pvc-1")),
        Err(ServiceError::Fork(TreeError::KeyUnknown))
    ));
    let mut domains = stage(dir.path()).unwrap();
    let automatic = ForkSettings {
        landing: Landing::Automatic,
    };
    let fork = domains
        .fork(TreeId::Root, Some(key("pvc-1")), automatic)
        .unwrap();
    drop(domains);
    end_fork(dir.path(), launcher(), &key("pvc-1")).unwrap();
    let domains = stage(dir.path()).unwrap();
    assert_ne!(domains.keyed(&key("pvc-1")), Some((fork, ForkPhase::Open)));
}

/// A fork's change lands in its upstream with only the library running: the
/// staged volume's own take worker lands it (docs/library/service.md,
/// "Reading history and landing forks"), and its observer hears `Landed`
/// after the changed files, on the worker's thread.
#[test]
fn a_forks_change_lands_with_only_the_library_running() {
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::Duration;

    use agentfs_service::TakeEvent;

    let dir = volume();
    let mut domains = stage(dir.path()).unwrap();
    let (heard, events) = mpsc::channel();
    let heard = Mutex::new(heard);
    domains.observe_takes(Arc::new(move |event: TakeEvent<'_>| {
        let said = match event {
            TakeEvent::Changed(changed) => format!("changed {}", changed.len()),
            TakeEvent::Landed => "landed".to_owned(),
            TakeEvent::Failed => "failed".to_owned(),
        };
        let _ = heard.lock().unwrap().send(said);
    }));
    let automatic = ForkSettings {
        landing: Landing::Automatic,
    };
    let fork = domains
        .fork(TreeId::Root, Some(key("pvc-1")), automatic)
        .unwrap();
    let writer = domains
        .bind(
            fork,
            label("fork"),
            Access::ReadWrite,
            PodContext::default(),
        )
        .unwrap();
    let reader = domains
        .bind(
            TreeId::Root,
            label("reader"),
            Access::ReadOnly,
            PodContext::default(),
        )
        .unwrap();
    let file = Attrs {
        perm: Perm::from_mode(0o644),
        owner: FileOwner {
            uid: 1000,
            gid: 1000,
        },
    };
    let session = domains.sessions().session(writer.session).unwrap();
    let handle = {
        let mut guard = session.lock().unwrap();
        let handle = guard.write_open("forked.txt", Some(file)).unwrap();
        guard.write(handle, 0, b"from the fork\n", false).unwrap();
        handle
    };
    session.close(handle).unwrap();
    let root = domains.sessions().session(reader.session).unwrap();
    // The worker's events, each take's landing heard after the files it
    // changed, until the root shows the fork's file. The bound only fails a
    // test whose worker never takes: nothing waits on it.
    let shows = || root.lock().unwrap().read("forked.txt").ok();
    let mut said = Vec::new();
    while shows().as_deref() != Some(b"from the fork\n".as_slice()) {
        let event = events
            .recv_timeout(Duration::from_secs(60))
            .unwrap_or_else(|e| panic!("no take landed the fork's change ({e}): {said:?}"));
        said.push(event);
    }
    // The last take's `Landed` may follow the read that showed it.
    assert!(
        said.first().is_some_and(|e| e.starts_with("changed")),
        "{said:?}"
    );
    for (i, event) in said.iter().enumerate() {
        let next = said.get(i + 1).map(String::as_str);
        if event.starts_with("changed") {
            assert!(matches!(next, Some("landed") | None), "{said:?}");
        }
    }
    // The landing let nothing go that the caller must settle by hand: a
    // drain releases with the worker's landing settled on this thread.
    domains.settle();
    assert_eq!(
        domains.unstage(&[writer.client, reader.client]),
        Unstaged::Draining
    );
}

/// The engine page's example of directories, metadata, links and times
/// (docs/library/engine.md), as a consumer writes it: through a bound
/// client's session guard.
#[test]
fn the_engine_pages_directory_example_runs_through_a_session()
-> Result<(), Box<dyn std::error::Error>> {
    use agentfs_engine::tree_actor::{PathStep, RenameMode, SetTime};

    let dir = volume();
    let mut domains = stage(dir.path())?;
    let binding = domains.bind(
        TreeId::Root,
        label("docs"),
        Access::ReadWrite,
        PodContext::default(),
    )?;
    let session = domains.sessions().session(binding.session).unwrap();
    // The page's example, from here.
    let me = FileOwner {
        uid: 1000,
        gid: 1000,
    };
    let exec = Attrs {
        perm: Perm::from_mode(0o755),
        owner: me,
    };
    let h = {
        let mut g = session.lock()?;
        g.mkdir("bin", exec)?;
        let h = g.write_open("bin/run.sh", Some(exec))?; // created 0755
        g.write(h, 0, b"#!/bin/sh\necho hi\n", false)?;
        h
    };
    session.close(h)?; // with the guard dropped
    let mut g = session.lock()?;
    // A step that meets a pending save answers `WaitFor` with nothing done:
    // retry it once `Recording::when_saved_then` calls back.
    let moved = g.rename("bin", "tools", RenameMode::Replace)?; // everything under it moves
    assert!(matches!(moved, PathStep::Done(())));
    g.symlink("run", "tools/run.sh", me)?;
    let timed = g.set_times("run", None, Some(SetTime::At(0)))?; // no commit
    assert!(matches!(timed, PathStep::Done(())));
    for entry in g.children("", 0, 100)? {
        /* name, number, kind */
        let _ = entry;
    }
    // To here.
    assert!(g.read("tools/run.sh").is_ok());
    Ok(())
}

/// A fork's landing in the root, held: the root's save of `a.txt` is left
/// open across the fork's save, so the landing, which writes `a.txt`, waits
/// for it (a take never lands where a write-open holds a key it writes:
/// docs/trees.md, "Takes"). Answers the fork, its writer, and the root's
/// session and open handle: closing it lets the landing go.
fn a_held_landing(
    domains: &mut Domains,
) -> (
    TreeId,
    agentfs_contracts::clients::Binding,
    agentfs_engine::session::TreeSession,
    u64,
) {
    let file = Attrs {
        perm: Perm::from_mode(0o644),
        owner: FileOwner {
            uid: 1000,
            gid: 1000,
        },
    };
    let root_writer = domains
        .bind(
            TreeId::Root,
            label("root"),
            Access::ReadWrite,
            PodContext::default(),
        )
        .unwrap();
    let root = domains.sessions().session(root_writer.session).unwrap();
    let base = root
        .lock()
        .unwrap()
        .write_open("a.txt", Some(file))
        .unwrap();
    root.lock()
        .unwrap()
        .write(base, 0, b"base\n", false)
        .unwrap();
    root.close(base).unwrap();
    let fork = domains
        .fork(
            TreeId::Root,
            Some(key("pvc-1")),
            ForkSettings {
                landing: Landing::Automatic,
            },
        )
        .unwrap();
    let held = root.lock().unwrap().write_open("a.txt", None).unwrap();
    root.lock()
        .unwrap()
        .write(held, 0, b"root\n", false)
        .unwrap();
    let writer = domains
        .bind(
            fork,
            label("fork"),
            Access::ReadWrite,
            PodContext::default(),
        )
        .unwrap();
    let session = domains.sessions().session(writer.session).unwrap();
    let h = session.lock().unwrap().write_open("a.txt", None).unwrap();
    session
        .lock()
        .unwrap()
        .write(h, 0, b"fork\n", false)
        .unwrap();
    session.close(h).unwrap();
    (fork, writer, root, held)
}

/// `observe_takes` settles the domains as it installs the observer: a
/// landing the worker made before then, which no one settled, lets its
/// ended fork go then (docs/library/service.md, "Reading history and
/// landing forks").
#[test]
fn a_landing_before_the_observer_is_settled_as_it_is_installed() {
    use std::sync::Arc;

    let dir = volume();
    let mut domains = stage(dir.path()).unwrap();
    let (fork, writer, root, held) = a_held_landing(&mut domains);
    domains.detach_all(&[writer.client]);
    domains.end_keyed(&key("pvc-1")).unwrap();
    assert_eq!(
        domains.keyed(&key("pvc-1")),
        Some((fork, ForkPhase::Ended)),
        "its landing is queued"
    );
    root.close(held).unwrap();
    // The worker's landing, with no observer: on the volume's built events.
    let recording = domains.sessions().recording().clone();
    let mut epoch = 0;
    while recording.actor().unwrap().queued().contains(&TreeId::Root) {
        epoch = recording.wait_for_work(epoch);
    }
    assert_eq!(
        domains.keyed(&key("pvc-1")),
        Some((fork, ForkPhase::Ended)),
        "nothing settled the landing"
    );
    domains.observe_takes(Arc::new(|_| {}));
    assert_eq!(
        domains.keyed(&key("pvc-1")),
        Some((fork, ForkPhase::Dropped))
    );
}

/// The take worker's threads in this process: nextest runs each test in a
/// process of its own, so they are this test's.
fn take_workers() -> usize {
    std::fs::read_dir("/proc/self/task")
        .unwrap()
        .flatten()
        .filter(|task| {
            std::fs::read_to_string(task.path().join("comm"))
                .is_ok_and(|comm| comm.trim_end() == "tree-takes")
        })
        .count()
}

/// The stop's `stop_mirrors` stops the take worker and joins it before the
/// last push: no take is made after it, so none appends a record after the
/// stop's build. A fork's save after it stays queued for whoever takes it.
#[test]
fn the_stop_ends_the_take_worker_before_its_last_push() {
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::Duration;

    use agentfs_engine::tree_actor::Progress;
    use agentfs_service::TakeEvent;

    let dir = volume();
    let mut domains = stage(dir.path()).unwrap();
    let (heard, events) = mpsc::channel();
    let heard = Mutex::new(heard);
    domains.observe_takes(Arc::new(move |event: TakeEvent<'_>| {
        if event == TakeEvent::Landed {
            let _ = heard.lock().unwrap().send(());
        }
    }));
    let (_, writer, root, held) = a_held_landing(&mut domains);
    root.close(held).unwrap();
    // The bound only fails a test whose worker never takes: nothing waits
    // on it. A thread is named before it runs anything, so the worker that
    // took has its name.
    events
        .recv_timeout(Duration::from_secs(60))
        .expect("the worker landed the fork's save");
    assert_eq!(take_workers(), 1);
    domains.stop_mirrors(Duration::ZERO);
    assert_eq!(take_workers(), 0, "the take worker was joined");
    let fork = domains.sessions().session(writer.session).unwrap();
    let h = fork.lock().unwrap().write_open("a.txt", None).unwrap();
    fork.lock().unwrap().write(h, 0, b"again\n", false).unwrap();
    fork.close(h).unwrap();
    let recording = domains.sessions().recording().clone();
    recording.settle().unwrap();
    let queued = recording.actor().unwrap().queued();
    assert!(
        queued.contains(&TreeId::Root),
        "no take after the stop: {queued:?}"
    );
    assert_eq!(recording.progress().unwrap(), Progress::Landed);
}

/// This test run again in a child process with `env` set (a failpoints
/// build's `AGENTFS_FAILPOINTS` or `AGENTFS_TAKE_GATE`), its stderr
/// captured: `None` in the child, which runs the scenario.
#[cfg(feature = "failpoints")]
fn in_child(name: &str, env: &[(&str, &std::ffi::OsStr)]) -> Option<String> {
    const CHILD: &str = "AGENTFS_VOLUME_CHILD";
    if std::env::var(CHILD).as_deref() == Ok(name) {
        return None;
    }
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([name, "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD, name)
        .envs(env.iter().copied())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "{stderr}");
    Some(stderr)
}

/// A take that fails tells the observer `Failed`, and the settle it asks
/// for releases the drain with the failing tree's entry still queued (owner,
/// 2026-12-01: "Don't wait indefinitely"; docs/trees.md, "Volume
/// lifecycle"): the drain is judged again there, not only at the next
/// landing, which never comes.
#[cfg(feature = "failpoints")]
#[test]
fn a_failed_take_settles_the_drain() {
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::Duration;

    use agentfs_service::TakeEvent;

    const NAME: &str = "a_failed_take_settles_the_drain";
    let failpoints = std::ffi::OsStr::new("tree.take_decide=error@*");
    if let Some(stderr) = in_child(NAME, &[("AGENTFS_FAILPOINTS", failpoints)]) {
        assert!(stderr.contains("tree TakeFailed: tree=root"), "{stderr}");
        return;
    }
    let dir = volume();
    let mut domains = stage(dir.path()).unwrap();
    let (heard, events) = mpsc::channel();
    let heard = Mutex::new(heard);
    domains.observe_takes(Arc::new(move |event: TakeEvent<'_>| {
        if event == TakeEvent::Failed {
            let _ = heard.lock().unwrap().send(());
        }
    }));
    let (_, writer, root, held) = a_held_landing(&mut domains);
    root.close(held).unwrap();
    assert_eq!(domains.unstage(&[writer.client]), Unstaged::Draining);
    // The bound only fails a test whose worker never says `Failed`: nothing
    // waits on it.
    while !domains.released() {
        events
            .recv_timeout(Duration::from_secs(60))
            .expect("no failed take settled the drain");
        domains.settle();
    }
    let queued = domains.sessions().recording().actor().unwrap().queued();
    assert!(
        queued.contains(&TreeId::Root),
        "the failing entry stays queued: {queued:?}"
    );
}

/// A test's take gate (`AGENTFS_TAKE_GATE`) whose fifo fails (a line that
/// is not UTF-8) ends with a `tree TakeGateFailed` line, and the worker
/// takes on its own from then: a fork's change still lands, so no drain
/// waits for a gate that is gone.
#[cfg(feature = "failpoints")]
#[test]
fn a_failed_take_gate_leaves_the_worker_taking() {
    use std::io::Write as _;
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::Duration;

    use agentfs_service::TakeEvent;

    const NAME: &str = "a_failed_take_gate_leaves_the_worker_taking";
    const GATE: &str = "AGENTFS_VOLUME_TEST_GATE";
    if std::env::var_os(GATE).is_none() {
        let gate = tempfile::tempdir().unwrap();
        for fifo in ["go", "took"] {
            let made = std::process::Command::new("mkfifo")
                .arg(gate.path().join(fifo))
                .status()
                .unwrap();
            assert!(made.success());
        }
        let dir = gate.path().as_os_str();
        let stderr = in_child(NAME, &[("AGENTFS_TAKE_GATE", dir), (GATE, dir)]).unwrap();
        assert!(stderr.contains("tree TakeGateFailed: "), "{stderr}");
        return;
    }
    // Read and write, as the gate opens it: the write never blocks.
    let gate = std::path::PathBuf::from(std::env::var_os(GATE).unwrap());
    let mut go = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(gate.join("go"))
        .unwrap();
    go.write_all(b"\xff\n").unwrap();
    let dir = volume();
    let mut domains = stage(dir.path()).unwrap();
    let (heard, events) = mpsc::channel();
    let heard = Mutex::new(heard);
    domains.observe_takes(Arc::new(move |event: TakeEvent<'_>| {
        if event == TakeEvent::Landed {
            let _ = heard.lock().unwrap().send(());
        }
    }));
    let (_, _, root, held) = a_held_landing(&mut domains);
    root.close(held).unwrap();
    // The bound only fails a test whose worker never takes: nothing waits
    // on it.
    events
        .recv_timeout(Duration::from_secs(60))
        .expect("the worker took nothing after its gate failed");
}
