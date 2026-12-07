//! `HomeRemote` against bare repositories on local paths, through the real
//! `git` program: the create and its adoption, the refusal of a home without
//! atomic pushes, a stale lease on any ref landing nothing, a claim that
//! stops before anything is sent, a hook refusing every ref, and the tips
//! fetched at depth 1 with their floors.

use std::path::{Path, PathBuf};
use std::process::Command;

use agentfs_contracts::name::{RemoteName, VolumeName};
use agentfs_contracts::replication::{BuiltPoint, CredentialFiles};
use agentfs_contracts::tree::{ForkId, TreeId};
use agentfs_contracts::volume::VOLUME_ID_TRAILER;
use git2::Signature;

use super::*;

const VOLUME: u128 = 7;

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
    // nothing and adopts the volume the root names.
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
        home.create(&carried, VolumeId(uuid::Uuid::from_u128(9)))
            .unwrap(),
        Created::Adopted(volume_id())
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

#[test]
fn tips_are_fetched_at_depth_one_with_their_floors() {
    let setup = Setup::new();
    let into = setup.dir.path().join("fetch.git");
    let mut bare = HomeRemote::bind(
        None,
        &setup.dir.path().join("scratch"),
        &spec(setup.home_path.to_str().unwrap()),
        prefix(),
    )
    .unwrap();
    assert_eq!(bare.fetch_tips(&into).unwrap(), HomeSeen::NoPrefix);

    let (root, row) = setup.created();
    let root2 = commit(
        &setup.store,
        Some(root),
        &format!("{}Agentfs-Open: 12\n", save("root 2", 13)),
    );
    let fork = commit(&setup.store, None, &save("fork 3", 20));
    let clients = commit(&setup.store, None, &save("clients", 15));
    let fork_ref = prefix().carried(CarriedRef::Row(RowRef::Trees(ForkId(3))));
    let clients_ref = prefix().carried(CarriedRef::Row(RowRef::Clients(TreeId::Root)));
    let sent = setup
        .home()
        .push(&[
            ff(root_ref(), root2),
            ff(fork_ref.clone(), fork),
            ff(clients_ref.clone(), clients),
        ])
        .unwrap();
    assert!(matches!(sent, PushReport::Sent(_)));
    // A save of a divergence at root, and a queued patch: neither carried.
    let remote = setup.remote();
    let found = commit(&remote, None, "found at root");
    let saved = prefix().diverged(CarriedRef::Root, commit_id(found));
    remote.reference(saved.as_str(), root, false, "t").unwrap();

    let HomeSeen::Tips(tips) = bare.fetch_tips(&into).unwrap() else {
        panic!("no tips");
    };
    assert_eq!(tips.root, commit_id(root2));
    assert_eq!(tips.owner, TipOwner::Volume(volume_id()));
    assert_eq!(tips.volume_row, Some(commit_id(row)));
    assert_eq!(tips.root_saved_over, vec![commit_id(found)]);
    assert_eq!(
        tips.floors,
        Floors {
            events: 20,
            opens: 12,
            forks: 3,
            clients: 15
        }
    );
    let mut names: Vec<&str> = tips.carried.iter().map(|(r, _)| r.as_str()).collect();
    names.sort_unstable();
    let mut want = [root_ref(), row_ref(), fork_ref, clients_ref];
    want.sort();
    assert_eq!(
        names,
        want.iter().map(RemoteRef::as_str).collect::<Vec<_>>()
    );
    // Depth 1: the root's tip is there, its parent is not.
    let fetched = Repository::open_bare(&into).unwrap();
    assert!(fetched.is_shallow());
    assert!(fetched.find_commit(root2).is_ok());
    assert!(fetched.find_commit(root).is_err());
    assert_eq!(fetched.refname_to_id(root_ref().as_str()).unwrap(), root2);
}

/// A shallow store, as a laid-out cache's is: a commit on its boundary
/// fast-forwards the home, though the boundary's parents are not there.
#[test]
fn a_shallow_store_fast_forwards_from_its_boundary() {
    let setup = Setup::new();
    let (root, _) = setup.created();
    let remote = setup.remote();
    let on = commit(&remote, Some(root), &save("root 2", 3));
    remote
        .reference(root_ref().as_str(), on, true, "t")
        .unwrap();
    let shallow = setup.dir.path().join("shallow.git");
    std::fs::create_dir_all(&shallow).unwrap();
    git(&shallow, &["init", "--quiet", "--bare"]);
    let url = format!("file://{}", setup.home_path.display());
    let refspec = format!("{0}:{0}", root_ref().as_str());
    git(&shallow, &["fetch", "--quiet", "--depth=1", &url, &refspec]);
    let store = Repository::open_bare(&shallow).unwrap();
    assert!(store.is_shallow());
    let next = commit(&store, Some(on), &save("root 3", 4));
    let mut home = HomeRemote::bind(
        Some(&shallow),
        &setup.dir.path().join("scratch"),
        &spec(setup.home_path.to_str().unwrap()),
        prefix(),
    )
    .unwrap();
    assert_eq!(
        home.push(&[ff(root_ref(), next)]).unwrap(),
        PushReport::Sent(vec![(
            root_ref(),
            Applied::FastForwarded {
                from: commit_id(on)
            }
        )])
    );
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
