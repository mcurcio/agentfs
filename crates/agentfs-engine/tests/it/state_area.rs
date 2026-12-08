//! `ensure` on a real state area (docs/trees.md, "Volume identity"): one id
//! however often it runs, and every refusal made before any write. The
//! lifecycle over it (docs/trees.md, "Volume lifecycle"): each move one
//! journal step with its row, and a drain that waits for the queues but
//! not for a failing take.
#![cfg_attr(
    not(feature = "failpoints"),
    allow(unused_imports, dead_code, reason = "some tests need failpoints")
)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use agentfs_contracts::caps::{LaunchCap, LaunchScope, Minter};
use agentfs_contracts::clients::FileOwner;
use agentfs_contracts::clients::{AttachedLookup, ClientSet};
use agentfs_contracts::name::{LauncherId, VolumeName};
use agentfs_contracts::pod::PodContext;
use agentfs_contracts::ports::VolumeStore;
use agentfs_contracts::ports::{Event, EventSink};
use agentfs_contracts::volume::{
    Blocker, Disposition, Drain, EnsureOutcome, ReleaseVerdict, SpecField, StartPoint, Volume,
    VolumeError, VolumeEvent, VolumeSpec, VolumeState,
};
use agentfs_engine::state_area::TreeStateArea;
use agentfs_engine::store::TreeStore;
use agentfs_engine::tree_actor::{Error, Recording, TreeActor};
use agentfs_volume::VolumeService;
use std::sync::Arc;

use crate::trees;
use trees::ATTRS;

struct NoClients;

impl AttachedLookup for NoClients {
    fn attached_any(&self) -> ClientSet {
        ClientSet::new()
    }
}

/// The events published, shared by every clone.
#[derive(Clone, Default)]
struct Events(std::rc::Rc<std::cell::RefCell<Vec<Event>>>);

impl EventSink for Events {
    fn publish(&mut self, event: Event) {
        self.0.borrow_mut().push(event);
    }
}

fn volume(root: &Path) -> VolumeService<TreeStateArea, NoClients, Events> {
    volume_with(root, Events::default())
}

fn volume_with(root: &Path, events: Events) -> VolumeService<TreeStateArea, NoClients, Events> {
    VolumeService::new(TreeStateArea::at(root), NoClients, events)
}

fn spec(name: &str) -> VolumeSpec {
    VolumeSpec {
        id: None,
        name: VolumeName::parse(name).unwrap(),
        start: StartPoint::Empty,
        root_owner: None,
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "a test is its own composition root"
)]
fn root_cap() -> LaunchCap {
    LaunchCap::mint(
        &Minter::new(),
        LauncherId::parse("cli").unwrap(),
        LaunchScope::Root,
    )
}

/// Every path under `root` with its bytes (a directory's are empty), and each
/// one's permission bits.
fn contents(root: &Path) -> BTreeMap<PathBuf, (Vec<u8>, u32)> {
    use std::os::unix::fs::PermissionsExt;
    let mut all = BTreeMap::new();
    let mut pending = vec![root.to_owned()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let meta = fs::symlink_metadata(&path).unwrap();
            let bytes = if meta.is_dir() {
                pending.push(path.clone());
                Vec::new()
            } else {
                fs::read(&path).unwrap()
            };
            all.insert(path, (bytes, meta.permissions().mode()));
        }
    }
    all
}

#[test]
fn ensure_three_times_gives_one_id() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("state");
    let at = PodContext::default();
    let first = volume(&root).ensure(spec("t"), &at, &root_cap()).unwrap();
    assert_eq!(first.outcome, EnsureOutcome::Created);
    for _ in 0..2 {
        let again = volume(&root).ensure(spec("t"), &at, &root_cap()).unwrap();
        assert_eq!((again.id, again.outcome), (first.id, EnsureOutcome::Found));
    }
    let actor = TreeActor::open(&root, &at).unwrap();
    assert_eq!(actor.identity().id, first.id);
    assert_eq!(actor.identity().name.as_str(), "t");
    assert_eq!(
        fs::read_to_string(root.join("volume")).unwrap(),
        format!("{{\"name\":\"t\",\"id\":\"{}\"}}\n", first.id.0)
    );
}

