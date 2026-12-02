//! How history keeps a file: the stores. The builder, History and the takes
//! call them through [`Stores`], the one dispatch on [`Keep`]; a store
//! derives a file's value from the recorded bytes alone (what the workload
//! saved wins over a rebuild), lays out its entries, checks it out and reads
//! it back, all over the engine's [`crate::ports`]. It never reads the
//! journal, writes a commit or starts a process
//! (docs/target-architecture/future/storage-forms.md).

pub mod leaf;
mod lines;
pub mod pieces;

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use agentfs_contracts::forms::Keep;
use agentfs_lines::Image;
use agentfs_referee::{EventNumber, Value};

pub use lines::Lines;
pub use pieces::Pieces;

use crate::Part;
use crate::Ranges;
use crate::ports::{Checkout, Commit, Differ, Entries, PortError};
use crate::sealed::Sealed;

/// The "how kept" half of a form. Sealed: [`Lines`] and [`Pieces`].
pub trait Store: Sealed {
    /// The bytes a point copies for these written ranges: pieces round them
    /// out to whole pieces; lines copies them as they are. Every store
    /// answers, since any trigger may pair with any store (a lines file at
    /// points is a form the contracts admit, though none is built).
    fn extent(&self, written: &Ranges) -> Ranges;

    /// The value of a file of this store with no bytes saved yet: what an
    /// object holds from its create until its first save.
    fn empty(&self) -> FileValue;

    /// The file's value after step `event`, from the recorded bytes `after`
    /// only, never a rebuild's (R2). `event` numbers the step's new versions.
    ///
    /// # Errors
    ///
    /// [`StoreError`]: a prior of another store, a damaged value, the line
    /// maps' or a port's failure.
    fn derive(
        &self,
        event: EventNumber,
        prior: Prior<'_>,
        after: &dyn Image,
        changed: Changed<'_>,
        diff: &mut dyn Differ,
    ) -> Result<FileValue, StoreError>;

    /// The file's entries for its name `name`, by the value's own record, so
    /// a rewrite reads no bytes it need not.
    ///
    /// # Errors
    ///
    /// [`StoreError`]: a value of another store, a port's failure.
    fn lay_out(
        &self,
        name: &str,
        value: &FileValue,
        after: &dyn Image,
        out: &mut dyn Entries,
    ) -> Result<(), StoreError>;

    /// The file's entries for a name that is gone or moved away. `prior` is
    /// the removed file's value, or this store's [`Store::empty`] where the
    /// caller asks every store ([`Stores::remove_gone`]): a store removes
    /// its entries for the name whatever `prior` holds, and removing
    /// entries a commit lacks changes nothing.
    fn remove(&self, name: &str, prior: &FileValue, out: &mut dyn Entries);

    /// The store's files of commit `to` on disk for the views (lines: the
    /// `files/` checkout, as today). The port owns the checkout as it is
    /// now and writes only what differs from it.
    ///
    /// # Errors
    ///
    /// A port's failure.
    fn check_out(&self, to: &dyn Commit, out: &mut dyn Checkout) -> Result<(), StoreError>;

    /// One file's bytes at a commit: a take, a sync, a rebase.
    ///
    /// # Errors
    ///
    /// [`StoreError::Format`] for a commit that lacks them; a port's failure.
    fn bytes(
        &self,
        value: &FileValue,
        name: &str,
        at: &dyn Commit,
    ) -> Result<Box<dyn Image + Send + Sync>, StoreError>;

    /// Whether commit `at` keeps exactly `file`'s bytes as the file of
    /// value `value` at `name`: a recovery's check that a member is
    /// unchanged since its group's last point, so a save of nothing commits
    /// nothing (R8.2). Reads both a bounded part at a time.
    ///
    /// # Errors
    ///
    /// As [`Store::bytes`]; `file`'s read.
    fn holds(
        &self,
        value: &FileValue,
        name: &str,
        at: &dyn Commit,
        file: &dyn Image,
    ) -> Result<bool, StoreError> {
        let kept = self.bytes(value, name, at)?;
        same(&*kept, 0, file, 0, file.len()).map(|same| same && kept.len() == file.len())
    }

    /// A value the landing rules decided, as a value of this store and the
    /// parts of its sources' bytes it is made of, in file order.
    ///
    /// # Errors
    ///
    /// [`StoreError`]: a decided value no source holds, a source of another
    /// store, the line maps' failure.
    fn assemble(
        &self,
        decided: &Value,
        sources: &[(&FileValue, &dyn Image)],
    ) -> Result<(FileValue, Vec<Part>), StoreError>;
}

