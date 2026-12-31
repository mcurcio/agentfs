//! The builder: makes each durable step's commits behind the call path, on
//! its own thread (docs/trees.md, "History trails the files"; git-model §12).
//!
//! It reads the journal's durable records from its own cursor, replays each
//! step on the built trees with the transitions the actor ran at the call
//! ([`Shape::apply`], [`pages::close_calls`], [`Call::apply`]), feeds the
//! commits to one `git fast-import` per batch, and installs the batch in this
//! order: pack, then index (git's own), the pack files and directory fsynced,
//! then the built-log entry fsynced. Only then are refs, `config` and the
//! checkouts copied and the built event sent. It decides nothing: outcomes,
//! dates and take decisions are in the records. A save is built from its
//! recorded layout: when the builder's own replay of it does not match, the
//! commit is flagged and building goes on ([`super::verify`]); only a layout
//! that cannot be laid (`Disagrees`) stops building with the alarm.
//!
//! A rename comes after its file's earlier saves (docs/trees.md, "Pending
//! saves"): each save of the file begun before the rename (a directory's,
//! of every file under it) is built just ahead of it, at its own event and
//! date and the file's old name, and passed over when its record is reached.
//! A batch never ends between the two; one that meets such a rename before
//! the save is durable ends just before it and waits for the next request.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Bound;

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use agentfs_contracts::pod::{PodContext, WriterAt};
use agentfs_contracts::volume::VolumeIdentity;
use git2::Oid;

use super::built::{BuildError, BuiltObjects, History, Owners};
use super::built_log::{BuiltEntry, BuiltLog, BuiltValue};
use super::feed::{BuildRef, CommitSpec, Edit, Feed, Parent};
use super::format::{self, BlobRef};
use super::message::{self, Action, Message};
use super::ports::{AlignDiffer, BlobOf};
use super::upstreams::Upstreams;
use super::verify::{self, Evidence, Flag, Inputs, Verification};
use super::{Objects, TreeMoved, checkout, objects_after, objects_of, refs};
use crate::tree_actor::journal::durable::{Durability, RecordNo};
use crate::tree_actor::journal::readback::CallReader;
use crate::tree_actor::journal::segment::{FramePos, Relocations, Segment};
use crate::tree_actor::journal::{
    ApplyRecord, At, Change, Entry, ForkStart, Frame, PagePiece, PointGroup, PointMember,
    PointerChange, Record, RowRecord, SaveOutcome, Tail, TakeHead, TakeRecord, Target, chunk_map,
    chunk_maps, frame_at, link_map, runs_from_frame, take_chunks,
};
use crate::tree_actor::pointers::Pointers;
use crate::tree_actor::recording::file_map::{BaseFile, Source};
use crate::tree_actor::recording::layout::{Layout, Positions};
use crate::tree_actor::recording::{Call, FileMap, pages};
use crate::tree_actor::stages::{Timer, Which};
use crate::tree_actor::tree::{FileBytes, Tree, TreeFile};
use crate::tree_actor::{Error, Result};
use crate::tree_git::{RefUpdate, TreeGit};
use agentfs_contracts::TreeId;
use agentfs_contracts::forms::Form;
use agentfs_forms::Ranges;
use agentfs_forms::keep::{Changed, FileValue, Prior, Stores};
use agentfs_referee::queue::Key;
use agentfs_referee::{EventNumber, MergeFileIdentity, NameHistory, NameVersion};

/// The most steps one batch builds: a batch's built event wakes the lag gate,
/// so a long backlog is built in slices that each end in one.
pub(super) const MAX_BATCH_STEPS: usize = 256;

/// Where a reader stands: a segment and a byte in it.
type ReadAt = (Arc<Segment>, u64);

/// The builder's own reader of the journal: frames after its cursor, through
/// the durable mark, along the segments in order. A segment it holds stays
/// readable after compaction drops it; carried frames and checkpoints number
/// at or below the cursor and are passed over.
pub(in crate::tree_actor) struct JournalReader {
    durability: Arc<Durability>,
    salt: u32,
    segment: Arc<Segment>,
    offset: u64,
    cursor: RecordNo,
}

impl JournalReader {
    /// A reader of the journal whose cursor is `cursor`: the next read starts
    /// after it. A segment is named by its first record, so the last one that
    /// starts at or before that read holds it, and none before is read.
    pub fn open(durability: Arc<Durability>, salt: u32, cursor: RecordNo) -> Result<Self> {
        let segments = durability.table();
        let segment = segments
            .iter()
            .rev()
            .find(|segment| segment.first() <= cursor.next())
            .or(segments.first())
            .cloned()
            .ok_or(Error::CorruptJournal(0))?;
        let mut reader = Self {
            durability,
            salt,
            segment,
            offset: 0,
            cursor,
        };
        // Past every frame at or below the cursor.
        loop {
            match frame_at(&reader.segment, reader.offset, salt, cursor)? {
                At::Frame(_, len) => reader.offset += len,
                At::Later => break,
                At::End => {
                    if !reader.next_segment() {
                        break;
                    }
                }
            }
        }
        Ok(reader)
    }

    /// The segment after `segment`, if the journal has one.
    fn segment_after(&self, segment: &Segment) -> Option<Arc<Segment>> {
        let first = segment.first();
        self.durability
            .segments()
            .into_iter()
            .find(|s| s.first() > first)
    }

    /// Moves to the segment after the one read, if the journal has one.
    fn next_segment(&mut self) -> bool {
        match self.segment_after(&self.segment) {
            Some(next) => {
                self.segment = next;
                self.offset = 0;
                true
            }
            None => false,
        }
    }

    /// Each frame after the cursor from `from` on, through `through` and
    /// never past the durable mark, handed to `each` until it answers
    /// false; returns where the reading stopped. Moves nothing.
    fn scan(
        &self,
        (mut segment, mut offset): ReadAt,
        through: RecordNo,
        mut each: impl FnMut(Frame) -> bool,
    ) -> Result<ReadAt> {
        // A record past the mark may yet be torn: nothing is built from it.
        let through = through.min(self.durability.mark());
        loop {
            match frame_at(&segment, offset, self.salt, through)? {
                At::Frame(frame, len) => {
                    offset += len;
                    if frame.0.seq > self.cursor && !each(*frame) {
                        break;
                    }
                }
                At::Later => break,
                At::End => match self.segment_after(&segment) {
                    Some(next) => {
                        segment = next;
                        offset = 0;
                    }
                    None => break,
                },
            }
        }
        Ok((segment, offset))
    }

    /// Frames after the cursor through `through`, never past the durable
    /// mark, stopping after `max_steps` steps, and where they end. The cursor
    /// moves only at [`JournalReader::advance`].
    pub fn read(&mut self, through: RecordNo, max_steps: usize) -> Result<(Vec<Frame>, ReadAt)> {
        self.read_from((Arc::clone(&self.segment), self.offset), through, max_steps)
    }

    /// [`JournalReader::read`] from `from`, where an earlier read ended.
    fn read_from(
        &self,
        from: ReadAt,
        through: RecordNo,
        max_steps: usize,
    ) -> Result<(Vec<Frame>, ReadAt)> {
        let mut frames = Vec::new();
        if max_steps == 0 {
            return Ok((frames, from));
        }
        let mut steps = 0;
        let end = self.scan(from, through, |frame| {
            steps += usize::from(matches!(frame.0.entry, Entry::Step { .. }));
            frames.push(frame);
            steps < max_steps
        })?;
        Ok((frames, end))
    }

    /// The frames of each handle's save step and the `Entry::Bytes` records
    /// just before it (`SaveOutcome::Saved { chunks }` of them), and every
    /// `PageWrite` before the last of those steps, in record order: read
    /// forward from the reader's position through `through` (never past the
    /// durable mark), without moving the cursor. `Ok(None)` where any
    /// handle's save step is not durable yet. What a rename's earlier saves
    /// are built from ahead of it (docs/trees.md, "Pending saves").
    fn saves_ahead(&self, handles: &[u64], through: RecordNo) -> Result<Option<Vec<Frame>>> {
        let mut left: BTreeSet<u64> = handles.iter().copied().collect();
        let mut found = Vec::new();
        // The run of chunk records just read: a save's are right before it.
        let mut chunks: Vec<Frame> = Vec::new();
        self.scan((Arc::clone(&self.segment), self.offset), through, |frame| {
            match &frame.0.entry {
                Entry::Bytes => {
                    chunks.push(frame);
                    return true;
                }
                Entry::PageWrite { .. } => found.push(frame),
                Entry::Step {
                    change:
                        Change::Save {
                            handle, outcome, ..
                        },
                    ..
                } if left.remove(handle) => {
                    let n = match outcome {
                        SaveOutcome::Saved { chunks, .. } => {
                            usize::try_from(*chunks).unwrap_or(usize::MAX)
                        }
                        _ => 0,
                    };
                    let from = chunks.len().saturating_sub(n);
                    found.extend(chunks.drain(from..));
                    found.push(frame);
                }
                _ => {}
            }
            chunks.clear();
            !left.is_empty()
        })?;
        Ok(left.is_empty().then_some(found))
    }

    /// The batch read up to `end`, through `through`, is built.
    pub fn advance(&mut self, end: ReadAt, through: RecordNo) {
        (self.segment, self.offset) = end;
        self.cursor = self.cursor.max(through);
    }

    /// A batch that stopped short of a rename is built through `through`:
    /// the cursor moves, the position stays, and the next read passes over
    /// the frames at or below the cursor again.
    fn advance_cursor(&mut self, through: RecordNo) {
        self.cursor = self.cursor.max(through);
    }
}

/// A write-open as the builder knows it.
#[derive(Clone)]
struct BuildOpen {
    tree: TreeId,
    object: u64,
    calls: imbl::Vector<(u64, Call, FramePos)>,
}

/// What the builder has built: the trees with line maps and name histories,
/// the pointers as built (a batch's own commits as marks until it finishes),
/// the live opens' calls and page writes.
///
/// Every map that grows with the volume is persistent, so a batch's copy
/// (`next = state.clone()`) is O(1) and shares every node it does not
/// change: a batch allocates in proportion to its own steps, and a failed
/// batch is still dropped whole.
#[derive(Clone)]
pub(in crate::tree_actor) struct BuildState {
    trees: imbl::OrdMap<TreeId, Tree>,
    /// O(refs), copied as it is.
    pointers: Pointers<Parent>,
    upstreams: Upstreams,
    opens: imbl::OrdMap<u64, BuildOpen>,
    pages: imbl::OrdMap<(TreeId, u64), imbl::Vector<(u64, pages::Run)>>,
    /// Each direct save's commit, as built: History's snapshot, shared.
    owners: Owners,
    /// Each step's head, for a later record naming it (`Target::Step`).
    heads: imbl::OrdMap<RecordNo, Parent>,
    /// Test builds with the oracle armed: trees whose head moved to a commit
    /// the builder did not write (a fast-forward, a fork's start), whose
    /// next commit the oracle checks against a whole listing.
    #[cfg(feature = "oracle")]
    listed: imbl::OrdSet<TreeId>,
    /// Each tree's object numbers as built, as History publishes them.
    objects: BuiltObjects,
    /// Chunk records no take has taken yet.
    bytes: imbl::Vector<(u64, Tail)>,
    /// Each point's batches no point step has read yet, in order.
    points: imbl::OrdMap<u64, imbl::Vector<Tail>>,
    /// Files whose built map still reads journal frames: what rebase visits.
    framed: imbl::OrdSet<(TreeId, u64)>,
    /// Closes begun whose save step is not applied yet, by file: the handles
    /// in close order. A rename of the file builds their saves ahead of it.
    begun: imbl::OrdMap<(TreeId, u64), imbl::Vector<u64>>,
    /// Records already applied ahead of their place: a save step built ahead
    /// of a rename, the `Entry::Bytes` records its layout reads and the
    /// file's page writes before it. Passed over when reached in order;
    /// empty at every built point.
    ahead: imbl::OrdSet<RecordNo>,
}

/// A map for a file the builder's state just took: a save, a create, a take.
fn saved_map(map: FileMap, step: u64) -> FileMap {
    let mut map = map;
    map.saved_at(RecordNo::new(step));
    map
}

/// One batch's packer and what it fed.
struct Batch<'a> {
    repo: &'a TreeGit,
    marks: &'a Path,
    feed: Option<Feed>,
    /// Blobs fed this batch, by the bytes they hold: where each one's id goes
    /// and its mark. Never the file: a batch may save one file many times,
    /// and each version's line map is as long as its history.
    blobs: HashMap<*const OnceLock<Oid>, (Arc<OnceLock<Oid>>, u64)>,
    /// Every `Target::Step` the batch's records name, resolved.
    values: Vec<(RecordNo, String, Parent)>,
    /// The last commit each scratch ref got.
    scratch: BTreeMap<BuildRef, u64>,
    /// This batch's direct saves, by their commit's mark: History's owners
    /// once the pack is installed.
    owners: BTreeMap<EventNumber, u64>,
    /// A fork made or dropped: `config`'s branch merges change.
    forked: bool,
    /// Trees whose names or objects a step moved.
    moved: BTreeSet<TreeId>,
    /// Files whose map a step replaced: History hands the new maps to the actor.
    files: BTreeSet<(TreeId, u64)>,
    /// This batch's flagged saves, by their commit's mark.
    flags: Vec<Flagged>,
}