/// The Root commit's record of the root directory.
fn root_record(root: &Path) -> String {
    let first = git(root, &["rev-list", "--max-parents=0", "--all"]);
    let commit = first.lines().next().expect("a Root commit");
    git(root, &["cat-file", "blob", &format!("{commit}:dirs/root")])
}

/// The root owner is what the Root commit records the root directory with;
/// without one, the creating process's ids. A found volume keeps its own.
#[test]
fn the_root_owner_is_recorded_at_create() {
    let tmp = tempfile::tempdir().unwrap();
    let at = PodContext::default();
    let owned = tmp.path().join("owned");
    let spec_owned = VolumeSpec {
        root_owner: Some(FileOwner {
            uid: 4242,
            gid: 4343,
        }),
        ..spec("t")
    };
    volume(&owned).ensure(spec_owned, &at, &root_cap()).unwrap();
    let record = root_record(&owned);
    assert!(record.contains(r#""uid":4242,"gid":4343"#), "{record}");
    let found = volume(&owned).ensure(spec("t"), &at, &root_cap()).unwrap();
    assert_eq!(found.outcome, EnsureOutcome::Found);
    assert_eq!(root_record(&owned), record);

    let plain = tmp.path().join("plain");
    volume(&plain).ensure(spec("t"), &at, &root_cap()).unwrap();
    // SAFETY: neither call has preconditions or fails.
    let ids = unsafe { (libc::geteuid(), libc::getegid()) };
    let record = root_record(&plain);
    assert!(
        record.contains(&format!(r#""uid":{},"gid":{}"#, ids.0, ids.1)),
        "{record}"
    );
}

#[test]
fn another_name_leaves_the_state_area_byte_identical() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("state");
    let at = PodContext::default();
    volume(&root).ensure(spec("t"), &at, &root_cap()).unwrap();
    let before = contents(&root);
    assert_eq!(
        volume(&root).ensure(spec("u"), &at, &root_cap()),
        Err(VolumeError::SpecMismatch(SpecField::Name))
    );
    assert_eq!(contents(&root), before);
}

#[test]
fn format_3_is_refused_unchanged() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("state");
    let at = PodContext::default();
    volume(&root).ensure(spec("t"), &at, &root_cap()).unwrap();
    fs::write(root.join("format"), "agentfs-trees-3\n").unwrap();
    let before = contents(&root);
    assert_eq!(
        volume(&root).ensure(spec("t"), &at, &root_cap()),
        Err(VolumeError::OtherFormat)
    );
    assert!(matches!(TreeActor::open(&root, &at), Err(Error::Format)));
    assert_eq!(contents(&root), before);
}

#[test]
fn a_create_cut_short_is_created_again() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("state");
    let at = PodContext::default();
    let first = volume(&root).ensure(spec("t"), &at, &root_cap()).unwrap();
    // As a crash before `format` leaves it.
    fs::remove_file(root.join("format")).unwrap();
    fs::write(root.join("initializing"), b"").unwrap();
    assert!(matches!(
        TreeActor::open(&root, &at),
        Err(Error::NotCreated)
    ));
    let again = volume(&root).ensure(spec("t"), &at, &root_cap()).unwrap();
    assert_eq!(again.outcome, EnsureOutcome::Created);
    assert_ne!(again.id, first.id);
    assert!(!root.join("initializing").exists());
}

/// A state area that cannot be read is said to be unreadable, naming it,
/// through the port and through `ensure`, with nothing written.
#[test]
fn a_state_area_that_cannot_be_read_is_unreadable() {
    use agentfs_contracts::ports::StateArea;
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("file");
    fs::write(&file, b"").unwrap();
    // Its parent is a regular file: reading it fails (ENOTDIR) as root too.
    let root = file.join("state");
    let shown = root.display().to_string();
    match TreeStateArea::at(&root).inspect() {
        Err(VolumeError::Unreadable(m)) => assert!(m.starts_with(&shown), "{m}"),
        other => panic!("inspect: {other:?}"),
    }
    match volume(&root).ensure(spec("t"), &PodContext::default(), &root_cap()) {
        Err(VolumeError::Unreadable(m)) => assert!(m.starts_with(&shown), "{m}"),
        other => panic!("ensure: {other:?}"),
    }
    assert_eq!(fs::read(&file).unwrap(), b"");
}

#[test]
fn open_never_creates() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("state");
    let at = PodContext::default();
    assert!(matches!(
        TreeActor::open(&root, &at),
        Err(Error::NotCreated)
    ));
    assert!(!root.exists());
    fs::create_dir(&root).unwrap();
    assert!(matches!(
        TreeActor::open(&root, &at),
        Err(Error::NotCreated)
    ));
    assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
}

