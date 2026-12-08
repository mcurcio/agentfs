//! `HomeRemote` against bare repositories on local paths, through the real
//! `git` program: the create and its adoption with its line, the refusal of
//! a home without atomic pushes, a stale lease on any ref landing nothing,
//! a take or a line push at a stale lease landing nothing, the release
//! moving the holder with the line, a claim that stops before anything is
//! sent, a hook refusing every ref, and the line fetched with its whole
//! history, carrying only what it names.

use std::path::{Path, PathBuf};
use std::process::Command;

use agentfs_contracts::name::{RemoteName, VolumeName};
use agentfs_contracts::replication::{BuiltPoint, CredentialFiles, RowRef};
use agentfs_contracts::tree::{ForkId, TreeId};
use agentfs_contracts::volume::VOLUME_ID_TRAILER;
use git2::Signature;

use super::*;

const VOLUME: u128 = 7;

impl HomeRemote {
    /// One atomic push of `pushes`, each leased at its `listed` value.
    fn atomic_push(
        &self,
        pushes: &[RefPush],
        listed: &BTreeMap<String, Oid>,
    ) -> Result<Pushed, RemoteError> {
        self.atomic(&Self::leased(pushes, listed))
    }
}

fn volume_id() -> VolumeId {
    VolumeId(uuid::Uuid::from_u128(VOLUME))
}

fn prefix() -> Prefix {
    Prefix::of(&VolumeName::parse("vol").unwrap())
}

fn spec(url: &str) -> RemoteSpec {
    RemoteSpec {
        name: RemoteName::parse("home").unwrap(),
        push_url: url.to_owned(),
        published: None,
        files: CredentialFiles::default(),
        proxy: None,
    }
}

/// A commit on `parent` in `repo`, with `message`.
fn commit(repo: &Repository, parent: Option<Oid>, message: &str) -> Oid {
    let sig = Signature::new("t", "t@example.invalid", &git2::Time::new(0, 0)).unwrap();
    let tree = repo
        .find_tree(repo.treebuilder(None).unwrap().write().unwrap())
        .unwrap();
    let parents: Vec<git2::Commit<'_>> = parent
        .iter()
        .map(|p| repo.find_commit(*p).unwrap())
        .collect();
    let parents: Vec<&git2::Commit<'_>> = parents.iter().collect();
    repo.commit(None, &sig, &sig, message, &tree, &parents)
        .unwrap()
}

/// A save's message: its event, and the volume's id.
fn save(subject: &str, event: u64) -> String {
    format!(
        "{subject}\n\nAgentfs-Event: {event}\n{VOLUME_ID_TRAILER}: {}\n",
        uuid::Uuid::from_u128(VOLUME)
    )
}

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .arg("-C")
        .arg(dir)
        .args(args)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

struct Setup {
    dir: tempfile::TempDir,
    store: Repository,
    store_path: PathBuf,
    home_path: PathBuf,
}

impl Setup {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("history.git");
        let home_path = dir.path().join("home.git");
        let store = Repository::init_bare(&store_path).unwrap();
        std::fs::create_dir_all(&home_path).unwrap();
        git(&home_path, &["init", "--quiet", "--bare"]);
        Self {
            dir,
            store,
            store_path,
            home_path,
        }
    }

    fn home(&self) -> HomeRemote {
        HomeRemote::bind(
            Some(&self.store_path),
            &self.dir.path().join("scratch"),
            &spec(self.home_path.to_str().unwrap()),
            prefix(),
        )
        .unwrap()
    }

    fn remote(&self) -> Repository {
        Repository::open_bare(&self.home_path).unwrap()
    }

    fn on_home(&self, name: &RemoteRef) -> Option<Oid> {
        self.remote().refname_to_id(name.as_str()).ok()
    }

    /// The volume made: a root save and a volume row, created on the home.
    fn created(&self) -> (Oid, Oid) {
        let root = commit(&self.store, None, &save("root", 1));
        let row = commit(&self.store, None, &save("row", 2));
        let carried = Carried {
            at: BuiltPoint(2),
            root: commit_id(root),
            collisions: vec![],
            rows: vec![(RowRef::Volume, commit_id(row))],
            verify: None,
            evidence: None,
        };
        assert_eq!(
            self.home().create(&carried, volume_id()).unwrap(),
            Created::New(volume_id())
        );
        (root, row)
    }
}

fn root_ref() -> RemoteRef {
    prefix().carried(CarriedRef::Root)
}

fn row_ref() -> RemoteRef {
    prefix().carried(CarriedRef::Row(RowRef::Volume))
}

fn ff(name: RemoteRef, new: Oid) -> RefPush {
    RefPush {
        name,
        new: commit_id(new),
        rule: Rule::FastForward,
    }
}

