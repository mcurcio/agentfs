//! The pieces store, a group member's: its bytes as pieces of [`PIECE`]
//! bytes at fixed offsets, each a blob at `pieces/<aa>/<bb>/<path>/<i>`, and
//! an opaque value won or lost whole. A point writes only the pieces its
//! copy changed: those its written ranges touch, those past the old length,
//! and the last after a truncate; it deletes those past the new length. A
//! member holds exactly ceil(length / [`PIECE`]) pieces, every index
//! present, the last holding what remains; an empty member has no folder;
//! a zero piece is one blob, shared. Nothing here aligns or line-maps a
//! member, or reads a piece no step changed.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::ops::Range;

use agentfs_lines::Image;
use agentfs_referee::{EventNumber, Opaque, OpaqueHistory, Value};
use serde::{Deserialize, Serialize};

use super::{Changed, FileValue, KeptBy, Prior, Store, StoreError};
use crate::Part;
use crate::Ranges;
use crate::ports::{BlobId, Checkout, Commit, Differ, Entries, Folder, Place};

/// A piece's size: SQLite's default page, fixed (the owner, 2026-11-30:
/// the piece size is not a setting).
pub const PIECE: u64 = 4096;

/// The largest index eight hex digits name: 16 TiB of pieces.
const LAST_INDEX: u64 = u32::MAX as u64;

/// [`agentfs_contracts::forms::Keep::Pieces`]'s store.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pieces;

/// Pieces' record of a file beside its opaque value: its length, and the
/// step that derived it, which only that step's layout reads.
#[derive(Clone, Debug, Eq)]
pub(super) struct Record {
    length: u64,
    step: Step,
}

/// Two records of the same length are the same: the step is how a layout
/// writes the value, not the value.
impl PartialEq for Record {
    fn eq(&self, other: &Self) -> bool {
        self.length == other.length
    }
}

/// What a step changed, for its layout.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Step {
    /// Not known (a leaf read back, a first point, a recovery): every piece
    /// written, the folder replaced.
    All,
    /// The written ranges, rounded out to whole pieces, over a prior of
    /// `before` bytes.
    Ranges { before: u64, written: Ranges },
}

/// The record as the `lines/` leaf's fourth element holds it:
/// `{"pieces": {"piece": 4096, "length": n}}`.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase", deny_unknown_fields)]
pub(super) enum Stored {
    Pieces { piece: u64, length: u64 },
}

impl Record {
    /// The file's length.
    pub(super) fn length(&self) -> u64 {
        self.length
    }

    /// The leaf's fourth element.
    pub(super) fn stored(&self) -> Stored {
        Stored::Pieces {
            piece: PIECE,
            length: self.length,
        }
    }

    /// A leaf's fourth element read back: [`StoreError::Format`] for another
    /// piece size.
    pub(super) fn read(stored: Stored) -> Result<Self, StoreError> {
        let Stored::Pieces { piece, length } = stored;
        if piece != PIECE {
            return Err(StoreError::Format);
        }
        Ok(Self {
            length,
            step: Step::All,
        })
    }
}

/// A value's opaque value and pieces' record: [`StoreError::OtherStore`]
/// for a value pieces does not keep.
fn record_of(value: &FileValue) -> Result<(&Opaque, &Record), StoreError> {
    match (&value.landing, &value.kept.0) {
        (Value::Opaque(opaque), KeptBy::Pieces(record)) => Ok((opaque, record)),
        _ => Err(StoreError::OtherStore),
    }
}

/// A file value of pieces.
pub(super) fn value(opaque: Opaque, record: Record) -> FileValue {
    FileValue {
        landing: Value::Opaque(opaque),
        kept: super::Kept(KeptBy::Pieces(record)),
    }
}

/// The version an empty value holds: no step wrote it.
const NO_VERSION: EventNumber = EventNumber::new(0);

/// The pieces that hold `length` bytes.
fn count(length: u64) -> u64 {
    length.div_ceil(PIECE)
}

