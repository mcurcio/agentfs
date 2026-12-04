//! Recording a change boundary.
//!
//! The FUSE operations describe what changed as [`Change`]s on raw paths.
//! [`Boundary::record`] classifies each path ([`crate::names`]): paths under
//! a `.git`, at the root or in a nested repository, raise `PathRefused` once
//! per such `.git` per mount, never skipped silently (docs/recording.md,
//! "Nested repositories"); invalid names raise `PathRefused`; and the rest go to
//! [`Recorder::record`] as one record, synchronously, before the operation
//! replies.
//!
//! When recording fails the core has already raised
//! `RecordFailed`. FLUSH returns `EIO` and leaves the inode dirty, so the
//! next boundary records it again. A namespace operation (rename, unlink,
//! link, ...) has already changed the backing tree by then, so its paths go
//! on the *repair queue*: the sweep re-derives each queued path's absolute
//! state from the backing tree and records it. Records hold absolute state,
//! so a repair is idempotent and cannot undo a later change.
//!
//! The queue outlives the process: [`Boundary::persist_repairs`] keeps it
//! in `meta/repairs` in the state area, rewritten whenever it changes, and
//! `agentfs mount` repairs what a previous mount left there before it
//! serves any request. If that file cannot be written either (the state
//! area is full), shutdown lists the paths: history differs from the
//! backing tree there until each is changed again.
//!
//! A front of a history service keeps its queue in its slot's
//! file, which the next front leasing the slot loads. Each entry keeps the
//! pod that failed to record it (`@origin` lines), so a repair a front
//! inherits from a dead predecessor is committed as that pod's
//! ([`Recorder::record_as`]), not as the front's own.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use agentfs_contracts::paths::PathError;
use agentfs_core::fsync_class::GroupMembers;
use agentfs_core::record::{Caller, Origin, SavedRepairs, Trigger, read_repairs, repairs_tmp};
use agentfs_core::volume::{Input, MoveOutcome, Recorded, Recorder, VolumeError};

use crate::names::{Class, classify};

/// One path's new state, before classification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    /// Relative to the mount root.
    pub path: Vec<u8>,
    pub state: State,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    /// A regular file whose content is at `backing` (a `/proc/self/fd`
    /// path the caller keeps open until the record returns).
    File {
        backing: PathBuf,
        executable: bool,
    },
    Symlink {
        target: Vec<u8>,
    },
    Removed,
}

impl Change {
    pub fn removed(path: Vec<u8>) -> Self {
        Self {
            path,
            state: State::Removed,
        }
    }
}

/// The recorder as the FUSE layer uses it, with the repair queue.
pub struct Boundary {
    recorder: Recorder,
    repairs: Mutex<Repairs>,
    git_dirs: Mutex<GitDirs>,
}

/// Paths whose record failed after the backing tree changed, with the
/// caller that changed them and a generation, so a repair made from an
/// older entry never drops a newer one.
#[derive(Default)]
struct Repairs {
    queue: BTreeMap<Vec<u8>, Entry>,
    /// This front's own pod, written for its own entries so the next
    /// holder of the slot commits them as this pod's.
    own: Option<Origin>,
    next: u64,
    /// Where the queue is kept across mounts, if anywhere.
    store: Option<PathBuf>,
    /// The last save failed, with this message.
    save_error: Option<String>,
}

/// One queued path.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    caller: Caller,
    generation: u64,
    /// The pod that failed to record it, if not this process's own: a
    /// predecessor in the slot.
    origin: Option<Origin>,
}

/// The `.git` directories [`Boundary::record`] has reported this mount, by
/// the path of the directory holding them. Bounded: cleared when it grows
/// past [`GIT_DIRS_MAX`], so a `.git` may then be reported again.
#[derive(Default)]
struct GitDirs {
    refused: HashSet<Vec<u8>>,
}

const GIT_DIRS_MAX: usize = 4096;

/// One queued repair, as [`Boundary::repairs`] lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repair {
    pub path: Vec<u8>,
    pub caller: Caller,
    /// The pod it is committed as, if not this process's own.
    pub origin: Option<Origin>,
    generation: u64,
}

impl Boundary {
    /// The boundary over `recorder`, with an empty repair queue kept only
    /// in memory.
    pub fn new(recorder: Recorder) -> Self {
        let own = recorder.front_origin().cloned();
        Self {
            recorder,
            repairs: Mutex::new(Repairs {
                own,
                ..Repairs::default()
            }),
            git_dirs: Mutex::new(GitDirs::default()),
        }
    }

