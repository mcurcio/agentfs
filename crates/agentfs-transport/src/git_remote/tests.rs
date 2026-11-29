//! `GitRemote` against bare repositories on local paths: what a push sends,
//! what a failed claim keeps, and [`check`]'s verdicts.

use std::path::Path;

use agentfs_contracts::name::{PublishedName, RemoteName, VolumeName};
use agentfs_contracts::replication::{CarriedRef, CredentialFiles, Prefix, ProxySpec, RowRef};
use git2::Signature;

use super::*;

fn spec(url: &str) -> RemoteSpec {
    RemoteSpec {
        name: RemoteName::parse("origin").unwrap(),
        push_url: url.to_owned(),
        published: None,
        files: CredentialFiles::default(),
        proxy: None,
    }
}

/// A commit on `parent` (none: a root commit) in `repo`, with `message`.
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

fn id(oid: Oid) -> CommitId {
    commit_id(oid)
}

fn prefix() -> Prefix {
    Prefix::of(&VolumeName::parse("vol").unwrap())
}

fn root_ref() -> RemoteRef {
    prefix().carried(CarriedRef::Root)
}

fn remote_ref(remote: &Path, name: &str) -> Option<Oid> {
    Repository::open_bare(remote)
        .unwrap()
        .refname_to_id(name)
        .ok()
}

struct Pair {
    _dir: tempfile::TempDir,
    store: Repository,
    store_path: std::path::PathBuf,
    remote_path: std::path::PathBuf,
    git: GitRemote,
}

fn pair() -> Pair {
    let dir = tempfile::tempdir().unwrap();
    let store_path = dir.path().join("history.git");
    let remote_path = dir.path().join("remote.git");
    let store = Repository::init_bare(&store_path).unwrap();
    Repository::init_bare(&remote_path).unwrap();
    let git = GitRemote::bind(
        &store_path,
        &dir.path().join("scratch"),
        &spec(remote_path.to_str().unwrap()),
    )
    .unwrap();
    Pair {
        _dir: dir,
        store,
        store_path,
        remote_path,
        git,
    }
}

fn ff(name: RemoteRef, new: Oid) -> RefPush {
    RefPush {
        name,
        new: id(new),
        rule: Rule::FastForward,
    }
}

#[test]
fn the_refspec_builder_never_forces_or_deletes() {
    let push = ff(root_ref(), Oid::from_bytes(&[7; 20]).unwrap());
    let spec = refspec(&push);
    assert!(!spec.starts_with('+'), "{spec}");
    assert!(!spec.starts_with(':'), "{spec}");
    assert_eq!(spec, format!("{}:{}", "07".repeat(20), root_ref().as_str()));
}

#[test]
fn a_push_creates_then_fast_forwards_then_is_up_to_date() {
    let mut p = pair();
    let a = commit(&p.store, None, "a");
    let b = commit(&p.store, Some(a), "b");
    let published = RemoteRef::published(&PublishedName::parse("main").unwrap());
    let first = p
        .git
        .push(&[ff(root_ref(), a), ff(published.clone(), a)])
        .unwrap();
    assert_eq!(
        first,
        PushReport::Sent(vec![
            (root_ref(), Applied::Created),
            (published.clone(), Applied::Created)
        ])
    );
    let second = p
        .git
        .push(&[ff(root_ref(), b), ff(published.clone(), a)])
        .unwrap();
    assert_eq!(
        second,
        PushReport::Sent(vec![
            (root_ref(), Applied::FastForwarded { from: id(a) }),
            (published, Applied::UpToDate)
        ])
    );
    assert_eq!(remote_ref(&p.remote_path, root_ref().as_str()), Some(b));
}

/// One failed claim stops the whole push: nothing is sent, not even the
/// refs whose claims held.
#[test]
fn a_failed_claim_sends_nothing() {
    let mut p = pair();
    let a = commit(&p.store, None, "a");
    let remote = Repository::open_bare(&p.remote_path).unwrap();
    let foreign = commit(&remote, None, "someone else's");
    remote
        .reference(root_ref().as_str(), foreign, false, "test")
        .unwrap();
    let row = prefix().carried(CarriedRef::Row(RowRef::Volume));
    let report = p
        .git
        .push(&[ff(root_ref(), a), ff(row.clone(), a)])
        .unwrap();
    assert_eq!(report, PushReport::Stopped(vec![(root_ref(), id(foreign))]));
    assert_eq!(
        remote_ref(&p.remote_path, root_ref().as_str()),
        Some(foreign)
    );
    assert_eq!(remote_ref(&p.remote_path, row.as_str()), None);
    // A remote value this store holds that is not an ancestor of the
    // value: also stopped.
    let b = commit(&p.store, Some(a), "b");
    let c = commit(&p.store, Some(a), "c");
    assert!(matches!(
        p.git.push(&[ff(row.clone(), c)]),
        Ok(PushReport::Sent(_))
    ));
    assert_eq!(
        p.git.push(&[ff(row.clone(), b)]).unwrap(),
        PushReport::Stopped(vec![(row.clone(), id(c))])
    );
    assert_eq!(remote_ref(&p.remote_path, row.as_str()), Some(c));
}

