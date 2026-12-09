use std::mem::MaybeUninit;

use agentfs_contracts::replication::line::{LineCommit, LineValue, encode};
use agentfs_contracts::replication::{BuiltPoint, Carried, CommitId};
use rustix::fs::inotify;

use super::*;

fn label(text: &str) -> Label {
    Label::parse(text).unwrap()
}

fn volume() -> VolumeId {
    VolumeId("3f1c2a4e-9b7d-4c1e-8a2f-6d5e4c3b2a10".parse().unwrap())
}

fn value(n: u8) -> LineValue {
    let line = LineCommit::create(
        volume(),
        Carried {
            at: BuiltPoint(1),
            root: CommitId::from_bytes([1; 20]),
            collisions: Vec::new(),
            rows: Vec::new(),
            verify: None,
            evidence: None,
        },
    );
    LineValue::decoded(CommitId::from_bytes([n; 20]), &encode(&line))
        .unwrap()
        .0
}

fn cache(root: &Path) -> CacheDir {
    CacheDir::at(root, volume(), label("node-a"))
}

fn serving(pending: Option<LineValue>) -> Phase {
    Phase::Serving {
        hold: label("pod-a"),
        line: value(1),
        pending,
    }
}

/// A cache laid out: its record, a state area and a kept repository.
fn laid_out(cache: &mut CacheDir, lock: &CacheLock) {
    cache.write(serving(None), Writer::Host, lock).unwrap();
    fs::create_dir_all(cache.state().join("objects")).unwrap();
    fs::write(cache.state().join("objects").join("pack"), b"pack").unwrap();
    let kept = cache.kept(&RemoteName::parse("home").unwrap());
    fs::create_dir_all(&kept).unwrap();
    fs::write(kept.join("HEAD"), b"ref: refs/heads/main\n").unwrap();
}

#[test]
fn lock_outlives_cache() {
    let root = tempfile::tempdir().unwrap();
    let mut cache = cache(root.path());
    let lock = cache.lock().unwrap();
    assert!(
        cache.try_lock().unwrap().is_none(),
        "the lock is one holder's"
    );
    laid_out(&mut cache, &lock);
    cache.write(Phase::Removing, Writer::Host, &lock).unwrap();
    cache.remove(&lock).unwrap();
    assert!(!cache.dir().exists());
    assert_eq!(CacheDir::read_phase(root.path(), volume()).unwrap(), None);
    let lock_file = root.path().join("locks").join(id(volume()));
    assert!(lock_file.exists(), "the lock file outlives the cache");
    drop(lock);
    assert!(cache.try_lock().unwrap().is_some());
}

#[test]
fn remove_refuses_a_phase_not_removing() {
    let root = tempfile::tempdir().unwrap();
    let mut cache = cache(root.path());
    let lock = cache.lock().unwrap();
    laid_out(&mut cache, &lock);
    assert!(cache.remove(&lock).is_err());
    assert!(cache.state().exists());
    assert_eq!(cache.read().unwrap().unwrap().phase, serving(None));
}

#[test]
fn record_removed_last() {
    let root = tempfile::tempdir().unwrap();
    let mut cache = cache(root.path());
    let lock = cache.lock().unwrap();
    laid_out(&mut cache, &lock);
    cache.write(Phase::Removing, Writer::Host, &lock).unwrap();
    let watch =
        inotify::init(inotify::CreateFlags::CLOEXEC | inotify::CreateFlags::NONBLOCK).unwrap();
    inotify::add_watch(&watch, cache.dir(), inotify::WatchFlags::DELETE).unwrap();
    cache.remove(&lock).unwrap();
    let mut buf = [MaybeUninit::uninit(); 4096];
    let mut reader = inotify::Reader::new(&watch, &mut buf);
    let mut removed = Vec::new();
    loop {
        match reader.next() {
            Ok(event) => {
                if let Some(name) = event.file_name() {
                    removed.push(name.to_string_lossy().into_owned());
                }
            }
            Err(rustix::io::Errno::AGAIN) => break,
            Err(e) => panic!("{e}"),
        }
    }
    assert_eq!(
        removed.last().map(String::as_str),
        Some(RECORD),
        "{removed:?}"
    );
    assert!(removed.iter().any(|name| name == "state"), "{removed:?}");
    assert!(removed.iter().any(|name| name == "remotes"), "{removed:?}");
}

#[test]
fn created_is_kept() {
    let root = tempfile::tempdir().unwrap();
    let mut cache = cache(root.path());
    let lock = cache.lock().unwrap();
    let first = cache.write(serving(None), Writer::Host, &lock).unwrap();
    assert_eq!(first.created, first.changed);
    let second = cache
        .write(Phase::Settled { line: None }, Writer::Evict, &lock)
        .unwrap();
    assert_eq!(second.created, first.created);
    assert_eq!(second.changed.by, Writer::Evict);
    assert_eq!(second.changed.node, label("node-a"));
    assert_eq!(second.changed.pid, std::process::id());
    assert!(second.changed.at >= first.changed.at);
    assert_eq!(
        CacheDir::read_phase(root.path(), volume()).unwrap(),
        Some(second)
    );
}

#[test]
fn another_volumes_record_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let mut cache = cache(root.path());
    let lock = cache.lock().unwrap();
    cache.write(serving(None), Writer::Host, &lock).unwrap();
    let other = VolumeId(uuid::Uuid::nil());
    let path = cache.dir().join(RECORD);
    let text = fs::read_to_string(&path)
        .unwrap()
        .replace(&id(volume()), &id(other));
    fs::write(&path, text).unwrap();
    assert!(matches!(
        cache.read(),
        Err(StoreError::OtherVolume { found }) if found == other
    ));
}

#[cfg(feature = "failpoints")]
#[test]
fn pending_survives_failpoint() {
    let root = tempfile::tempdir().unwrap();
    let mut cache = cache(root.path());
    let lock = cache.lock().unwrap();
    let pending = serving(Some(value(2)));
    cache.write(pending.clone(), Writer::Host, &lock).unwrap();
    {
        let _failing = agentfs_failpoints::configure("state.json.before_rename=error").unwrap();
        let next = Phase::Leaving {
            hold: label("pod-a"),
            line: value(2),
            pending: None,
            blocked: None,
        };
        assert!(cache.write(next, Writer::Host, &lock).is_err());
    }
    let read = CacheDir::read_phase(root.path(), volume())
        .unwrap()
        .unwrap();
    assert_eq!(read.phase, pending);
    assert_eq!(read.phase.pending(), Some(&value(2)));
}