    /// Keeps the repair queue in the file `store` from now on, first
    /// loading what a previous mount left there. Returns how
    /// many paths were loaded.
    pub fn persist_repairs(&self, store: PathBuf) -> io::Result<usize> {
        // A crash between writing the new queue and renaming it over the
        // store leaves the new queue in the temporary file: its complete
        // lines are loaded too (`read_repairs`).
        let SavedRepairs { entries, had_tmp } = read_repairs(&store)?;
        let tmp = repairs_tmp(&store);
        let mut repairs = self.lock();
        repairs.store = Some(store);
        let n = entries.len();
        for (path, caller, origin) in entries {
            let generation = repairs.next;
            repairs.next += 1;
            // This pod's own entries (a restart in the same pod) are its own.
            let origin = origin.filter(|o| Some(o) != repairs.own.as_ref());
            repairs.queue.entry(path).or_insert(Entry {
                caller,
                generation,
                origin,
            });
        }
        if had_tmp {
            // Into the store (renaming the temporary file over it), or
            // gone when nothing is queued.
            repairs.save();
            if repairs.queue.is_empty() {
                match fs::remove_file(&tmp) {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                    _ => {}
                }
            }
        }
        Ok(n)
    }

    pub fn recorder(&self) -> &Recorder {
        &self.recorder
    }

    /// Records `changes` as one record. Returns what was journaled (its
    /// `seq` is `None` if nothing was); an error means nothing was (and
    /// `RecordFailed` was raised).
    pub fn record(
        &self,
        trigger: Trigger,
        caller: Caller,
        changes: Vec<Change>,
    ) -> Result<Recorded, VolumeError> {
        let inputs = self.inputs(changes);
        if inputs.is_empty() {
            return Ok(Recorded::default());
        }
        self.recorder.record(trigger, caller, inputs)
    }

    /// Records `changes` like [`Boundary::record`], as the pod `origin`
    /// when given ([`Recorder::record_as`]): an inherited repair.
    pub fn record_as(
        &self,
        trigger: Trigger,
        caller: Caller,
        changes: Vec<Change>,
        origin: Option<&Origin>,
    ) -> Result<bool, VolumeError> {
        let Some(origin) = origin else {
            return Ok(self.record(trigger, caller, changes)?.seq.is_some());
        };
        let inputs = self.inputs(changes);
        if inputs.is_empty() {
            return Ok(false);
        }
        Ok(self
            .recorder
            .record_as(trigger, caller, inputs, Some(origin.clone()))?
            .seq
            .is_some())
    }

    /// Records the rename of directory `from` to `to` as one move
    /// ([`Recorder::record_move`]). Repairs queued beneath
    /// `from` are queued again beneath `to`, where the files now are.
    /// [`MoveOutcome::Unsupported`] when either path is not one to record
    /// (inside a `.git`, or not a valid name) or the history service
    /// cannot take moves: the caller records the tree instead.
    pub fn record_move(
        &self,
        trigger: Trigger,
        caller: Caller,
        from: &[u8],
        to: &[u8],
    ) -> Result<MoveOutcome, VolumeError> {
        let (Class::Record(from_path), Class::Record(to_path)) = (classify(from), classify(to))
        else {
            return Ok(MoveOutcome::Unsupported);
        };
        let outcome = self
            .recorder
            .record_move(trigger, caller, from_path, to_path)?;
        if outcome != MoveOutcome::Unsupported {
            self.reroot_repairs(from, to);
        }
        Ok(outcome)
    }

    /// Queues again beneath `to` every repair queued at or beneath `from`.
    /// The entries at `from` stay: their repair records the removal.
    fn reroot_repairs(&self, from: &[u8], to: &[u8]) {
        let mut repairs = self.lock();
        let moved: Vec<(Vec<u8>, Entry)> = repairs
            .queue
            .iter()
            .filter_map(|(path, entry)| {
                let rest = path.strip_prefix(from)?;
                (rest.is_empty() || rest[0] == b'/').then(|| {
                    let mut new = to.to_vec();
                    new.extend_from_slice(rest);
                    (new, entry.clone())
                })
            })
            .collect();
        if moved.is_empty() {
            return;
        }
        for (path, mut entry) in moved {
            entry.generation = repairs.next;
            repairs.next += 1;
            repairs.queue.insert(path, entry);
        }
        repairs.save();
    }

