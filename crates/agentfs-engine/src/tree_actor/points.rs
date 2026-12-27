//! A group's point: begun under the actor's lock, its members copied off
//! it with the group's gate held, in batches each appended in its own short
//! hold, then its step (docs/trees.md, "Members and points"). The copy
//! reads each member's file in the tree's untracked area: the pieces its
//! calls wrote since the group's last point, those it grew into and the
//! last after a cut, or the whole member at a first point, after a failed
//! copy and at a recovery. Nothing here aligns or line-maps a member.

use std::collections::BTreeMap;
use std::io;
use std::os::unix::fs::FileExt;
use std::sync::Arc;

use agentfs_contracts::TreeId;
use agentfs_contracts::forms::Form;
use agentfs_contracts::meta::{Kind, Meta, Perm};
use agentfs_contracts::pod::WriterAt;
use agentfs_forms::Ranges;
use agentfs_forms::keep::Stores;
use agentfs_forms::when::{GroupKey, PointReason};
use rustix::fs::FileType;

use super::history::built::BuiltSnapshot;
use super::history::ports::{Blobs, GitCommit};
use super::journal::{Change, Entry, PointGroup, PointMember};
use super::recording::FileMap;
use super::tree::TreeFile;
use super::untracked::UntrackedArea;
use super::{Error, RecordNo, Result, TreeActor};

/// The most bytes one batch of a point's copy holds: one record, appended
/// in its own hold of the actor's lock.
pub(in crate::tree_actor) const COPY_BATCH: u64 = 1 << 20;

/// A point due, taken under the lock: its plan, its tree's untracked area,
/// and what the copy compares with: the members its calls reported, each
/// member's length at the group's last point, and that point as history
/// holds it. No record is appended before [`PointStart::unchanged`] has
/// answered that there is something to record.
#[derive(Debug)]
pub(in crate::tree_actor) struct PointStart {
    pub(in crate::tree_actor) tree: TreeId,
    pub(in crate::tree_actor) group: GroupKey,
    form: Form,
    /// Each member's written ranges since the last point, by object; `None`
    /// copies every member whole.
    written: Option<BTreeMap<u64, Ranges>>,
    reason: PointReason,
    by: WriterAt,
    area: UntrackedArea,
    /// Each member by path: its object, as the tree or a call's report
    /// named it.
    known: BTreeMap<String, u64>,
    /// Each member's path and length at the group's last point, by object.
    before: BTreeMap<u64, (String, u64)>,
    /// The group's last point as history's built head holds it; `None`
    /// where a step since changed a member or the head is not built.
    last: Option<Box<LastPoint>>,
}

/// A group's last point, read from history off the lock.
struct LastPoint {
    at: BuiltSnapshot,
    members: Vec<LastMember>,
}

impl std::fmt::Debug for LastPoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LastPoint")
            .field("at", &self.at.at())
            .field("members", &self.members)
            .finish()
    }
}

/// One member at its group's last point: its path, object, value and
/// metadata.
#[derive(Debug)]
struct LastMember {
    path: String,
    object: u64,
    file: Arc<TreeFile>,
    meta: Meta,
}

/// One member as its copy found it: its path, object (`None` for a file no
/// call reported and the tree lacks), metadata, length and copied ranges.
#[derive(Debug)]
pub(in crate::tree_actor) struct Copied {
    path: String,
    object: Option<u64>,
    meta: Meta,
    len: u64,
    ranges: Vec<(u64, u64)>,
}

impl PointStart {
    /// Whether this point would hold what history's last one does, so it
    /// commits nothing (R8.2: a save of nothing commits nothing): the area
    /// holds exactly that point's members, each the same object with its
    /// metadata, length and bytes, every piece a call may have changed
    /// compared. A read that fails is said and answers false, and the point
    /// is made. Off the actor's lock, with the group's gate held.
    pub(in crate::tree_actor) fn unchanged(&self) -> bool {
        self.compare().unwrap_or_else(|e| {
            eprintln!(
                "tree PointCompareFailed: tree={} group={}: {e}; recorded",
                self.tree, self.group.0
            );
            false
        })
    }