/// A save the batch flagged: its commit's mark, what its log line and its
/// evidence say, and when it was recorded.
struct Flagged {
    mark: u64,
    step: RecordNo,
    tree: TreeId,
    path: String,
    flag: Flag,
    evidence: Evidence,
    at_ns: u64,
}

impl Batch<'_> {
    fn feed(&mut self) -> Result<&mut Feed> {
        if self.feed.is_none() {
            self.feed = Some(Feed::start(self.repo, self.marks).map_err(build_error)?);
        }
        self.feed
            .as_mut()
            .ok_or_else(|| Error::Io(std::io::Error::other("no feed")))
    }

    /// Bytes a store writes as a blob of their own: a piece.
    fn blob_bytes(&mut self, bytes: &[u8]) -> Result<BlobRef> {
        let mark = self
            .feed()?
            .blob_from(bytes.len() as u64, bytes)
            .map_err(build_error)?;
        Ok(BlobRef::Mark(mark))
    }

    fn blob(&mut self, file: &Arc<TreeFile>) -> Result<BlobRef> {
        if let Some(oid) = file.bytes.known_blob() {
            return Ok(BlobRef::Stored(oid));
        }
        let key = file.bytes.bytes_key();
        if let Some((_, mark)) = self.blobs.get(&key) {
            return Ok(BlobRef::Mark(*mark));
        }
        let mark = self
            .feed()?
            .blob_from(file.bytes.len(), file.bytes.reader())
            .map_err(build_error)?;
        self.blobs.insert(key, (file.bytes.blob_slot(), mark));
        Ok(BlobRef::Mark(mark))
    }
}

/// A build failure as the actor's error, carried out of the batch.
fn build_error(e: BuildError) -> Error {
    Error::Io(std::io::Error::other(BuildFailure(e)))
}

#[derive(Debug)]
struct BuildFailure(BuildError);

impl std::fmt::Display for BuildFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for BuildFailure {}

/// The build error an actor error stands for.
fn to_build_error(e: Error) -> BuildError {
    if let Error::Io(io) = &e
        && let Some(inner) = io.get_ref()
        && let Some(BuildFailure(error)) = inner.downcast_ref::<BuildFailure>()
    {
        return error.clone();
    }
    e.into()
}

fn disagrees(step: u64) -> Error {
    build_error(BuildError::Disagrees(RecordNo::new(step)))
}

/// A commit's edits with each carried entry resolved against its first
/// parent, `base`: the entry the base holds at the path, as it is. Over a
/// parent of this batch (a mark, not yet readable) an edit commit already
/// holds what its parent holds, and the carry is dropped; a whole commit,
/// which empties its parent's tree first, cannot carry from one. A carry
/// the base cannot meet fails the batch: history never records bytes it
/// was not given.
fn carried(
    repo: &TreeGit,
    edits: Vec<Edit>,
    base: Option<&Parent>,
    whole: bool,
) -> Result<Vec<Edit>> {
    if !edits.iter().any(|e| matches!(e, Edit::Carry { .. })) {
        return Ok(edits);
    }
    let tree = match base {
        Some(Parent::Built(oid)) => Some(repo.read_commit(*oid)?.tree),
        Some(Parent::Mark(_)) if !whole => None,
        _ => return Err(Error::Format),
    };
    let mut out = Vec::with_capacity(edits.len());
    for edit in edits {
        match (edit, tree) {
            (Edit::Carry { .. }, None) => {}
            (Edit::Carry { path }, Some(tree)) => {
                let (oid, mode) = format::lookup_entry(repo, tree, &path)?.ok_or(Error::Format)?;
                out.push(Edit::Stored { path, oid, mode });
            }
            (edit, _) => out.push(edit),
        }
    }
    Ok(out)
}

/// A recorded layout that could not be read or laid: [`disagrees`]; any
/// other failure as it is.
fn unlaid(e: Error, step: u64) -> Error {
    match e {
        Error::Format => disagrees(step),
        e => e,
    }
}

impl BuildState {
    /// Moves every position the state holds (live opens' calls, held page
    /// writes, take chunks, file maps) to where compaction carried its
    /// frame, letting go of the dropped segments.
    ///
    /// Only a file in `framed` reads frames, so only those maps are visited,
    /// and only what moved is changed (a persistent map copies what changes).
    fn relocate(&mut self, moved: &Relocations) {
        let carried = |pos: &FramePos| pos.relocated(moved).is_some();
        let opens: Vec<u64> = self
            .opens
            .iter()
            .filter(|(_, open)| open.calls.iter().any(|(_, _, pos)| carried(pos)))
            .map(|(handle, _)| *handle)
            .collect();
        for handle in opens {
            if let Some(open) = self.opens.get_mut(&handle) {
                for (_, _, pos) in open.calls.iter_mut() {
                    pos.relocate(moved);
                }
            }
        }
        let held: Vec<(TreeId, u64)> = self
            .pages
            .iter()
            .filter(|(_, runs)| runs.iter().any(|(_, run)| carried(&run.at)))
            .map(|(key, _)| *key)
            .collect();
        for key in held {
            if let Some(runs) = self.pages.get_mut(&key) {
                for (_, run) in runs.iter_mut() {
                    run.at.relocate(moved);
                }
            }
        }
        if self.bytes.iter().any(|(_, tail)| carried(&tail.pos)) {
            for (_, tail) in self.bytes.iter_mut() {
                tail.pos.relocate(moved);
            }
        }
        let points: Vec<u64> = self
            .points
            .iter()
            .filter(|(_, tails)| tails.iter().any(|tail| carried(&tail.pos)))
            .map(|(point, _)| *point)
            .collect();
        for point in points {
            if let Some(tails) = self.points.get_mut(&point) {
                for tail in tails.iter_mut() {
                    tail.pos.relocate(moved);
                }
            }
        }
        let framed: Vec<(TreeId, u64)> = self.framed.iter().copied().collect();
        for (tree, object) in framed {
            let Some(t) = self.trees.get(&tree) else {
                continue;
            };
            let Some(file) = t.files.get(&object) else {
                continue;
            };
            let mut map = (*file.bytes).clone();
            if map.relocate(moved) {
                let relocated = Arc::new(file.with_map(map));
                if let Some(t) = self.trees.get_mut(&tree) {
                    t.files.insert(object, relocated);
                }
            }
        }
    }