#[test]
fn create_makes_every_ref_then_a_retry_adopts() {
    let setup = Setup::new();
    let (root, row) = setup.created();
    assert_eq!(setup.on_home(&root_ref()), Some(root));
    assert_eq!(setup.on_home(&row_ref()), Some(row));
    // A retried create, from another node's cache with other commits, sends
    // nothing and adopts the volume the root names: the same id.
    let other = Setup::new();
    let foreign = commit(&other.store, None, "another cache");
    let mut home = HomeRemote::bind(
        Some(&other.store_path),
        &other.dir.path().join("scratch"),
        &spec(setup.home_path.to_str().unwrap()),
        prefix(),
    )
    .unwrap();
    let carried = Carried {
        at: BuiltPoint(1),
        root: commit_id(foreign),
        collisions: vec![],
        rows: vec![],
        verify: None,
        evidence: None,
    };
    assert_eq!(
        home.create(&carried, volume_id()).unwrap(),
        Created::Adopted(volume_id())
    );
    assert_eq!(setup.on_home(&root_ref()), Some(root));
}

/// A create that finds the prefix made by another volume (another id)
/// refuses, sends nothing and adopts nothing.
#[test]
fn create_refuses_a_prefix_another_volume_made() {
    let setup = Setup::new();
    let (root, _) = setup.created();
    let other = VolumeId(uuid::Uuid::from_u128(9));
    let carried = Carried {
        at: BuiltPoint(1),
        root: commit_id(root),
        collisions: vec![],
        rows: vec![],
        verify: None,
        evidence: None,
    };
    assert_eq!(
        setup.home().create(&carried, other),
        Err(CreateError::OtherVolume { found: volume_id() })
    );
    assert_eq!(setup.on_home(&root_ref()), Some(root));
}

#[test]
fn create_refuses_a_prefix_no_volume_wrote() {
    let setup = Setup::new();
    let remote = setup.remote();
    let unmarked = commit(&remote, None, "no trailer");
    remote
        .reference(root_ref().as_str(), unmarked, false, "t")
        .unwrap();
    let root = commit(&setup.store, None, &save("root", 1));
    let carried = Carried {
        at: BuiltPoint(1),
        root: commit_id(root),
        collisions: vec![],
        rows: vec![],
        verify: None,
        evidence: None,
    };
    assert_eq!(
        setup.home().create(&carried, volume_id()),
        Err(CreateError::Unmarked)
    );
}

#[test]
fn create_refuses_a_home_without_atomic_pushes() {
    let setup = Setup::new();
    git(
        &setup.home_path,
        &["config", "receive.advertiseAtomic", "false"],
    );
    let root = commit(&setup.store, None, &save("root", 1));
    let carried = Carried {
        at: BuiltPoint(1),
        root: commit_id(root),
        collisions: vec![],
        rows: vec![],
        verify: None,
        evidence: None,
    };
    assert_eq!(
        setup.home().create(&carried, volume_id()),
        Err(CreateError::NoAtomic)
    );
    assert_eq!(setup.on_home(&root_ref()), None);
}

/// A retried create that finds the prefix adopts it only while the home
/// still advertises `atomic`: one that stopped is `NoAtomic`, the prefix
/// untouched and no probe ref written.
#[test]
fn an_adopting_create_refuses_a_home_without_atomic_pushes() {
    let setup = Setup::new();
    let (root, _) = setup.created();
    let carried = Carried {
        at: BuiltPoint(1),
        root: commit_id(root),
        collisions: vec![],
        rows: vec![],
        verify: None,
        evidence: None,
    };
    assert_eq!(
        setup.home().create(&carried, volume_id()),
        Ok(Created::Adopted(volume_id()))
    );
    git(
        &setup.home_path,
        &["config", "receive.advertiseAtomic", "false"],
    );
    assert_eq!(
        setup.home().create(&carried, volume_id()),
        Err(CreateError::NoAtomic)
    );
    assert_eq!(setup.on_home(&root_ref()), Some(root));
    let names: Vec<String> = setup
        .remote()
        .references()
        .unwrap()
        .map(|r| r.unwrap().name().unwrap().to_owned())
        .collect();
    assert!(
        names.iter().all(|n| !n.ends_with("atomic-probe")),
        "a dry run writes nothing: {names:?}"
    );
}

#[test]
fn a_push_moves_every_ref_at_once() {
    let setup = Setup::new();
    let (root, row) = setup.created();
    let root2 = commit(&setup.store, Some(root), &save("root 2", 3));
    let row2 = commit(&setup.store, Some(row), &save("row 2", 4));
    let sent = setup
        .home()
        .push(&[ff(root_ref(), root2), ff(row_ref(), row2)])
        .unwrap();
    assert_eq!(
        sent,
        PushReport::Sent(vec![
            (
                root_ref(),
                Applied::FastForwarded {
                    from: commit_id(root)
                }
            ),
            (
                row_ref(),
                Applied::FastForwarded {
                    from: commit_id(row)
                }
            ),
        ])
    );
    assert_eq!(setup.on_home(&root_ref()), Some(root2));
    assert_eq!(setup.on_home(&row_ref()), Some(row2));
}