    fn compare(&self) -> Result<bool> {
        let Some(last) = &self.last else {
            return Ok(false);
        };
        let found = area_members(&self.area, &self.form, &self.group)?;
        if !last.members.iter().map(|m| &m.path).eq(found.iter()) {
            return Ok(false);
        }
        if last.members.is_empty() {
            return Ok(true);
        }
        // What costs no read of history first: a log's new length is seen
        // before a byte of the database is.
        let mut files = Vec::with_capacity(last.members.len());
        for member in &last.members {
            if self.known.get(&member.path) != Some(&member.object) {
                return Ok(false);
            }
            let fd = match self.area.open_file(&member.path) {
                Ok(fd) => fd,
                Err(e) if agentfs_os::confined::is_gone(&e) => return Ok(false),
                Err(e) => return Err(e.into()),
            };
            let (meta, len) = area_meta(&fd)?;
            let before = self.before.get(&member.object).map(|(_, len)| *len);
            if meta != member.meta || before != Some(len) {
                return Ok(false);
            }
            files.push((member, AreaFile(std::fs::File::from(fd), len)));
        }
        let Some(head) = last.at.head(self.tree) else {
            return Ok(false);
        };
        let blobs = Blobs::default();
        let commit = GitCommit::new(last.at.repo(), head, &blobs)?;
        let stores = Stores::new();
        let none = Ranges::new();
        for (member, file) in &files {
            let within = self
                .written
                .as_ref()
                .map(|written| written.get(&member.object).unwrap_or(&none));
            let value = &member.file.value;
            if !stores
                .store(value.keep())
                .holds(value, &member.path, &commit, file, within)?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The group's member files in the area, in path order, each with what
    /// its copy holds, the bytes read and handed to `append` in batches of
    /// at most [`COPY_BATCH`]. Failpoint `tree.point_copy` before each
    /// batch but the first.
    ///
    /// # Errors
    ///
    /// A failed read of the area, or `append`'s failure.
    pub(in crate::tree_actor) fn copy(
        &self,
        mut append: impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<Vec<Copied>> {
        let members = area_members(&self.area, &self.form, &self.group)?;
        let stores = Stores::new();
        let mut batch: Vec<u8> = Vec::new();
        let mut batches = 0_u64;
        let mut copied = Vec::new();
        for path in members {
            let fd = match self.area.open_file(&path) {
                Ok(fd) => fd,
                Err(e) if agentfs_os::confined::is_gone(&e) => continue,
                Err(e) => return Err(e.into()),
            };
            let (meta, len) = area_meta(&fd)?;
            let object = self.known.get(&path).copied();
            let ranges = self.ranges(&stores, (&path, object), len);
            let file = std::fs::File::from(fd);
            for (start, end) in &ranges {
                let mut at = *start;
                while at < *end {
                    let room = COPY_BATCH - batch.len() as u64;
                    let n = (end - at).min(room);
                    let from = batch.len();
                    batch.resize(from + usize::try_from(n).map_err(|_| Error::TooLarge)?, 0);
                    read_exact_at(&file, &mut batch[from..], at)?;
                    at += n;
                    if batch.len() as u64 == COPY_BATCH {
                        if batches > 0 {
                            agentfs_failpoints::hit("tree.point_copy")?;
                        }
                        append(&batch)?;
                        batches += 1;
                        batch.clear();
                    }
                }
            }
            copied.push(Copied {
                path,
                object,
                meta,
                len,
                ranges,
            });
        }
        if !batch.is_empty() {
            if batches > 0 {
                agentfs_failpoints::hit("tree.point_copy")?;
            }
            append(&batch)?;
        }
        Ok(copied)
    }

    /// What the copy of member `path` of `len` bytes holds: the pieces its
    /// calls wrote, those it grew into since the last point and the last
    /// after a cut, each whole; every byte of a member the last point lacks
    /// or held at another path (its pieces are kept by path), or of a point
    /// that copies all.
    fn ranges(
        &self,
        stores: &Stores,
        (path, object): (&str, Option<u64>),
        len: u64,
    ) -> Vec<(u64, u64)> {
        let whole = if len == 0 { vec![] } else { vec![(0, len)] };
        let (Some(object), Some(written)) = (object, &self.written) else {
            return whole;
        };
        let Some(before) = self
            .before
            .get(&object)
            .filter(|(at, _)| at == path)
            .map(|(_, len)| *len)
        else {
            return whole;
        };
        let mut changed = written.get(&object).cloned().unwrap_or_default();
        if len > before {
            changed.insert(before..len);
        } else if len < before && len > 0 {
            changed.insert(len - 1..len);
        }
        stores
            .store(self.form.keep)
            .extent(&changed)
            .iter()
            .filter(|range| range.start < len)
            .map(|range| (range.start, range.end.min(len)))
            .collect()
    }
}

/// The member files of `group` (members of `form`) in `area`, in path
/// order: every regular file at a name of the group.
///
/// # Errors
///
/// [`Error::Invalid`] for a form of no group; the area's read.
fn area_members(area: &UntrackedArea, form: &Form, group: &GroupKey) -> Result<Vec<String>> {
    let kind = form.group().ok_or(Error::Invalid)?.kind;
    let (dir, _) = group.0.rsplit_once('/').unwrap_or(("", &group.0));
    let mut members = Vec::new();
    for (name, file) in area.entries(dir)? {
        let path = if dir.is_empty() {
            name
        } else {
            format!("{dir}/{name}")
        };
        if file != FileType::RegularFile
            || kind.member(&path).is_none_or(|(main, _)| main != group.0)
        {
            continue;
        }
        members.push(path);
    }
    Ok(members)
}

/// A history image read in order, as a placement reads its bytes.
struct ImageReader<'a> {
    image: &'a (dyn agentfs_lines::Image + Send + Sync),
    at: u64,
}

impl io::Read for ImageReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.image.read_at(buf, self.at)?;
        self.at += read as u64;
        Ok(read)
    }
}