    /// The state at a built point: the trees its pointers' heads hold, the
    /// opens, calls, page writes and take chunks live then.
    #[allow(
        clippy::too_many_arguments,
        reason = "what a start reads, passed through"
    )]
    pub(in crate::tree_actor) fn at(
        trees: BTreeMap<TreeId, Tree>,
        pointers: &Pointers,
        upstreams: Upstreams,
        opens: &BTreeMap<u64, crate::tree_actor::journal::FoldedOpen>,
        pages: BTreeMap<(TreeId, u64), Vec<(u64, pages::Run)>>,
        (bytes, points): (Vec<(u64, Tail)>, &[PendingBatch]),
        owners: &Owners,
        heads: BTreeMap<RecordNo, Oid>,
    ) -> Result<Self> {
        let mut trees = trees;
        let objects = trees
            .iter()
            .map(|(id, tree)| Ok((*id, objects_of(&tree.shape)?)))
            .collect::<Result<_>>()?;
        for folded in opens.values() {
            if folded.open.anonymous {
                trees
                    .get_mut(&folded.open.tree)
                    .ok_or(Error::Format)?
                    .add_anonymous(
                        folded.open.object,
                        folded.open.meta.ok_or(Error::Format)?,
                        0,
                    );
            }
        }
        // Each open whose close has begun, in close order.
        let mut closing: Vec<(RecordNo, u64, TreeId, u64)> = opens
            .iter()
            .filter_map(|(handle, folded)| {
                let open = &folded.open;
                Some((open.close_begun?, *handle, open.tree, open.object))
            })
            .collect();
        closing.sort_unstable();
        let begun = closing.into_iter().fold(
            imbl::OrdMap::new(),
            |mut begun: imbl::OrdMap<(TreeId, u64), imbl::Vector<u64>>,
             (_, handle, tree, object)| {
                begun.entry((tree, object)).or_default().push_back(handle);
                begun
            },
        );
        let framed = trees
            .iter()
            .flat_map(|(id, tree)| {
                tree.files
                    .iter()
                    .filter(|(_, file)| file.bytes.on_frames())
                    .map(|(object, _)| (*id, *object))
            })
            .collect();
        Ok(Self {
            trees: trees.into_iter().collect(),
            pointers: Pointers::new(
                pointers
                    .iter()
                    .map(|(name, oid)| (name.clone(), Parent::Built(*oid)))
                    .collect(),
            ),
            upstreams,
            opens: opens
                .iter()
                .map(|(handle, folded)| {
                    (
                        *handle,
                        BuildOpen {
                            tree: folded.open.tree,
                            object: folded.open.object,
                            calls: folded.calls.iter().cloned().collect(),
                        },
                    )
                })
                .collect(),
            pages: pages
                .into_iter()
                .map(|(key, runs)| (key, imbl::Vector::from(runs)))
                .collect(),
            owners: owners.clone(),
            heads: heads
                .into_iter()
                .map(|(step, oid)| (step, Parent::Built(oid)))
                .collect(),
            #[cfg(feature = "oracle")]
            listed: imbl::OrdSet::new(),
            objects,
            bytes: bytes.into_iter().collect(),
            points: points
                .iter()
                .fold(imbl::OrdMap::new(), |mut points, (point, _, tail)| {
                    points.entry(*point).or_default().push_back(tail.clone());
                    points
                }),
            framed,
            begun,
            ahead: imbl::OrdSet::new(),
        })
    }

    fn tree(&self, tree: TreeId) -> Result<&Tree> {
        self.trees.get(&tree).ok_or(Error::Format)
    }

    /// Each tree's objects as built: the published map, else (a tree no
    /// batch has moved yet) its shape's.
    fn objects_of_tree(&self, tree: TreeId, t: &Tree) -> Result<Objects> {
        match self.objects.get(&tree) {
            Some(objects) => Ok(objects.clone()),
            None => objects_of(&t.shape),
        }
    }

    /// What `next`, this state after a batch, moved of each tree's object
    /// numbers and locals: the built-log entry's `moved`. Visits the diffs of
    /// the persistent maps only (O(trees) plus what moved).
    fn moved_to(&self, next: &Self) -> Result<Vec<TreeMoved>> {
        let trees: BTreeSet<TreeId> = self
            .trees
            .keys()
            .chain(next.trees.keys())
            .copied()
            .collect();
        let mut moved = Vec::new();
        for tree in trees {
            let before = match self.trees.get(&tree) {
                Some(t) => Some((t, self.objects_of_tree(tree, t)?)),
                None => None,
            };
            let after = match next.trees.get(&tree) {
                Some(t) => Some((t, next.objects_of_tree(tree, t)?)),
                None => None,
            };
            let change = TreeMoved::between(
                tree,
                before.as_ref().map(|(t, o)| (&t.shape, o)),
                after.as_ref().map(|(t, o)| (&t.shape, o)),
            )?;
            // The unit tests' check, at every batch: the moves carry the
            // before-state's objects and locals to the after-state's.
            #[cfg(test)]
            {
                let (mut objects, mut locals) = (BTreeMap::new(), BTreeMap::new());
                if let Some((t, _)) = &before {
                    objects.insert(tree, objects_of(&t.shape)?);
                    locals.insert(tree, t.shape.locals());
                }
                if let Some(change) = &change {
                    change.apply(&mut objects, &mut locals)?;
                }
                let (mut want_objects, mut want_locals) = (BTreeMap::new(), BTreeMap::new());
                if let Some((t, _)) = &after {
                    want_objects.insert(tree, objects_of(&t.shape)?);
                    want_locals.insert(tree, t.shape.locals());
                }
                assert_eq!(
                    (objects, locals),
                    (want_objects, want_locals),
                    "{tree}: a batch's moves disagree with its trees"
                );
            }
            moved.extend(change);
        }
        Ok(moved)
    }

    fn head(&self, tree: TreeId) -> Result<Parent> {
        self.pointers.get(&refs::branch(tree)).ok_or(Error::Format)
    }

    /// One record of a batch.
    fn apply(
        &mut self,
        record: &Record,
        tail: &Tail,
        ctx: &Context<'_>,
        batch: &mut Batch<'_>,
    ) -> Result<()> {
        let seq = record.seq.get();
        if self.ahead.remove(&record.seq).is_some() {
            return match &record.entry {
                Entry::Step {
                    change,
                    pointers,
                    rows,
                    ..
                } => self.reached(record, change, rows, pointers, ctx, batch),
                // Its runs were applied with the save built ahead; its times
                // move here, in record order, as the actor moved them.
                Entry::PageWrite { tree, object, .. } => {
                    self.written(tree.parse::<TreeId>()?, *object, record.at_ns);
                    Ok(())
                }
                // Applied with the save built ahead.
                _ => Ok(()),
            };
        }
        match &record.entry {
            Entry::Checkpoint { .. } => return Err(Error::Format),
            Entry::Open { tree, object, .. } => {
                let tree = tree.parse::<TreeId>()?;
                self.opened(seq, tree, *object);
            }
            Entry::AnonymousOpen { tree, meta, .. } => {
                let tree = tree.parse::<TreeId>()?;
                self.trees
                    .get_mut(&tree)
                    .ok_or(Error::Format)?
                    .add_anonymous(seq, *meta, record.at_ns);
                self.opened(seq, tree, seq);
            }
            Entry::Call { handle, call } => {
                call.check_tail(tail.len)?;
                let open = self.opens.get_mut(handle).ok_or(Error::Format)?;
                open.calls.push_back((seq, call.clone(), tail.pos.clone()));
                let (tree, object) = (open.tree, open.object);
                self.written(tree, object, record.at_ns);
            }
            // A close's start builds nothing: its save step does, ahead of
            // a rename of its file.
            Entry::CloseBegun { handle } => {
                if let Some(open) = self.opens.get(handle) {
                    self.begun
                        .entry((open.tree, open.object))
                        .or_default()
                        .push_back(*handle);
                }
            }
            Entry::PageWrite { tree, object, runs } => {
                let tree = tree.parse::<TreeId>()?;
                self.written(tree, *object, record.at_ns);
                self.pages
                    .entry((tree, *object))
                    .or_default()
                    .extend(runs_from_frame(runs, tail)?.into_iter().map(|r| (seq, r)));
            }
            Entry::Bytes => self.bytes.push_back((seq, tail.clone())),
            Entry::PointBytes { point } => self
                .points
                .entry(*point)
                .or_default()
                .push_back(tail.clone()),
            Entry::Step {
                by,
                change,
                pointers,
                rows,
            } => self.step(record, tail, by, (change, rows), pointers, ctx, batch)?,
            // The builder's pointers are built values already; a group's
            // adoption builds nothing (its first point does).
            Entry::Switch { .. } | Entry::Group { .. } => {}
        }
        Ok(())
    }

    /// A call or page write changed `object`'s bytes at `at_ns`: its times
    /// move as the actor moved them at the call
    /// ([`crate::tree_actor::tree::Shape::written`]), so a checkpoint's
    /// locals and the actor's rebuilt trees hold them.
    fn written(&mut self, tree: TreeId, object: u64, at_ns: u64) {
        if let Some(t) = self.trees.get_mut(&tree) {
            t.shape.written(object, at_ns);
        }
    }

    fn opened(&mut self, handle: u64, tree: TreeId, object: u64) {
        self.opens.insert(
            handle,
            BuildOpen {
                tree,
                object,
                calls: imbl::Vector::new(),
            },
        );
        self.pages.entry((tree, object)).or_default();
    }

    /// A commit of the tree as it now is over `parents`: the edits of the
    /// paths and identities in `changed`. The built tree is its head's tree
    /// whatever moved the head (a fast-forward's tip, a fork's start), so
    /// no commit lists the whole tree.
    #[allow(
        clippy::too_many_arguments,
        reason = "the commit's parts, passed through"
    )]
    fn commit(
        &mut self,
        tree: TreeId,
        parents: &[Parent],
        changed: &BTreeSet<Key>,
        message: &str,
        at_ns: u64,
        batch: &mut Batch<'_>,
    ) -> Result<Parent> {
        let after = self.trees.get(&tree).ok_or(Error::Format)?;
        #[cfg(feature = "oracle")]
        if self.listed.contains(&tree) {
            self.listed.remove(&tree);
            let parent = match parents.first() {
                Some(Parent::Built(oid)) => Some(*oid),
                _ => None,
            };
            crate::tree_actor::oracle::whole_listing(batch.repo, after, parent, changed)?;
        }
        let edits = format::edits(after, Some(changed), |of| match of {
            BlobOf::File(file) => batch.blob(file),
            BlobOf::Bytes(bytes) => batch.blob_bytes(bytes),
        })?;
        let edits = carried(batch.repo, edits, parents.first(), false)?;
        // A tree that holds a keyed entry is `envelope-4`'s, one that holds
        // a member's pieces `envelope-3`'s.
        let message = &message::with_envelope(message, after.envelope());
        let mark = batch
            .feed()?
            .commit(&CommitSpec {
                on: BuildRef::Tree(tree),
                parents,
                at_ns,
                message,
                edits: &edits,
            })
            .map_err(build_error)?;
        batch.scratch.insert(BuildRef::Tree(tree), mark);
        Ok(Parent::Mark(mark))
    }

    /// Each row of a step, in order, as an event commit over its chain's
    /// tip in the batch (none: a root commit), dated by the step's record.
    /// Returns each chain's last commit in this step.
    fn commit_rows(
        &mut self,
        record: &Record,
        rows: &[RowRecord],
        ctx: &Context<'_>,
        batch: &mut Batch<'_>,
    ) -> Result<BTreeMap<String, Parent>> {
        let mut tips = BTreeMap::new();
        for row in rows {
            let chain = refs::chain_of_row(&row.chain).ok_or(Error::Format)?;
            let message = Message::Row {
                row,
                chain,
                event: EventNumber::new(record.seq.get()),
            }
            .render(ctx.identity)?;
            let parents: Vec<Parent> = self.pointers.get(&row.chain).into_iter().collect();
            let mark = batch
                .feed()?
                .commit(&CommitSpec {
                    on: BuildRef::Rows,
                    parents: &parents,
                    at_ns: record.at_ns,
                    message: &message,
                    edits: &format::row_edits(&row.row),
                })
                .map_err(build_error)?;
            batch.scratch.insert(BuildRef::Rows, mark);
            self.pointers.set(&row.chain, Some(Parent::Mark(mark)));
            tips.insert(row.chain.clone(), Parent::Mark(mark));
        }
        Ok(tips)
    }

    /// A direct step's commit over the tree's head.
    fn commit_direct(
        &mut self,
        tree: TreeId,
        changed: &BTreeSet<Key>,
        message: &str,
        at_ns: u64,
        batch: &mut Batch<'_>,
    ) -> Result<Parent> {
        let parent = self.head(tree)?;
        self.commit(tree, &[parent], changed, message, at_ns, batch)
    }

    fn tree_mut(&mut self, tree: TreeId) -> Result<&mut Tree> {
        self.trees.get_mut(&tree).ok_or(Error::Format)
    }

    /// One step, applied to the built trees in place: a failed batch drops
    /// the copy it built on.
    #[allow(
        clippy::too_many_arguments,
        reason = "the record's parts, passed through"
    )]
    fn step(
        &mut self,
        record: &Record,
        tail: &Tail,
        by: &WriterAt,
        (change, rows): (&Change, &[RowRecord]),
        changes: &[PointerChange],
        ctx: &Context<'_>,
        batch: &mut Batch<'_>,
    ) -> Result<()> {
        let (head, owner) = self.change(record, tail, by, change, ctx, batch)?;
        if let (Some(head), true) = (head, owner) {
            self.own(EventNumber::new(record.seq.get()), head, batch);
        }
        self.finish_step(record, head, rows, changes, ctx, batch)
    }

    /// A save step built ahead of a rename, reached in order: no commit; its
    /// head is the tree's head now, which holds the save, so its pointer
    /// changes never move the branch back to the commit built ahead. Its
    /// rows are committed here, in order.
    fn reached(
        &mut self,
        record: &Record,
        change: &Change,
        rows: &[RowRecord],
        changes: &[PointerChange],
        ctx: &Context<'_>,
        batch: &mut Batch<'_>,
    ) -> Result<()> {
        let Change::Save { tree, outcome, .. } = change else {
            return Err(disagrees(record.seq.get()));
        };
        let head = match outcome {
            SaveOutcome::Saved { .. } => {
                // Its own chunk records were passed over; any before them
                // are spent, as a save in order spends them.
                self.bytes.clear();
                Some(self.head(tree.parse::<TreeId>()?)?)
            }
            _ => None,
        };
        self.finish_step(record, head, rows, changes, ctx, batch)
    }

    /// `head` is the commit of direct step `event`: what a sync asks of it.
    fn own(&mut self, event: EventNumber, head: Parent, batch: &mut Batch<'_>) {
        match head {
            Parent::Mark(mark) => {
                batch.owners.insert(event, mark);
            }
            Parent::Built(oid) => {
                self.owners.insert(event, oid);
            }
        }
    }

    /// The handles of every close begun and not yet saved of the files
    /// `record` renames (a directory's: every file under it), when it is a
    /// rename: whose saves are built ahead of it. Empty for any other record.
    fn renamed_begun(&self, record: &Record) -> Result<Vec<u64>> {
        let Entry::Step {
            change: Change::Rename { tree, from, to },
            ..
        } = &record.entry
        else {
            return Ok(Vec::new());
        };
        if from == to || self.begun.is_empty() {
            return Ok(Vec::new());
        }
        let id = tree.parse::<TreeId>()?;
        // A tree that is not there: the step itself says so.
        let Some(t) = self.trees.get(&id) else {
            return Ok(Vec::new());
        };
        let objects: Vec<u64> = match t.names.get(from.as_str()) {
            Some(object) => vec![*object],
            None => {
                let prefix = format!("{from}/");
                t.names
                    .range::<_, str>((Bound::Included(prefix.as_str()), Bound::Unbounded))
                    .take_while(|(path, _)| path.starts_with(&prefix))
                    .map(|(_, object)| *object)
                    .collect()
            }
        };
        Ok(objects
            .into_iter()
            .filter_map(|object| self.begun.get(&(id, object)))
            .flat_map(|handles| handles.iter().copied())
            .collect())
    }

    /// The saves of `handles`, begun before the rename at record `rename`,
    /// built ahead of it from `frames` ([`JournalReader::saves_ahead`]), in
    /// record order: each file's page writes recorded after the rename and
    /// before its save, then the save with its chunk records. Each at its
    /// own event and date, at its old name; each record noted in `ahead`.
    fn build_ahead(
        &mut self,
        rename: RecordNo,
        handles: &[u64],
        frames: &[Frame],
        ctx: &Context<'_>,
        batch: &mut Batch<'_>,
    ) -> Result<()> {
        let files: BTreeSet<(TreeId, u64)> = handles
            .iter()
            .filter_map(|handle| self.opens.get(handle).map(|o| (o.tree, o.object)))
            .collect();
        let mut chunks: Vec<(u64, Tail)> = Vec::new();
        for (record, tail) in frames {
            let seq = record.seq.get();
            match &record.entry {
                // The file's page writes before its rename are held already.
                Entry::PageWrite { tree, object, runs } => {
                    let key = (tree.parse::<TreeId>()?, *object);
                    if record.seq > rename && files.contains(&key) {
                        let runs = runs_from_frame(runs, tail)?;
                        self.pages
                            .entry(key)
                            .or_default()
                            .extend(runs.into_iter().map(|r| (seq, r)));
                        self.ahead.insert(record.seq);
                    }
                }
                Entry::Bytes => chunks.push((seq, tail.clone())),
                Entry::Step {
                    by,
                    change:
                        Change::Save {
                            tree,
                            handle,
                            pages: pieces,
                            outcome,
                        },
                    ..
                } => {
                    let id = tree.parse::<TreeId>()?;
                    let taken = match outcome {
                        SaveOutcome::Saved { chunks: n, .. } => {
                            // Checked: the `n` records right before the step.
                            let taken = take_chunks(&mut chunks, seq, *n)?;
                            for k in 1..=*n {
                                self.ahead.insert(RecordNo::new(seq - k));
                            }
                            taken
                        }
                        _ => Vec::new(),
                    };
                    chunks.clear();
                    let head = self.save(
                        record,
                        by,
                        (id, *handle),
                        (pieces, *outcome),
                        taken,
                        ctx,
                        batch,
                    )?;
                    if let Some(head) = head {
                        self.own(EventNumber::new(seq), head, batch);
                        // The rename's commit goes over it. Its own pointer
                        // changes wait for its record (`reached`).
                        self.pointers.set(&refs::branch(id), Some(head));
                    }
                    self.ahead.insert(record.seq);
                }
                _ => return Err(Error::Format),
            }
        }
        Ok(())
    }

    /// What one step changes: the commit it makes or moves its tree's head
    /// to, if any, and whether that commit is the step's own (a direct
    /// step's, which `owners` records).
    #[allow(
        clippy::too_many_lines,
        reason = "one arm per kind of step, as the record has"
    )]
    fn change(
        &mut self,
        record: &Record,
        tail: &Tail,
        by: &WriterAt,
        change: &Change,
        ctx: &Context<'_>,
        batch: &mut Batch<'_>,
    ) -> Result<(Option<Parent>, bool)> {
        let seq = record.seq.get();
        let event = EventNumber::new(seq);
        let direct = |action: Action, tree: TreeId, open: Option<u64>| {
            Message::Direct {
                action,
                by,
                tree,
                event,
                open,
                unverified: None,
            }
            .render(ctx.identity)
        };
        // The commit this step makes or moves its tree's head to.
        let mut head: Option<Parent> = None;
        let mut owner = false;
        let at_ns = record.at_ns;
        let dir_rename = match change {
            Change::Rename { tree, from, to } if from != to => self
                .tree(tree.parse::<TreeId>()?)?
                .dirs
                .contains_key(from.as_str()),
            _ => false,
        };
        match change {
            Change::Create { tree, path, .. } => {
                let id = tree.parse::<TreeId>()?;
                let t = self.tree_mut(id)?;
                let keys = t.apply(change, event, at_ns)?;
                let object = event.object();
                let map = saved_map(FileMap::empty(), seq);
                let value = derive(
                    ctx,
                    t.form(object),
                    event,
                    Prior::Fresh,
                    &map,
                    Changed::Appended,
                )?;
                t.files.insert(
                    object,
                    Arc::new(TreeFile {
                        bytes: map.into(),
                        value,
                    }),
                );
                batch.files.insert((id, object));
                let identity = t.identity_of(object).ok_or(Error::Format)?;
                t.namespace
                    .insert(identity, NameHistory::created(event, path.clone()));
                let message = direct(Action::Create, id, None)?;
                head = Some(self.commit_direct(id, &keys, &message, record.at_ns, batch)?);
                self.opened(seq, id, object);
                owner = true;
                batch.moved.insert(id);
            }
            Change::Symlink { tree, path, .. } => {
                let id = tree.parse::<TreeId>()?;
                let t = self.tree_mut(id)?;
                let keys = t.apply(change, event, at_ns)?;
                let object = event.object();
                let map = link_map(tail, seq)?;
                let value = derive(
                    ctx,
                    t.form(object),
                    event,
                    Prior::Fresh,
                    &map,
                    Changed::Appended,
                )?;
                t.files.insert(
                    object,
                    Arc::new(TreeFile {
                        bytes: map.into(),
                        value,
                    }),
                );
                batch.files.insert((id, object));
                let identity = t.identity_of(object).ok_or(Error::Format)?;
                t.namespace
                    .insert(identity, NameHistory::created(event, path.clone()));
                let message = direct(Action::Symlink, id, None)?;
                head = Some(self.commit_direct(id, &keys, &message, at_ns, batch)?);
                owner = true;
                batch.moved.insert(id);
            }
            Change::Mkdir { tree, .. }
            | Change::Rmdir { tree, .. }
            | Change::SetMeta { tree, .. } => {
                let id = tree.parse::<TreeId>()?;
                let keys = self.tree_mut(id)?.apply(change, event, at_ns)?;
                let action = match change {
                    Change::Mkdir { .. } => Action::Mkdir,
                    Change::Rmdir { .. } => Action::Rmdir,
                    _ => Action::Meta,
                };
                let message = direct(action, id, None)?;
                head = Some(self.commit_direct(id, &keys, &message, at_ns, batch)?);
                owner = true;
                batch.moved.insert(id);
            }
            // Times are each tree's own: no commit.
            Change::SetTimes { tree, .. } => {
                let id = tree.parse::<TreeId>()?;
                self.tree_mut(id)?.apply(change, event, at_ns)?;
            }
            Change::Link {
                tree, object, path, ..
            } => {
                let id = tree.parse::<TreeId>()?;
                let t = self.tree_mut(id)?;
                let keys = t.apply(change, event, at_ns)?;
                let identity = t.identity_of(*object).ok_or_else(|| disagrees(seq))?;
                t.namespace
                    .insert(identity, NameHistory::created(event, path.clone()));
                let message = direct(Action::Create, id, None)?;
                head = Some(self.commit_direct(id, &keys, &message, record.at_ns, batch)?);
                owner = true;
                batch.moved.insert(id);
            }
            Change::Save {
                tree,
                handle,
                pages: pieces,
                outcome,
            } => {
                let id = tree.parse::<TreeId>()?;
                let chunks = match outcome {
                    SaveOutcome::Saved { chunks, .. } => self.take_chunks(seq, *chunks)?,
                    _ => Vec::new(),
                };
                head = self.save(
                    record,
                    by,
                    (id, *handle),
                    (pieces, *outcome),
                    chunks,
                    ctx,
                    batch,
                )?;
                owner = head.is_some();
            }
            Change::Rename { tree, from, to } if dir_rename => {
                // A directory's rename: each file under it gets a new name version.
                let id = tree.parse::<TreeId>()?;
                let t = self.tree_mut(id)?;
                let prefix = format!("{from}/");
                let moved: Vec<(String, u64)> = t
                    .names
                    .range::<_, str>((Bound::Included(prefix.as_str()), Bound::Unbounded))
                    .take_while(|(path, _)| path.starts_with(&prefix))
                    .map(|(path, object)| (path.to_string(), *object))
                    .collect();
                for (path, object) in moved {
                    let identity = t.identity_of(object).ok_or(Error::Format)?;
                    t.namespace
                        .get_mut(&identity)
                        .ok_or(Error::Format)?
                        .advance(event, Some(format!("{to}{}", &path[from.len()..])), None);
                }
                let keys = t.apply(change, event, at_ns)?;
                let message = direct(Action::Rename, id, None)?;
                head = Some(self.commit_direct(id, &keys, &message, at_ns, batch)?);
                owner = true;
                batch.moved.insert(id);
            }
            Change::Rename { tree, from, to } => {
                let id = tree.parse::<TreeId>()?;
                let t = self.tree_mut(id)?;
                let object = *t.names.get(from.as_str()).ok_or_else(|| disagrees(seq))?;
                let source = t.identity_of(object).ok_or_else(|| disagrees(seq))?;
                match t.names.get(to.as_str()).copied() {
                    Some(replaced) if t.is_fresh(object) => {
                        t.namespace
                            .get_mut(&source)
                            .ok_or(Error::Format)?
                            .advance(event, None, None);
                        let form = t.form(object);
                        let over = t.files.get(&replaced).ok_or(Error::Format)?;
                        let fresh = t.files.get(&object).ok_or(Error::Format)?;
                        let value = derive(
                            ctx,
                            form,
                            event,
                            prior(form, over, true),
                            &fresh.bytes,
                            Changed::Unknown,
                        )?;
                        let file = TreeFile {
                            bytes: fresh.bytes.with_map((*fresh.bytes).clone()),
                            value,
                        };
                        t.files.insert(object, Arc::new(file));
                    }
                    replaced => {
                        if let Some(replaced) = replaced {
                            let replaced = t.identity_of(replaced).ok_or(Error::Format)?;
                            t.namespace
                                .get_mut(&replaced)
                                .ok_or(Error::Format)?
                                .advance(event, None, Some(source));
                        }
                        t.namespace.get_mut(&source).ok_or(Error::Format)?.advance(
                            event,
                            Some(to.clone()),
                            None,
                        );
                    }
                }
                let keys = t.apply(change, event, at_ns)?;
                let message = direct(Action::Rename, id, None)?;
                head = Some(self.commit_direct(id, &keys, &message, record.at_ns, batch)?);
                owner = true;
                batch.moved.insert(id);
            }
            Change::Unlink { tree, path } => {
                let id = tree.parse::<TreeId>()?;
                let t = self.tree_mut(id)?;
                let object = *t.names.get(path.as_str()).ok_or_else(|| disagrees(seq))?;
                let identity = t.identity_of(object).ok_or(Error::Format)?;
                t.namespace
                    .get_mut(&identity)
                    .ok_or(Error::Format)?
                    .advance(event, None, None);
                let keys = t.apply(change, event, at_ns)?;
                let message = direct(Action::Unlink, id, None)?;
                head = Some(self.commit_direct(id, &keys, &message, record.at_ns, batch)?);
                owner = true;
                batch.moved.insert(id);
            }
            Change::Fork { upstream, start } => {
                let upstream = upstream.parse::<TreeId>()?;
                let fork = TreeId::Fork(seq);
                let mut t = self.tree(upstream)?.clone();
                for object in std::mem::take(&mut t.shape.anonymous) {
                    t.drop_object(object);
                }
                self.trees.insert(fork, t);
                self.upstreams.add(seq, upstream);
                #[cfg(feature = "oracle")]
                if self.listed.contains(&upstream) {
                    self.listed.insert(fork);
                }
                // The fork's maps are the upstream's: so are those that read
                // frames, noted or replaced earlier in this batch.
                let fork_tree = self.tree(fork)?;
                let framed: Vec<u64> = self
                    .framed
                    .range((upstream, 0)..=(upstream, u64::MAX))
                    .chain(batch.files.range((upstream, 0)..=(upstream, u64::MAX)))
                    .map(|(_, object)| *object)
                    .filter(|object| {
                        fork_tree
                            .bytes_of(*object)
                            .is_some_and(|bytes| bytes.on_frames())
                    })
                    .collect();
                for object in framed {
                    self.framed.insert((fork, object));
                }
                head = Some(self.head(upstream)?);
                if let Some(start) = start {
                    head = Some(self.fork_start(fork, upstream, seq, start, ctx, at_ns, batch)?);
                }
                batch.forked = true;
                batch.moved.insert(fork);
            }
            Change::Apply {
                tree,
                entries,
                lens,
                chunks,
                action,
                source,
                groups,
                live,
            } => {
                let id = tree.parse::<TreeId>()?;
                let chunks = self.take_chunks(seq, *chunks)?;
                let mut maps = chunk_maps(&chunks, lens, record.seq)?;
                let files_written = entries
                    .iter()
                    .filter(|e| matches!(e, ApplyRecord::File { .. }))
                    .count();
                // The files' bytes, then each group's members', whole.
                if maps.len() < files_written {
                    return Err(disagrees(seq));
                }
                let images = maps.split_off(files_written);
                let members: Vec<&PointMember> = change.point_members().collect();
                if images.len() != members.len() {
                    return Err(disagrees(seq));
                }
                let t = self.tree_mut(id)?;
                let before = members_before(t, groups, &members, event)?;
                let found = end_removed(t, entries, event)?;
                let keys = t.apply(change, event, at_ns)?;
                let written = derive_written(t, entries, maps, &found, (event, ctx), None)?;
                batch
                    .files
                    .extend(written.into_iter().map(|object| (id, object)));
                members_after(t, (&members, images, before), (event, ctx), (id, batch))?;
                let message = Message::Apply {
                    action,
                    by,
                    tree: id,
                    event,
                    source,
                    live: *live,
                    unsupported: &[],
                }
                .render(ctx.identity)?;
                head = Some(self.commit_direct(id, &keys, &message, at_ns, batch)?);
                lay_members(self.tree_mut(id)?, change);
                owner = true;
                batch.moved.insert(id);
            }
            Change::Take { tree, take } => {
                let id = tree.parse::<TreeId>()?;
                head = self.take(id, seq, take, ctx, record.at_ns, batch)?;
                batch.moved.insert(id);
            }
            // A save of the file there, or a create and a save: built as both.
            Change::Replace {
                tree,
                path,
                len,
                chunks,
                ..
            } => {
                let id = tree.parse::<TreeId>()?;
                let chunks = self.take_chunks(seq, *chunks)?;
                let map = chunk_map(&chunks, *len, record.seq)?;
                let t = self.tree_mut(id)?;
                let existing = t.names.get(path.as_str()).copied();
                let keys = t.apply(change, event, at_ns)?;
                let object = existing.unwrap_or(event.object());
                let form = t.form(object);
                let from = match existing {
                    Some(object) => prior(
                        form,
                        t.files.get(&object).ok_or_else(|| disagrees(seq))?,
                        false,
                    ),
                    None => {
                        let identity = t.identity_of(object).ok_or(Error::Format)?;
                        t.namespace
                            .insert(identity, NameHistory::created(event, path.clone()));
                        batch.moved.insert(id);
                        Prior::Fresh
                    }
                };
                let value = derive(ctx, form, event, from, &map, Changed::Unknown)?;
                t.files.insert(
                    object,
                    Arc::new(TreeFile {
                        bytes: map.into(),
                        value,
                    }),
                );
                batch.files.insert((id, object));
                let message = direct(Action::Direct, id, None)?;
                head = Some(self.commit_direct(id, &keys, &message, at_ns, batch)?);
                owner = true;
            }
            Change::Point {
                tree,
                groups,
                dropped,
                ..
            } => {
                let id = tree.parse::<TreeId>()?;
                // Each group's members' images, from its own batches, in the
                // order the point lists them.
                let mut images = Vec::new();
                for g in groups {
                    let batches: Vec<Tail> = self
                        .points
                        .remove(&g.point)
                        .map(|tails| tails.into_iter().collect())
                        .unwrap_or_default();
                    images.extend(point_images(&g.members, &batches).map_err(|e| unlaid(e, seq))?);
                }
                for gone in dropped {
                    self.points.remove(gone);
                }
                let members: Vec<&PointMember> = change.point_members().collect();
                let t = self.tree_mut(id)?;
                let before = members_before(t, groups, &members, event)?;
                let keys = t.apply(change, event, at_ns)?;
                members_after(t, (&members, images, before), (event, ctx), (id, batch))?;
                let message = direct(Action::Point, id, None)?;
                head = Some(self.commit_direct(id, &keys, &message, at_ns, batch)?);
                lay_members(self.tree_mut(id)?, change);
                owner = true;
                batch.moved.insert(id);
            }
            Change::Outside {
                base,
                entries,
                lens,
                chunks,
                source,
                unsupported,
                ..
            } => {
                let chunks = self.take_chunks(seq, *chunks)?;
                let maps = chunk_maps(&chunks, lens, record.seq)?;
                let base = Oid::from_str(base).map_err(|_| Error::Format)?;
                // The fork no one opened: its tree is read here from its
                // base, whole, and goes with this step's commit.
                let mut t = Tree::of_commit(ctx.repo, base)?;
                let found = end_removed(&mut t, entries, event)?;
                let keys = t.apply_entries(entries, event, at_ns)?;
                derive_written(&mut t, entries, maps, &found, (event, ctx), Some(base))?;
                let fork = TreeId::Fork(seq);
                let message = Message::Apply {
                    action: "Change",
                    by,
                    tree: fork,
                    event,
                    source,
                    live: false,
                    unsupported,
                }
                .render(ctx.identity)?;
                self.trees.insert(fork, t);
                let made = self.commit(fork, &[Parent::Built(base)], &keys, &message, at_ns, batch);
                self.trees.remove(&fork);
                head = Some(made?);
                owner = true;
            }
            Change::Rows => {}
            Change::Drop { fork } => {
                // Its branch and queue entries go with the step's pointer
                // changes; its checkout at the copy.
                let fork = fork.parse::<TreeId>()?;
                if self.opens.values().any(|o| o.tree == fork) {
                    return Err(disagrees(seq));
                }
                self.trees.remove(&fork).ok_or_else(|| disagrees(seq))?;
                self.upstreams.remove(fork);
                self.objects.remove(&fork);
                #[cfg(feature = "oracle")]
                self.listed.remove(&fork);
                let held: Vec<(TreeId, u64)> = self
                    .pages
                    .range((fork, 0)..=(fork, u64::MAX))
                    .map(|(key, _)| *key)
                    .collect();
                for key in held {
                    self.pages.remove(&key);
                }
                let framed: Vec<(TreeId, u64)> = self
                    .framed
                    .range((fork, 0)..=(fork, u64::MAX))
                    .copied()
                    .collect();
                for key in framed {
                    self.framed.remove(&key);
                }
                let begun: Vec<(TreeId, u64)> = self
                    .begun
                    .range((fork, 0)..=(fork, u64::MAX))
                    .map(|(key, _)| *key)
                    .collect();
                for key in begun {
                    self.begun.remove(&key);
                }
                batch.moved.remove(&fork);
                batch.files.retain(|(tree, _)| *tree != fork);
                batch.forked = true;
            }
        }
        Ok((head, owner))
    }

    /// The rest of a step once its change is made: its head noted for a
    /// later record naming it, its rows, its pointer changes.
    fn finish_step(
        &mut self,
        record: &Record,
        head: Option<Parent>,
        rows: &[RowRecord],
        changes: &[PointerChange],
        ctx: &Context<'_>,
        batch: &mut Batch<'_>,
    ) -> Result<()> {
        let seq = record.seq.get();
        if let Some(head) = head {
            self.heads.insert(record.seq, head);
        }
        // After the change, its rows: a row chain's `Step(n)` is step `n`'s
        // last commit on that chain, never the step's head.
        let row_tips = self.commit_rows(record, rows, ctx, batch)?;
        for pointer in changes {
            let value = match &pointer.new {
                None => None,
                Some(Target::Oid(hex)) => Some(Parent::Built(
                    Oid::from_str(hex).map_err(|_| Error::Format)?,
                )),
                Some(Target::Step(step)) if refs::chain_of_row(&pointer.name).is_some() => {
                    // The actor names a chain's own step only (`record_step`).
                    let value = *row_tips
                        .get(&pointer.name)
                        .filter(|_| *step == record.seq)
                        .ok_or_else(|| disagrees(seq))?;
                    batch.values.push((*step, pointer.name.clone(), value));
                    Some(value)
                }
                Some(Target::Step(step)) if *step == record.seq => {
                    let value = head.ok_or_else(|| disagrees(seq))?;
                    batch.values.push((*step, pointer.name.clone(), value));
                    Some(value)
                }
                Some(Target::Step(step)) => {
                    let value = *self.heads.get(step).ok_or_else(|| disagrees(seq))?;
                    batch.values.push((*step, pointer.name.clone(), value));
                    Some(value)
                }
            };
            self.pointers.set(&pointer.name, value);
        }
        Ok(())
    }

    /// A save step's change: the open's calls and page writes laid as its
    /// recorded layout (from `chunks`, its `Entry::Bytes` records' tails)
    /// over the file's saved bytes, and the commit it makes, if any. In
    /// order, or ahead of a rename of its file (`BuildState::build_ahead`):
    /// either way at its own event and date, at the name the file has now.
    #[allow(
        clippy::too_many_lines,
        reason = "one save, as the record has it: laid, derived, verified, committed"
    )]
    #[allow(
        clippy::too_many_arguments,
        reason = "the record's parts, passed through"
    )]
    fn save(
        &mut self,
        record: &Record,
        by: &WriterAt,
        (id, handle): (TreeId, u64),
        (pieces, outcome): (&[PagePiece], SaveOutcome),
        chunks: Vec<Tail>,
        ctx: &Context<'_>,
        batch: &mut Batch<'_>,
    ) -> Result<Option<Parent>> {
        let seq = record.seq.get();
        let event = EventNumber::new(seq);
        let mut head = None;
        let open = self.opens.remove(&handle).ok_or_else(|| disagrees(seq))?;
        if open.tree != id {
            return Err(disagrees(seq));
        }
        let t = self.trees.get_mut(&id).ok_or(Error::Format)?;
        let keys = t.shape.save(open.object, outcome);
        match outcome {
            SaveOutcome::AnonymousDropped => {
                t.files.remove(&open.object);
                self.framed.remove(&(id, open.object));
            }
            SaveOutcome::Unchanged | SaveOutcome::OrphanDropped => {}
            SaveOutcome::Saved { len, .. } => {
                // The record wins: a layout that cannot be read or
                // laid is the only disagreement that stops building.
                let recorded = Layout::read(len, &chunks).map_err(|e| unlaid(e, seq))?;
                let writes: Vec<(u64, pages::Run)> = self
                    .pages
                    .get(&(id, open.object))
                    .map(|runs| runs.iter().cloned().collect())
                    .unwrap_or_default();
                let t = self.trees.get_mut(&id).ok_or(Error::Format)?;
                let saved = t.bytes_of(open.object).ok_or_else(|| disagrees(seq))?;
                // The open's calls are read where they are held.
                let replayed = Layout::replay(saved.len(), open.calls.iter(), &writes, pieces)?;
                // Each place from the calls and runs tracked here,
                // else from the journal by its record.
                let mut known = Positions::default();
                for (_, _, pos) in open.calls.iter() {
                    known.add(pos);
                }
                for (_, run) in &writes {
                    known.add(&run.at);
                }
                let mut journal: Option<CallReader> = None;
                let map = recorded
                    .lay(saved, &mut |place| {
                        if let Some(pos) = known.find(place) {
                            return Ok(Some(pos));
                        }
                        let reader = match &mut journal {
                            Some(reader) => reader,
                            empty => empty.insert(CallReader::of_segments(
                                ctx.durability.segments(),
                                ctx.salt,
                            )?),
                        };
                        Ok(reader
                            .record(place.record)?
                            .map(|(_, tail)| tail.pos.at(place.at)))
                    })
                    .map_err(|e| unlaid(e, seq))?;
                let old = t.files.get(&open.object).ok_or_else(|| disagrees(seq))?;
                let appended = recorded.only_extends(old.bytes.len());
                let before_len = old.bytes.len();
                let form = t.form(open.object);
                let changed = if appended {
                    Changed::Appended
                } else {
                    Changed::Unknown
                };
                let value = derive(ctx, form, event, prior(form, old, false), &map, changed)?;
                let map = saved_map(map, seq);
                t.files.insert(
                    open.object,
                    Arc::new(TreeFile {
                        bytes: map.into(),
                        value,
                    }),
                );
                batch.files.insert((id, open.object));
                let flag = (replayed.as_ref() != Some(&recorded)).then(|| Flag {
                    recorded: recorded.fingerprint(),
                    replayed: replayed.as_ref().map(Layout::fingerprint),
                    builder: verify::release_or_unknown(),
                });
                let message = Message::Direct {
                    action: Action::Direct,
                    by,
                    tree: id,
                    event,
                    open: Some(handle),
                    unverified: flag.as_ref(),
                }
                .render(ctx.identity)?;
                let commit = self.commit_direct(id, &keys, &message, record.at_ns, batch)?;
                if let (Some(flag), Parent::Mark(mark)) = (flag, &commit) {
                    let path = self
                        .tree(id)?
                        .names
                        .of(open.object)
                        .next()
                        .unwrap_or_default()
                        .to_owned();
                    let evidence = Evidence::of(&Inputs {
                        step: record.seq,
                        handle,
                        tree: id,
                        object: open.object,
                        path: &path,
                        before_len,
                        own: &open.calls,
                        writes: &writes,
                        pieces,
                        recorded: &recorded,
                        replayed: replayed.as_ref(),
                    });
                    batch.flags.push(Flagged {
                        mark: *mark,
                        step: record.seq,
                        tree: id,
                        path,
                        flag,
                        evidence,
                        at_ns: record.at_ns,
                    });
                }
                head = Some(commit);
            }
        }
        if !self
            .opens
            .values()
            .any(|o| o.tree == id && o.object == open.object)
        {
            self.pages.remove(&(id, open.object));
        }
        self.close_ended(id, open.object, handle);
        Ok(head)
    }

    /// `handle`'s close of `(tree, object)` has its save: it is no longer begun.
    fn close_ended(&mut self, tree: TreeId, object: u64, handle: u64) {
        if let Some(handles) = self.begun.get_mut(&(tree, object)) {
            handles.retain(|h| *h != handle);
            if handles.is_empty() {
                self.begun.remove(&(tree, object));
            }
        }
    }

    /// A fork's start ([`ForkStart`]): the copy of its upstream moved by
    /// the start's take, as a take moves a tree, and its branch: the start's
    /// commit (or the upstream's head), or one agentfs commit on it that
    /// removes the files that never cross, its edits those files' paths and
    /// identities.
    #[allow(
        clippy::too_many_arguments,
        reason = "the record's parts, passed through"
    )]
    fn fork_start(
        &mut self,
        fork: TreeId,
        upstream: TreeId,
        seq: u64,
        start: &ForkStart,
        ctx: &Context<'_>,
        at_ns: u64,
        batch: &mut Batch<'_>,
    ) -> Result<Parent> {
        self.take(fork, seq, &start.take, ctx, at_ns, batch)?;
        let base = match &start.at {
            Some(at) => Parent::Built(Oid::from_str(at).map_err(|_| Error::Format)?),
            None => self.head(upstream)?,
        };
        #[cfg(feature = "oracle")]
        if start.at.is_some() || !start.locks.is_empty() {
            self.listed.insert(fork);
        }
        if start.locks.is_empty() {
            return Ok(base);
        }
        // Each lock's identity, as the commit the branch starts at holds it:
        // `at`'s leaf, or the upstream's built tree, which is its head's.
        let mut changed = BTreeSet::new();
        for lock in &start.locks {
            let id = match &base {
                Parent::Built(at) if start.at.is_some() => {
                    let tree = ctx.repo.read_commit(*at)?.tree;
                    format::leaf_at(ctx.repo, tree, lock)?
                        .ok_or(Error::Format)?
                        .0
                        .identity
                }
                _ => {
                    let t = self.tree(upstream)?;
                    let object = t.names.get(lock.as_str()).ok_or(Error::Format)?;
                    t.identity_of(*object).ok_or(Error::Format)?
                }
            };
            changed.insert(Key::Name(lock.clone()));
            changed.insert(Key::File(id));
        }
        let message = Message::Sync {
            service: ctx.service,
            tree: fork,
            event: EventNumber::new(seq),
        }
        .render(ctx.identity)?;
        self.commit(fork, &[base], &changed, &message, at_ns, batch)
    }

    /// A take: its decided files and names laid over the tree by the take's
    /// lists, and its head. The shape moves by its own transition, the one
    /// the actor ran; each file the take leaves takes its bytes from the
    /// record's tail and its value from the record; every other file, name
    /// history and directory is left as it is.
    #[allow(
        clippy::too_many_arguments,
        reason = "the step's parts, passed through"
    )]
    fn take(
        &mut self,
        id: TreeId,
        seq: u64,
        take: &TakeRecord,
        ctx: &Context<'_>,
        at_ns: u64,
        batch: &mut Batch<'_>,
    ) -> Result<Option<Parent>> {
        let event = EventNumber::new(seq);
        let chunks = self.take_chunks(seq, take.chunks)?;
        let current = self.tree(id)?;
        let mut t = current.clone();
        // What the commit rewrites: each identity the take changed, the
        // paths it had and has, and its directories.
        let changed = t.apply_take(take, event, at_ns)?;
        // A file the take leaves reads its bytes from the record's tail.
        let mut maps: BTreeMap<u64, FileMap> = take
            .maps(&chunks, RecordNo::new(seq))?
            .into_iter()
            .collect();
        let mut taken = Vec::new();
        // A member the take leaves keeps the record the take carries (its
        // length), or its own when the take left it as it was.
        let records: BTreeMap<MergeFileIdentity, &agentfs_forms::keep::Kept> =
            take.kept.iter().map(|(id, kept)| (*id, kept)).collect();
        for (identity, file) in &take.files {
            let Some(file) = file else { continue };
            let kept = match records.get(identity) {
                Some(kept) => FileValue::taken_kept(file.value.clone(), (*kept).clone()).ok(),
                None => current
                    .files
                    .get(&file.object)
                    .map(|file| file.value.clone()),
            }
            .filter(|value| *value.landing() == file.value);
            let mut map = || match maps.remove(&file.object) {
                Some(map) => {
                    taken.push(file.object);
                    Ok::<FileBytes, Error>(map.into())
                }
                None => current
                    .bytes_of(file.object)
                    .map(|bytes| bytes.with_map((**bytes).clone()))
                    .ok_or_else(|| disagrees(seq)),
            };
            let (bytes, value) = match kept {
                Some(value) => match value.length() {
                    Some(len) => (FileMap::as_before(len).into(), value),
                    None => (map()?, value),
                },
                None => (map()?, FileValue::taken(file.value.clone())?),
            };
            t.files
                .insert(file.object, Arc::new(TreeFile { bytes, value }));
        }
        for (identity, history) in &take.names {
            match history {
                Some(history) => t.namespace.insert(*identity, history.clone()),
                None => t.namespace.remove(identity),
            };
        }
        // A member the take leaves is laid out from the take's bytes, whole:
        // its value kept its length alone.
        for (id, file) in &take.files {
            if let (Some(file), true) = (file, records.contains_key(id))
                && let Some(map) = maps.remove(&file.object)
                && let Some(member) = t.files.get(&file.object)
            {
                let value = member.value.clone();
                t.files.insert(
                    file.object,
                    Arc::new(TreeFile {
                        bytes: map.into(),
                        value,
                    }),
                );
                taken.push(file.object);
            }
        }
        batch
            .files
            .extend(taken.into_iter().map(|object| (id, object)));
        self.trees.insert(id, t);
        let head = match &take.head {
            TakeHead::Stay => None,
            TakeHead::FastForward { to } => {
                #[cfg(feature = "oracle")]
                self.listed.insert(id);
                Some(Parent::Built(Oid::from_str(to).map_err(|_| Error::Format)?))
            }
            TakeHead::Landing { incoming } => {
                let parent = self.head(id)?;
                let incoming = Oid::from_str(incoming).map_err(|_| Error::Format)?;
                let commit = ctx.repo.read_commit(incoming)?;
                let landed = message::writer_at(&commit.message)?.ok_or(Error::Format)?;
                let message = Message::Landing {
                    landed: &landed,
                    tree: id,
                    event,
                    collisions: &take.collisions,
                }
                .render(ctx.identity)?;
                Some(self.commit(
                    id,
                    &[parent, Parent::Built(incoming)],
                    &changed,
                    &message,
                    at_ns,
                    batch,
                )?)
            }
            TakeHead::Sync { target } => {
                let parent = self.head(id)?;
                let target = Oid::from_str(target).map_err(|_| Error::Format)?;
                let message = Message::Sync {
                    service: ctx.service,
                    tree: id,
                    event,
                }
                .render(ctx.identity)?;
                Some(self.commit(
                    id,
                    &[parent, Parent::Built(target)],
                    &changed,
                    &message,
                    at_ns,
                    batch,
                )?)
            }
        };
        // Laid out: a member's bytes are its pieces now, and its map keeps
        // its length only, never a frame.
        let t = self.tree_mut(id)?;
        for (id, file) in &take.files {
            if let Some(file) = file
                && take.kept.iter().any(|(of, _)| of == id)
                && let Some(member) = t.files.get(&file.object)
                && let Some(len) = member.value.length()
            {
                let laid = TreeFile {
                    bytes: FileBytes::laid(len),
                    value: member.value.clone(),
                };
                t.files.insert(file.object, Arc::new(laid));
            }
        }
        Ok(head)
    }

    /// Every mark replaced by its object, once the batch's pack is installed:
    /// the pointers (O(refs)), the heads of the batch's steps (`from` on) and
    /// the batch's direct saves (`owners`, by mark).
    fn resolve(
        &mut self,
        marks: &BTreeMap<u64, Oid>,
        from: RecordNo,
        owners: &BTreeMap<EventNumber, u64>,
    ) -> Result<()> {
        let resolve = |value: &mut Parent| -> Result<()> {
            if let Parent::Mark(mark) = *value {
                *value = Parent::Built(*marks.get(&mark).ok_or(Error::Format)?);
            }
            Ok(())
        };
        let mut pointers = BTreeMap::new();
        for (name, value) in self.pointers.iter() {
            let mut value = *value;
            resolve(&mut value)?;
            pointers.insert(name.clone(), value);
        }
        self.pointers = Pointers::new(pointers);
        for (event, mark) in owners {
            self.owners
                .insert(*event, *marks.get(mark).ok_or(Error::Format)?);
        }
        let marked: Vec<RecordNo> = self
            .heads
            .range(from..)
            .filter(|(_, value)| matches!(value, Parent::Mark(_)))
            .map(|(step, _)| *step)
            .collect();
        for step in marked {
            if let Some(value) = self.heads.get_mut(&step) {
                resolve(value)?;
            }
        }
        Ok(())
    }

    /// A take's or replace's chunks ([`take_chunks`]) from the records no
    /// take has taken yet: few, and none at rest.
    fn take_chunks(&mut self, seq: u64, n: u64) -> Result<Vec<Tail>> {
        let mut pending: Vec<(u64, Tail)> = self.bytes.iter().cloned().collect();
        let chunks = take_chunks(&mut pending, seq, n)?;
        self.bytes = pending.into_iter().collect();
        Ok(chunks)
    }

    /// The unit tests' check, at every batch: a file no name reaches, but an
    /// anonymous one, holds no line map ([`Tree::apply`]), whatever step took
    /// its name. The batch fails otherwise, so a test's `settle` does.
    #[cfg(test)]
    fn check_unnamed_lines(&self) -> Result<()> {
        for (id, t) in &self.trees {
            for (object, file) in &t.files {
                let kept = !t.shape.is_named(*object)
                    && !t.shape.anonymous.contains(object)
                    && !file.value.needs_record()
                    && file.value != Stores::new().store(file.value.keep()).empty();
                if kept {
                    eprintln!("{id}: object {object} has no name and keeps its lines");
                    return Err(Error::Format);
                }
            }
        }
        Ok(())
    }

    /// The unit tests' check, at every batch: `framed` holds every built map
    /// that reads frames, so rebase and relocation visit them all.
    #[cfg(test)]
    fn check_framed(&self) {
        for (id, tree) in &self.trees {
            for (object, file) in &tree.files {
                assert!(
                    !file.bytes.on_frames() || self.framed.contains(&(*id, *object)),
                    "{id} {object} reads frames but is not noted"
                );
            }
        }
    }

    /// Notes whether each of `files`, whose maps a batch replaced, still
    /// reads frames.
    fn note_framed(&mut self, files: &BTreeSet<(TreeId, u64)>) {
        for (tree, object) in files {
            let framed = self
                .trees
                .get(tree)
                .and_then(|t| t.bytes_of(*object))
                .is_some_and(|bytes| bytes.on_frames());
            if framed {
                self.framed.insert((*tree, *object));
            } else {
                self.framed.remove(&(*tree, *object));
            }
        }
    }

    /// The pointers as oids; [`Error::Format`] while a mark is unresolved.
    fn built_pointers(&self) -> Result<Pointers> {
        Ok(Pointers::new(
            self.pointers
                .iter()
                .map(|(name, value)| match value {
                    Parent::Built(oid) => Ok((name.clone(), *oid)),
                    Parent::Mark(_) => Err(Error::Format),
                })
                .collect::<Result<_>>()?,
        ))
    }
}