#[test]
fn a_create_only_ref_is_left_where_another_commit_holds_it() {
    let mut p = pair();
    let a = commit(&p.store, None, "a");
    let b = commit(&p.store, Some(a), "b");
    let collision = prefix().collision(agentfs_contracts::TreeId::Root, id(b));
    let create = |new| RefPush {
        name: collision.clone(),
        new: id(new),
        rule: Rule::CreateOnly,
    };
    // Pushed once: created; again: up to date.
    assert_eq!(
        p.git.push(&[create(a)]).unwrap(),
        PushReport::Sent(vec![(collision.clone(), Applied::Created)])
    );
    assert_eq!(
        p.git.push(&[create(a)]).unwrap(),
        PushReport::Sent(vec![(collision.clone(), Applied::UpToDate)])
    );
    // At another commit, even a descendant: never moved.
    assert_eq!(
        p.git.push(&[create(b)]).unwrap(),
        PushReport::Stopped(vec![(collision.clone(), id(a))])
    );
    assert_eq!(remote_ref(&p.remote_path, collision.as_str()), Some(a));
}

#[test]
fn the_owner_is_read_from_the_trailer() {
    let mut p = pair();
    let volume = uuid::Uuid::from_u128(42);
    let ours = commit(
        &p.store,
        None,
        &format!("Save\n\nAgentfs-Volume: vol\n{VOLUME_ID_TRAILER}: {volume}\n"),
    );
    assert_eq!(
        p.git.owner_of(&root_ref(), id(ours)).unwrap(),
        TipOwner::Volume(VolumeId(volume))
    );
    // Only on the remote: read there in place.
    let remote = Repository::open_bare(&p.remote_path).unwrap();
    let other = uuid::Uuid::from_u128(7);
    let theirs = commit(
        &remote,
        None,
        &format!("x\n\n{VOLUME_ID_TRAILER}: {other}\n"),
    );
    let plain = commit(&remote, None, "a person's commit");
    assert_eq!(
        p.git.owner_of(&root_ref(), id(theirs)).unwrap(),
        TipOwner::Volume(VolumeId(other))
    );
    assert_eq!(
        p.git.owner_of(&root_ref(), id(plain)).unwrap(),
        TipOwner::Unmarked
    );
    assert!(p.store_path.exists());
}

#[test]
fn a_cancelled_push_sends_nothing() {
    let mut p = pair();
    let a = commit(&p.store, None, "a");
    p.git.stop_handle().cancel();
    assert_eq!(
        p.git.push(&[ff(root_ref(), a)]),
        Err(RemoteError::Cancelled)
    );
    assert_eq!(remote_ref(&p.remote_path, root_ref().as_str()), None);
}

#[test]
fn an_unreachable_remote_is_a_failure() {
    let dir = tempfile::tempdir().unwrap();
    let store_path = dir.path().join("history.git");
    let store = Repository::init_bare(&store_path).unwrap();
    let a = commit(&store, None, "a");
    let missing = dir.path().join("nowhere.git");
    let mut git =
        GitRemote::bind(&store_path, dir.path(), &spec(missing.to_str().unwrap())).unwrap();
    match git.push(&[ff(root_ref(), a)]) {
        Err(RemoteError::Failed { kind, .. }) => assert_eq!(kind, PushFailureKind::Unreachable),
        other => panic!("{other:?}"),
    }
}

#[test]
fn check_admits_only_what_s1_builds() {
    for url in [
        "/srv/r.git",
        "file:///srv/r.git",
        "http://git.example/r.git",
    ] {
        assert_eq!(check(&spec(url)), Ok(()), "{url}");
    }
    for url in [
        "http://user@git.example/r.git",
        "https://tok@git.example/r.git",
        "file://u:pw@/srv/r.git",
        "ssh://git:pw@host/r.git",
    ] {
        assert!(
            matches!(check(&spec(url)), Err(BindError::Userinfo { .. })),
            "{url}"
        );
    }
    for url in [
        "https://git.example/r.git",
        "ssh://git@host/r.git",
        "git@host:r.git",
        "git://host/r.git",
    ] {
        assert!(
            matches!(check(&spec(url)), Err(BindError::NotBuilt { .. })),
            "{url}"
        );
    }
    let mut with_files = spec("/srv/r.git");
    with_files.files.credentials = Some("/run/secrets/origin".into());
    assert!(matches!(
        check(&with_files),
        Err(BindError::NotBuilt { .. })
    ));
    let mut proxied = spec("http://git.example/r.git");
    proxied.proxy = Some(ProxySpec {
        url: "http://proxy:3128".into(),
        key: "http.proxy".into(),
    });
    assert!(matches!(check(&proxied), Err(BindError::NotBuilt { .. })));
}