    /// Records an fsync-class group's members as one all-or-nothing record
    /// ([`Recorder::record_group`]). Returns whether anything was
    /// journaled; a refusal is not an error.
    pub fn record_group(
        &self,
        trigger: Trigger,
        caller: Caller,
        changes: Vec<Change>,
    ) -> Result<bool, VolumeError> {
        let inputs = self.inputs(changes);
        if inputs.is_empty() {
            return Ok(false);
        }
        Ok(self
            .recorder
            .record_group(trigger, caller, inputs)?
            .seq
            .is_some())
    }

    /// The fsync-class group the path `raw` belongs to, if any.
    pub fn group_of(&self, raw: &[u8]) -> Option<GroupMembers> {
        if !self.recorder.has_fsync_class() {
            return None;
        }
        match classify(raw) {
            Class::Record(path) => self.recorder.fsync_group(&path),
            _ => None,
        }
    }

    /// Classifies `changes` into recorder inputs, reporting what cannot be
    /// recorded.
    fn inputs(&self, changes: Vec<Change>) -> Vec<Input> {
        let mut inputs = Vec::with_capacity(changes.len());
        for change in changes {
            let path = match classify(&change.path) {
                Class::Record(path) => path,
                Class::InGitDir { dir } => {
                    // Removing never-recorded paths needs no word.
                    if change.state != State::Removed {
                        self.check_git_dir(&dir, &change.path);
                    }
                    continue;
                }
                Class::Invalid { raw, error } => {
                    // A removal of a path git cannot store removes nothing
                    // that was ever recorded; only new content is refused.
                    if change.state != State::Removed {
                        self.recorder.refuse_invalid(&raw, error);
                    }
                    continue;
                }
            };
            inputs.push(match change.state {
                State::File {
                    backing,
                    executable,
                } => Input::Write {
                    path,
                    backing,
                    executable,
                },
                State::Symlink { target } => match String::from_utf8(target) {
                    Ok(target) => Input::Symlink { path, target },
                    Err(e) => {
                        let target = String::from_utf8_lossy(e.as_bytes()).into_owned();
                        self.recorder.refuse_invalid(
                            path.as_str(),
                            PathError::NotUtf8(format!("symlink target {target}")),
                        );
                        continue;
                    }
                },
                State::Removed => Input::Remove { path },
            });
        }
        inputs
    }

    /// New content at `raw`, under `dir/.git`: `PathRefused`, once per
    /// `.git` per mount, so a `git clone` raises one alarm, not one per
    /// object.
    fn check_git_dir(&self, dir: &[u8], raw: &[u8]) {
        let mut known = self.git_dirs();
        if known.refused.len() >= GIT_DIRS_MAX {
            known.refused.clear();
        }
        if known.refused.insert(dir.to_vec()) {
            drop(known);
            let raw = String::from_utf8_lossy(raw).into_owned();
            self.recorder
                .refuse_invalid(&raw, PathError::DotGit(raw.clone()));
        }
    }

    fn git_dirs(&self) -> std::sync::MutexGuard<'_, GitDirs> {
        self.git_dirs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Queues `paths` for the sweep to re-derive and record,
    /// and saves the queue.
    pub fn queue_repair(&self, paths: impl IntoIterator<Item = Vec<u8>>, caller: Caller) {
        let mut repairs = self.lock();
        for path in paths {
            let generation = repairs.next;
            repairs.next += 1;
            repairs.queue.insert(
                path,
                Entry {
                    caller,
                    generation,
                    origin: None,
                },
            );
        }
        repairs.save();
    }

    /// Everything queued, oldest path first. The entries stay queued until
    /// [`Boundary::repaired`] removes them.
    pub fn repairs(&self) -> Vec<Repair> {
        self.lock()
            .queue
            .iter()
            .map(|(path, e)| Repair {
                path: path.clone(),
                caller: e.caller,
                origin: e.origin.clone(),
                generation: e.generation,
            })
            .collect()
    }

    /// Removes `done` from the queue, unless a path was queued again since
    /// it was listed, and saves the queue.
    pub fn repaired(&self, done: &[Repair]) {
        let mut repairs = self.lock();
        for r in done {
            if repairs
                .queue
                .get(&r.path)
                .is_some_and(|e| e.generation == r.generation)
            {
                repairs.queue.remove(&r.path);
            }
        }
        repairs.save();
    }

    pub fn pending_repairs(&self) -> usize {
        self.lock().queue.len()
    }

    /// The queued paths, for the shutdown report.
    pub fn pending_paths(&self) -> Vec<String> {
        self.lock()
            .queue
            .keys()
            .map(|p| String::from_utf8_lossy(p).into_owned())
            .collect()
    }