/// A zombie's push: its leases were listed before another holder moved one
/// ref, whichever it is. The home lands nothing, not even the refs whose
/// leases still hold.
#[test]
fn a_stale_lease_on_any_ref_lands_nothing() {
    for moved in [root_ref(), row_ref()] {
        let setup = Setup::new();
        let (root, row) = setup.created();
        let home = setup.home();
        let listed = home.listed().unwrap();
        // Another holder moves `moved` on, from its own cache.
        let remote = setup.remote();
        let base = remote.refname_to_id(moved.as_str()).unwrap();
        let theirs = commit(&remote, Some(base), &save("theirs", 10));
        remote.reference(moved.as_str(), theirs, true, "t").unwrap();
        let root2 = commit(&setup.store, Some(root), &save("root 2", 3));
        let row2 = commit(&setup.store, Some(row), &save("row 2", 4));
        let pushed = home
            .atomic_push(&[ff(root_ref(), root2), ff(row_ref(), row2)], &listed)
            .unwrap();
        assert!(matches!(pushed, Pushed::Moved), "{moved:?}");
        let (want_root, want_row) = if moved == root_ref() {
            (theirs, row)
        } else {
            (root, theirs)
        };
        assert_eq!(setup.on_home(&root_ref()), Some(want_root), "{moved:?}");
        assert_eq!(setup.on_home(&row_ref()), Some(want_row), "{moved:?}");
    }
}

#[test]
fn a_claim_that_does_not_hold_stops_before_anything_is_sent() {
    let setup = Setup::new();
    let (root, row) = setup.created();
    let remote = setup.remote();
    let theirs = commit(&remote, Some(row), &save("theirs", 10));
    remote
        .reference(row_ref().as_str(), theirs, true, "t")
        .unwrap();
    let root2 = commit(&setup.store, Some(root), &save("root 2", 3));
    let row2 = commit(&setup.store, Some(row), &save("row 2", 4));
    let report = setup
        .home()
        .push(&[ff(root_ref(), root2), ff(row_ref(), row2)])
        .unwrap();
    assert_eq!(
        report,
        PushReport::Stopped(vec![(row_ref(), commit_id(theirs))])
    );
    assert_eq!(setup.on_home(&root_ref()), Some(root));
}

#[test]
fn a_hook_refusal_refuses_every_ref() {
    let setup = Setup::new();
    let (root, row) = setup.created();
    let hook = setup.home_path.join("hooks").join("pre-receive");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let root2 = commit(&setup.store, Some(root), &save("root 2", 3));
    let row2 = commit(&setup.store, Some(row), &save("row 2", 4));
    let PushReport::Sent(sent) = setup
        .home()
        .push(&[ff(root_ref(), root2), ff(row_ref(), row2)])
        .unwrap()
    else {
        panic!("not sent");
    };
    assert_eq!(sent.len(), 2);
    assert!(
        sent.iter().all(|(_, a)| matches!(a, Applied::Refused(_))),
        "{sent:?}"
    );
    assert_eq!(setup.on_home(&root_ref()), Some(root));
}

/// A record of the volume's holder: `pod` in `state`.
fn record(pod: &str, state: HolderState) -> HolderRecord {
    HolderRecord {
        volume: volume_id(),
        pod: Label::parse(pod).unwrap(),
        state,
        from: None,
        node: Some(Label::parse("node-a").unwrap()),
    }
}

/// The home as a start binds it: no store, its own scratch.
/// The line taken for `pod` on a home with no holder: the holder's value.
fn taken(home: &mut HomeRemote, pod: &str) -> CommitId {
    match home.take(None, &record(pod, HolderState::Held)).unwrap() {
        Taken::Taken(value) => value,
        lost => panic!("the take lost: {lost:?}"),
    }
}

fn bare(setup: &Setup, scratch: &str) -> HomeRemote {
    HomeRemote::bind(
        None,
        &setup.dir.path().join(scratch),
        &spec(setup.home_path.to_str().unwrap()),
        prefix(),
    )
    .unwrap()
}

/// The create writes the line beside the refs it names, and no holder.
#[test]
fn a_create_writes_the_line_and_no_holder() {
    let setup = Setup::new();
    let mut start = bare(&setup, "start");
    assert_eq!(start.read().unwrap(), HomeSeen::NoPrefix);
    let (root, row) = setup.created();
    let HomeSeen::Seen(state) = start.read().unwrap() else {
        panic!("no line");
    };
    assert_eq!(state.owner, TipOwner::Volume(volume_id()));
    assert_eq!(state.holder, None);
    assert_eq!(Some(oid(state.line)), setup.on_home(&prefix().line()));
    let line = start.fetch_line().unwrap();
    assert_eq!(line.value, state.line);
    assert_eq!(line.root, commit_id(root));
    assert_eq!(line.tip(&row_ref()), Some(commit_id(row)));
}

/// A take leased at a holder value someone else moved lands nothing; the
/// record the home keeps is read back whole.
#[test]
fn a_take_with_a_stale_lease_lands_nothing() {
    let setup = Setup::new();
    setup.created();
    let mut a = bare(&setup, "a");
    let mut b = bare(&setup, "b");
    let Taken::Taken(first) = a.take(None, &record("pod-a", HolderState::Held)).unwrap() else {
        panic!("the first take lost");
    };
    // `b` read the home before `a` took it: its lease is absent.
    assert_eq!(
        b.take(None, &record("pod-b", HolderState::Held)).unwrap(),
        Taken::LeaseLost
    );
    let HomeSeen::Seen(state) = b.read().unwrap() else {
        panic!("no line");
    };
    let holder = state.holder.unwrap();
    assert_eq!(holder.value, first);
    assert_eq!(holder.record, record("pod-a", HolderState::Held));
    // Leased at what it read, `b` takes it, its record naming the one before.
    let mut taking = record("pod-b", HolderState::Held);
    taking.from = Some((Label::parse("pod-a").unwrap(), HolderState::Held));
    let Taken::Taken(second) = b.take(Some(first), &taking).unwrap() else {
        panic!("a take at the read value lost");
    };
    assert_eq!(
        a.take(Some(first), &record("pod-a", HolderState::Held))
            .unwrap(),
        Taken::LeaseLost
    );
    let HomeSeen::Seen(state) = a.read().unwrap() else {
        panic!("no line");
    };
    let holder = state.holder.unwrap();
    assert_eq!(holder.value, second);
    assert_eq!(holder.record, taking);
}

