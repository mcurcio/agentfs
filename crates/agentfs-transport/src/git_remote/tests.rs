//! `GitRemote` against bare repositories on local paths: what a push sends,
//! what a failed claim keeps, and [`check`]'s verdicts; with the `ssh`
//! feature, pushes over agentfs's SSH transport to an in-process server.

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
fn stale_locks_are_cleared_only_under_the_prefix_of_a_local_remote() {
    let p = pair();
    let a = commit(&p.store, None, "a");
    let mut git = GitRemote::bind(
        &p.store_path,
        &p.remote_path.with_extension("scratch"),
        &spec(&format!("file://{}", p.remote_path.display())),
    )
    .unwrap();
    git.push(&[ff(root_ref(), a)]).unwrap();
    let plant = |name: &str| {
        let lock = p.remote_path.join(name);
        std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
        std::fs::write(&lock, "").unwrap();
        lock
    };
    let ours = [
        "refs/agentfs/vol/v0/root.lock",
        "refs/agentfs/vol/v0/rows/clients/root.lock",
        "refs/notes/agentfs/vol/v0/verify.lock",
    ];
    for name in ours {
        plant(name);
    }
    let theirs = [
        plant("refs/agentfs/other/v0/root.lock"),
        plant("refs/heads/main.lock"),
        plant("packed-refs.lock"),
    ];
    let cleared = git.clear_stale_locks(&prefix());
    let mut removed = cleared.removed.clone();
    removed.sort();
    assert_eq!(removed, ours.map(str::to_owned));
    assert!(cleared.not_removed.is_empty(), "{:?}", cleared.not_removed);
    for lock in theirs {
        assert!(lock.exists(), "{lock:?}");
    }
    assert_eq!(remote_ref(&p.remote_path, root_ref().as_str()), Some(a));
    assert!(git.clear_stale_locks(&prefix()).removed.is_empty());
    // A network remote has none to clear.
    let http = GitRemote::bind(&p.store_path, &p.remote_path, &spec("http://h/r.git")).unwrap();
    assert!(http.clear_stale_locks(&prefix()).removed.is_empty());
}

#[test]
fn check_refuses_secrets_in_urls_and_binds_every_transport() {
    for url in [
        "/srv/r.git",
        "file:///srv/r.git",
        "http://git.example/r.git",
        "git://host/r.git",
    ] {
        assert_eq!(check(&spec(url)), Ok(()), "{url}");
    }
    // https binds with its feature (`check_refuses_each_connection_rule`).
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
    let mut with_files = spec("http://git.example/r.git");
    with_files.files.credentials = Some("/run/secrets/origin".into());
    assert_eq!(check(&with_files), Ok(()));
    let mut proxied = spec("http://git.example/r.git");
    proxied.proxy = Some(ProxySpec {
        url: "http://proxy:3128".into(),
        key: "http.proxy".into(),
    });
    assert_eq!(check(&proxied), Ok(()));
}

/// The ssh remote `origin` at `url` with `files` set as `(key, path)`.
fn ssh_spec(url: &str, files: &[(&str, &str)]) -> RemoteSpec {
    let mut remote = spec(url);
    for (key, path) in files {
        let path = Some(std::path::PathBuf::from(path));
        match *key {
            "agentfsCredentials" => remote.files.credentials = path,
            "agentfsSshKey" => remote.files.ssh_key = path,
            "agentfsSshKeyPassphrase" => remote.files.ssh_key_passphrase = path,
            "agentfsSshAgent" => remote.files.ssh_agent = path,
            "agentfsKnownHosts" => remote.files.known_hosts = path,
            other => panic!("{other}"),
        }
    }
    remote
}

/// Each of the transport's rules, through `check`: the error, and the key
/// its message names.
#[test]
fn check_refuses_each_connection_rule() {
    let key = ("agentfsSshKey", "/k");
    let hosts = ("agentfsKnownHosts", "/kh");
    let connection = |remote: RemoteSpec| match check(&remote) {
        Err(BindError::Connection(e)) => e,
        other => panic!("{:?}: {other:?}", remote.push_url),
    };
    let ssh = "ssh://git@host/r.git";
    let cases = [
        (
            ssh_spec("https://h/r.git", &[key]),
            ConnectionError::SshOnly {
                key: "remote.origin.agentfsSshKey".into(),
            },
        ),
        (
            ssh_spec("/srv/r.git", &[hosts]),
            ConnectionError::SshOnly {
                key: "remote.origin.agentfsKnownHosts".into(),
            },
        ),
        (
            ssh_spec("ssh://git@host:port/r.git", &[key, hosts]),
            ConnectionError::SshUrl {
                key: "remote.origin.url".into(),
                value: "ssh://git@host:port/r.git".into(),
            },
        ),
        (
            ssh_spec(ssh, &[key, hosts, ("agentfsCredentials", "/c")]),
            ConnectionError::SshCredentials {
                key: "remote.origin.agentfsCredentials".into(),
            },
        ),
        (
            ssh_spec(ssh, &[hosts]),
            ConnectionError::SshNoIdentity {
                key: "remote.origin.agentfsSshKey".into(),
                agent: "remote.origin.agentfsSshAgent".into(),
            },
        ),
        (
            ssh_spec(ssh, &[key, hosts, ("agentfsSshAgent", "/a")]),
            ConnectionError::SshKeyAndAgent {
                key: "remote.origin.agentfsSshAgent".into(),
                ssh_key: "remote.origin.agentfsSshKey".into(),
            },
        ),
        (
            ssh_spec(
                ssh,
                &[
                    ("agentfsSshAgent", "/a"),
                    hosts,
                    ("agentfsSshKeyPassphrase", "/p"),
                ],
            ),
            ConnectionError::SshPassphraseWithoutKey {
                key: "remote.origin.agentfsSshKeyPassphrase".into(),
                ssh_key: "remote.origin.agentfsSshKey".into(),
            },
        ),
        (
            ssh_spec(ssh, &[key]),
            ConnectionError::SshNeeds {
                key: "remote.origin.agentfsKnownHosts".into(),
            },
        ),
    ];
    for (remote, want) in cases {
        assert_eq!(connection(remote), want);
    }
    // A password in an ssh URL is the URL's secret, refused first.
    assert!(matches!(
        check(&ssh_spec("ssh://git:pw@host/r.git", &[key, hosts])),
        Err(BindError::Userinfo { .. })
    ));
    assert_eq!(
        connection::check_keyed(
            &ssh_spec("ssh://git:pw@host/r.git", &[key, hosts]),
            "remote.origin.pushurl"
        ),
        Err(ConnectionError::SshPassword {
            key: "remote.origin.pushurl".into()
        })
    );
    // An https URL needs the `https` feature: without it the remote is
    // refused at its check, never retried as unreachable.
    let https = spec("https://h/r.git");
    if cfg!(feature = "https") {
        assert_eq!(check(&https), Ok(()));
    } else {
        assert_eq!(
            connection(https),
            ConnectionError::HttpsUnsupported {
                key: "remote.origin.url".into()
            }
        );
    }
    assert_eq!(check(&spec("http://h/r.git")), Ok(()));
    let complete = ssh_spec(ssh, &[key, hosts]);
    if cfg!(feature = "ssh") {
        assert_eq!(check(&complete), Ok(()));
    } else {
        assert_eq!(
            connection(complete),
            ConnectionError::SshUnsupported {
                key: "remote.origin.url".into()
            }
        );
    }
}