/// The bytes a part to compare holds at once.
const COMPARED: usize = 64 << 10;

/// Whether `len` bytes of `a` at `a_at` equal those of `b` at `b_at`: false
/// where either ends first.
///
/// # Errors
///
/// Either image's read.
fn same(a: &dyn Image, a_at: u64, b: &dyn Image, b_at: u64, len: u64) -> Result<bool, StoreError> {
    let mut left = vec![0_u8; COMPARED];
    let mut right = vec![0_u8; COMPARED];
    let mut done = 0;
    while done < len {
        let n =
            usize::try_from((len - done).min(COMPARED as u64)).map_err(|_| StoreError::Format)?;
        if !read_exact(a, &mut left[..n], a_at + done)?
            || !read_exact(b, &mut right[..n], b_at + done)?
            || left[..n] != right[..n]
        {
            return Ok(false);
        }
        done += n as u64;
    }
    Ok(true)
}

/// Fills `buf` from `image` at `at`: false where the image ends first.
fn read_exact(image: &dyn Image, buf: &mut [u8], at: u64) -> Result<bool, StoreError> {
    let mut done = 0;
    while done < buf.len() {
        let read = image
            .read_at(&mut buf[done..], at + done as u64)
            .map_err(agentfs_lines::Error::from)?;
        if read == 0 {
            return Ok(false);
        }
        done += read;
    }
    Ok(true)
}

/// The value a step derives from.
#[derive(Clone, Copy)]
pub enum Prior<'a> {
    /// No prior, or another store's (a rename across forms).
    Fresh,
    /// The file's own last value and bytes.
    Same(&'a FileValue, &'a dyn Image),
    /// A rename over a fresh file: the replaced file's value and bytes.
    Replaced(&'a FileValue, &'a dyn Image),
}

/// What a step changed of the file's bytes.
#[derive(Clone, Copy, Debug)]
pub enum Changed<'a> {
    /// Bytes appended only (today's `only_extends`).
    Appended,
    /// These ranges: a point's copy, or a save's layout.
    Ranges(&'a Ranges),
    /// Not known: a first point, a recovery, a rewrite.
    Unknown,
}

/// Why a store could not derive, lay out or read a file. None reaches a
/// call, which returned at its append: the build stops, as today.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// A value or entry it cannot read: damaged history.
    #[error("a stored file value is damaged")]
    Format,
    /// Given another store's value.
    #[error("a file value of another store")]
    OtherStore,
    /// The line maps' own.
    #[error(transparent)]
    Lines(#[from] agentfs_lines::Error),
    /// The engine's port: git, the disk.
    #[error(transparent)]
    Port(#[from] PortError),
}

/// A file's value: what the landing rules judge and the store's own record.
/// Fields private: the engine stores and passes it, never reads inside.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileValue {
    landing: Value,
    kept: Kept,
}

impl FileValue {
    /// The value the landing rules read, for the snapshots handed to them.
    pub fn landing(&self) -> &Value {
        &self.landing
    }

    /// The store it was written with.
    pub fn keep(&self) -> Keep {
        self.kept.keep()
    }

    /// The file's length as its store's own record holds it, where the
    /// record holds one (pieces); `None` for lines, whose bytes are kept
    /// whole.
    pub fn length(&self) -> Option<u64> {
        match &self.kept.0 {
            KeptBy::Lines => None,
            KeptBy::Pieces(record) => Some(record.length()),
        }
    }

    /// A take's file: the decided value, kept by the store of its kind
    /// with the record that store keeps of it (lines: none). A store whose
    /// record holds more than its landing value (pieces: the length) carries
    /// it in the take (slice DB3: `TakeRecord.kept`).
    ///
    /// # Errors
    ///
    /// [`StoreError::OtherStore`] for a value no store keeps from the value
    /// alone: an opaque value.
    pub fn taken(value: Value) -> Result<Self, StoreError> {
        let kept = Kept(KeptBy::of(&value).ok_or(StoreError::OtherStore)?);
        Ok(Self {
            landing: value,
            kept,
        })
    }

    /// The store's own record of the value: what a take carries beside a
    /// member's decided value (`TakeRecord.kept`).
    pub fn kept(&self) -> &Kept {
        &self.kept
    }

