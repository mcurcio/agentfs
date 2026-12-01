//! How history keeps a file: the stores. The builder, History and the takes
//! call them through [`Stores`], the one dispatch on [`Keep`]; a store
//! derives a file's value from the recorded bytes alone (what the workload
//! saved wins over a rebuild), lays out its entries, checks it out and reads
//! it back, all over the engine's [`crate::ports`]. It never reads the
//! journal, writes a commit or starts a process
//! (docs/target-architecture/future/storage-forms.md).

pub mod leaf;
mod lines;

use alloc::boxed::Box;
use alloc::vec::Vec;

use agentfs_contracts::forms::Keep;
use agentfs_lines::Image;
use agentfs_referee::{EventNumber, Value};

pub use lines::Lines;

use crate::Part;
use crate::Ranges;
use crate::ports::{Checkout, Commit, Differ, Entries, PortError};
use crate::sealed::Sealed;

/// The "how kept" half of a form. Sealed: [`Lines`]; database groups add
/// `Pieces` (slice DB2).
pub trait Store: Sealed {
    /// The bytes a point copies for these written ranges: pieces round them
    /// out to whole pieces; lines copies them as they are. Every store
    /// answers, since any trigger may pair with any store (a lines file at
    /// points is a form the contracts admit, though none is built).
    fn extent(&self, written: &Ranges) -> Ranges;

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

    /// The file's entries for a name that is gone or moved away.
    fn remove(&self, name: &str, prior: &FileValue, out: &mut dyn Entries);

    /// The store's files on disk for the views (lines: the `files/`
    /// checkout, as today), from `from`'s checkout to `to`'s.
    ///
    /// # Errors
    ///
    /// A port's failure.
    fn check_out(
        &self,
        to: &dyn Commit,
        from: Option<&dyn Commit>,
        out: &mut dyn Checkout,
    ) -> Result<(), StoreError>;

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
    ) -> Result<Box<dyn Image>, StoreError>;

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

    /// A take's file as its record holds it: the decided value and the
    /// store's record (lines: [`Kept::default`]).
    ///
    /// # Errors
    ///
    /// [`StoreError::OtherStore`] for a value the store cannot keep.
    ///
    pub fn taken(value: Value, kept: Kept) -> Result<Self, StoreError> {
        // Each value kind is kept by its own store: lines by lines.
        match (&value, &kept.0) {
            (Value::Lines(_), KeptBy::Lines) => Ok(Self {
                landing: value,
                kept,
            }),
        }
    }

    /// A lines value: its line map and lines' record.
    pub(crate) fn lines(map: agentfs_referee::Lines) -> Self {
        Self {
            landing: Value::Lines(map),
            kept: Kept(KeptBy::Lines),
        }
    }
}

/// A store's own record of a file beside its landing value (lines: none).
/// Public type, private inside; slice DB2 decides what pieces keep and how
/// it is stored.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Kept(KeptBy);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum KeptBy {
    #[default]
    Lines,
}

impl Kept {
    /// The store whose record this is.
    pub fn keep(&self) -> Keep {
        match self.0 {
            KeptBy::Lines => Keep::Lines,
        }
    }
}

/// The one dispatch on [`Keep`]: the store of each.
#[derive(Clone, Debug, Default)]
pub struct Stores {
    lines: Lines,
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
        }
    }
}

impl Sealed for Lines {}