/// A rule the volume does not build refuses `stage` with the rule itself,
/// file and line, never as a durability failure.
#[test]
fn a_rule_not_built_refuses_stage_naming_it() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("state");
    let at = PodContext::default();
    volume(&root).ensure(spec("t"), &at, &root_cap()).unwrap();
    let info = root.join("history.git/info");
    fs::create_dir_all(&info).unwrap();
    fs::write(info.join("attributes"), "*.db agentfs.size=x\n").unwrap();
    assert_eq!(
        volume(&root).stage(&at, &root_cap()),
        Err(VolumeError::RulesRefused(
            "info/attributes line 1: agentfs.size=x is not built for tree volumes".into()
        ))
    );
}

// Slice S6: the lifecycle.

const WORKER: &str = "AGENTFS_STATE_AREA_WORKER";

/// `git` in the state area's store: its stdout, trimmed.
fn git(root: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .env("GIT_DIR", root.join("history.git"))
        .args(args)
        .output()
        .unwrap();
    String::from_utf8(output.stdout)
        .unwrap()
        .trim_end()
        .to_owned()
}

/// The volume's row as the reopened journal leaves it.
fn row(root: &Path) -> Option<VolumeState> {
    let recording = Recording::open(root, &PodContext::default()).unwrap();
    TreeStore::new(recording)
        .load()
        .unwrap()
        .map(|row| row.value)
}

/// A created volume, then its stage: whichever failpoint the spec names
/// kills it on the way.
#[test]
fn stage_worker() {
    let Some(dir) = std::env::var_os(WORKER) else {
        return;
    };
    let root = Path::new(&dir);
    let at = PodContext::default();
    volume(root).ensure(spec("t"), &at, &root_cap()).unwrap();
    let mut volume = volume(root);
    volume.stage(&at, &root_cap()).unwrap();
    volume.area().recording().unwrap().settle().unwrap();
    unreachable!("the failpoint kills this process");
}

/// Runs `stage_worker` in a child process with the failpoint `spec`, which
/// kills it; returns once the state area's lease is free.
fn run_killed(root: &Path, spec: &str) {
    use std::os::unix::process::ExitStatusExt;
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            test_name!("stage_worker").as_str(),
            "--nocapture",
        ])
        .env(WORKER, root)
        .env(agentfs_failpoints::ENV_VAR, spec)
        .output()
        .unwrap();
    assert_eq!(
        output.status.signal(),
        Some(libc::SIGKILL),
        "{spec} did not kill the worker: {output:?}"
    );
    trees::wait_for_lease(root);
}

/// A lifecycle move and its row are one record: killed before its step,
/// the volume has no row and no event; killed once its bytes are in the
/// journal, it is staged, though nothing had built its event commit.
#[cfg(feature = "failpoints")]
#[test]
fn a_lifecycle_move_and_its_row_are_one_record() {
    let tmp = tempfile::tempdir().unwrap();
    let before = tmp.path().join("before");
    run_killed(&before, "tree.before_step=kill@1");
    assert_eq!(row(&before), None);
    assert_eq!(git(&before, &["for-each-ref", "refs/agentfs/volume"]), "");

    let after = tmp.path().join("after");
    run_killed(&after, "tree.wal_after_payload=kill@1");
    assert_eq!(git(&after, &["for-each-ref", "refs/agentfs/volume"]), "");
    assert_eq!(row(&after), Some(VolumeState::Staged));
    assert_eq!(
        git(&after, &["log", "--format=%s", "refs/agentfs/volume"]),
        "VolumeStaged"
    );
}