/// The line is fetched by name with its whole history, and its trailers
/// alone say what is carried: a save, and a ref moved without the line,
/// are not.
#[test]
fn fetch_line_brings_full_history_and_only_what_the_line_names() {
    let setup = Setup::new();
    let (root, row) = setup.created();
    let mut home = setup.home();
    let held = taken(&mut home, "pod-a");
    let snapshot = home.fetch_line().unwrap();
    let root2 = commit(
        &setup.store,
        Some(root),
        &format!("{}Agentfs-Open: 12\n", save("root 2", 13)),
    );
    let fork = commit(&setup.store, None, &save("fork 3", 20));
    let clients = commit(&setup.store, None, &save("clients", 15));
    let fork_ref = prefix().carried(CarriedRef::Row(RowRef::Trees(ForkId(3))));
    let clients_ref = prefix().carried(CarriedRef::Row(RowRef::Clients(TreeId::Root)));
    let landed = home
        .push_line(
            &[
                ff(root_ref(), root2),
                ff(fork_ref.clone(), fork),
                ff(clients_ref.clone(), clients),
            ],
            &snapshot,
            held,
            None,
        )
        .unwrap();
    let LinePushed::Landed(value) = landed else {
        panic!("{landed:?}");
    };
    // A fenced save, and the root moved on the home without the line.
    let remote = setup.remote();
    let fenced = prefix().fenced(&Label::parse("pod-z").unwrap(), CarriedRef::Root);
    remote.reference(fenced.as_str(), root, false, "t").unwrap();
    let torn = commit(&remote, Some(root2), &save("torn", 30));
    remote
        .reference(root_ref().as_str(), torn, true, "t")
        .unwrap();

    let mut start = bare(&setup, "start");
    let line = start.fetch_line().unwrap();
    assert_eq!(line.value, value);
    assert_eq!(line.root, commit_id(root2));
    assert_eq!(line.owner, TipOwner::Volume(volume_id()));
    assert_eq!(line.tip(&row_ref()), Some(commit_id(row)));
    assert_eq!(
        line.floors,
        Floors {
            events: 20,
            opens: 12,
            forks: 3,
            clients: 15
        }
    );
    let mut names: Vec<&str> = line.carried.iter().map(|(r, _)| r.as_str()).collect();
    names.sort_unstable();
    let mut want = [root_ref(), row_ref(), fork_ref, clients_ref];
    want.sort();
    assert_eq!(
        names,
        want.iter().map(RemoteRef::as_str).collect::<Vec<_>>()
    );
    // Full history: the root's parent is there, and nothing is shallow.
    let fetched = Repository::open_bare(start.work()).unwrap();
    assert!(!fetched.is_shallow());
    assert!(fetched.find_commit(root).is_ok());
    assert!(start.holds(commit_id(root2), commit_id(root)).unwrap());
    assert!(!start.holds(commit_id(root), commit_id(root2)).unwrap());
}

/// A line push leased at a snapshot another writer moved past lands
/// nothing: not the line, not the refs it carries.
#[test]
fn a_line_push_at_a_stale_snapshot_lands_nothing() {
    let setup = Setup::new();
    let (root, row) = setup.created();
    let mut ours = setup.home();
    let held = taken(&mut ours, "pod-a");
    let stale = ours.fetch_line().unwrap();
    // Another writer, with its own copy of the store's objects.
    let mut theirs = HomeRemote::bind(
        Some(&setup.store_path),
        &setup.dir.path().join("theirs"),
        &spec(setup.home_path.to_str().unwrap()),
        prefix(),
    )
    .unwrap();
    // A writer reads the holder it leases (`Home::read`) before it pushes.
    assert!(matches!(theirs.read().unwrap(), HomeSeen::Seen(_)));
    let at = theirs.fetch_line().unwrap();
    let row2 = commit(&setup.store, Some(row), &save("their row", 9));
    let moved = theirs
        .push_line(&[ff(row_ref(), row2)], &at, held, None)
        .unwrap();
    assert!(matches!(moved, LinePushed::Landed(_)), "{moved:?}");
    let line_now = setup.on_home(&prefix().line());

    let root2 = commit(&setup.store, Some(root), &save("root 2", 3));
    assert_eq!(
        ours.push_line(&[ff(root_ref(), root2)], &stale, held, None)
            .unwrap(),
        LinePushed::LeaseLost
    );
    assert_eq!(setup.on_home(&root_ref()), Some(root));
    assert_eq!(setup.on_home(&prefix().line()), line_now);
}

