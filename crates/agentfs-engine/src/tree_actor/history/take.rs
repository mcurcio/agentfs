//! Queue takes decided on built history: a landing judged into its upstream,
//! and a fork synced from its upstream (target git-model §6). Pure over a
//! [`BuiltSnapshot`]'s Git reads and the tree as built; the actor records the
//! decision as a take step.

use std::collections::{BTreeMap, BTreeSet};

use git2::Oid;

use std::io;
use std::sync::Arc;

use super::built::{BuiltSnapshot, Owners};
use super::format::{self, read_commit_snapshot};
use super::message;
use super::ports::{Blobs, GitCommit};
use super::refs;
use crate::tree_actor::journal::{DecidedFile, TAKE_CHUNK, TakeHead};
use crate::tree_actor::stages::{Timer, Which};
use crate::tree_actor::{Error, Result};
use crate::tree_git::{STREAMED_BLOB, TreeGit};
use agentfs_contracts::TreeId;
use agentfs_contracts::meta::Meta;
use agentfs_forms::Part;
use agentfs_forms::keep::{FileValue, Stores};
use agentfs_lines::{FileImage, Image};
use agentfs_referee::queue;
use agentfs_referee::{EventNumber, MergeFileIdentity, Value};

/// A record's value in one commit, as [`LandedInto`] caches it: the commit, and the record (a
/// file's identity, or none and a directory's path).
type RecordAt = (Oid, Option<MergeFileIdentity>, String);

/// The actor's [`agentfs_referee::Landed`]: whether a save's commit is in `upstream`'s history. That
/// never changes, and every line one save wrote has that save's commit: ask Git once per commit,
/// not once per line (an 8 MiB file is 8,000 lines). A record's writing commit is found from the
/// fork's head as the model finds it: back through each parent holding the same value.
struct LandedInto<'a> {
    repo: &'a TreeGit,
    owners: &'a Owners,
    upstream: Oid,
    reached: BTreeMap<Oid, bool>,
    fork_head: Oid,
    values: &'a mut BTreeMap<RecordAt, Option<Meta>>,
}

impl LandedInto<'_> {
    /// Whether `commit` is in the upstream's history.
    fn reaches(&mut self, commit: Oid) -> Result<bool> {
        if let Some(known) = self.reached.get(&commit) {
            return Ok(*known);
        }
        let answer = self.repo.is_ancestor(commit, self.upstream)?;
        self.reached.insert(commit, answer);
        Ok(answer)
    }

    fn value(&mut self, commit: Oid, record: agentfs_referee::Record<'_>) -> Result<Option<Meta>> {
        let key = match record {
            agentfs_referee::Record::Meta(id) => (commit, Some(id), String::new()),
            agentfs_referee::Record::Dir(path) => (commit, None, path.to_owned()),
        };
        if let Some(known) = self.values.get(&key) {
            return Ok(*known);
        }
        let value = format::meta_of(self.repo, commit, record)?;
        self.values.insert(key, value);
        Ok(value)
    }
}

impl agentfs_referee::Landed for LandedInto<'_> {
    type Error = Error;

    fn landed(&mut self, save: EventNumber) -> Result<bool> {
        let owner = *self.owners.get(&save).ok_or(Error::Format)?;
        self.reaches(owner)
    }

    /// The walk stops at the first commit in the upstream's history: the writing commit is that
    /// one or older, so it is in it too. Only the fork's undecided commits are walked.
    fn record_landed(&mut self, record: agentfs_referee::Record<'_>) -> Result<bool> {
        let mine = self.value(self.fork_head, record)?;
        let mut at = self.fork_head;
        loop {
            if self.reaches(at)? {
                return Ok(true);
            }
            let mut next = None;
            for parent in self.repo.read_commit(at)?.parents {
                if self.value(parent, record)? == mine {
                    next = Some(parent);
                    break;
                }
            }
            match next {
                Some(parent) => at = parent,
                None => return Ok(false),
            }
        }
    }
}

/// One upstream commit a sync can take, the fork's snapshot after it, and the
/// older commits whose files hold lines it keeps (finding 44's last lines).
pub(in crate::tree_actor) struct SyncStep {
    pub(in crate::tree_actor) commit: Oid,
    pub(in crate::tree_actor) snapshot: agentfs_referee::Snapshot,
    pub(in crate::tree_actor) older: Vec<Oid>,
    /// An entry the snapshot leaves out because the rules do not decide it
    /// (`agentfs_referee::Synced::unruled`): this step may not be the one shown.
    pub(in crate::tree_actor) unruled: Option<String>,
}