/// The lifecycle on record: stage, unstage and release are three event
/// commits on `refs/agentfs/volume`, each with its row, its principal and
/// the history service's pod context.
#[test]
fn the_lifecycle_is_a_chain_of_events() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("state");
    let at = PodContext {
        pod: Some(agentfs_contracts::name::Label::parse("p-1").unwrap()),
        ..PodContext::default()
    };
    volume(&root).ensure(spec("t"), &at, &root_cap()).unwrap();
    let events = Events::default();
    let mut volume = volume_with(&root, events.clone());
    assert_eq!(volume.stage(&at, &root_cap()), Ok(VolumeState::Staged));
    assert_eq!(
        volume.unstage(&root_cap()),
        Ok(VolumeState::Released(Disposition::Keep))
    );
    assert_eq!(
        *events.0.borrow(),
        [
            Event::Volume(VolumeEvent::VolumeStaged),
            Event::Volume(VolumeEvent::VolumeDraining(Drain::Stop)),
            Event::Volume(VolumeEvent::VolumeReleased(Disposition::Keep)),
        ]
    );
    volume.area().recording().unwrap().settle().unwrap();
    assert_eq!(
        git(
            &root,
            &[
                "log",
                "--format=%s|%(trailers:key=Agentfs-By,valueonly,separator=)|%(trailers:key=Agentfs-Pod,valueonly,separator=)",
                "refs/agentfs/volume"
            ]
        ),
        "VolumeReleased Keep|agentfs|p-1\nVolumeDraining Stop|launcher cli|p-1\nVolumeStaged|launcher cli|p-1"
    );
    let shown = git(&root, &["show", "refs/agentfs/volume:row.json"]);
    assert!(
        shown.contains("\"value\":{\"Released\":\"Keep\"}"),
        "{shown}"
    );
    drop(volume);
    // A new run stages a released volume again.
    let mut volume = volume_with(&root, Events::default());
    assert_eq!(volume.stage(&at, &root_cap()), Ok(VolumeState::Staged));
}

/// A volume of `root`, staged, with a fork whose save queued one landing in
/// the root: the volume, its events, its recording and the fork.
#[cfg(feature = "failpoints")]
fn staged_with_a_landing(
    root: &Path,
) -> (
    VolumeService<TreeStateArea, NoClients, Events>,
    Events,
    Arc<Recording>,
) {
    use agentfs_contracts::TreeId;
    use agentfs_contracts::ports::ForkStore;
    use agentfs_contracts::trees::{ForkSettings, Landing};

    let at = PodContext::default();
    let events = Events::default();
    let mut volume = volume_with(root, events.clone());
    assert_eq!(volume.stage(&at, &root_cap()), Ok(VolumeState::Staged));
    let recording = volume.area().recording().unwrap();
    let mut store = TreeStore::new(Arc::clone(&recording));
    let fork = ForkStore::create(
        &mut store,
        TreeId::Root,
        None,
        ForkSettings {
            landing: Landing::Automatic,
        },
        &LauncherId::parse("cli").unwrap(),
        &at,
    )
    .unwrap()
    .value
    .fork;
    {
        let mut actor = recording.actor().unwrap();
        let h = actor
            .write_open(fork.into(), "f", &trees::writer("w"), Some(ATTRS))
            .unwrap();
        actor.write(h, 0, b"landing\n", false).unwrap();
        actor.close(h).unwrap();
    }
    (volume, events, recording)
}