/// A holder's line push is leased at the `holder` it read: once another
/// pod took the line, the old holder's push lands nothing, even at the
/// line it fetched, so no ref lands on the line behind the new holder's
/// back.
#[test]
fn a_line_push_after_another_take_lands_nothing() {
    let setup = Setup::new();
    let (root, row) = setup.created();
    let mut old = setup.home();
    let held = taken(&mut old, "pod-a");
    let snapshot = old.fetch_line().unwrap();
    let taken_by_b = bare(&setup, "b")
        .take(Some(held), &record("pod-b", HolderState::Held))
        .unwrap();
    assert!(matches!(taken_by_b, Taken::Taken(_)), "{taken_by_b:?}");
    let line_then = setup.on_home(&prefix().line());
    let clients = commit(&setup.store, None, &save("clients", 15));
    let clients_ref = prefix().carried(CarriedRef::Row(RowRef::Clients(TreeId::Root)));
    let row2 = commit(&setup.store, Some(row), &save("row 2", 16));
    assert_eq!(
        old.push_line(
            &[ff(clients_ref.clone(), clients), ff(row_ref(), row2)],
            &snapshot,
            held,
            None
        )
        .unwrap(),
        LinePushed::LeaseLost
    );
    assert_eq!(setup.on_home(&prefix().line()), line_then);
    assert_eq!(setup.on_home(&clients_ref), None);
    assert_eq!(setup.on_home(&row_ref()), Some(row));
    assert_eq!(setup.on_home(&root_ref()), Some(root));
}

/// The stop's release moves the holder with the line, both leased, in one
/// push.
#[test]
fn a_release_moves_the_holder_with_the_line() {
    let setup = Setup::new();
    let (root, _) = setup.created();
    let mut home = setup.home();
    let Taken::Taken(held) = home
        .take(None, &record("pod-a", HolderState::Held))
        .unwrap()
    else {
        panic!("the take lost");
    };
    let snapshot = home.fetch_line().unwrap();
    let root2 = commit(&setup.store, Some(root), &save("root 2", 3));
    let released = record("pod-a", HolderState::Released);
    let landed = home
        .push_line(&[ff(root_ref(), root2)], &snapshot, held, Some(&released))
        .unwrap();
    assert!(matches!(landed, LinePushed::Landed(_)), "{landed:?}");
    assert_eq!(setup.on_home(&root_ref()), Some(root2));
    let HomeSeen::Seen(state) = bare(&setup, "reader").read().unwrap() else {
        panic!("no line");
    };
    assert_eq!(state.holder.unwrap().record, released);
    // Another pod takes the line; a release leased at the value before it
    // lands nothing.
    let HomeSeen::Seen(state) = home.read().unwrap() else {
        panic!("no line");
    };
    let mut other = bare(&setup, "other");
    let taken = other
        .take(
            Some(state.holder.unwrap().value),
            &record("pod-b", HolderState::Held),
        )
        .unwrap();
    assert!(matches!(taken, Taken::Taken(_)), "{taken:?}");
    let snapshot = home.fetch_line().unwrap();
    let root3 = commit(&setup.store, Some(root2), &save("root 3", 4));
    assert_eq!(
        home.push_line(&[ff(root_ref(), root3)], &snapshot, held, Some(&released))
            .unwrap(),
        LinePushed::LeaseLost
    );
    assert_eq!(setup.on_home(&root_ref()), Some(root2));
}

/// Option A's lease, where a plain fast-forward would land: another holder
/// moved a ref to an ancestor of our new value, backward along its history
/// or forward along ours, or created a ref listed as absent. `git` would
/// fast-forward each without the lease; with it, nothing lands and every
/// ref is as the other holder left it.
#[test]
fn a_stale_lease_refuses_what_a_fast_forward_would_accept() {
    let fork_ref = || prefix().carried(CarriedRef::Row(RowRef::Trees(ForkId(1))));
    for case in ["rewound", "forward along ours", "created"] {
        let setup = Setup::new();
        let (root, row) = setup.created();
        // Commits are made at a fixed time on an empty tree, so the same
        // parent and message give the same commit in the store and the home.
        let root1 = commit(&setup.store, Some(root), &save("root 1", 3));
        let fork1 = commit(&setup.store, None, &save("fork 1", 4));
        if case == "rewound" {
            let sent = setup.home().push(&[ff(root_ref(), root1)]).unwrap();
            assert!(matches!(sent, PushReport::Sent(_)), "{case}");
        }
        let home = setup.home();
        let listed = home.listed().unwrap();
        let remote = setup.remote();
        match case {
            "rewound" => {
                remote
                    .reference(root_ref().as_str(), root, true, "t")
                    .unwrap();
            }
            "forward along ours" => {
                let on = commit(&remote, Some(root), &save("root 1", 3));
                assert_eq!(on, root1);
                remote
                    .reference(root_ref().as_str(), on, true, "t")
                    .unwrap();
            }
            _ => {
                let on = commit(&remote, None, &save("fork 1", 4));
                assert_eq!(on, fork1);
                remote
                    .reference(fork_ref().as_str(), on, false, "t")
                    .unwrap();
            }
        }
        let before: Vec<Option<Oid>> = [root_ref(), row_ref(), fork_ref()]
            .iter()
            .map(|r| setup.on_home(r))
            .collect();
        let root2 = commit(&setup.store, Some(root1), &save("root 2", 5));
        let row2 = commit(&setup.store, Some(row), &save("row 2", 6));
        let fork2 = commit(&setup.store, Some(fork1), &save("fork 2", 7));
        let pushed = home
            .atomic_push(
                &[
                    ff(root_ref(), root2),
                    ff(row_ref(), row2),
                    ff(fork_ref(), fork2),
                ],
                &listed,
            )
            .unwrap();
        assert!(matches!(pushed, Pushed::Moved), "{case}");
        let after: Vec<Option<Oid>> = [root_ref(), row_ref(), fork_ref()]
            .iter()
            .map(|r| setup.on_home(r))
            .collect();
        assert_eq!(after, before, "{case}: nothing landed");
    }
}