/// A take as decided: how the head moves, the snapshot it leaves, its
/// collisions, whether its queue entry goes, the commits other than the
/// tree's head whose files hold its lines, and the keys of the tree it read
/// beside those it writes (a landing's directories, rule 14).
pub(in crate::tree_actor) struct Decided {
    pub head: TakeHead,
    pub snapshot: Option<agentfs_referee::Snapshot>,
    pub collisions: Vec<agentfs_referee::Collision>,
    pub entry_done: bool,
    pub sources: Vec<Oid>,
    pub reads: BTreeSet<queue::Key>,
}

/// Where a take's files' bytes are, in its record's `files` order.
///
/// - `Assembled`: the blobs of the files whose lines it keeps, and each
///   file's pieces of them. A version's bytes are the same in every file
///   that holds it, so a judged take's file is written from them without a
///   line's bytes in any map.
/// - `Stored`: each file whole on one commit (a fast-forward's tip, a fork's
///   start commit), read from its store's reader when its bytes are read,
///   one file at a time: naming a file costs its path and two blob ids.
pub(in crate::tree_actor) enum TakeBytes {
    Assembled {
        images: Vec<Box<dyn Image + Send + Sync>>,
        files: Vec<Vec<Part>>,
        /// Each member's record (its length), by identity.
        kept: Vec<(MergeFileIdentity, agentfs_forms::keep::Kept)>,
    },
    Stored {
        repo: TreeGit,
        /// The commit's tree.
        tree: Oid,
        files: Vec<StoredFile>,
        kept: Vec<(MergeFileIdentity, agentfs_forms::keep::Kept)>,
    },
}

/// One file of [`TakeBytes::Stored`]: its path on the commit, its length,
/// its leaf's blob (its value, read again when its bytes are read) and its
/// `files/` blob where the walk saw it.
pub(in crate::tree_actor) struct StoredFile {
    pub path: Box<str>,
    pub len: u64,
    pub leaf: Oid,
    pub blob: Option<Oid>,
}

impl std::fmt::Debug for TakeBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Assembled { images, files, .. } => f
                .debug_struct("TakeBytes::Assembled")
                .field("images", &images.len())
                .field("files", files)
                .finish(),
            Self::Stored { files, .. } => f
                .debug_struct("TakeBytes::Stored")
                .field("files", &files.len())
                .finish(),
        }
    }
}

impl TakeBytes {
    /// Bytes read from each file's store on the commit whose tree is `tree`.
    pub(in crate::tree_actor) fn stored(
        repo: TreeGit,
        tree: Oid,
        files: Vec<StoredFile>,
        kept: Vec<(MergeFileIdentity, agentfs_forms::keep::Kept)>,
    ) -> Self {
        Self::Stored {
            repo,
            tree,
            files,
            kept,
        }
    }

    /// Each member's record (its length), by identity: `TakeRecord.kept`.
    pub(in crate::tree_actor) fn kept(
        &self,
    ) -> Vec<(MergeFileIdentity, agentfs_forms::keep::Kept)> {
        match self {
            Self::Assembled { kept, .. } | Self::Stored { kept, .. } => kept.clone(),
        }
    }