/// What every step's build reads and never changes.
pub(in crate::tree_actor) struct Context<'a> {
    pub identity: &'a VolumeIdentity,
    pub service: &'a PodContext,
    pub repo: &'a TreeGit,
    /// The state area: where an alignment writes the files `git diff` reads.
    pub root: &'a Path,
    /// The journal's segments and salt: where a save's bytes the builder
    /// does not track are read by record.
    pub durability: &'a Arc<Durability>,
    pub salt: u32,
}

/// The value `form`'s store derives for step `event` from the recorded
/// bytes `after` alone (what the workload saved wins over a rebuild). A
/// step that does not only append is timed as the line alignment it may run
/// ([`Which::Align`]); the diff, when one runs, writes both images to the
/// state area's `align/` ([`AlignDiffer`]).
fn derive(
    ctx: &Context<'_>,
    form: Form,
    event: EventNumber,
    prior: Prior<'_>,
    after: &FileMap,
    changed: Changed<'_>,
) -> Result<FileValue> {
    let _timer = (!matches!(changed, Changed::Appended)).then(|| Timer::start(Which::Align));
    let mut diff = AlignDiffer::new(ctx.root, ctx.repo);
    Ok(Stores::new()
        .store(form.keep)
        .derive(event, prior, after, changed, &mut diff)?)
}