/// A file of the untracked area as an image a store compares.
struct AreaFile(std::fs::File, u64);

impl agentfs_lines::Image for AreaFile {
    fn len(&self) -> u64 {
        self.1
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let room = self.1.saturating_sub(offset);
        let n = usize::try_from(room).map_or(buf.len(), |room| room.min(buf.len()));
        self.0.read_at(&mut buf[..n], offset)
    }
}

/// `file`'s metadata as a point records it, and its length.
fn area_meta(fd: &rustix::fd::OwnedFd) -> Result<(Meta, u64)> {
    let st = rustix::fs::fstat(fd).map_err(io::Error::from)?;
    let len = u64::try_from(st.st_size).map_err(|_| Error::Format)?;
    let meta = Meta {
        kind: Kind::File,
        mode: Perm::from_mode(st.st_mode & 0o7777),
        uid: st.st_uid,
        gid: st.st_gid,
    };
    Ok((meta, len))
}

/// `buf.len()` bytes of `file` at `at`: a file cut short meanwhile cannot
/// be, as the group's calls wait at its gate.
fn read_exact_at(file: &std::fs::File, buf: &mut [u8], at: u64) -> io::Result<()> {
    file.read_exact_at(buf, at)
}

impl TreeActor {
    /// Begins a point of `group` in `tree` under the lock: takes what the
    /// copy compares with. It appends nothing ([`TreeActor::point_open`]).
    /// One that fails here is owed still ([`TreeActor::point_made`]).
    /// Failpoint `tree.point_begin`.
    ///
    /// # Errors
    ///
    /// [`Error::Stopped`]; the area's open.
    pub(in crate::tree_actor) fn point_begin(
        &mut self,
        tree: TreeId,
        group: GroupKey,
        written: Option<Vec<(u64, Ranges)>>,
        reason: PointReason,
        by: Option<WriterAt>,
    ) -> Result<PointStart> {
        if self.is_stopped() {
            return Err(Error::Stopped);
        }
        // The last point as built, when the builder has it by now.
        self.caught_up();
        let form = self.member_of(tree, &group.0)?.3;
        agentfs_failpoints::hit("tree.point_begin")?;
        let area = self.untracked_area(tree)?;
        let t = self.tree(tree)?;
        let mut known: BTreeMap<String, u64> = t.group_members(&group.0).into_iter().collect();
        known.extend(self.asking.reported(tree, &group));
        let before = t
            .group_members(&group.0)
            .into_iter()
            .filter_map(|(path, object)| Some((object, (path, t.bytes.get(&object)?.len()))))
            .collect();
        let by = by.unwrap_or_else(|| self.agentfs());
        let last = self.last_point(tree, &group, reason)?;
        Ok(PointStart {
            tree,
            group,
            form,
            written: written.map(|w| w.into_iter().collect()),
            reason,
            by,
            area,
            known,
            before,
            last,
        })
    }