/// `GitRemote` over agentfs's SSH transport, against the in-process SSH
/// server that runs the real git.
#[cfg(feature = "ssh")]
mod ssh {
    use super::*;
    use crate::ssh_transport::test_server::{Fixture, Mode, TestServer, ed25519};

    /// `f`'s store bound to `remote`, with a scratch area beside it.
    fn bind(f: &Fixture, remote: &RemoteSpec) -> GitRemote {
        GitRemote::bind(f.repo.path(), &f.dir.path().join("scratch"), remote).unwrap()
    }

    fn served_ref(f: &Fixture, name: &RemoteRef) -> Option<Oid> {
        remote_ref(&f.served, name.as_str())
    }

    #[test]
    fn carried_refs_are_pushed_with_the_remotes_key() {
        let f = Fixture::new();
        let client = ed25519(1);
        let server = TestServer::start(ed25519(9), vec![client.public_key().clone()], Mode::Git);
        let remote = f.remote(&server.url(&f.served), &client, &server.known_hosts_line());
        let mut git = bind(&f, &remote);
        let published = RemoteRef::published(&PublishedName::parse("main").unwrap());
        let report = git
            .push(&[ff(root_ref(), f.head), ff(published.clone(), f.head)])
            .unwrap();
        assert_eq!(
            report,
            PushReport::Sent(vec![
                (root_ref(), Applied::Created),
                (published.clone(), Applied::Created)
            ])
        );
        assert_eq!(served_ref(&f, &root_ref()), Some(f.head));
        assert_eq!(served_ref(&f, &published), Some(f.head));
        assert_eq!(
            server.offered(),
            [crate::ssh_transport::test_server::fingerprint(
                client.public_key()
            )]
        );
        // The owner of a commit only the remote holds: fetched over SSH.
        let served = Repository::open_bare(&f.served).unwrap();
        let other = uuid::Uuid::from_u128(7);
        let theirs = commit(
            &served,
            Some(f.head),
            &format!("x\n\n{VOLUME_ID_TRAILER}: {other}\n"),
        );
        served
            .reference(root_ref().as_str(), theirs, true, "another writer")
            .unwrap();
        assert_eq!(
            git.owner_of(&root_ref(), id(theirs)).unwrap(),
            TipOwner::Volume(VolumeId(other))
        );
    }

    #[test]
    fn an_unknown_host_key_is_refused_before_any_key_is_offered() {
        let f = Fixture::new();
        let client = ed25519(1);
        let server = TestServer::start(ed25519(9), vec![client.public_key().clone()], Mode::Git);
        let wrong = format!(
            "[127.0.0.1]:{} {}",
            server.port,
            ed25519(8).public_key().to_openssh().unwrap()
        );
        let remote = f.remote(&server.url(&f.served), &client, &wrong);
        let mut git = bind(&f, &remote);
        match git.push(&[ff(root_ref(), f.head)]) {
            Err(RemoteError::Failed { kind, message }) => {
                assert_eq!(kind, PushFailureKind::UntrustedHost, "{message}");
                assert!(message.contains("does not match"), "{message}");
            }
            other => panic!("{other:?}"),
        }
        assert!(server.offered().is_empty(), "{:?}", server.offered());
        assert!(server.log.lock().unwrap().commands.is_empty());
        assert_eq!(served_ref(&f, &root_ref()), None);
    }

    #[test]
    fn a_refused_key_is_an_auth_failure() {
        let f = Fixture::new();
        let server =
            TestServer::start(ed25519(9), vec![ed25519(1).public_key().clone()], Mode::Git);
        let remote = f.remote(
            &server.url(&f.served),
            &ed25519(2),
            &server.known_hosts_line(),
        );
        let mut git = bind(&f, &remote);
        match git.push(&[ff(root_ref(), f.head)]) {
            Err(RemoteError::Failed { kind, message }) => {
                assert_eq!(kind, PushFailureKind::Auth, "{message}");
                assert!(!message.contains("***"), "{message}");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(served_ref(&f, &root_ref()), None);
    }
}