/// A home whose remote publishes the root as a branch: the branch is listed
/// with the prefix, so its lease carries the value the home holds and every
/// later push lands, not only the first.
#[test]
fn a_published_branch_is_leased_at_its_listed_value() {
    use agentfs_contracts::name::PublishedName;
    let setup = Setup::new();
    let (root, _) = setup.created();
    let branch = RemoteRef::published(&PublishedName::parse("main").unwrap());
    let mut published = spec(setup.home_path.to_str().unwrap());
    published.published = Some(PublishedName::parse("main").unwrap());
    let mut home = HomeRemote::bind(
        Some(&setup.store_path),
        &setup.dir.path().join("scratch"),
        &published,
        prefix(),
    )
    .unwrap();
    let mut parent = root;
    for n in 0..3u64 {
        let next = commit(&setup.store, Some(parent), &save("root", 10 + n));
        let report = home
            .push(&[ff(root_ref(), next), ff(branch.clone(), next)])
            .unwrap();
        assert!(
            matches!(report, PushReport::Sent(_)),
            "push {n}: {report:?}"
        );
        assert_eq!(setup.on_home(&root_ref()), Some(next), "push {n}");
        assert_eq!(setup.on_home(&branch), Some(next), "push {n}");
        parent = next;
    }
    // The branch is not under the prefix: it is not one of the volume's refs.
    assert!(home.list().unwrap().iter().all(|(r, _)| *r != branch));
}

/// A home's `agentfsCAInfo` reaches git as `http.<url>.sslCAInfo` in the
/// `GIT_CONFIG_*` variables, never on the command line, so git reads the
/// file at each connection and a rotated CA needs no restart. (An `http://`
/// URL, so the test binds without the `https` feature; the key is the same.)
#[test]
fn the_remotes_ca_reaches_git_in_env() {
    let url = "http://git.example.invalid/git/i/vol.git";
    let mut with_ca = spec(url);
    with_ca.files.ca_info = Some(PathBuf::from("/etc/ca/ca.crt"));
    let dir = tempfile::tempdir().unwrap();
    let home = HomeRemote::bind(None, dir.path(), &with_ca, prefix()).unwrap();
    let config = home.git_config().unwrap();
    assert!(
        config
            .iter()
            .any(|(k, v)| k == &format!("http.{url}.sslCAInfo") && v == "/etc/ca/ca.crt"),
        "{config:?}"
    );
    let without = HomeRemote::bind(None, dir.path(), &spec(url), prefix()).unwrap();
    assert!(
        !without
            .git_config()
            .unwrap()
            .iter()
            .any(|(k, _)| k.ends_with("sslCAInfo")),
        "no CA file, no sslCAInfo"
    );
}

/// An SSH home is refused at bind, whether its URL is `ssh://` or scp-like.
#[test]
fn an_ssh_home_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    for url in [
        "ssh://git@example.invalid/r.git",
        "git@example.invalid:r.git",
    ] {
        let mut ssh = spec(url);
        ssh.files.ssh_agent = Some(dir.path().join("agent.sock"));
        ssh.files.known_hosts = Some(dir.path().join("known_hosts"));
        let refused = HomeRemote::bind(None, dir.path(), &ssh, prefix());
        // Without the `ssh` feature every SSH remote is refused at its
        // check; with it, the check passes and the home refuses it.
        #[cfg(feature = "ssh")]
        let homes_refuse = matches!(
            refused,
            Err(HomeBindError::SshNotBuilt { ref remote }) if remote == "home"
        );
        #[cfg(not(feature = "ssh"))]
        let homes_refuse = matches!(refused, Err(HomeBindError::Bind(_)));
        assert!(homes_refuse, "{url}: {:?}", refused.err());
    }
}

/// A home that stopped advertising `atomic` after its create: the push is
/// an error, nothing is sent, so the attempt never counts as settled.
#[test]
fn a_push_to_a_home_that_lost_atomic_is_an_error_and_sends_nothing() {
    let setup = Setup::new();
    let (root, row) = setup.created();
    git(
        &setup.home_path,
        &["config", "receive.advertiseAtomic", "false"],
    );
    let root2 = commit(&setup.store, Some(root), &save("root 2", 3));
    let row2 = commit(&setup.store, Some(row), &save("row 2", 4));
    let pushed = setup
        .home()
        .push(&[ff(root_ref(), root2), ff(row_ref(), row2)]);
    assert!(
        matches!(
            pushed,
            Err(RemoteError::Failed {
                kind: PushFailureKind::Refused,
                ..
            })
        ),
        "{pushed:?}"
    );
    assert_eq!(setup.on_home(&root_ref()), Some(root));
    assert_eq!(setup.on_home(&row_ref()), Some(row));
}