    /// The `index`th file's bytes, in order: what a take places in the
    /// untracked area for a member.
    pub(in crate::tree_actor) fn reader(&self, index: usize) -> Box<dyn io::Read + '_> {
        match self {
            Self::Assembled { images, files, .. } => Box::new(PartsReader {
                images,
                parts: files.get(index).map_or(&[][..], Vec::as_slice),
                at: 0,
                done: 0,
            }),
            Self::Stored {
                repo, tree, files, ..
            } => Box::new(StoredReader {
                repo,
                tree: *tree,
                file: files.get(index),
                image: None,
                at: 0,
            }),
        }
    }

    /// Each file's length, in order.
    pub(in crate::tree_actor) fn lens(&self) -> Vec<u64> {
        match self {
            Self::Assembled { files, .. } => files
                .iter()
                .map(|pieces| pieces.iter().map(|p| p.len).sum())
                .collect(),
            Self::Stored { files, .. } => files.iter().map(|f| f.len).collect(),
        }
    }

    /// The files' bytes in order, in chunks of at most [`TAKE_CHUNK`]: one
    /// chunk in memory at a time, each file read through its reader for
    /// exactly its length.
    pub(in crate::tree_actor) fn chunks(&self) -> impl Iterator<Item = io::Result<Vec<u8>>> + '_ {
        let lens = self.lens();
        let mut index = 0;
        let mut current: Option<(Box<dyn io::Read + '_>, u64)> = None;
        std::iter::from_fn(move || {
            let mut buf = Vec::new();
            while (buf.len() as u64) < TAKE_CHUNK {
                let (reader, left) = match &mut current {
                    Some((reader, left)) if *left > 0 => (reader, left),
                    _ => {
                        let Some(len) = lens.get(index).copied() else {
                            break;
                        };
                        current = Some((self.reader(index), len));
                        index += 1;
                        continue;
                    }
                };
                let n = (*left).min(TAKE_CHUNK - buf.len() as u64);
                let start = buf.len();
                buf.resize(start + n as usize, 0);
                let mut done = 0;
                while done < n as usize {
                    match reader.read(&mut buf[start + done..]) {
                        Ok(0) => return Some(Err(io::ErrorKind::UnexpectedEof.into())),
                        Ok(got) => done += got,
                        Err(e) => return Some(Err(e)),
                    }
                }
                *left -= n;
            }
            (!buf.is_empty()).then_some(Ok(buf))
        })
    }
}

/// One stored file's bytes read in order: its image opened from its store
/// at the first read.
struct StoredReader<'a> {
    repo: &'a TreeGit,
    tree: Oid,
    file: Option<&'a StoredFile>,
    image: Option<Box<dyn Image + Send + Sync>>,
    at: u64,
}

impl StoredReader<'_> {
    /// The file's image: its leaf read again for its value, its store asked.
    fn open(&self, file: &StoredFile) -> Result<Box<dyn Image + Send + Sync>> {
        let value = format::leaf_in(self.repo, &file.path, file.leaf)?.value;
        let images = Blobs::default();
        let at = super::ports::KnownFile::new(self.repo, self.tree, &images, &file.path, file.blob);
        Ok(Stores::new()
            .store(value.keep())
            .bytes(&value, &file.path, &at)?)
    }
}

impl io::Read for StoredReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let Some(file) = self.file else {
            return Ok(0);
        };
        if self.image.is_none() {
            self.image = Some(self.open(file).map_err(io::Error::other)?);
        }
        let Some(image) = &self.image else {
            return Ok(0);
        };
        let n = usize::try_from(file.len.saturating_sub(self.at))
            .unwrap_or(usize::MAX)
            .min(buf.len());
        if n == 0 {
            return Ok(0);
        }
        let got = image.read_at(&mut buf[..n], self.at)?;
        self.at += got as u64;
        Ok(got)
    }
}

/// One file's parts read in order.
struct PartsReader<'a> {
    images: &'a [Box<dyn Image + Send + Sync>],
    parts: &'a [Part],
    /// The part being read, and how much of it is read.
    at: usize,
    done: u64,
}

impl io::Read for PartsReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while let Some(part) = self.parts.get(self.at) {
            if self.done == part.len {
                self.at += 1;
                self.done = 0;
                continue;
            }
            let n = usize::try_from(part.len - self.done)
                .unwrap_or(usize::MAX)
                .min(buf.len());
            let got = self.images[part.source].read_at(&mut buf[..n], part.offset + self.done)?;
            if got == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            self.done += got as u64;
            return Ok(got);
        }
        Ok(0)
    }
}

/// A blob as an image: up to [`STREAMED_BLOB`] read when first read, through
/// the bounded cache of read blobs ([`LazyBlob`]), else streamed by
/// `git cat-file` into an unlinked file of the state area. Naming a blob
/// costs no memory, so a take or an Apply step of any number of files holds
/// at most the cache's budget of their bytes.
pub(in crate::tree_actor) fn blob_image(
    repo: &TreeGit,
    oid: Oid,
) -> Result<Box<dyn Image + Send + Sync>> {
    let len = repo.blob_size(oid)?;
    if len <= STREAMED_BLOB {
        return Ok(Box::new(LazyBlob {
            repo: repo.clone(),
            oid,
            len,
        }));
    }
    Ok(Box::new(LazyFile {
        repo: repo.clone(),
        oid,
        len,
        file: std::sync::Mutex::new(None),
    }))
}