    /// `group`'s last point in `tree` as history's built head holds it:
    /// `None` where a step since changed a member, or none is built; and for
    /// a group with no member, whose point ends its adoption, but at a
    /// recovery.
    fn last_point(
        &self,
        tree: TreeId,
        group: &GroupKey,
        reason: PointReason,
    ) -> Result<Option<Box<LastPoint>>> {
        let t = self.tree(tree)?;
        let members = t.group_members(&group.0);
        if members.is_empty() && reason != PointReason::Recovery {
            return Ok(None);
        }
        let members: Option<Vec<LastMember>> = members
            .into_iter()
            .map(|(path, object)| {
                Some(LastMember {
                    file: Arc::clone(t.bytes.built_unchanged(&object)?),
                    meta: *t.meta_of(object)?,
                    path,
                    object,
                })
            })
            .collect();
        Ok(members.map(|members| {
            Box::new(LastPoint {
                at: self.history.snapshot(),
                members,
            })
        }))
    }

    /// A point's first record, an empty batch whose number is the point's
    /// id: what its batches and its step name.
    ///
    /// # Errors
    ///
    /// [`Error::Stopped`]; the append's failure.
    pub(in crate::tree_actor) fn point_open(&mut self) -> Result<u64> {
        if self.is_stopped() {
            return Err(Error::Stopped);
        }
        let point = self.next;
        let (seq, _) = self.append_record(Entry::PointBytes { point }, &[])?;
        if seq.record().get() != point {
            return Err(Error::Format);
        }
        Ok(point)
    }

    /// One batch of point `point`'s copy, appended in its own hold.
    ///
    /// # Errors
    ///
    /// [`Error::Stopped`]; the append's failure.
    pub(in crate::tree_actor) fn point_bytes(&mut self, point: u64, batch: &[u8]) -> Result<()> {
        if self.is_stopped() {
            return Err(Error::Stopped);
        }
        self.append_record(Entry::PointBytes { point }, batch)?;
        Ok(())
    }

    /// The step of points `parts`, each begun, opened and copied: one group's, or
    /// two of one tree for a rename between them, recorded as one step so
    /// the change lands or loses whole (rule 3e). From what each copy
    /// found: each member's object (a new number for a file no call
    /// reported), the step appended, the saved tree moved. Its writer and
    /// reason are the first part's. Failpoint `tree.point_before_step`.
    ///
    /// # Errors
    ///
    /// [`Error::Stopped`]; [`Error::Invalid`] for no part or parts of two
    /// trees; a point that does not apply to the tree; the step's append.
    pub(in crate::tree_actor) fn point_finish(
        &mut self,
        parts: Vec<(PointStart, u64, Vec<Copied>)>,
    ) -> Result<RecordNo> {
        agentfs_failpoints::hit("tree.point_before_step")?;
        if self.is_stopped() {
            return Err(Error::Stopped);
        }
        let Some((first, ..)) = parts.first() else {
            return Err(Error::Invalid);
        };
        let (tree, reason, by) = (first.tree, first.reason, first.by.clone());
        if parts.iter().any(|(start, ..)| start.tree != tree) {
            return Err(Error::Invalid);
        }
        let mut groups = Vec::with_capacity(parts.len());
        for (start, point, copied) in parts {
            let mut members = Vec::with_capacity(copied.len());
            for found in copied {
                let object = match found.object {
                    Some(object) => object,
                    None => self.member_object(tree, &found.path)?,
                };
                members.push(PointMember {
                    object,
                    path: found.path,
                    meta: found.meta,
                    len: found.len,
                    ranges: found.ranges,
                });
            }
            groups.push(PointGroup {
                group: start.group.0,
                form: start.form,
                members,
                point,
            });
        }
        let change = Change::Point {
            tree: tree.to_string(),
            groups,
            reason,
            dropped: self.asking.take_lost(),
        };
        if let Err(e) = self.tree(tree)?.check(&change) {
            if let Change::Point { dropped, .. } = change {
                self.asking.lost_at_open(dropped);
            }
            return Err(e);
        }
        let started = std::time::Instant::now();
        let seq = self.next;
        let pointers = self.publish(tree, seq);
        let (recorded, _) = match self.record_step(by, &change, pointers, &mut std::iter::empty()) {
            Ok(recorded) => recorded,
            Err(e) => {
                if let Change::Point { dropped, .. } = change {
                    self.asking.lost_at_open(dropped);
                }
                return Err(e);
            }
        };
        let at_ns = self.last_at_ns;
        let t = self.trees.get_mut(&tree).ok_or(Error::NotFound)?;
        let keys = Self::apply_shape(&mut self.stopped, t, &change, recorded, at_ns);
        let Change::Point { groups, .. } = &change else {
            return Err(Error::Format);
        };
        for member in change.point_members() {
            t.bytes
                .insert(member.object, FileMap::as_before(member.len));
        }
        for g in groups {
            self.asking.pointed(
                tree,
                &GroupKey(g.group.clone()),
                g.members.iter().map(|m| (m.path.clone(), m.object)),
            );
            self.point_made(tree, &GroupKey(g.group.clone()));
        }
        self.touch(tree, recorded, keys);
        self.count_save(started);
        self.after_step();
        Ok(RecordNo::new(recorded))
    }