    /// Where the queue is saved, and whether the last save worked.
    pub fn repair_store(&self) -> Option<(PathBuf, Option<String>)> {
        let repairs = self.lock();
        repairs
            .store
            .clone()
            .map(|s| (s, repairs.save_error.clone()))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Repairs> {
        self.repairs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Repairs {
    /// Writes the queue to the store (atomically: a temporary file renamed
    /// over it), or removes the store when the queue is empty. A failure is
    /// reported once and remembered for the shutdown report.
    fn save(&mut self) {
        let Some(store) = &self.store else {
            return;
        };
        let result = if self.queue.is_empty() {
            match fs::remove_file(store) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            }
        } else {
            write_atomic(store, &format_repairs(&self.queue, self.own.as_ref()))
        };
        match result {
            Ok(()) => self.save_error = None,
            Err(e) => {
                let message = format!("saving the repair queue to {}: {e}", store.display());
                if self.save_error.is_none() {
                    eprintln!("agentfs: {message}");
                }
                self.save_error = Some(message);
            }
        }
    }
}

fn write_atomic(path: &Path, content: &[u8]) -> io::Result<()> {
    let tmp = repairs_tmp(path);
    {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(content)?;
        f.sync_all()?;
    }
    agentfs_failpoints::hit("repairs.before_rename")?;
    fs::rename(&tmp, path)?;
    if let Some(dir) = path.parent() {
        fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

/// One line per path, `uid gid pid <path in hex>`, after an
/// `@origin <JSON>` line naming the pod its entries are committed as
/// (`@origin -`: the loading process's own). Each entry of this process
/// is written with `own`, so the next holder of the slot commits it as
/// this pod's. Older builds skip the `@origin` lines (they are not four
/// fields), and so commit every entry as their own, as before.
fn format_repairs(queue: &BTreeMap<Vec<u8>, Entry>, own: Option<&Origin>) -> Vec<u8> {
    let mut out = String::new();
    let mut current: Option<&Origin> = None;
    for (path, e) in queue {
        let origin = e.origin.as_ref().or(own);
        if origin != current {
            match origin {
                Some(o) => {
                    let json = serde_json::to_string(o).expect("an origin serializes");
                    out.push_str(&format!("@origin {json}\n"));
                }
                None => out.push_str("@origin -\n"),
            }
            current = origin;
        }
        let c = e.caller;
        let hex: String = path.iter().map(|b| format!("{b:02x}")).collect();
        out.push_str(&format!("{} {} {} {hex}\n", c.uid, c.gid, c.pid));
    }
    out.into_bytes()
}

/// The trigger a recorded change gets when the sweep repairs it.
pub const REPAIR_TRIGGER: Trigger = Trigger::Sweep;

#[cfg(test)]
mod tests {
    use super::*;
    use agentfs_core::record::parse_repairs;

    fn entry(caller: Caller, generation: u64, origin: Option<Origin>) -> Entry {
        Entry {
            caller,
            generation,
            origin,
        }
    }

    fn pod(name: &str) -> Origin {
        Origin {
            namespace: "ns".into(),
            pod: name.into(),
            pod_uid: format!("{name}-uid"),
            node: "n".into(),
            replica: name.into(),
        }
    }

    #[test]
    fn saved_queues_round_trip() {
        let c = Caller {
            uid: 1000,
            gid: 100,
            pid: 7,
        };
        let mut q = BTreeMap::new();
        q.insert(b"big.log".to_vec(), entry(c, 0, None));
        q.insert(
            b"dir/with space/\xff".to_vec(),
            entry(NOBODY_CALLER, 1, None),
        );
        let text = format_repairs(&q, None);
        assert!(!String::from_utf8_lossy(&text).contains("@origin {"));
        let parsed = parse_repairs(&text);
        assert_eq!(
            parsed,
            vec![
                (b"big.log".to_vec(), c, None),
                (b"dir/with space/\xff".to_vec(), NOBODY_CALLER, None),
            ]
        );
        assert!(parse_repairs(b"garbage\n1 2 3 zz\n1 2 3 abc\n").is_empty());
    }

    #[test]
    fn saved_queues_keep_each_entrys_pod() {
        let c = Caller {
            uid: 1000,
            gid: 100,
            pid: 7,
        };
        let mut q = BTreeMap::new();
        // Inherited from pod-a; queued by this front (pod-b) itself.
        q.insert(b"a1".to_vec(), entry(c, 0, Some(pod("pod-a"))));
        q.insert(b"a2".to_vec(), entry(c, 1, Some(pod("pod-a"))));
        q.insert(b"b1".to_vec(), entry(c, 2, None));
        let text = format_repairs(&q, Some(&pod("pod-b")));
        let lines = String::from_utf8(text.clone()).unwrap();
        assert_eq!(lines.matches("@origin ").count(), 2, "{lines}");
        assert_eq!(
            parse_repairs(&text),
            vec![
                (b"a1".to_vec(), c, Some(pod("pod-a"))),
                (b"a2".to_vec(), c, Some(pod("pod-a"))),
                (b"b1".to_vec(), c, Some(pod("pod-b"))),
            ]
        );
        // Single-process mode (no own pod) after an inherited entry.
        let text = format_repairs(&q, None);
        let parsed = parse_repairs(&text);
        assert_eq!(parsed[2], (b"b1".to_vec(), c, None));
        assert!(String::from_utf8(text).unwrap().contains("@origin -\n"));
        // A malformed origin line counts as none; older files have none.
        assert_eq!(
            parse_repairs(b"@origin {nope\n1 2 3 61\n"),
            vec![(
                b"a".to_vec(),
                Caller {
                    uid: 1,
                    gid: 2,
                    pid: 3
                },
                None
            )]
        );
    }

    #[test]
    fn an_older_build_reads_entries_and_skips_origin_lines() {
        // What an older build's parser accepted: exactly four fields.
        let mut q = BTreeMap::new();
        let c = Caller {
            uid: 1,
            gid: 2,
            pid: 3,
        };
        q.insert(b"a".to_vec(), entry(c, 0, Some(pod("pod-a"))));
        let text = String::from_utf8(format_repairs(&q, None)).unwrap();
        let four_fields: Vec<&str> = text
            .lines()
            .filter(|l| {
                l.split(' ').count() == 4 && l.split(' ').next().unwrap().parse::<u32>().is_ok()
            })
            .collect();
        assert_eq!(four_fields, vec!["1 2 3 61"]);
    }

    /// The reported-`.git` set holds at most [`GIT_DIRS_MAX`] entries: below
    /// it a `.git` already reported raises nothing, and once it is full the
    /// next check clears it, so that `.git` is reported again.
    #[test]
    fn reported_git_dirs_are_bounded_at_git_dirs_max() {
        use agentfs_core::events::{Event, MemorySink};
        use agentfs_core::identity::Context;
        use agentfs_core::telemetry::Telemetry;
        use agentfs_core::volume::{self, StateDir};
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let backing = dir.path().join("backing");
        std::fs::create_dir_all(&backing).unwrap();
        let state = StateDir::new(dir.path().join("state"));
        volume::init(&state, "vol", None).unwrap();
        let sink = Arc::new(MemorySink::new());
        let (recorder, _committer, _) = volume::open(
            &state,
            &backing,
            Context {
                volume: "vol".into(),
                replica: "pod-0".into(),
                pod_uid: "u".into(),
                ..Context::default()
            },
            sink.clone(),
            &Telemetry::noop(),
        )
        .unwrap();
        let boundary = Boundary::new(recorder);
        let refused = || {
            sink.snapshot()
                .into_iter()
                .filter(|e| matches!(e, Event::PathRefused { .. }))
                .count()
        };
        let check = |i: usize| {
            let dir = format!("d{i}");
            boundary.check_git_dir(dir.as_bytes(), format!("{dir}/.git/HEAD").as_bytes());
        };

        for i in 0..GIT_DIRS_MAX - 1 {
            check(i);
        }
        assert_eq!(refused(), GIT_DIRS_MAX - 1);
        // One short of the bound: a known `.git` is not reported again.
        check(0);
        assert_eq!(refused(), GIT_DIRS_MAX - 1);
        check(GIT_DIRS_MAX - 1);
        assert_eq!(refused(), GIT_DIRS_MAX);
        assert_eq!(boundary.git_dirs().refused.len(), GIT_DIRS_MAX);
        // At the bound: the set is cleared, so a known `.git` is reported
        // again and the set never grows past the bound.
        check(0);
        assert_eq!(refused(), GIT_DIRS_MAX + 1);
        assert_eq!(boundary.git_dirs().refused.len(), 1);
    }

    const NOBODY_CALLER: Caller = Caller {
        uid: 0,
        gid: 0,
        pid: 0,
    };
}