/// A point's batch no step has read: its point, its record and its tail.
type PendingBatch = (u64, u64, Tail);

/// Each member's bytes as its point copied them: its copied ranges laid
/// from the point's batches, in the order the point lists them, over zeros
/// its store never reads (a point's pieces are those its ranges touch).
/// [`Error::Format`] where the batches hold more or fewer bytes than the
/// ranges.
fn point_images(members: &[PointMember], batches: &[Tail]) -> Result<Vec<FileMap>> {
    let mut batch = 0;
    let mut used = 0;
    let mut images = Vec::with_capacity(members.len());
    for member in members {
        let mut map = FileMap::as_before(member.len);
        for (start, end) in &member.ranges {
            if start > end || *end > member.len {
                return Err(Error::Format);
            }
            let mut at = *start;
            while at < *end {
                let tail = batches.get(batch).ok_or(Error::Format)?;
                let n = (end - at).min(tail.len - used);
                if n > 0 {
                    map.lay(
                        at,
                        n,
                        Source::Frame {
                            pos: tail.pos.clone(),
                            at: used,
                        },
                    );
                }
                at += n;
                used += n;
                if used == tail.len {
                    batch += 1;
                    used = 0;
                }
            }
        }
        images.push(map);
    }
    if batches[batch..].iter().any(|tail| tail.len > used) {
        return Err(Error::Format);
    }
    Ok(images)
}