    /// At open, before any close or recovery point: each take's note a stop
    /// left between the note and its members placed has its groups laid
    /// out in the tree's untracked area as history's built head holds them,
    /// each member placed whole from history, every other file of the group
    /// gone. The head holds the take when its record reached the journal,
    /// else the groups as they were before it: either way the area then
    /// holds what history records, so no recovery point records an unplaced
    /// or part-placed take as a revert. A dropped fork's note goes.
    ///
    /// # Errors
    ///
    /// A failed read of history or write of the area: the open fails and
    /// the note stays, for the next open.
    pub(in crate::tree_actor) fn relay_placings(&mut self) -> Result<()> {
        let placings = self.areas.placings()?;
        if placings.is_empty() {
            return Ok(());
        }
        self.history.wait_built(self.durability().appended())?;
        for placing in placings {
            if self.trees.contains_key(&placing.tree) {
                for group in &placing.groups {
                    self.relay_group(placing.tree, &GroupKey(group.clone()))?;
                    eprintln!(
                        "tree TakeRelaid: tree={} group={group}: a take's members laid out from history at open",
                        placing.tree
                    );
                }
            }
            self.areas.placed(placing.tree)?;
        }
        Ok(())
    }

    /// `group` of `tree` laid out in its untracked area as history's built
    /// head holds it ([`TreeActor::relay_placings`]).
    fn relay_group(&self, tree: TreeId, group: &GroupKey) -> Result<()> {
        let form = self.member_of(tree, &group.0)?.3;
        let area = self.untracked_area(tree)?;
        let t = self.tree(tree)?;
        let members = t.group_members(&group.0);
        for path in area_members(&area, &form, group)? {
            if !members.iter().any(|(member, _)| *member == path) {
                match area.writing().unlink_file(&path) {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    other => other?,
                }
            }
        }
        if members.is_empty() {
            return Ok(());
        }
        let snapshot = self.history.snapshot();
        let head = snapshot.head(tree).ok_or(Error::NotFound)?;
        let blobs = Blobs::default();
        let commit = GitCommit::new(snapshot.repo(), head, &blobs)?;
        let stores = Stores::new();
        let dirs: BTreeMap<String, Meta> = t
            .dirs
            .iter()
            .map(|(path, state)| (path.to_string(), state.meta))
            .collect();
        for (path, object) in members {
            let id = t.identity_of(object).ok_or(Error::Format)?;
            let (value, name) =
                super::history::format::file_of(snapshot.repo(), head, id)?.ok_or(Error::Format)?;
            let meta = *t.meta_of(object).ok_or(Error::Format)?;
            let image = stores.store(value.keep()).bytes(&value, &name, &commit)?;
            let len = image.len();
            let writing = area.writing();
            writing.containers(&path, &mut |dir| dirs.get(dir).copied())?;
            writing.place(
                &path,
                &mut ImageReader {
                    image: &*image,
                    at: 0,
                },
                len,
                meta,
            )?;
        }
        Ok(())
    }

