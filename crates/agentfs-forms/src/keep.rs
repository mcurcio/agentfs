//! How history keeps a file: the stores. The builder, History and the takes
//! call them through [`Stores`], the one dispatch on [`Keep`]; a store
//! derives a file's value from the recorded bytes alone (what the workload
//! saved wins over a rebuild), lays out its entries, checks it out and reads
//! it back, all over the engine's [`crate::ports`]. It never reads the
//! journal, writes a commit or starts a process
//! (docs/library/forms.md).

pub mod leaf;
mod lines;
pub mod pieces;
mod whole;

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use agentfs_contracts::forms::{Form, Group, GroupKind, Keep, When};
use agentfs_lines::Image;
use agentfs_referee::{EventNumber, Value};

pub use lines::Lines;
pub use pieces::Pieces;
pub use whole::Whole;

use crate::Part;
use crate::Ranges;
use crate::ports::{Checkout, Commit, Differ, Entries, PortError};
use crate::sealed::Sealed;

/// The "how kept" half of a form. Sealed: [`Lines`], [`Pieces`] and
/// [`Whole`].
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

    /// The file's entries laid over those of the commit this one builds on
    /// ([`Entries::carry`]): what a commit that lists the whole tree (its
    /// parent's entries all emptied first) lays out, and what any commit
    /// lays out for a file whose bytes the caller no longer holds (`after`
    /// `None`: a member laid out at an earlier commit, its bytes its pieces
    /// there). A store never writes an entry from bytes it was not given.
    ///
    /// # Errors
    ///
    /// As [`Store::lay_out`].
    fn lay_out_over_base(
        &self,
        name: &str,
        value: &FileValue,
        after: Option<&dyn Image>,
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
    /// value `value` at `name`: a point's check that a member is unchanged
    /// since its group's last, so a save of nothing commits nothing (R8.2).
    /// `within` names the ranges that may differ, the rest known to be the
    /// same; `None` compares every byte. The lengths are always compared.
    /// Reads both a bounded part at a time.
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
        within: Option<&Ranges>,
    ) -> Result<bool, StoreError> {
        let kept = self.bytes(value, name, at)?;
        if kept.len() != file.len() {
            return Ok(false);
        }
        for range in compared(within, file.len()) {
            if !same(
                &*kept,
                range.start,
                file,
                range.start,
                range.end - range.start,
            )? {
                return Ok(false);
            }
        }
        Ok(true)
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

/// What [`Store::holds`] compares of a file of `len` bytes: `within`, cut to
/// the file, or every byte.
fn compared(within: Option<&Ranges>, len: u64) -> Vec<core::ops::Range<u64>> {
    match within {
        None => alloc::vec![0..len],
        Some(ranges) => ranges
            .iter()
            .filter(|range| range.start < len)
            .map(|range| range.start..range.end.min(len))
            .collect(),
    }
}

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

    /// The form a file laid out from history takes (a remote-backed
    /// volume's cache): its record's store; a member's trigger is the one
    /// the rules place its name in (`placed`) when they place it in pieces
    /// too, else a group of one.
    pub fn laid_out_form(&self, placed: Option<Form>) -> Form {
        match self.keep() {
            Keep::Lines => Form::LINES,
            Keep::Whole => Form::WHOLE,
            Keep::Pieces => match placed {
                Some(form) if form.keep == Keep::Pieces => form,
                _ => Form {
                    when: When::Points(Group {
                        kind: GroupKind::One,
                    }),
                    keep: Keep::Pieces,
                },
            },
        }
    }

    /// The file's length as its store's own record holds it, where the
    /// record holds one (pieces: a member's); `None` for lines and whole,
    /// whose bytes are one blob.
    pub fn length(&self) -> Option<u64> {
        match &self.kept.0 {
            KeptBy::Lines | KeptBy::Whole => None,
            KeptBy::Pieces(record) => Some(record.length()),
        }
    }

    /// Whether the landing value alone does not name the file's store
    /// (pieces, whole: an opaque value either keeps): the engine keeps the
    /// record beside it (a tree's records, a take's `kept`).
    pub fn needs_record(&self) -> bool {
        !matches!(self.kept.0, KeptBy::Lines)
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
            (Value::Lines(_), KeptBy::Lines)
                | (Value::Opaque(_), KeptBy::Pieces(_) | KeptBy::Whole)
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
/// pieces: the file's length; whole: its name alone), the `lines/` leaf's
/// fourth element. Public type, private inside, made only here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Kept(KeptBy);

#[derive(Clone, Debug, PartialEq, Eq)]
enum KeptBy {
    Lines,
    Pieces(pieces::Record),
    Whole,
}

impl KeptBy {
    /// The record of the store that keeps a value of this kind from the
    /// value alone: lines. An opaque value is kept by pieces or whole,
    /// which the value does not say.
    fn of(value: &Value) -> Option<Self> {
        match value {
            Value::Lines(_) => Some(Self::Lines),
            Value::Opaque(_) => None,
        }
    }
}

/// A record as a take's journal record holds it: lines' as `"lines"`, the
/// others as the leaf's fourth element (pieces':
/// `{"pieces": {"piece": 4096, "length": n}}`, whole's `{"whole": {}}`).
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
enum StoredKept {
    Lines(LinesKept),
    Pieces(pieces::Stored),
    Whole(whole::Stored),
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
            KeptBy::Whole => StoredKept::Whole(whole::Stored::Whole {}),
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
            StoredKept::Whole(whole::Stored::Whole {}) => KeptBy::Whole,
        }))
    }
}