/// What a point's or an Apply step's groups held before its shape moves:
/// the members it ends, and each listed member's file, in list order.
struct MembersBefore {
    gone: Vec<u64>,
    priors: Vec<Option<Arc<TreeFile>>>,
}

/// Before the shape of a step writing `groups` moves: each member of a
/// listed group that `members` moves or ends advances its name history
/// (moved there, or gone), and each listed member's file as it was.
fn members_before(
    t: &mut Tree,
    groups: &[PointGroup],
    members: &[&PointMember],
    event: EventNumber,
) -> Result<MembersBefore> {
    let listed: BTreeMap<u64, &str> = members
        .iter()
        .map(|m| (m.object, m.path.as_str()))
        .collect();
    let mut gone = Vec::new();
    for g in groups {
        for (path, object) in t.shape.group_members(&g.group) {
            let identity = t.identity_of(object).ok_or(Error::Format)?;
            let history = t.namespace.get_mut(&identity).ok_or(Error::Format)?;
            match listed.get(&object) {
                Some(to) if *to == path => {}
                Some(to) => history.advance(event, Some((*to).to_owned()), None),
                None => {
                    history.advance(event, None, None);
                    gone.push(object);
                }
            }
        }
    }
    let priors = members
        .iter()
        .map(|m| t.files.get(&m.object).cloned())
        .collect();
    Ok(MembersBefore { gone, priors })
}