    /// Group `group`'s members as `commit`, a commit of history, holds
    /// them, in path order: each member's path, metadata and bytes, read
    /// whole from its pieces. A member is a file of `group` by `tree`'s
    /// forms ([`TreeActor::member_of`]); none for a group the commit lacks.
    ///
    /// # Errors
    ///
    /// A failed read of history.
    pub(in crate::tree_actor) fn members_at(
        &self,
        tree: TreeId,
        group: &GroupKey,
        commit: git2::Oid,
    ) -> Result<Vec<(String, Meta, Vec<u8>)>> {
        let snapshot = self.history.snapshot();
        let repo = snapshot.repo();
        let read = super::history::format::read_commit_snapshot(repo, commit)?;
        let blobs = Blobs::default();
        let at = GitCommit::new(repo, commit, &blobs)?;
        let stores = Stores::new();
        let mut members = BTreeMap::new();
        for (id, file) in &read.files {
            if !matches!(file.value, agentfs_referee::Value::Opaque(_)) {
                continue;
            }
            let Some(path) = read.names.get(id).map(|h| h.path()).transpose()?.flatten() else {
                continue;
            };
            if self
                .member_of(tree, path)
                .map_or(true, |(key, ..)| key != *group)
            {
                continue;
            }
            let (value, name) =
                super::history::format::file_of(repo, commit, *id)?.ok_or(Error::Format)?;
            let image = stores.store(value.keep()).bytes(&value, &name, &at)?;
            let mut bytes = Vec::new();
            io::Read::read_to_end(
                &mut ImageReader {
                    image: &*image,
                    at: 0,
                },
                &mut bytes,
            )?;
            if bytes.len() as u64 != image.len() {
                return Err(Error::Format);
            }
            members.insert(path.to_owned(), (file.meta, bytes));
        }
        Ok(members
            .into_iter()
            .map(|(path, (meta, bytes))| (path, meta, bytes))
            .collect())
    }