/// The owner, 2026-12-01: "Don't wait indefinitely". A take that fails does
/// not hold the drain: the stop releases with the entry still queued, the
/// next start decides it again, and with the failure gone it lands.
#[cfg(feature = "failpoints")]
#[test]
fn a_failing_take_does_not_hold_the_drain() {
    use agentfs_contracts::TreeId;
    use agentfs_engine::tree_actor::Progress;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("state");
    let at = PodContext::default();
    volume(&root).ensure(spec("t"), &at, &root_cap()).unwrap();
    let failing = agentfs_failpoints::configure("tree.take_decide=error@*").unwrap();
    let (mut volume, events, recording) = staged_with_a_landing(&root);
    recording.settle().unwrap();
    assert_eq!(recording.progress().unwrap(), Progress::Failed);
    assert_eq!(recording.actor().unwrap().queued(), [TreeId::Root]);
    assert_eq!(
        volume.release_verdict(),
        ReleaseVerdict::Wait(vec![Blocker::Staged])
    );
    // The stop's drain judges at once, and does not wait for the root.
    assert_eq!(
        volume.unstage(&root_cap()),
        Ok(VolumeState::Released(Disposition::Keep))
    );
    assert_eq!(
        events.0.borrow().last(),
        Some(&Event::Volume(VolumeEvent::VolumeReleased(
            Disposition::Keep
        )))
    );
    drop(recording);
    drop(volume);
    drop(failing);

    // The next start: the entry is still queued, and lands.
    let mut volume = volume_with(&root, Events::default());
    assert_eq!(volume.stage(&at, &root_cap()), Ok(VolumeState::Staged));
    let recording = volume.area().recording().unwrap();
    assert_eq!(recording.actor().unwrap().queued(), [TreeId::Root]);
    recording.settle().unwrap();
    assert_eq!(recording.progress().unwrap(), Progress::Landed);
    // The landing's sync back into the fork, then nothing.
    loop {
        recording.settle().unwrap();
        match recording.progress().unwrap() {
            Progress::Landed => {}
            Progress::Empty => break,
            other => panic!("every entry is built and nothing is open: {other:?}"),
        }
    }
    assert_eq!(
        fs::read(trees::checkout(&root, "root", "f")).unwrap(),
        b"landing\n"
    );
    assert_eq!(
        volume.unstage(&root_cap()),
        Ok(VolumeState::Released(Disposition::Keep))
    );
}

/// A failed builder fails the take waiting on it, so it does not hold the
/// drain either: the stop releases with the landing queued while recording
/// goes on; the next start builds it, and it lands.
#[cfg(feature = "failpoints")]
#[test]
fn a_failed_builder_does_not_hold_the_drain() {
    use agentfs_contracts::TreeId;
    use agentfs_engine::tree_actor::Progress;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("state");
    let at = PodContext::default();
    volume(&root).ensure(spec("t"), &at, &root_cap()).unwrap();
    let held = agentfs_failpoints::configure("tree.build_before_batch=error@*").unwrap();
    let (mut volume, events, recording) = staged_with_a_landing(&root);
    assert_eq!(recording.progress().unwrap(), Progress::Failed);
    // Recording goes on while the builder fails.
    {
        let mut actor = recording.actor().unwrap();
        let h = actor
            .write_open(TreeId::Root, "during", &trees::writer("w"), Some(ATTRS))
            .unwrap();
        actor.write(h, 0, b"saved\n", false).unwrap();
        actor.close(h).unwrap();
    }
    // The root's save queues its sync in the fork: a take that fails too.
    assert_eq!(recording.progress().unwrap(), Progress::Failed);
    assert_eq!(
        recording.actor().unwrap().take_failures().counts().failing,
        2
    );
    assert_eq!(
        volume.unstage(&root_cap()),
        Ok(VolumeState::Released(Disposition::Keep))
    );
    assert_eq!(
        events.0.borrow().last(),
        Some(&Event::Volume(VolumeEvent::VolumeReleased(
            Disposition::Keep
        )))
    );
    assert_eq!(recording.actor().unwrap().queued().len(), 2);
    drop(recording);
    drop(volume);
    drop(held);

    let mut volume = volume_with(&root, Events::default());
    assert_eq!(volume.stage(&at, &root_cap()), Ok(VolumeState::Staged));
    let recording = volume.area().recording().unwrap();
    loop {
        recording.settle().unwrap();
        match recording.progress().unwrap() {
            Progress::Landed => {}
            Progress::Empty => break,
            other => panic!("every entry is built and nothing is open: {other:?}"),
        }
    }
    recording.settle().unwrap();
    assert_eq!(
        fs::read(trees::checkout(&root, "root", "during")).unwrap(),
        b"saved\n"
    );
    assert_eq!(
        fs::read(trees::checkout(&root, "root", "f")).unwrap(),
        b"landing\n"
    );
}