/// A large blob, streamed by `git cat-file` into an unlinked file of the
/// state area at its first read: its length costs a header read only.
struct LazyFile {
    repo: TreeGit,
    oid: Oid,
    len: u64,
    file: std::sync::Mutex<Option<Arc<FileImage>>>,
}

impl LazyFile {
    fn file(&self) -> io::Result<Arc<FileImage>> {
        let mut slot = self
            .file
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(file) = &*slot {
            return Ok(Arc::clone(file));
        }
        let dir = self
            .repo
            .path()
            .parent()
            .ok_or_else(|| io::Error::other(Error::Format))?;
        let file = unlinked_file(dir)?;
        self.repo
            .blob_to(self.oid, &file)
            .map_err(io::Error::other)?;
        let image = Arc::new(FileImage::of(file)?);
        *slot = Some(Arc::clone(&image));
        Ok(image)
    }
}

impl Image for LazyFile {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        if offset >= self.len || buf.is_empty() {
            return Ok(0);
        }
        self.file()?.read_at(buf, offset)
    }
}

/// The most bytes of small blobs held read at once, process-wide: what a
/// take's or an Apply step's reads cost, whatever their number of files.
const READ_BLOBS_BUDGET: u64 = 16 << 20;

/// The small blobs read last, oldest first, and their total length. A blob's
/// id names its bytes in any repository, so one cache serves every volume.
static READ_BLOBS: std::sync::Mutex<ReadBlobs> =
    std::sync::Mutex::new((std::collections::VecDeque::new(), 0));

/// The cached blobs, oldest first, and their total length.
type ReadBlobs = (std::collections::VecDeque<(Oid, Arc<Vec<u8>>)>, u64);

/// A small blob, read from its repository when first read and kept in
/// [`READ_BLOBS`] while it is among the most recently read.
struct LazyBlob {
    repo: TreeGit,
    oid: Oid,
    len: u64,
}