    /// Whether `tree`'s untracked area holds group `group` exactly as
    /// `members` lists it: the same member files, each with its metadata
    /// and bytes.
    ///
    /// # Errors
    ///
    /// A failed read of the area.
    pub(in crate::tree_actor) fn area_holds(
        &self,
        tree: TreeId,
        group: &GroupKey,
        members: &[(String, Meta, Vec<u8>)],
    ) -> Result<bool> {
        let form = self.member_of(tree, &group.0)?.3;
        let area = self.untracked_area(tree)?;
        let found = area_members(&area, &form, group)?;
        if !found.iter().eq(members.iter().map(|(path, ..)| path)) {
            return Ok(false);
        }
        for (path, meta, bytes) in members {
            let fd = match area.open_file(path) {
                Ok(fd) => fd,
                Err(e) if agentfs_os::confined::is_gone(&e) => return Ok(false),
                Err(e) => return Err(e.into()),
            };
            let (there, len) = area_meta(&fd)?;
            if there != *meta || len != bytes.len() as u64 {
                return Ok(false);
            }
            let mut held = Vec::with_capacity(bytes.len());
            io::Read::read_to_end(&mut std::fs::File::from(fd), &mut held)?;
            if held != *bytes {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Group `group` of `tree` laid out in its untracked area as `members`
    /// lists it: every other member file gone, each listed one placed
    /// whole and atomically, its directories made as `tree` holds them.
    ///
    /// # Errors
    ///
    /// A failed write of the area.
    pub(in crate::tree_actor) fn lay_group(
        &self,
        tree: TreeId,
        group: &GroupKey,
        form: &Form,
        members: &[(String, Meta, &[u8])],
    ) -> Result<()> {
        let area = self.untracked_area(tree)?;
        for path in area_members(&area, form, group)? {
            if !members.iter().any(|(member, ..)| *member == path) {
                match area.writing().unlink_file(&path) {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    other => other?,
                }
            }
        }
        let t = self.tree(tree)?;
        let dirs: BTreeMap<String, Meta> = t
            .dirs
            .iter()
            .map(|(path, state)| (path.to_string(), state.meta))
            .collect();
        for (path, meta, bytes) in members {
            let writing = area.writing();
            writing.containers(path, &mut |dir| dirs.get(dir).copied())?;
            writing.place(path, &mut &bytes[..], bytes.len() as u64, *meta)?;
        }
        Ok(())
    }

    /// Point `start` copied and recorded with the actor's lock held: a
    /// stop's, a fork's and a recovery's, when no call runs. One that would
    /// hold what the last does records nothing ([`PointStart::unchanged`]).
    /// A failure is the point's loss ([`TreeActor::point_lost`]).
    ///
    /// # Errors
    ///
    /// The copy's or the step's failure.
    pub(in crate::tree_actor) fn point_here(
        &mut self,
        start: PointStart,
    ) -> Result<Option<RecordNo>> {
        let (tree, group) = (start.tree, start.group.clone());
        if start.unchanged() {
            self.point_made(tree, &group);
            return Ok(None);
        }
        let mut opened = None;
        let done = (|| {
            let point = *opened.insert(self.point_open()?);
            let copied = start.copy(|batch| self.point_bytes(point, batch))?;
            self.point_finish(vec![(start, point, copied)])
        })();
        if done.is_err() {
            self.point_lost(tree, &group, opened);
        }
        done.map(Some)
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::FileExt;
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use agentfs_contracts::TreeId;
    use agentfs_contracts::clients::FileOwner;
    use agentfs_contracts::pod::PodContext;

    use super::COPY_BATCH;
    use crate::tree_actor::Recording;
    use crate::tree_actor::test_support::{ATTRS, new_actor_with, writer};

    const ROOT: TreeId = TreeId::Root;

    /// The gate test: while one group's point is copied (its gate held, the
    /// copy between two batches), another group's member writes and makes
    /// its own point, and another file is saved, each to its end: the copy
    /// holds neither the actor's lock nor any other group.
    #[test]
    fn a_copy_holds_only_its_group() {
        let tmp = tempfile::tempdir().unwrap();
        drop(new_actor_with(
            tmp.path(),
            crate::tree_actor::Upkeep::default(),
        ));
        let info = tmp.path().join("history.git/info");
        std::fs::create_dir_all(&info).unwrap();
        std::fs::write(
            info.join("attributes"),
            "*.db* agentfs.commit=fsync agentfs.group=sqlite\n",
        )
        .unwrap();
        let recording = Recording::open(tmp.path(), &PodContext::default()).unwrap();
        let w = writer("w");
        let owner = FileOwner {
            uid: rustix::process::getuid().as_raw(),
            gid: rustix::process::getgid().as_raw(),
        };
        // Two batches of a.db.
        let big = vec![7_u8; usize::try_from(COPY_BATCH).unwrap() + 4096];
        let (done, finished) = mpsc::channel();
        let finished = Mutex::new(finished);
        let once = Mutex::new(Some(done));
        let other = Arc::clone(&recording);
        let w_b = w.clone();
        let seen: Arc<Mutex<Vec<Result<(), String>>>> = Arc::default();
        let seen_hook = Arc::clone(&seen);
        recording.in_copy_with(move || {
            let Some(done) = once.lock().unwrap().take() else {
                return;
            };
            let (other, w_b) = (Arc::clone(&other), w_b.clone());
            std::thread::spawn(move || {
                let result = (|| -> crate::tree_actor::Result<()> {
                    let held = [other.hold_group(ROOT, "b.db")?];
                    let (fd, h) =
                        other.member_create(&held, ROOT, "b.db", w_b.clone(), (0o644, owner))?;
                    other.member_writing(&held, h, 0..5)?;
                    std::fs::File::from(fd).write_all_at(b"other", 0)?;
                    other.member_wrote(&held, h, false)?;
                    other.member_synced(&held, h)?;
                    other.member_closed(&held, h)?;
                    drop(held);
                    let mut actor = other.actor()?;
                    let f = actor.write_open(ROOT, "notes.md", &w_b, Some(ATTRS))?;
                    actor.write(f, 0, b"saved", false)?;
                    actor.close(f)?;
                    Ok(())
                })();
                let _ = done.send(result.map_err(|e| e.to_string()));
            });
            let answer = finished
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(60))
                .map_err(|e| format!("held by the copy: {e}"))
                .and_then(|r| r);
            seen_hook.lock().unwrap().push(answer);
        });
        let held = [recording.hold_group(ROOT, "a.db").unwrap()];
        let (fd, h) = recording
            .member_create(&held, ROOT, "a.db", w.clone(), (0o644, owner))
            .unwrap();
        recording
            .member_writing(&held, h, 0..big.len() as u64)
            .unwrap();
        std::fs::File::from(fd).write_all_at(&big, 0).unwrap();
        recording.member_wrote(&held, h, false).unwrap();
        recording.member_synced(&held, h).unwrap();
        drop(held);
        assert_eq!(*seen.lock().unwrap(), vec![Ok(())]);
        let actor = recording.actor().unwrap();
        assert_eq!(actor.read(ROOT, "notes.md").unwrap(), b"saved");
    }
}