/// Piece `index`'s name below its file's folder: eight hex digits in four
/// folders, so a name never changes as the file grows.
fn index_name(index: u64) -> Result<String, StoreError> {
    if index > LAST_INDEX {
        return Err(StoreError::Format);
    }
    Ok(format!(
        "{:02x}/{:02x}/{:02x}/{:02x}",
        (index >> 24) & 0xff,
        (index >> 16) & 0xff,
        (index >> 8) & 0xff,
        index & 0xff
    ))
}

/// The folder of `name`'s pieces, or one piece in it.
fn place<'a>(name: &'a str, within: Option<&'a str>) -> Place<'a> {
    Place {
        folder: Folder::Pieces,
        name,
        within,
    }
}

/// `range` rounded out to whole pieces.
fn rounded(range: Range<u64>) -> Range<u64> {
    let start = range.start - range.start % PIECE;
    let end = range.end.div_ceil(PIECE).saturating_mul(PIECE);
    start..end
}

/// Writes pieces into one layout: each read once, a zero piece stored once.
struct Writer<'a> {
    name: &'a str,
    after: &'a dyn Image,
    out: &'a mut dyn Entries,
    zero: Option<BlobId>,
    buf: Vec<u8>,
}

impl Writer<'_> {
    fn put(&mut self, index: u64) -> Result<(), StoreError> {
        let at = index * PIECE;
        let len = PIECE.min(self.after.len() - at);
        let n = usize::try_from(len).map_err(|_| StoreError::Format)?;
        self.buf.resize(n, 0);
        let mut done = 0;
        while done < n {
            let read = self
                .after
                .read_at(&mut self.buf[done..], at + done as u64)
                .map_err(agentfs_lines::Error::from)?;
            if read == 0 {
                return Err(StoreError::Format);
            }
            done += read;
        }
        let within = index_name(index)?;
        let place = place(self.name, Some(&within));
        let zero = len == PIECE && self.buf.iter().all(|b| *b == 0);
        match (zero, self.zero) {
            (true, Some(id)) => self.out.put_blob(place, id),
            _ => {
                let piece: &[u8] = &self.buf;
                let id = self.out.put_image(place, &piece, 0..len)?;
                if zero {
                    self.zero = Some(id);
                }
            }
        }
        Ok(())
    }
}

impl Store for Pieces {
    /// Each range rounded out to whole pieces: a point copies a piece
    /// written in part whole, so it is of one instant.
    fn extent(&self, written: &Ranges) -> Ranges {
        let mut out = Ranges::new();
        for range in written.iter() {
            out.insert(rounded(range));
        }
        out
    }

    /// No bytes, no version.
    fn empty(&self) -> FileValue {
        value(
            Opaque {
                version: NO_VERSION,
                history: OpaqueHistory::default(),
            },
            Record {
                length: 0,
                step: Step::All,
            },
        )
    }

    /// A new version written over the prior's, and the step's pieces: the
    /// written ranges over the prior's length, or all where no prior or
    /// change is known. A rename over a fresh file is written over the
    /// replaced file's version, every piece new at its name.
    fn derive(
        &self,
        event: EventNumber,
        prior: Prior<'_>,
        after: &dyn Image,
        changed: Changed<'_>,
        _: &mut dyn Differ,
    ) -> Result<FileValue, StoreError> {
        let over = |old: &Opaque| {
            if old.version == NO_VERSION {
                Opaque::first(event)
            } else {
                old.written_over(event)
            }
        };
        let (opaque, before) = match prior {
            Prior::Fresh => (Opaque::first(event), None),
            Prior::Same(value, _) => {
                let (old, record) = record_of(value)?;
                (over(old), Some(record.length))
            }
            Prior::Replaced(value, _) => (over(record_of(value)?.0), None),
        };
        let length = after.len();
        let step = match (before, changed) {
            (Some(before), Changed::Ranges(written)) => Step::Ranges {
                before,
                written: self.extent(written),
            },
            (Some(before), Changed::Appended) => {
                let mut written = Ranges::new();
                written.insert(rounded(before.min(length)..length));
                Step::Ranges { before, written }
            }
            _ => Step::All,
        };
        Ok(value(opaque, Record { length, step }))
    }