/// One HTTP request read off `stream`: its head (request line and headers)
/// and its body, by `Content-Length`.
fn read_request(stream: &mut std::net::TcpStream) -> String {
    use std::io::Read as _;
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte).unwrap_or(0) == 0 {
            break;
        }
        buf.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&buf).into_owned();
    let length = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0);
    let mut body = vec![0u8; length];
    let _ = stream.read_exact(&mut body);
    head
}

/// A server on its own thread answering each connection with `answer`
/// (given the request's head); every request head is kept.
fn serve(
    answer: impl Fn(&str) -> Vec<u8> + Send + 'static,
) -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use std::io::Write as _;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let kept = std::sync::Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let head = read_request(&mut stream);
            kept.lock().unwrap().push(head.clone());
            let _ = stream.write_all(&answer(&head));
        }
    });
    (port, seen)
}

/// A redirecting home: the credential is never sent to the host the
/// redirect names, and the call fails.
#[test]
fn a_redirect_never_carries_the_credential_to_another_host() {
    let (other, seen_by_other) = serve(|head| {
        let body: &[u8] = if head.starts_with("GET") {
            b"001e# service=git-upload-pack\n0000000eversion 2\n000cls-refs\n000afetch\n0000"
        } else {
            b"0000"
        };
        let kind = if head.starts_with("GET") {
            "advertisement"
        } else {
            "result"
        };
        let mut out = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/x-git-upload-pack-{kind}\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        out.extend_from_slice(body);
        out
    });
    let (home, _) = serve(move |_| {
        format!(
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{other}/r.git/info/refs?service=git-upload-pack\r\n\
             Content-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .into_bytes()
    });
    let dir = tempfile::tempdir().unwrap();
    let credentials = dir.path().join("credentials");
    std::fs::write(&credentials, "username=u\npassword=secret\n").unwrap();
    let mut home_spec = spec(&format!("http://127.0.0.1:{home}/r.git"));
    home_spec.files.credentials = Some(credentials);
    let mut remote = HomeRemote::bind(None, &dir.path().join("scratch"), &home_spec, prefix())
        .unwrap()
        .with_bounds(Bounds {
            stall: Duration::from_secs(5),
            silence: Duration::from_secs(20),
        });
    let listed = remote.list();
    let leaked: Vec<String> = seen_by_other
        .lock()
        .unwrap()
        .iter()
        .filter(|head| head.to_ascii_lowercase().contains("authorization:"))
        .cloned()
        .collect();
    assert!(
        leaked.is_empty(),
        "the credential reached another host: {leaked:?}"
    );
    assert!(
        matches!(
            &listed,
            Err(RemoteError::Failed {
                kind: PushFailureKind::Redirected,
                message,
            }) if message.starts_with("the home redirected to another URL")
        ),
        "{listed:?}"
    );
}

/// A home that accepts and never answers: the call fails within its bounds
/// instead of hanging, and a later call is free to try again.
#[test]
fn a_stalled_home_fails_within_its_bounds() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming() {
            // Read nothing, answer nothing: hold each connection open.
            held.push(stream);
        }
    });
    let dir = tempfile::tempdir().unwrap();
    for bounds in [
        // The stall limit ends it.
        Bounds {
            stall: Duration::from_secs(1),
            silence: Duration::from_secs(60),
        },
        // Its silence kills it.
        Bounds {
            stall: Duration::from_secs(600),
            silence: Duration::from_secs(2),
        },
    ] {
        let mut remote = HomeRemote::bind(
            None,
            &dir.path().join("scratch"),
            &spec(&format!("http://127.0.0.1:{port}/r.git")),
            prefix(),
        )
        .unwrap()
        .with_bounds(bounds);
        let started = std::time::Instant::now();
        let listed = remote.list();
        assert!(
            matches!(
                listed,
                Err(RemoteError::Failed {
                    kind: PushFailureKind::Unreachable,
                    ..
                })
            ),
            "{bounds:?}: {listed:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "{bounds:?}: took {:?}",
            started.elapsed()
        );
    }
}