/// After the shape of a step writing groups moved: each member it ended
/// forgotten, and each listed member's value derived from its image (its
/// copied ranges over its prior, or whole), a new one's name history
/// begun.
fn members_after(
    t: &mut Tree,
    (members, images, before): (&[&PointMember], Vec<FileMap>, MembersBefore),
    (event, ctx): (EventNumber, &Context<'_>),
    (id, batch): (TreeId, &mut Batch<'_>),
) -> Result<()> {
    for object in before.gone {
        t.files.remove(&object);
    }
    for ((member, map), prior_file) in members.iter().zip(images).zip(&before.priors) {
        let form = t.form(member.object);
        let ranges = member_ranges(member);
        let (from, changed) = match prior_file {
            Some(file) if !member.whole() => (prior(form, file, false), Changed::Ranges(&ranges)),
            Some(file) => (prior(form, file, false), Changed::Unknown),
            None => {
                let identity = t.identity_of(member.object).ok_or(Error::Format)?;
                t.namespace
                    .insert(identity, NameHistory::created(event, member.path.clone()));
                (Prior::Fresh, Changed::Unknown)
            }
        };
        let value = derive(ctx, form, event, from, &map, changed)?;
        t.files.insert(
            member.object,
            Arc::new(TreeFile {
                bytes: map.into(),
                value,
            }),
        );
        batch.files.insert((id, member.object));
    }
    Ok(())
}

/// Once committed, laid out: a member's bytes are its pieces now, and its
/// map keeps its length only, never a frame.
fn lay_members(t: &mut Tree, change: &Change) {
    for member in change.point_members() {
        if let Some(file) = t.files.get(&member.object) {
            let laid = TreeFile {
                bytes: FileBytes::laid(member.len),
                value: file.value.clone(),
            };
            t.files.insert(member.object, Arc::new(laid));
        }
    }
}

/// A member's copied ranges as its store reads them.
fn member_ranges(member: &PointMember) -> Ranges {
    let mut ranges = Ranges::new();
    for (start, end) in &member.ranges {
        ranges.insert(*start..*end);
    }
    ranges
}

/// What an Apply step's entries found at their paths ([`end_removed`]).
struct Before<'e> {
    /// The object of each file one saves over, whose value is its prior.
    existing: BTreeMap<&'e str, u64>,
    /// What each remove took away, a file by its identity.
    removed: BTreeMap<&'e str, Option<MergeFileIdentity>>,
}

/// Before an Apply step's entries are applied to `t`: each file one removes
/// ends its name, before the shape forgets it.
fn end_removed<'e>(
    t: &mut Tree,
    entries: &'e [ApplyRecord],
    event: EventNumber,
) -> Result<Before<'e>> {
    let mut removed = BTreeMap::new();
    let mut existing = BTreeMap::new();
    for entry in entries {
        match entry {
            ApplyRecord::Remove { path } => {
                if let Some(object) = t.names.get(path.as_str()).copied() {
                    let identity = t.identity_of(object).ok_or(Error::Format)?;
                    t.namespace
                        .get_mut(&identity)
                        .ok_or(Error::Format)?
                        .advance(event, None, None);
                    removed.insert(path.as_str(), Some(identity));
                } else {
                    removed.insert(path.as_str(), None);
                }
            }
            ApplyRecord::File { path, meta, .. } if !removed.contains_key(path.as_str()) => {
                if let Some(object) = t.names.get(path.as_str()).copied()
                    && t.meta_of(object).is_some_and(|m| m.kind == meta.kind)
                {
                    existing.insert(path.as_str(), object);
                }
            }
            ApplyRecord::File { .. } | ApplyRecord::Dir { .. } => {}
        }
    }
    Ok(Before { existing, removed })
}

/// Once an Apply step's entries are applied to `t`: each file one writes,
/// with its bytes from `maps` in order and its value derived from its prior's
/// (`before`), or fresh, its name begun; one made where the step removed a
/// file (a link in a file's place) replaced it, as a rename over it does, so
/// the path is free for it wherever it lands (R11.2). A prior's bytes are the tree's,
/// or, for a tree read from a commit with none of its bytes, its blob's in
/// that commit (`from`). Returns the objects written.
fn derive_written(
    t: &mut Tree,
    entries: &[ApplyRecord],
    maps: Vec<FileMap>,
    before: &Before<'_>,
    (event, ctx): (EventNumber, &Context<'_>),
    from: Option<Oid>,
) -> Result<Vec<u64>> {
    let seq = event.get();
    let read = from
        .map(|commit| ctx.repo.read_commit(commit))
        .transpose()?;
    let files = entries.iter().filter_map(|e| match e {
        ApplyRecord::File { path, .. } => Some(path),
        _ => None,
    });
    let mut written = Vec::new();
    for (path, map) in files.zip(maps) {
        let object = *t.names.get(path.as_str()).ok_or_else(|| disagrees(seq))?;
        let form = t.form(object);
        let value = match before.existing.get(path.as_str()) {
            Some(before) => {
                let before = t.files.get(before).ok_or_else(|| disagrees(seq))?;
                match &read {
                    Some(commit) if before.value.keep() == form.keep => {
                        let entry =
                            format::entry_path(agentfs_forms::ports::Folder::Files.name(), path);
                        let blob = format::lookup_leaf(ctx.repo, commit.tree, &entry)?
                            .ok_or_else(|| disagrees(seq))?;
                        let bytes = super::take::blob_image(ctx.repo, blob)?;
                        let prior = Prior::Same(&before.value, &*bytes);
                        derive(ctx, form, event, prior, &map, Changed::Unknown)?
                    }
                    _ => derive(
                        ctx,
                        form,
                        event,
                        prior(form, before, false),
                        &map,
                        Changed::Unknown,
                    )?,
                }
            }
            None => {
                let identity = t.identity_of(object).ok_or(Error::Format)?;
                t.namespace
                    .insert(identity, NameHistory::created(event, path.clone()));
                if let Some(Some(gone)) = before.removed.get(path.as_str())
                    && let Some(name) = t.namespace.get_mut(gone)
                {
                    let over = name.head_version()?.over;
                    let replaced = NameVersion {
                        path: None,
                        over,
                        replaced_by: Some(identity),
                    };
                    name.versions.insert(event, replaced);
                }
                derive(ctx, form, event, Prior::Fresh, &map, Changed::Unknown)?
            }
        };
        t.files.insert(
            object,
            Arc::new(TreeFile {
                bytes: map.into(),
                value,
            }),
        );
        written.push(object);
    }
    Ok(written)
}

/// The prior a step of a `form` file derives from: `file`'s value and bytes
/// (`replaced`: a rename over a fresh file, the replaced file's), or none
/// when another store kept it, so a value's two records never disagree.
fn prior(form: Form, file: &TreeFile, replaced: bool) -> Prior<'_> {
    if file.value.keep() != form.keep {
        return Prior::Fresh;
    }
    if replaced {
        Prior::Replaced(&file.value, &*file.bytes)
    } else {
        Prior::Same(&file.value, &*file.bytes)
    }
}

/// How one attempt at a batch ended ([`Builder::build`]).
enum Built {
    /// Built and installed, or nothing to install; `short` when it stopped
    /// short of a rename whose file's earlier save is not durable yet.
    Done { short: bool },
    /// It met such a rename inside an earlier rename's saves built ahead:
    /// try again, stopping short of that earlier rename, this record.
    Redo(RecordNo),
}

/// The builder thread's own state.
pub(in crate::tree_actor) struct Builder {
    pub state: BuildState,
    pub reader: JournalReader,
    pub history: History,
    pub durability: Arc<Durability>,
    pub built_log: BuiltLog,
    pub root: PathBuf,
    pub identity: VolumeIdentity,
    pub service: PodContext,
    /// The pointers Git's refs hold.
    pub copied: Pointers,
    /// What each checkout holds.
    pub checked_out: BTreeMap<TreeId, format::CheckedOut>,
    /// A copy failed: the next batch rebuilds refs, config and checkouts whole.
    pub stale: bool,
    /// The volume's flagged commits by state: each flag counted once its
    /// batch is built.
    pub verification: Verification,
}

impl Builder {
    /// Its own thread: builds each wanted record, retrying a failed batch at
    /// the next request; returns once History asks it to stop.
    pub fn run(mut self) {
        let mut seen = 0;
        // The last batch stopped short of a rename whose earlier save is not
        // appended yet: the next waits for a new request (the save's step,
        // or a stop), never a timer.
        let mut short = false;
        while self.history.next_work(&mut seen, short).is_some() {
            short = match self.batch() {
                Ok(short) => short,
                Err(e) => {
                    self.history.failed_event(e, seen);
                    false
                }
            };
        }
    }

    /// One batch: every durable record past the built point, built and
    /// installed, or nothing reachable changed. True when it stopped short
    /// of a rename whose file's earlier save is not durable yet
    /// ([`JournalReader::saves_ahead`]).
    fn batch(&mut self) -> std::result::Result<bool, BuildError> {
        agentfs_failpoints::hit("tree.build_before_batch")?;
        #[cfg(test)]
        self.history.batch_read(None);
        let started = std::time::Instant::now();
        let checkpointed = self.history.checkpointed_through();
        if self
            .built_log
            .first_through()
            .is_some_and(|through| through <= checkpointed)
        {
            let keep = self.built_log.entries_after(checkpointed)?;
            self.built_log.rewrite(&keep)?;
        }
        let last = self.durability.last();
        let through = last.record();
        #[cfg(test)]
        self.history.batch_read(Some(through));
        self.durability
            .make_durable(last)
            .map_err(|e| BuildError::Io(e.errno()))?;
        // `checkpointed` never passes the record before the checkpoint's
        // oldest step head, so every head a record after it may still name
        // (a fork's target, a save's `old`, a switch record's step) stays.
        if self
            .state
            .heads
            .get_min()
            .is_some_and(|(step, _)| *step <= checkpointed)
        {
            self.state.heads = self.state.heads.split(&checkpointed).1;
        }
        self.state.relocate(self.durability.relocations());
        let mut stop = None;
        loop {
            match self.build(through, stop, started)? {
                Built::Done { short } => return Ok(short),
                Built::Redo(at) => stop = Some(at),
            }
        }
    }