impl Kept {
    /// The store whose record this is.
    pub fn keep(&self) -> Keep {
        match self.0 {
            KeptBy::Lines => Keep::Lines,
            KeptBy::Pieces(_) => Keep::Pieces,
            KeptBy::Whole => Keep::Whole,
        }
    }
}

/// The one dispatch on [`Keep`]: the store of each.
#[derive(Clone, Debug, Default)]
pub struct Stores {
    lines: Lines,
    pieces: Pieces,
    whole: Whole,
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
            Keep::Whole => &self.whole,
        }
    }

    /// Every store, each once.
    fn all(&self) -> [&dyn Store; 3] {
        [&self.lines, &self.pieces, &self.whole]
    }

    /// The store of a decided value, which assembles a take's file: lines
    /// for a lines value; for an opaque value, the store of the source
    /// whose value shows it ([`Value::shows_the_same`]), as pieces and
    /// whole both keep one.
    ///
    /// # Errors
    ///
    /// [`StoreError::OtherStore`] where no source shows an opaque value.
    pub fn of_decided(
        &self,
        decided: &Value,
        sources: &[&FileValue],
    ) -> Result<&dyn Store, StoreError> {
        match decided {
            Value::Lines(_) => Ok(&self.lines),
            Value::Opaque(_) => sources
                .iter()
                .find(|source| source.landing.shows_the_same(decided))
                .map(|source| self.store(source.keep()))
                .ok_or(StoreError::OtherStore),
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
impl Sealed for Whole {}

#[cfg(test)]
mod tests {
    use agentfs_referee::Opaque;

    use super::*;

    struct NoDiff;

    impl Differ for NoDiff {
        fn histogram(
            &mut self,
            _: &dyn Image,
            _: &dyn Image,
        ) -> Result<Vec<agentfs_lines::Hunk>, agentfs_lines::Error> {
            unreachable!("no step here aligns")
        }
    }

    fn derived(store: &dyn Store, event: u64) -> FileValue {
        store
            .derive(
                EventNumber::new(event),
                Prior::Fresh,
                &&b"x\n"[..],
                Changed::Unknown,
                &mut NoDiff,
            )
            .unwrap()
    }

    /// The engine keeps a record beside a value of pieces or whole, never
    /// of lines: their opaque value does not name the store.
    #[test]
    fn a_record_is_needed_beside_an_opaque_value_only() {
        let stores = Stores::new();
        assert!(!stores.store(Keep::Lines).empty().needs_record());
        assert!(stores.store(Keep::Pieces).empty().needs_record());
        assert!(stores.store(Keep::Whole).empty().needs_record());
        assert!(derived(stores.store(Keep::Whole), 3).needs_record());
        assert!(!derived(stores.store(Keep::Lines), 3).needs_record());
    }

    /// A decided opaque value's store is the store of the source showing
    /// it; a lines value's is lines; an opaque value no source shows has
    /// none.
    #[test]
    fn a_decided_values_store_is_its_sources() {
        let stores = Stores::new();
        let whole = derived(stores.store(Keep::Whole), 4);
        let member = derived(stores.store(Keep::Pieces), 5);
        let lines = derived(stores.store(Keep::Lines), 6);
        let sources = [&lines, &member, &whole];
        let of = |decided: &Value| {
            stores
                .of_decided(decided, &sources)
                .map(|store| store.empty().keep())
        };
        assert_eq!(of(whole.landing()).unwrap(), Keep::Whole);
        assert_eq!(of(member.landing()).unwrap(), Keep::Pieces);
        assert_eq!(of(lines.landing()).unwrap(), Keep::Lines);
        assert_eq!(
            stores
                .of_decided(lines.landing(), &[])
                .map(|store| store.empty().keep())
                .unwrap(),
            Keep::Lines
        );
        let unknown = Value::Opaque(Opaque::first(EventNumber::new(99)));
        assert!(matches!(of(&unknown), Err(StoreError::OtherStore)));
    }
}