/// `git http-backend` serving the bare repositories under `root`, each
/// request on its own connection; a `POST`'s answer is sent `chunk` bytes
/// at a time, `pause` apart, as a slow link would carry it.
fn serve_slowly(root: PathBuf, chunk: usize, pause: Duration) -> u16 {
    use std::io::{Read as _, Write as _};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let root = root.clone();
            std::thread::spawn(move || {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    if stream.read(&mut byte).unwrap_or(0) == 0 {
                        return;
                    }
                    head.push(byte[0]);
                }
                let head = String::from_utf8_lossy(&head).into_owned();
                let mut lines = head.lines();
                let mut request = lines.next().unwrap_or_default().split(' ');
                let method = request.next().unwrap_or_default().to_owned();
                let target = request.next().unwrap_or_default().to_owned();
                let (path, query) = target.split_once('?').unwrap_or((&target, ""));
                let header = |name: &str| {
                    head.lines().find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case(name).then(|| v.trim().to_owned())
                    })
                };
                let length: usize = header("content-length")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                let mut body = vec![0u8; length];
                if stream.read_exact(&mut body).is_err() {
                    return;
                }
                let mut cmd = Command::new("git");
                cmd.arg("http-backend")
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env("GIT_PROJECT_ROOT", &root)
                    .env("GIT_HTTP_EXPORT_ALL", "1")
                    .env("PATH_INFO", path)
                    .env("QUERY_STRING", query)
                    .env("REQUEST_METHOD", &method)
                    .env("CONTENT_LENGTH", length.to_string())
                    .env("CONTENT_TYPE", header("content-type").unwrap_or_default())
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped());
                if let Some(protocol) = header("git-protocol") {
                    cmd.env("GIT_PROTOCOL", protocol);
                }
                if let Some(encoding) = header("content-encoding") {
                    cmd.env("HTTP_CONTENT_ENCODING", encoding);
                }
                let mut child = cmd.spawn().unwrap();
                let mut stdin = child.stdin.take().unwrap();
                std::thread::spawn(move || {
                    let _ = stdin.write_all(&body);
                });
                let out = child.wait_with_output().unwrap().stdout;
                let split = out
                    .windows(4)
                    .position(|w| w == b"\r\n\r\n")
                    .unwrap_or(out.len());
                let cgi = String::from_utf8_lossy(&out[..split]).into_owned();
                let answer = out.get(split + 4..).unwrap_or_default();
                let mut status = "200 OK".to_owned();
                let mut response = String::new();
                for line in cgi.lines() {
                    match line.strip_prefix("Status: ") {
                        Some(s) => status = s.to_owned(),
                        None => response.push_str(&format!("{line}\r\n")),
                    }
                }
                let start = format!("HTTP/1.1 {status}\r\n{response}Connection: close\r\n\r\n");
                if stream.write_all(start.as_bytes()).is_err() {
                    return;
                }
                if method == "POST" {
                    for piece in answer.chunks(chunk) {
                        if stream.write_all(piece).is_err() {
                            return;
                        }
                        std::thread::sleep(pause);
                    }
                } else {
                    let _ = stream.write_all(answer);
                }
            });
        }
    });
    port
}

/// A tree of `count` blobs of random bytes, `size` each, none compressible.
fn random_tree(repo: &Repository, count: usize, size: usize) -> Oid {
    let mut builder = repo.treebuilder(None).unwrap();
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    for i in 0..count {
        let bytes: Vec<u8> = (0..size)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed.to_le_bytes()[0]
            })
            .collect();
        let blob = repo.blob(&bytes).unwrap();
        builder.insert(format!("f{i}"), blob, 0o100_644).unwrap();
    }
    builder.write().unwrap()
}

/// A home on a slow link that keeps sending: the fetch takes several times
/// the silence limit and still lands, because the program keeps reporting
/// its progress.
#[test]
fn a_slow_transfer_that_keeps_moving_is_not_killed() {
    let setup = Setup::new();
    let (root, _row) = setup.created();
    let sig = Signature::new("t", "t@example.invalid", &git2::Time::new(0, 0)).unwrap();
    let tree = setup
        .store
        .find_tree(random_tree(&setup.store, 300, 4096))
        .unwrap();
    let parent = setup.store.find_commit(root).unwrap();
    let big = setup
        .store
        .commit(None, &sig, &sig, &save("big", 3), &tree, &[&parent])
        .unwrap();
    let mut home = setup.home();
    let held = taken(&mut home, "pod-a");
    let snapshot = home.fetch_line().unwrap();
    let sent = home
        .push_line(&[ff(root_ref(), big)], &snapshot, held, None)
        .unwrap();
    assert!(matches!(sent, LinePushed::Landed(_)), "{sent:?}");
    // About 1.2 MB, 4 KiB every 20 ms: some 6 s, three times the limit.
    let port = serve_slowly(
        setup.dir.path().to_path_buf(),
        4096,
        Duration::from_millis(20),
    );
    let silence = Duration::from_secs(2);
    let mut remote = HomeRemote::bind(
        None,
        &setup.dir.path().join("slow"),
        &spec(&format!("http://127.0.0.1:{port}/home.git")),
        prefix(),
    )
    .unwrap()
    .with_bounds(Bounds {
        stall: Duration::from_secs(5),
        silence,
    });
    let started = std::time::Instant::now();
    let seen = remote.fetch_line();
    let took = started.elapsed();
    let Ok(line) = seen else {
        panic!("after {took:?}: {seen:?}");
    };
    assert_eq!(line.root, commit_id(big));
    assert!(
        took > silence * 2,
        "the transfer was not slow ({took:?}): the test proves nothing"
    );
}

/// The program's progress is left out of a failure's message; its own
/// words stay.
#[test]
fn progress_is_left_out_of_the_programs_messages() {
    let stderr = b"Enumerating objects: 5, done.\n\
        Counting objects:  20% (1/5)\rCounting objects: 100% (5/5), done.\n\
        remote: Resolving deltas: 100% (2/2), done.\n\
        Writing objects:  40% (2/5)\rerror: RPC failed; HTTP 413 curl 22\n\
        fatal: the remote end hung up unexpectedly\n";
    assert_eq!(
        String::from_utf8(without_progress(stderr)).unwrap(),
        "error: RPC failed; HTTP 413 curl 22\nfatal: the remote end hung up unexpectedly\n"
    );
}