/// A remote-backed volume's cache facts (docs/remotes.md, "Homes"): the
/// pod its last `VolumeStaged` was for, from the journal before it is
/// built, and that step's commit once built; a later stop clears both.
#[test]
fn a_caches_facts_name_the_pod_it_was_staged_for() {
    use agentfs_contracts::name::Label;
    use agentfs_contracts::volume::Cache as _;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("state");
    let service = PodContext::default();
    let pod = PodContext {
        pod_uid: Some(Label::parse("uid-1").unwrap()),
        ..PodContext::default()
    };
    volume(&root)
        .ensure(spec("t"), &service, &root_cap())
        .unwrap();
    let mut volume = volume(&root);
    assert_eq!(
        volume.stage_for(&service, &pod, &root_cap()),
        Ok(VolumeState::Staged)
    );
    let facts = volume.area().facts().unwrap();
    assert_eq!(facts.state, VolumeState::Staged);
    assert_eq!(facts.staged_for, pod.pod_uid);
    volume.area().recording().unwrap().settle().unwrap();
    let tip = git(&root, &["rev-parse", "refs/agentfs/volume"]);
    assert_eq!(
        volume
            .area()
            .facts()
            .unwrap()
            .staged_at
            .map(|c| c.to_string()),
        Some(tip.trim().to_owned()),
        "the built VolumeStaged"
    );
    volume.unstage(&root_cap()).unwrap();
    let facts = volume.area().facts().unwrap();
    assert_eq!((facts.staged_for, facts.staged_at), (None, None));
}

/// The cache facts read only a `VolumeStaged`, and only its own pod's: a
/// built `VolumeStaged` of an earlier pod is never the staged commit of a
/// later one, and a later step of another kind (a drain held by a queued
/// landing, which carries the pod too) names no pod staged for.
#[test]
fn a_caches_facts_read_only_the_last_stage_of_its_pod() {
    use agentfs_contracts::TreeId;
    use agentfs_contracts::name::Label;
    use agentfs_contracts::ports::ForkStore;
    use agentfs_contracts::trees::{ForkSettings, Landing};
    use agentfs_contracts::volume::Cache as _;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("state");
    let service = PodContext::default();
    let pod = |uid: &str| PodContext {
        pod_uid: Some(Label::parse(uid).unwrap()),
        ..PodContext::default()
    };
    volume(&root)
        .ensure(spec("t"), &service, &root_cap())
        .unwrap();
    let mut volume = volume(&root);
    assert_eq!(
        volume.stage_for(&service, &pod("uid-2"), &root_cap()),
        Ok(VolumeState::Staged)
    );
    let recording = volume.area().recording().unwrap();
    recording.settle().unwrap();
    let staged_2 = git(&root, &["rev-parse", "refs/agentfs/volume"])
        .trim()
        .to_owned();
    // A new pod's start on the same cache: its stage, not built yet, is
    // not the earlier pod's built one.
    assert_eq!(
        volume.stage_anew(&service, &pod("uid-1"), &root_cap()),
        Ok(VolumeState::Staged)
    );
    let facts = volume.area().facts().unwrap();
    assert_eq!(facts.staged_for, pod("uid-1").pod_uid);
    assert_ne!(
        facts.staged_at.map(|c| c.to_string()),
        Some(staged_2),
        "another pod's built stage"
    );
    // A landing queued holds the drain: its step is the row's last, and
    // carries the pod, but is no stage.
    let mut store = TreeStore::new(Arc::clone(&recording));
    let fork = ForkStore::create(
        &mut store,
        TreeId::Root,
        None,
        ForkSettings {
            landing: Landing::Automatic,
        },
        &LauncherId::parse("cli").unwrap(),
        &service,
    )
    .unwrap()
    .value
    .fork;
    {
        let mut actor = recording.actor().unwrap();
        let h = actor
            .write_open(fork.into(), "f", &trees::writer("w"), Some(ATTRS))
            .unwrap();
        actor.write(h, 0, b"landing\n", false).unwrap();
        actor.close(h).unwrap();
    }
    let state = volume.unstage(&root_cap()).unwrap();
    assert!(matches!(state, VolumeState::Draining(_)), "{state:?}");
    let facts = volume.area().facts().unwrap();
    assert_eq!(facts.staged_for, None, "{facts:?}");
    assert_eq!(facts.staged_at, None, "{facts:?}");
}