    /// A take's file with the record `kept` its source held: a member's
    /// decided value and its length.
    ///
    /// # Errors
    ///
    /// [`StoreError::OtherStore`] for a record of another store than the
    /// value's kind.
    pub fn taken_kept(value: Value, kept: Kept) -> Result<Self, StoreError> {
        let matches = matches!(
            (&value, &kept.0),
            (Value::Lines(_), KeptBy::Lines) | (Value::Opaque(_), KeptBy::Pieces(_))
        );
        if !matches {
            return Err(StoreError::OtherStore);
        }
        Ok(Self {
            landing: value,
            kept,
        })
    }

    /// A lines value: its line map and lines' record.
    pub(crate) fn lines(map: agentfs_referee::Lines) -> Self {
        Self {
            landing: Value::Lines(map),
            kept: Kept(KeptBy::Lines),
        }
    }
}

/// A store's own record of a file beside its landing value (lines: none;
/// pieces: the file's length, the `lines/` leaf's fourth element). Public
/// type, private inside, made only here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Kept(KeptBy);

#[derive(Clone, Debug, PartialEq, Eq)]
enum KeptBy {
    Lines,
    Pieces(pieces::Record),
}

impl KeptBy {
    /// The record of the store that keeps a value of this kind from the
    /// value alone: lines. An opaque value's record holds its length, which
    /// the value does not.
    fn of(value: &Value) -> Option<Self> {
        match value {
            Value::Lines(_) => Some(Self::Lines),
            Value::Opaque(_) => None,
        }
    }
}

/// A record as a take's journal record holds it: lines' as `"lines"`, pieces'
/// as the leaf's fourth element (`{"pieces": {"piece": 4096, "length": n}}`).
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
enum StoredKept {
    Lines(LinesKept),
    Pieces(pieces::Stored),
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
enum LinesKept {
    Lines,
}

impl serde::Serialize for Kept {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match &self.0 {
            KeptBy::Lines => StoredKept::Lines(LinesKept::Lines),
            KeptBy::Pieces(record) => StoredKept::Pieces(record.stored()),
        }
        .serialize(serializer)
    }
}

impl<'de> serde::Deserialize<'de> for Kept {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self(match StoredKept::deserialize(deserializer)? {
            StoredKept::Lines(LinesKept::Lines) => KeptBy::Lines,
            StoredKept::Pieces(stored) => KeptBy::Pieces(
                pieces::Record::read(stored)
                    .map_err(|_| serde::de::Error::custom("another piece size"))?,
            ),
        }))
    }
}

impl Kept {
    /// The store whose record this is.
    pub fn keep(&self) -> Keep {
        match self.0 {
            KeptBy::Lines => Keep::Lines,
            KeptBy::Pieces(_) => Keep::Pieces,
        }
    }
}

/// The one dispatch on [`Keep`]: the store of each.
#[derive(Clone, Debug, Default)]
pub struct Stores {
    lines: Lines,
    pieces: Pieces,
}

impl Stores {
    /// Every store.
    pub fn new() -> Self {
        Self::default()
    }

    /// The store `keep` names.
    pub fn store(&self, keep: Keep) -> &dyn Store {
        match keep {
            Keep::Lines => &self.lines,
            Keep::Pieces => &self.pieces,
        }
    }

    /// Every store, each once.
    fn all(&self) -> [&dyn Store; 2] {
        [&self.lines, &self.pieces]
    }

    /// The store that keeps a decided value of this kind: a take's file
    /// that no source holds is assembled by it.
    pub fn of_value(&self, value: &Value) -> &dyn Store {
        match value {
            Value::Lines(_) => &self.lines,
            Value::Opaque(_) => &self.pieces,
        }
    }

    /// The entries of a name gone from a tree whose removed file's value
    /// the caller does not hold (a commit built from the tree after the
    /// step): every store removes its own, given its empty value.
    pub fn remove_gone(&self, name: &str, out: &mut dyn Entries) {
        for store in self.all() {
            store.remove(name, &store.empty(), out);
        }
    }

    /// Every store's files of commit `to` checked out: a tree's files may
    /// be of any store.
    ///
    /// # Errors
    ///
    /// A store's failure.
    pub fn check_out(&self, to: &dyn Commit, out: &mut dyn Checkout) -> Result<(), StoreError> {
        self.all()
            .into_iter()
            .try_for_each(|store| store.check_out(to, out))
    }
}

impl Sealed for Lines {}
impl Sealed for Pieces {}