    /// The step's pieces at `name`: those written, those past the old
    /// length, the last after a cut; those past the new length deleted.
    /// A value read back, or a step of unknown change, replaces the folder
    /// whole. An empty member has no folder.
    fn lay_out(
        &self,
        name: &str,
        value: &FileValue,
        after: &dyn Image,
        out: &mut dyn Entries,
    ) -> Result<(), StoreError> {
        let (_, record) = record_of(value)?;
        let length = record.length;
        if after.len() != length {
            return Err(StoreError::Format);
        }
        if count(length) > LAST_INDEX + 1 {
            return Err(StoreError::Format);
        }
        let mut writer = Writer {
            name,
            after,
            out,
            zero: None,
            buf: vec![0; 0],
        };
        match &record.step {
            Step::All => {
                writer.out.delete(place(name, None));
                for index in 0..count(length) {
                    writer.put(index)?;
                }
            }
            Step::Ranges { before, written } => {
                let before = *before;
                let mut write = Ranges::new();
                for range in written.iter() {
                    write.insert(range.start..range.end.min(count(length) * PIECE));
                }
                if length > before {
                    // Every index the file grew into: written or a hole.
                    write.insert(rounded(before..length));
                } else if length < before && length % PIECE != 0 {
                    // The cut's last piece holds less than it did.
                    write.insert(rounded(length - 1..length));
                }
                for range in write.iter() {
                    for index in range.start / PIECE..range.end.div_ceil(PIECE) {
                        writer.put(index)?;
                    }
                }
                if length == 0 {
                    writer.out.delete(place(name, None));
                } else {
                    for index in count(length)..count(before) {
                        let within = index_name(index)?;
                        writer.out.delete(place(name, Some(&within)));
                    }
                }
            }
        }
        Ok(())
    }

    /// The step's pieces over the base's folder: a step of ranges writes
    /// only the pieces it changed, so the rest are the base's; a step of
    /// unknown change replaces the folder and needs none of it. Without the
    /// bytes, every piece is the base's (an empty member has none).
    fn lay_out_over_base(
        &self,
        name: &str,
        value: &FileValue,
        after: Option<&dyn Image>,
        out: &mut dyn Entries,
    ) -> Result<(), StoreError> {
        let (_, record) = record_of(value)?;
        let kept = match (&record.step, after) {
            (_, None) => record.length,
            (Step::Ranges { before, .. }, Some(_)) => *before,
            (Step::All, Some(_)) => 0,
        };
        if kept > 0 {
            out.carry(place(name, None));
        }
        match after {
            Some(after) => self.lay_out(name, value, after, out),
            None => Ok(()),
        }
    }

    /// The name's folder, whole.
    fn remove(&self, name: &str, _: &FileValue, out: &mut dyn Entries) {
        out.delete(place(name, None));
    }

    /// Nothing: a member is a file of its tree's untracked area, never of
    /// the private checkout. A take or a sync that writes a member writes it
    /// from its pieces (slice DB3).
    fn check_out(&self, _: &dyn Commit, _: &mut dyn Checkout) -> Result<(), StoreError> {
        Ok(())
    }

    /// The member's bytes at `at`, every piece read in index order.
    fn bytes(
        &self,
        value: &FileValue,
        name: &str,
        at: &dyn Commit,
    ) -> Result<Box<dyn Image + Send + Sync>, StoreError> {
        let (_, record) = record_of(value)?;
        let mut bytes = Vec::new();
        for index in 0..count(record.length) {
            let within = index_name(index)?;
            let piece = at
                .blob(place(name, Some(&within)))?
                .ok_or(StoreError::Format)?;
            let want = PIECE.min(record.length - index * PIECE);
            if piece.len() != want {
                return Err(StoreError::Format);
            }
            let start = bytes.len();
            bytes.resize(
                start + usize::try_from(want).map_err(|_| StoreError::Format)?,
                0,
            );
            let mut done = start;
            while done < bytes.len() {
                let read = piece
                    .read_at(&mut bytes[done..], (done - start) as u64)
                    .map_err(agentfs_lines::Error::from)?;
                if read == 0 {
                    return Err(StoreError::Format);
                }
                done += read;
            }
        }
        Ok(Box::new(bytes))
    }