impl LazyBlob {
    /// The blob's bytes: from the cache, else read and cached.
    fn bytes(&self) -> io::Result<Arc<Vec<u8>>> {
        let lock = || {
            READ_BLOBS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        if let Some((_, bytes)) = lock().0.iter().rev().find(|(oid, _)| *oid == self.oid) {
            return Ok(Arc::clone(bytes));
        }
        let bytes = Arc::new(self.repo.read_blob(self.oid).map_err(io::Error::other)?);
        if bytes.len() as u64 != self.len {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut cache = lock();
        cache.1 += self.len;
        cache.0.push_back((self.oid, Arc::clone(&bytes)));
        while cache.1 > READ_BLOBS_BUDGET && cache.0.len() > 1 {
            if let Some((_, old)) = cache.0.pop_front() {
                cache.1 -= old.len() as u64;
            }
        }
        Ok(bytes)
    }
}

impl Image for LazyBlob {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        if offset >= self.len || buf.is_empty() {
            return Ok(0);
        }
        self.bytes()?.as_slice().read_at(buf, offset)
    }
}

/// A new file in `dir` with no name: its space returns when it is dropped.
fn unlinked_file(dir: &std::path::Path) -> io::Result<std::fs::File> {
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    loop {
        let n = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = dir.join(format!(".take-{}-{n}", std::process::id()));
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => {
                std::fs::remove_file(&path)?;
                return Ok(file);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}

/// The bytes of each file `files` leaves, from the files of the same identity
/// in the tree's head and in `sources`: its store's parts of their blobs.
pub(in crate::tree_actor) fn take_bytes(
    snapshot: &BuiltSnapshot,
    tree: TreeId,
    files: &[(MergeFileIdentity, Option<DecidedFile>)],
    sources: &[Oid],
) -> Result<TakeBytes> {
    let repo = snapshot.repo();
    // Each blob is read once, however many commits and files hold it.
    let blobs = Blobs::default();
    let commits = snapshot
        .head(tree)
        .into_iter()
        .chain(sources.iter().copied())
        .map(|commit| Ok((commit, GitCommit::new(repo, commit, &blobs)?)))
        .collect::<Result<Vec<_>>>()?;
    let mut images: Vec<Box<dyn Image + Send + Sync>> = Vec::new();
    let stores = Stores::new();
    let mut out = Vec::new();
    let mut kept = Vec::new();
    for (identity, file) in files {
        let Some(file) = file else {
            continue;
        };
        let mut held = Vec::new();
        for (oid, commit) in &commits {
            if let Some((value, name)) = format::file_of(repo, *oid, *identity)? {
                images.push(stores.store(value.keep()).bytes(&value, &name, commit)?);
                held.push((value, images.len() - 1));
            }
        }
        let sources: Vec<(&FileValue, &dyn Image)> = held
            .iter()
            .map(|(value, at)| (value, &*images[*at] as &dyn Image))
            .collect();
        // A lines value's kind names its store; an opaque value's is the
        // store of the source that shows it.
        let shown: Vec<&FileValue> = held.iter().map(|(value, _)| value).collect();
        let (value, parts) = stores
            .of_decided(&file.value, &shown)?
            .assemble(&file.value, &sources)?;
        if value.needs_record() {
            kept.push((*identity, value.kept().clone()));
        }
        out.push(
            parts
                .into_iter()
                .map(|p| Part {
                    source: held[p.source].1,
                    ..p
                })
                .collect(),
        );
    }
    Ok(TakeBytes::Assembled {
        images,
        files: out,
        kept,
    })
}

/// Whether two snapshots show the same: the same files, each showing the same
/// value ([`Value::shows_the_same`]: the same line versions in the same order)
/// and the same metadata, the same name versions and the same directories.
/// The versions each line version was written over may differ.
fn shows_the_same(a: &agentfs_referee::Snapshot, b: &agentfs_referee::Snapshot) -> bool {
    a.files.len() == b.files.len()
        && a.names.len() == b.names.len()
        && a.dirs == b.dirs
        && a.files.iter().all(|(id, file)| {
            b.files.get(id).is_some_and(|other| {
                other.value.shows_the_same(&file.value) && other.meta == file.meta
            })
        })
        && a.names.iter().all(|(id, history)| {
            b.names
                .get(id)
                .is_some_and(|other| other.head == history.head)
        })
}

pub(in crate::tree_actor) fn prior_decisions(
    repo: &TreeGit,
    mut head: Oid,
) -> Result<agentfs_referee::PriorDecisions> {
    let _timer = Timer::start(Which::PriorDecisions);
    let mut result = BTreeMap::new();
    loop {
        let commit = repo.read_commit(head)?;
        for collision in message::collisions(&commit.message)? {
            result.entry(collision.lost).or_insert(collision.winner);
        }
        match commit.parents.first() {
            Some(parent) => head = *parent,
            None => break,
        }
    }
    Ok(result)
}

/// The plan of one root queue entry: the fork it lands, and the keys it
/// touches, read by walking the entry's commit against its first parent.
pub(in crate::tree_actor) fn plan_landing(
    snapshot: &BuiltSnapshot,
    incoming: Oid,
) -> Result<queue::Plan> {
    let repo = snapshot.repo();
    let commit = repo.read_commit(incoming)?;
    let base = *commit.parents.first().ok_or(Error::Format)?;
    let source = message::tree_of(&commit.message)?.ok_or(Error::Format)?;
    let files = super::fast_forward::plan_keys(repo, base, incoming)?;
    Ok(queue::Plan { source, files })
}

/// A landing of `incoming` into `tree`, whose built snapshot is `mine`, judged
/// whole by `agentfs_referee::land`: what a landing that is no fast-forward
/// (`super::fast_forward`) takes.
pub(in crate::tree_actor) fn decide_landing(
    snapshot: &BuiltSnapshot,
    tree: TreeId,
    mine: &agentfs_referee::Snapshot,
    incoming: Oid,
) -> Result<Decided> {
    let repo = snapshot.repo();
    let current = snapshot.head(tree).ok_or(Error::NotFound)?;
    let incoming_commit = repo.read_commit(incoming)?;
    let base_commit = *incoming_commit.parents.first().ok_or(Error::Format)?;
    // Read with no tree's objects: a file new to `tree` is numbered by the
    // take that lands it (`TakeRecord::numbered`).
    let (base, theirs) = (
        read_commit_snapshot(repo, base_commit)?,
        read_commit_snapshot(repo, incoming)?,
    );
    let prior = prior_decisions(repo, current)?;
    let unsupported = message::unsupported(&incoming_commit.message)?;
    let decision = {
        let _timer = Timer::start(Which::Judge);
        match unsupported.first() {
            Some(path) => agentfs_referee::refuse(mine, &base, &theirs, &prior, path)?,
            None => agentfs_referee::land(mine, &base, &theirs, &prior)?,
        }
    };
    let reads = agentfs_referee::consulted(&base, &theirs)?;
    let head = if base_commit == current && unsupported.is_empty() {
        // Made on the parent's current version: every line replaces the
        // parent's, so nothing collides, and the save itself is the head;
        // unless the crossing rules took part of it out (a lock, an object's
        // delete: docs/trees.md, "Nested repositories"), when it is a landing.
        if !decision.collisions.is_empty() {
            return Err(Error::Format);
        }
        if agentfs_referee::touches(&decision.snapshot, &theirs).is_empty() {
            TakeHead::FastForward {
                to: incoming.to_string(),
            }
        } else {
            TakeHead::Landing {
                incoming: incoming.to_string(),
            }
        }
    } else {
        TakeHead::Landing {
            incoming: incoming.to_string(),
        }
    };
    Ok(Decided {
        head,
        snapshot: Some(decision.snapshot),
        collisions: decision.collisions,
        entry_done: true,
        sources: vec![incoming],
        reads,
    })
}

/// [`queue::cut`] over the upstream commits the fork lacks, oldest first: each is synced
/// and diffed against the last taken (or the fork's own snapshot) with `agentfs_referee::touches`.
pub(in crate::tree_actor) fn plan_sync(
    snapshot: &BuiltSnapshot,
    tree: TreeId,
    upstream: TreeId,
    fork_snapshot: &agentfs_referee::Snapshot,
    open: &BTreeSet<queue::Key>,
) -> Result<queue::Cut<SyncStep>> {
    let repo = snapshot.repo();
    let fork_head = snapshot.head(tree).ok_or(Error::NotFound)?;
    let mut todo = Vec::new();
    let mut cursor = snapshot.head(upstream).ok_or(Error::NotFound)?;
    while !repo.is_ancestor(cursor, fork_head)? {
        todo.push(cursor);
        let commit = repo.read_commit(cursor)?;
        let Some(parent) = commit.parents.first() else {
            break;
        };
        cursor = *parent;
    }
    todo.reverse();
    let mut values = BTreeMap::new();
    queue::cut(todo, open, |last: Option<&SyncStep>, oid| {
        let parent = read_commit_snapshot(repo, oid)?;
        let undecided = agentfs_referee::undecided(
            fork_snapshot,
            &parent,
            &mut LandedInto {
                repo,
                owners: snapshot.owners(),
                upstream: oid,
                reached: BTreeMap::new(),
                fork_head,
                values: &mut values,
            },
        )?;
        let (ended, older) = last_values(repo, &parent, oid, &undecided)?;
        let next = {
            let _timer = Timer::start(Which::SyncMerge);
            agentfs_referee::sync(&parent, fork_snapshot, &undecided, &ended)?
        };
        let current = last.map_or(fork_snapshot, |step| &step.snapshot);
        let keys = agentfs_referee::touches(current, &next.snapshot);
        Ok((
            SyncStep {
                commit: oid,
                snapshot: next.snapshot,
                older,
                unruled: next.unruled,
            },
            keys,
        ))
    })
}

/// The value each file held in the parent's last version of it, for the
/// files the parent at `at` has ended and a fork keeps under an undecided
/// name, and the commits they were read from. The parent's snapshot has no
/// file to read them from (finding 44).
fn last_values(
    repo: &TreeGit,
    parent: &agentfs_referee::Snapshot,
    at: Oid,
    undecided: &agentfs_referee::Undecided,
) -> Result<(BTreeMap<MergeFileIdentity, Value>, Vec<Oid>)> {
    let mut wanted = agentfs_referee::ended_files(parent, undecided)?;
    let mut values = BTreeMap::new();
    let mut older = Vec::new();
    let mut cursor = at;
    while !wanted.is_empty() {
        let Some(previous) = repo.read_commit(cursor)?.parents.first().copied() else {
            break;
        };
        let snapshot = read_commit_snapshot(repo, previous)?;
        let before = wanted.len();
        wanted.retain(|id| match snapshot.files.get(id) {
            Some(file) => {
                values.insert(*id, file.value.clone());
                false
            }
            None => true,
        });
        if wanted.len() < before {
            older.push(previous);
        }
        cursor = previous;
    }
    Ok((values, older))
}

/// Whether a landing of `tree` waits in `upstream`'s queue, as built.
pub(in crate::tree_actor) fn pending_from(
    snapshot: &BuiltSnapshot,
    tree: TreeId,
    upstream: TreeId,
) -> Result<bool> {
    for (_, oid) in snapshot.pointers().under(&refs::queue(upstream)) {
        let commit = snapshot.repo().read_commit(oid)?;
        if message::tree_of(&commit.message)? == Some(tree) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A sync of `tree` to the cut's last change.
pub(in crate::tree_actor) fn decide_sync(
    snapshot: &BuiltSnapshot,
    tree: TreeId,
    upstream: TreeId,
    cut: queue::Cut<SyncStep>,
) -> Result<Decided> {
    let entry_done = !cut.remaining();
    let Some(SyncStep {
        commit: target,
        snapshot: mut synced,
        older,
        unruled,
    }) = cut.into_taken()
    else {
        return Ok(Decided {
            head: TakeHead::Stay,
            snapshot: None,
            collisions: Vec::new(),
            entry_done,
            sources: Vec::new(),
            reads: BTreeSet::new(),
        });
    };
    // The step shown is one the rules do not decide: the sync waits for the
    // upstream to decide the fork's change, as the model stops there.
    if let Some(path) = unruled {
        return Err(Error::Unruled { path });
    }
    let parent = read_commit_snapshot(snapshot.repo(), target)?;
    // R6.1: a sync that can fast-forward does. It can when nothing of the fork waits
    // for the upstream and the sync shows what the upstream's commit shows (the
    // model's `World::sync`). The fork then takes that commit's line maps and names,
    // so a version the upstream decided against stays in history only (finding 51).
    let head = if shows_the_same(&parent, &synced) && !pending_from(snapshot, tree, upstream)? {
        for (id, file) in &mut synced.files {
            if let Some(theirs) = parent.files.get(id) {
                file.value = theirs.value.clone();
            }
        }
        synced.names = parent.names.clone();
        TakeHead::FastForward {
            to: target.to_string(),
        }
    } else {
        TakeHead::Sync {
            target: target.to_string(),
        }
    };
    let mut sources = vec![target];
    sources.extend(older);
    Ok(Decided {
        head,
        snapshot: Some(synced),
        collisions: Vec::new(),
        entry_done,
        sources,
        reads: BTreeSet::new(),
    })
}

/// Whether the file at `path` never crosses between two trees (a git lock,
/// a temporary object: `agentfs_referee::crossing`), judged against a tree
/// whose files and directories `has_file` and `has_dir` answer: the bare
/// repositories are the directories holding a file `HEAD`, a directory
/// `objects` and a directory `refs`, as the landing rules find them.
pub(in crate::tree_actor) fn never_crosses(
    path: &str,
    has_file: impl Fn(&str) -> bool,
    has_dir: impl Fn(&str) -> bool,
) -> bool {
    use agentfs_referee::crossing::{Crossing, crossing};
    let joined = |dir: &str, name: &str| {
        if dir.is_empty() {
            name.to_owned()
        } else {
            format!("{dir}/{name}")
        }
    };
    crossing(path, |dir| {
        has_file(&joined(dir, "HEAD"))
            && has_dir(&joined(dir, "objects"))
            && has_dir(&joined(dir, "refs"))
    }) == Crossing::Never
}

/// `snapshot` with every live file at a path that never crosses taken out,
/// its name with it, and those files' paths: what a new fork's start holds
/// of a commit (the owner's lock rule; docs/trees.md, "Forks").
///
/// # Errors
///
/// [`Error::Format`] for a name history that does not read.
#[cfg(feature = "oracle")]
pub(in crate::tree_actor) fn without_never(
    snapshot: &agentfs_referee::Snapshot,
) -> Result<(agentfs_referee::Snapshot, Vec<String>)> {
    let mut live = BTreeMap::new();
    for id in snapshot.files.keys() {
        if let Some(path) = snapshot
            .names
            .get(id)
            .map(agentfs_referee::NameHistory::path)
            .transpose()?
            .flatten()
        {
            live.insert(path.to_owned(), *id);
        }
    }
    let has_dir = |dir: &str| snapshot.dirs.contains_key(dir);
    let mut out = snapshot.clone();
    let mut locks = Vec::new();
    for (path, id) in &live {
        if never_crosses(path, |p| live.contains_key(p), has_dir) {
            out.files.remove(id);
            out.names.remove(id);
            locks.push(path.clone());
        }
    }
    Ok((out, locks))
}