    /// One attempt at a batch through `through`, stopping short of record
    /// `stop` when given. A batch that builds a save ahead of a rename ends
    /// at or after that save's own record, past [`MAX_BATCH_STEPS`] if need
    /// be: a restart's builder state at a built point between them starts
    /// with nothing built ahead ([`BuildState::at`]), so it would build that
    /// save again from its own record. One that meets a rename
    /// whose file's earlier save is not durable ends before it; when that is
    /// inside an earlier rename's saves built ahead, it is tried again
    /// ending before that rename ([`Built::Redo`]).
    #[allow(
        clippy::too_many_lines,
        reason = "one batch's build and install, in the order they must happen"
    )]
    fn build(
        &mut self,
        through: RecordNo,
        stop: Option<RecordNo>,
        started: std::time::Instant,
    ) -> std::result::Result<Built, BuildError> {
        let (mut frames, mut end) = self
            .reader
            .read(through, MAX_BATCH_STEPS)
            .map_err(to_build_error)?;
        // A batch cut at its step limit is built through its last record; the
        // next batch follows at once, so built events (and the gate) keep coming.
        let mut cut = frames
            .iter()
            .filter(|(r, _)| matches!(r.entry, Entry::Step { .. }))
            .count()
            >= MAX_BATCH_STEPS;
        let mut next = self.state.clone();
        let marks_path = self.root.join("build.marks");
        let repo = self.history.repo().clone();
        let ctx = Context {
            identity: &self.identity,
            service: &self.service,
            repo: &repo,
            root: &self.root,
            durability: &self.durability,
            salt: self.reader.salt,
        };
        let mut batch = Batch {
            repo: &repo,
            marks: &marks_path,
            feed: None,
            blobs: HashMap::new(),
            values: Vec::new(),
            scratch: BTreeMap::new(),
            owners: BTreeMap::new(),
            forked: false,
            moved: BTreeSet::new(),
            files: BTreeSet::new(),
            flags: Vec::new(),
        };
        // Where the batch stops short: the rename it cannot build yet.
        let mut short = None;
        // The rename whose saves built ahead are not all reached yet.
        let mut opened = None;
        let mut at = 0;
        loop {
            if at == frames.len() {
                // A save built ahead past the frames read: read on to it.
                match (next.ahead.get_max(), frames.last()) {
                    (Some(wanted), Some((last, _))) if last.seq < *wanted => {
                        let (more, more_end) = self
                            .reader
                            .read_from(end.clone(), *wanted, usize::MAX)
                            .map_err(to_build_error)?;
                        if more.is_empty() {
                            return Err(to_build_error(Error::Format));
                        }
                        frames.extend(more);
                        end = more_end;
                        cut = true;
                        continue;
                    }
                    _ => break,
                }
            }
            let (record, tail) = &frames[at];
            at += 1;
            if stop.is_some_and(|stop| record.seq >= stop) {
                short = Some(record.seq);
                break;
            }
            let handles = next.renamed_begun(record).map_err(to_build_error)?;
            if !handles.is_empty() {
                let Some(ahead) = self
                    .reader
                    .saves_ahead(&handles, through)
                    .map_err(to_build_error)?
                else {
                    short = Some(record.seq);
                    break;
                };
                if next.ahead.is_empty() {
                    opened = Some(record.seq);
                }
                next.build_ahead(record.seq, &handles, &ahead, &ctx, &mut batch)
                    .map_err(to_build_error)?;
            }
            next.apply(record, tail, &ctx, &mut batch)
                .map_err(to_build_error)?;
            if next.ahead.is_empty() {
                opened = None;
            }
        }
        if !next.ahead.is_empty() {
            // Stopped short between a rename and its saves built ahead.
            return match (short, opened) {
                (Some(_), Some(opened)) => Ok(Built::Redo(opened)),
                _ => Err(to_build_error(Error::Format)),
            };
        }
        let through = match (short, frames.last()) {
            (Some(short), _) => RecordNo::new(short.get().saturating_sub(1)),
            (None, Some((record, _))) if cut => record.seq,
            (None, _) => through,
        };
        // Nothing past the built point before the rename: nothing to install,
        // no built-log entry; the builder waits for the save's step.
        if short.is_some() && through <= self.reader.cursor {
            return Ok(Built::Done { short: true });
        }
        let marks = match batch.feed.take() {
            Some(feed) => {
                #[cfg(test)]
                self.history.batch_packing();
                let _timer = Timer::start(Which::Objects);
                feed.finish()?
            }
            None => BTreeMap::new(),
        };
        let from = frames.first().map_or(through, |(record, _)| record.seq);
        next.resolve(&marks, from, &batch.owners)
            .map_err(to_build_error)?;
        next.note_framed(&batch.files);
        #[cfg(test)]
        next.check_framed();
        #[cfg(test)]
        next.check_unnamed_lines().map_err(to_build_error)?;
        for tree in &batch.moved {
            let after = &next.tree(*tree).map_err(to_build_error)?.shape;
            // A tree this batch made (a fork) has none to start from.
            let objects = match (self.state.trees.get(tree), self.state.objects.get(tree)) {
                (Some(before), Some(objects)) => objects_after(&before.shape, objects, after),
                _ => objects_of(after),
            }
            .map_err(to_build_error)?;
            // The unit tests' check, at every batch: the objects moved are
            // all the tree's.
            #[cfg(test)]
            assert!(
                objects_of(after).is_ok_and(|all| all == objects),
                "{tree}: the objects a batch moved disagree with its tree's"
            );
            next.objects.insert(*tree, objects);
        }
        let objects = next.objects.clone();
        for (blob, mark) in batch.blobs.values() {
            if let Some(oid) = marks.get(mark) {
                // Content-addressed: whoever set it first set the same id.
                let _ = blob.set(*oid);
            }
        }
        let mut values = Vec::with_capacity(batch.values.len());
        for (step, name, value) in &batch.values {
            let oid = match value {
                Parent::Built(oid) => *oid,
                Parent::Mark(mark) => *marks
                    .get(mark)
                    .ok_or_else(|| BuildError::Packer("an unknown mark".into()))?,
            };
            values.push(BuiltValue {
                step: *step,
                name: name.clone(),
                oid,
            });
        }
        let moved = self.state.moved_to(&next).map_err(to_build_error)?;
        // Each flag's commit is in the pack: its evidence, best effort. The
        // flag itself is the commit's trailer, already durable.
        let mut flagged = Vec::with_capacity(batch.flags.len());
        for pending in std::mem::take(&mut batch.flags) {
            let commit = *marks
                .get(&pending.mark)
                .ok_or_else(|| BuildError::Packer("an unknown mark".into()))?;
            write_evidence(&repo, commit, &pending);
            flagged.push((commit, pending));
        }
        agentfs_failpoints::hit("tree.build_after_pack")?;
        let entry = BuiltEntry {
            through,
            values,
            moved,
        };
        self.built_log.append(&entry)?;
        // Built: each flag counts once, whatever builds the batch again.
        self.verification.add_unresolved(flagged.len() as u64);
        for (commit, pending) in &flagged {
            let replayed = pending
                .flag
                .replayed
                .map_or_else(|| "none".to_owned(), |f| f.to_string());
            eprintln!(
                "tree HistoryUnverified: step={} tree={} commit={commit} path={}: the builder's \
                 replay of this save does not match its recorded layout (recorded {}, replayed \
                 {replayed}); history holds the bytes the workload saved \
                 (docs/runbooks/recording-failures.md)",
                pending.step.get(),
                pending.tree,
                serde_json::to_string(&pending.path).unwrap_or_default(),
                pending.flag.recorded,
            );
        }
        if short.is_some() {
            self.reader.advance_cursor(through);
        } else {
            self.reader.advance(end, through);
        }
        let built = next.built_pointers().map_err(to_build_error)?;
        let owners = next.owners.clone();
        let scratch: Vec<(BuildRef, Oid)> = batch
            .scratch
            .iter()
            .filter_map(|(on, mark)| Some((*on, *marks.get(mark)?)))
            .collect();
        let forked = batch.forked;
        let files = std::mem::take(&mut batch.files);
        self.state = next;
        let checked_out = match self.copy(&built, &scratch, forked) {
            Ok(trees) => trees,
            Err(e) => {
                self.stale = true;
                eprintln!("tree CopyStale: {e}");
                Vec::new()
            }
        };
        let maps = self.rebase(through, &checked_out, files);
        self.history.publish_maps(maps);
        let trees = self.state.trees.clone();
        self.history
            .built_event(through, built, (owners, objects, trees), started.elapsed());
        Ok(Built::Done {
            short: short.is_some(),
        })
    }

    /// The files of each tree checked out through `through` that still read
    /// frames, read from the checkout as built, letting go of their frames;
    /// returns those maps and every map in `files`, for the actor to take
    /// where it saved the same step. A file that cannot be opened keeps its
    /// frames. Visits `framed` within `checked_out`, and `files`: O(batch),
    /// never every name.
    fn rebase(
        &mut self,
        through: RecordNo,
        checked_out: &[TreeId],
        files: BTreeSet<(TreeId, u64)>,
    ) -> Vec<(TreeId, u64, FileMap)> {
        let mut changed = files;
        let visit: Vec<(TreeId, u64)> = checked_out
            .iter()
            .flat_map(|tree| {
                self.state
                    .framed
                    .range((*tree, 0)..=(*tree, u64::MAX))
                    .copied()
            })
            .collect();
        for (tree, object) in visit {
            let state = &mut self.state;
            let Some(file) = state
                .trees
                .get(&tree)
                .and_then(|t| t.files.get(&object))
                .filter(|file| file.bytes.on_frames())
                .cloned()
            else {
                state.framed.remove(&(tree, object));
                continue;
            };
            // A file no name reaches has no checkout: it keeps its frames.
            let Some(path) = state
                .trees
                .get(&tree)
                .and_then(|t| t.names.of(object).next())
                .map(str::to_owned)
            else {
                continue;
            };
            let base = match BaseFile::open(
                &self.root.join(super::BASES),
                &super::checkout_path(&self.root, tree, &path),
                through,
                file.bytes.known_blob(),
            ) {
                Ok(base) => base,
                Err(e) => {
                    eprintln!("tree BaseFile: {tree} {path}: {e}");
                    continue;
                }
            };
            let mut map = (*file.bytes).clone();
            map.rebase(base);
            let rebased = Arc::new(file.with_map(map));
            if !rebased.bytes.on_frames() {
                state.framed.remove(&(tree, object));
            }
            if let Some(t) = state.trees.get_mut(&tree) {
                t.files.insert(object, rebased);
            }
            changed.insert((tree, object));
        }
        changed
            .into_iter()
            .filter_map(|(tree, object)| {
                let map = self.state.trees.get(&tree)?.bytes_of(object)?;
                Some((tree, object, (**map).clone()))
            })
            .collect()
    }

    /// Git's refs, `config` and the checkouts: copies of the built state.
    /// Returns the trees whose checkout it rewrote.
    fn copy(
        &mut self,
        built: &Pointers,
        scratch: &[(BuildRef, Oid)],
        forked: bool,
    ) -> Result<Vec<TreeId>> {
        // The batch is built: from here a failure leaves only stale copies.
        agentfs_failpoints::hit("tree.build_after_built_log")?;
        let repo = self.history.repo().clone();
        repo.refresh()?;
        {
            let _timer = Timer::start(Which::RefCopy);
            if self.stale || forked {
                repo.write_config(&refs::head(), &self.state.upstreams.merges())?;
            }
            if self.stale {
                repo.rebuild_refs(&built.creates())?;
            } else {
                let mut changes = self.copied.changes_to(built);
                changes.extend(scratch.iter().map(|(on, oid)| RefUpdate {
                    refname: on.refname(),
                    new: None,
                    expected_old: Some(*oid),
                }));
                if !changes.is_empty() {
                    repo.ref_transaction(&changes)?;
                }
            }
        }
        let old = std::mem::replace(&mut self.copied, built.clone());
        agentfs_failpoints::hit("tree.build_after_ref_copy")?;
        // A dropped fork's checkout goes after its refs.
        let branches = refs::branches(built)?;
        let dropped: Vec<TreeId> = self
            .checked_out
            .keys()
            .copied()
            .filter(|tree| !branches.contains_key(tree))
            .collect();
        for tree in dropped {
            self.checked_out.remove(&tree);
            remove_checkout(&self.root, tree)?;
        }
        if self.stale {
            remove_stale_checkouts(&self.root, &branches)?;
        }
        let mut rewritten = Vec::new();
        for (tree, head) in branches {
            if !self.stale && old.get(&refs::branch(tree)) == Some(head) {
                continue;
            }
            let previous = self.checked_out.remove(&tree);
            let files = checkout(&repo, &self.root, tree, head, previous)?;
            self.checked_out.insert(tree, files);
            rewritten.push(tree);
        }
        self.stale = false;
        Ok(rewritten)
    }
}

/// A flagged save's evidence, under the notes ref, committed by the builder's
/// commit identity at the step's record time. Any failure is logged with the
/// evidence's text and never fails the batch: the flag is in the commit.
fn write_evidence(repo: &TreeGit, commit: Oid, pending: &Flagged) {
    let written = (|| -> Result<()> {
        let seconds = i64::try_from(pending.at_ns / 1_000_000_000).unwrap_or(i64::MAX);
        let committer =
            git2::Signature::new("agentfs", "agentfs@localhost", &git2::Time::new(seconds, 0))?;
        verify::write_evidence(repo, commit, &pending.evidence, &committer)
    })();
    if let Err(e) = written {
        let text = verify::render_evidence(&pending.evidence).unwrap_or_default();
        eprintln!(
            "tree HistoryEvidenceNotWritten: commit={commit}: {e}; the evidence was: {}",
            text.trim_end()
        );
    }
}

/// Copies at a start: `config`, every ref and every checkout, from the built
/// pointers. Returns what each checkout holds.
pub(in crate::tree_actor) fn copy_all(
    repo: &TreeGit,
    root: &Path,
    pointers: &Pointers,
    upstreams: &Upstreams,
) -> Result<BTreeMap<TreeId, format::CheckedOut>> {
    repo.write_config(&refs::head(), &upstreams.merges())?;
    repo.rebuild_refs(&pointers.creates())?;
    agentfs_failpoints::hit("tree.after_ref_rebuild")?;
    let branches = refs::branches(pointers)?;
    remove_stale_checkouts(root, &branches)?;
    let mut checked_out = BTreeMap::new();
    for (tree, head) in branches {
        checked_out.insert(tree, checkout(repo, root, tree, head, None)?);
    }
    Ok(checked_out)
}

/// Deletes `tree`'s checkout, if it has one.
fn remove_checkout(root: &Path, tree: TreeId) -> Result<()> {
    match std::fs::remove_dir_all(root.join("trees").join(tree.to_string())) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// Deletes each fork's checkout whose branch is gone: a dropped fork's, left
/// by a copy that failed or a process that died before it.
fn remove_stale_checkouts(root: &Path, branches: &BTreeMap<TreeId, Oid>) -> Result<()> {
    let forks = root.join("trees").join("fork");
    let entries = match std::fs::read_dir(&forks) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    for entry in entries {
        let name = entry?.file_name();
        let tree = format!("fork/{}", name.to_string_lossy()).parse::<TreeId>();
        match tree {
            Ok(tree) if branches.contains_key(&tree) => {}
            Ok(tree) => remove_checkout(root, tree)?,
            // Nothing a tree's checkout is named: never agentfs's to delete.
            Err(_) => {}
        }
    }
    Ok(())
}