    /// Piece by piece, each read once: the record's length first, then
    /// each piece `within` touches against `file`'s bytes at its offset.
    fn holds(
        &self,
        value: &FileValue,
        name: &str,
        at: &dyn Commit,
        file: &dyn Image,
        within: Option<&Ranges>,
    ) -> Result<bool, StoreError> {
        let (_, record) = record_of(value)?;
        if record.length != file.len() {
            return Ok(false);
        }
        let touched = within.map(|within| self.extent(within));
        for range in super::compared(touched.as_ref(), record.length) {
            for index in range.start / PIECE..count(range.end) {
                let piece = at
                    .blob(place(name, Some(&index_name(index)?)))?
                    .ok_or(StoreError::Format)?;
                let want = PIECE.min(record.length - index * PIECE);
                if piece.len() != want || !super::same(&*piece, 0, file, index * PIECE, want)? {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// A member is won or lost whole (R16.2): the decided value is one
    /// source's version, and the member is that source's bytes, one part.
    /// [`StoreError::Format`] where no source holds the version;
    /// [`StoreError::OtherStore`] for a decided value of lines. Its record
    /// is the source's length, laid out whole at its take.
    fn assemble(
        &self,
        decided: &Value,
        sources: &[(&FileValue, &dyn Image)],
    ) -> Result<(FileValue, Vec<Part>), StoreError> {
        let Value::Opaque(decided) = decided else {
            return Err(StoreError::OtherStore);
        };
        let (source, record, image) = sources
            .iter()
            .enumerate()
            .find_map(|(at, (value, image))| match record_of(value) {
                Ok((opaque, record)) if opaque.version == decided.version => {
                    Some((at, record, *image))
                }
                _ => None,
            })
            .ok_or(StoreError::Format)?;
        if image.len() != record.length {
            return Err(StoreError::Format);
        }
        let parts = if record.length == 0 {
            Vec::new()
        } else {
            vec![Part {
                source,
                offset: 0,
                len: record.length,
            }]
        };
        Ok((
            value(
                decided.clone(),
                Record {
                    length: record.length,
                    step: Step::All,
                },
            ),
            parts,
        ))
    }
}

#[cfg(test)]
#[expect(
    clippy::single_range_in_vec_init,
    reason = "a list of written ranges that holds one range"
)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::BTreeMap;

    use super::*;
    use crate::ports::PortResult;

    struct NoDiff;

    impl Differ for NoDiff {
        fn histogram(
            &mut self,
            _: &dyn Image,
            _: &dyn Image,
        ) -> Result<Vec<agentfs_lines::Hunk>, agentfs_lines::Error> {
            panic!("pieces never diff");
        }
    }

    /// An image that counts the bytes read from it.
    struct Counted<'a> {
        bytes: &'a [u8],
        read: Cell<u64>,
    }

    impl Image for Counted<'_> {
        fn len(&self) -> u64 {
            self.bytes.len() as u64
        }

        fn read_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
            let n = (&self.bytes).read_at(buf, offset)?;
            self.read.set(self.read.get() + n as u64);
            Ok(n)
        }
    }

    /// A commit's `pieces/` as a fake port lays it out: each blob by its
    /// place, with every `put_image` counted and every blob id's bytes.
    #[derive(Default)]
    struct Tree {
        entries: BTreeMap<String, BlobId>,
        blobs: Vec<Vec<u8>>,
        put_images: u64,
        /// The places carried from the base, in order.
        carried: Vec<String>,
    }

    impl Tree {
        fn key(at: &Place<'_>) -> String {
            match at.within {
                Some(within) => format!("{}/{}/{within}", at.folder.name(), at.name),
                None => format!("{}/{}", at.folder.name(), at.name),
            }
        }

        /// The pieces at `name`, in index order.
        fn pieces(&self, name: &str) -> Vec<(String, Vec<u8>)> {
            let prefix = format!("pieces/{name}/");
            self.entries
                .iter()
                .filter_map(|(k, id)| {
                    k.strip_prefix(&prefix).map(|i| {
                        (
                            i.to_owned(),
                            self.blobs[usize::try_from(id.get()).unwrap()].clone(),
                        )
                    })
                })
                .collect()
        }
    }

    impl Entries for Tree {
        fn put_image(
            &mut self,
            at: Place<'_>,
            image: &dyn Image,
            range: Range<u64>,
        ) -> PortResult<BlobId> {
            let mut buf = vec![0; usize::try_from(range.end - range.start).unwrap()];
            image.read_at(&mut buf, range.start).unwrap();
            self.put_images += 1;
            self.blobs.push(buf);
            let id = BlobId::new(self.blobs.len() as u64 - 1);
            self.entries.insert(Self::key(&at), id);
            Ok(id)
        }

        fn put_blob(&mut self, at: Place<'_>, id: BlobId) {
            self.entries.insert(Self::key(&at), id);
        }

        fn delete(&mut self, at: Place<'_>) {
            let key = Self::key(&at);
            let folder = format!("{key}/");
            self.entries
                .retain(|k, _| *k != key && !(at.within.is_none() && k.starts_with(&folder)));
        }

        /// The base is the tree laid out so far: what it holds stays.
        fn carry(&mut self, at: Place<'_>) {
            self.carried.push(Self::key(&at));
        }
    }

    /// The tree read back as a commit.
    struct Read<'a>(&'a RefCell<Tree>);

    impl Commit for Read<'_> {
        fn blob(&self, at: Place<'_>) -> PortResult<Option<Box<dyn Image + Send + Sync>>> {
            let tree = self.0.borrow();
            Ok(tree.entries.get(&Tree::key(&at)).map(|id| {
                Box::new(tree.blobs[usize::try_from(id.get()).unwrap()].clone())
                    as Box<dyn Image + Send + Sync>
            }))
        }
    }

    /// One member's steps laid out in one tree, each derived from the last.
    struct Member {
        tree: RefCell<Tree>,
        bytes: Vec<u8>,
        value: Option<FileValue>,
        event: u64,
    }

    impl Member {
        fn new() -> Self {
            Self {
                tree: RefCell::new(Tree::default()),
                bytes: Vec::new(),
                value: None,
                event: 0,
            }
        }

        /// A step to `after`, which changed `written` (`None`: unknown);
        /// the bytes read from `after` and the `put_image` calls it made.
        fn step(&mut self, after: &[u8], written: Option<&[Range<u64>]>) -> (u64, u64) {
            self.event += 1;
            let mut ranges = Ranges::new();
            for r in written.unwrap_or(&[]) {
                ranges.insert(r.clone());
            }
            let before: &[u8] = &self.bytes;
            let prior = match &self.value {
                Some(value) => Prior::Same(value, &before),
                None => Prior::Fresh,
            };
            let changed = match written {
                Some(_) => Changed::Ranges(&ranges),
                None => Changed::Unknown,
            };
            let image = Counted {
                bytes: after,
                read: Cell::new(0),
            };
            let value = Pieces
                .derive(
                    EventNumber::new(self.event),
                    prior,
                    &image,
                    changed,
                    &mut NoDiff,
                )
                .unwrap();
            let puts = self.tree.borrow().put_images;
            Pieces
                .lay_out("s.db", &value, &image, &mut *self.tree.borrow_mut())
                .unwrap();
            self.bytes = after.to_vec();
            self.value = Some(value);
            (image.read.get(), self.tree.borrow().put_images - puts)
        }

        /// The member read back: exactly its bytes, every piece present.
        fn check(&self) {
            let value = self.value.as_ref().unwrap();
            let image = Pieces.bytes(value, "s.db", &Read(&self.tree)).unwrap();
            let mut back = vec![0; usize::try_from(image.len()).unwrap()];
            image.read_at(&mut back, 0).unwrap();
            assert_eq!(back, self.bytes, "the pieces hold the member's bytes");
            let pieces = self.tree.borrow().pieces("s.db");
            assert_eq!(pieces.len() as u64, count(self.bytes.len() as u64));
            for (i, (name, _)) in pieces.iter().enumerate() {
                assert_eq!(*name, index_name(i as u64).unwrap(), "every index present");
            }
        }
    }

    fn bytes(len: usize, seed: u8) -> Vec<u8> {
        (0..len)
            .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed) | 1)
            .collect()
    }

    #[test]
    fn a_pieces_name_is_eight_hex_digits_in_four_folders() {
        assert_eq!(index_name(0).unwrap(), "00/00/00/00");
        assert_eq!(index_name(0x63ff).unwrap(), "00/00/63/ff");
        assert_eq!(index_name(LAST_INDEX).unwrap(), "ff/ff/ff/ff");
        assert!(index_name(LAST_INDEX + 1).is_err());
    }

    #[test]
    fn the_extent_rounds_out_to_whole_pieces() {
        let mut written = Ranges::new();
        written.insert(10..20);
        written.insert(4096..4097);
        written.insert(3 * PIECE..4 * PIECE);
        assert_eq!(
            Pieces.extent(&written).iter().collect::<Vec<_>>(),
            vec![0..2 * PIECE, 3 * PIECE..4 * PIECE]
        );
    }

    /// The first point writes every piece, exactly the bytes, the last
    /// holding what remains; a routine point writes only the pieces it
    /// changed and reads no other.
    #[test]
    fn a_point_writes_and_reads_only_the_pieces_it_changed() {
        let mut m = Member::new();
        let mut db = bytes(10 * PIECE as usize + 100, 1);
        let (read, puts) = m.step(&db, None);
        assert_eq!((read, puts), (db.len() as u64, 11));
        m.check();
        db[5000] ^= 0xff;
        db[9 * PIECE as usize] ^= 0xff;
        let (read, puts) = m.step(&db, Some(&[5000..5001, 9 * PIECE..9 * PIECE + 1]));
        assert_eq!(puts, 2, "only the two written pieces are hashed");
        assert_eq!(read, 2 * PIECE, "no other piece is read");
        m.check();
    }

    /// A truncate deletes the pieces past the new length and rewrites the
    /// last; no stale piece is left.
    #[test]
    fn a_truncate_leaves_no_stale_piece() {
        let mut m = Member::new();
        let db = bytes(8 * PIECE as usize, 2);
        m.step(&db, None);
        let cut = db[..3 * PIECE as usize + 10].to_vec();
        let (_, puts) = m.step(&cut, Some(&[]));
        assert_eq!(puts, 1, "the cut's last piece only");
        m.check();
        // A cut at a piece's edge rewrites nothing.
        let even = cut[..2 * PIECE as usize].to_vec();
        assert_eq!(m.step(&even, Some(&[])).1, 0);
        m.check();
    }

    /// An extension past the old length stores each new index: a hole's
    /// zero pieces are one shared blob, the written piece its own.
    #[test]
    fn a_holes_pieces_are_present_and_one_zero_blob() {
        let mut m = Member::new();
        let db = bytes(PIECE as usize, 3);
        m.step(&db, None);
        let mut grown = db.clone();
        grown.resize(6 * PIECE as usize, 0);
        grown[5 * PIECE as usize + 1] = 7;
        let (_, puts) = m.step(&grown, Some(&[5 * PIECE + 1..5 * PIECE + 2]));
        assert_eq!(puts, 2, "one zero blob and the written piece");
        m.check();
        let tree = m.tree.borrow();
        let ids: Vec<_> = (1..5)
            .map(|i| tree.entries[&format!("pieces/s.db/{}", index_name(i).unwrap())])
            .collect();
        assert!(ids.windows(2).all(|w| w[0] == w[1]), "{ids:?}");
    }

    /// A member's pieces hold a file's bytes only when every piece and
    /// the length match: one changed byte, one byte more or less, is not.
    #[test]
    fn the_pieces_hold_a_file_only_byte_for_byte() {
        let mut m = Member::new();
        let db = bytes(3 * PIECE as usize + 7, 8);
        m.step(&db, None);
        let value = m.value.clone().unwrap();
        let within = |file: &[u8], within: Option<&[Range<u64>]>| {
            let within = within.map(|ranges| {
                let mut out = Ranges::new();
                ranges.iter().for_each(|r| out.insert(r.clone()));
                out
            });
            Pieces
                .holds(&value, "s.db", &Read(&m.tree), &file, within.as_ref())
                .unwrap()
        };
        let holds = |file: &[u8]| within(file, None);
        assert!(holds(&db));
        let mut changed = db.clone();
        changed[2 * PIECE as usize + 1] ^= 1;
        assert!(!holds(&changed));
        // Only the pieces a range touches are compared, and the length.
        let at = 2 * PIECE + 1;
        assert!(!within(&changed, Some(&[at..at + 1])));
        assert!(!within(&changed, Some(&[2 * PIECE + 9..u64::MAX])));
        assert!(within(&changed, Some(&[0..2 * PIECE])));
        assert!(!within(&db[..db.len() - 1], Some(&[])));
        assert!(!holds(&db[..db.len() - 1]));
        assert!(!holds(&[db.as_slice(), &[0]].concat()));
        // An empty member holds no bytes, and no piece is read.
        m.step(&[], Some(&[]));
        let empty = m.value.clone().unwrap();
        assert!(
            Pieces
                .holds(&empty, "s.db", &Read(&m.tree), &&[][..], None)
                .unwrap()
        );
    }

    /// An empty member has no folder; its value reads back as no bytes.
    #[test]
    fn an_empty_member_has_no_folder() {
        let mut m = Member::new();
        m.step(&bytes(3 * PIECE as usize, 4), None);
        m.step(&[], Some(&[]));
        assert!(m.tree.borrow().entries.is_empty());
        m.check();
        let mut fresh = Member::new();
        assert_eq!(fresh.step(&[], None), (0, 0));
        assert!(fresh.tree.borrow().entries.is_empty());
    }

    /// A step of unknown change replaces the folder whole: a recovery's
    /// point leaves no piece of a longer past.
    #[test]
    fn an_unknown_change_replaces_the_folder() {
        let mut m = Member::new();
        m.step(&bytes(5 * PIECE as usize, 5), None);
        m.step(&bytes(2 * PIECE as usize, 6), None);
        m.check();
    }

    /// Over the base, a member without its bytes is its base's folder,
    /// nothing written; a step of ranges keeps the base's folder and writes
    /// only what it changed; a step of unknown change needs no base.
    #[test]
    fn a_layout_over_the_base_never_writes_bytes_it_was_not_given() {
        let mut m = Member::new();
        m.step(&bytes(3 * PIECE as usize, 1), None);
        let value = m.value.clone().unwrap();
        let puts = m.tree.borrow().put_images;
        Pieces
            .lay_out_over_base("s.db", &value, None, &mut *m.tree.borrow_mut())
            .unwrap();
        assert_eq!(m.tree.borrow().put_images, puts, "nothing written");
        assert_eq!(m.tree.borrow().carried, ["pieces/s.db"]);
        let mut after = m.bytes.clone();
        after[PIECE as usize] ^= 0xff;
        let mut written = Ranges::new();
        written.insert(PIECE..PIECE + 1);
        let slice: &[u8] = &after;
        let image: &dyn Image = &slice;
        let ranges = Pieces
            .derive(
                EventNumber::new(9),
                Prior::Same(&value, &&m.bytes[..]),
                &&after[..],
                Changed::Ranges(&written),
                &mut NoDiff,
            )
            .unwrap();
        Pieces
            .lay_out_over_base("s.db", &ranges, Some(image), &mut *m.tree.borrow_mut())
            .unwrap();
        assert_eq!(m.tree.borrow().carried.len(), 2, "the base's folder kept");
        assert_eq!(m.tree.borrow().put_images, puts + 1, "one piece written");
        let fresh = Pieces
            .derive(
                EventNumber::new(10),
                Prior::Fresh,
                &&after[..],
                Changed::Unknown,
                &mut NoDiff,
            )
            .unwrap();
        Pieces
            .lay_out_over_base("s.db", &fresh, Some(image), &mut *m.tree.borrow_mut())
            .unwrap();
        assert_eq!(m.tree.borrow().carried.len(), 2, "no base needed");
        m.bytes = after;
        m.value = Some(fresh);
        m.check();
    }

    /// A take writes a member whole from the one source holding its
    /// decided version: one part of its bytes, never a merge inside it; a
    /// version no source holds, or lines, is refused.
    #[test]
    fn a_decided_member_is_one_sources_bytes_whole() {
        let mut old = Member::new();
        old.step(&bytes(5000, 3), None);
        let mut new = Member::new();
        new.step(&bytes(9000, 7), None);
        new.step(&bytes(9100, 9), Some(&[8192..9100]));
        let (old_value, new_value) = (old.value.clone().unwrap(), new.value.clone().unwrap());
        let (old_bytes, new_bytes) = (&old.bytes[..], &new.bytes[..]);
        let sources: [(&FileValue, &dyn Image); 2] =
            [(&old_value, &old_bytes), (&new_value, &new_bytes)];
        let (value, parts) = Pieces.assemble(new_value.landing(), &sources).unwrap();
        assert_eq!(value.landing(), new_value.landing());
        assert_eq!(value.length(), Some(9100));
        assert_eq!(
            parts,
            vec![Part {
                source: 1,
                offset: 0,
                len: 9100
            }]
        );
        let mut tree = Tree::default();
        Pieces
            .lay_out("s.db", &value, &new_bytes, &mut tree)
            .unwrap();
        assert_eq!(tree.pieces("s.db").len(), 3, "laid out whole");
        // The record a take's journal record carries, and the value back.
        let text = serde_json::to_string(value.kept()).unwrap();
        assert_eq!(text, r#"{"pieces":{"piece":4096,"length":9100}}"#);
        let kept: super::super::Kept = serde_json::from_str(&text).unwrap();
        let back = FileValue::taken_kept(value.landing().clone(), kept.clone()).unwrap();
        assert_eq!(back.length(), Some(9100));
        assert!(matches!(
            FileValue::taken_kept(super::super::Lines.empty().landing().clone(), kept),
            Err(StoreError::OtherStore)
        ));
        let unknown = Value::Opaque(Opaque::first(EventNumber::new(99)));
        assert!(matches!(
            Pieces.assemble(&unknown, &sources),
            Err(StoreError::Format)
        ));
        assert!(matches!(
            Pieces.assemble(super::super::Lines.empty().landing(), &sources),
            Err(StoreError::OtherStore)
        ));
        let empty = Pieces.empty();
        let none: &[u8] = b"";
        let (_, parts) = Pieces
            .assemble(empty.landing(), &[(&empty, &none as &dyn Image)])
            .unwrap();
        assert!(parts.is_empty());
    }

    /// Each step a version written over the last; the leaf's record holds
    /// the length; a value of lines is another store's.
    #[test]
    fn each_point_is_a_version_written_over_the_last() {
        let mut m = Member::new();
        m.step(b"a", None);
        m.step(b"ab", Some(&[1..2]));
        let value = m.value.clone().unwrap();
        let Value::Opaque(opaque) = value.landing() else {
            panic!("an opaque value");
        };
        assert_eq!(opaque.version, EventNumber::new(2));
        assert!(opaque.descends_from(EventNumber::new(1)));
        assert_eq!(value.keep(), agentfs_contracts::forms::Keep::Pieces);
        let lines = super::super::Lines.empty();
        let mut tree = Tree::default();
        assert!(matches!(
            Pieces.lay_out("x", &lines, &&b""[..], &mut tree),
            Err(StoreError::OtherStore)
        ));
        assert!(matches!(
            FileValue::taken(value.landing().clone()),
            Err(StoreError::OtherStore)
        ));
    }
}
