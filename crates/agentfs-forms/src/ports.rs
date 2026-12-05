//! The ports a store works through, which the tree engine implements: the
//! alignment's diff, a commit's entries being laid out, a commit read back
//! and a private checkout. Each but the diff fails with [`PortError`], the
//! engine's own error boxed (docs/library/forms.md).

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::ops::Range;

use agentfs_lines::{Hunk, Image};

/// A top folder of a tree commit a store writes in (`files/` for lines,
/// `pieces/` for pieces).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Folder {
    /// `files/<aa>/<bb>/<path>`: a file's or a link's bytes.
    Files,
    /// `pieces/<aa>/<bb>/<path>/<i>`: a member's pieces, `<i>` its index
    /// as eight hex digits in four folders.
    Pieces,
}

impl Folder {
    /// The folder's name in a commit.
    pub fn name(self) -> &'static str {
        match self {
            Self::Files => "files",
            Self::Pieces => "pieces",
        }
    }
}

/// One entry a store writes, reads or deletes: in `folder`, under the
/// layout's hashed folders of `name` (the engine's fan-out), at `within`
/// below it (a piece's index), or the name's entry itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Place<'a> {
    pub folder: Folder,
    pub name: &'a str,
    pub within: Option<&'a str>,
}

/// The port's token for a blob of the commit being laid out: a stored blob
/// or one the batch feeds. Valid in that `lay_out` only, so a store passes
/// it back to [`Entries::put_blob`] there and never keeps it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BlobId(u64);

impl BlobId {
    /// The port's token `n`.
    pub const fn new(n: u64) -> Self {
        Self(n)
    }

    /// The token, for the port that made it.
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// The engine's failure behind a port (git, the disk), boxed; the engine
/// takes its own error back out when a store returns it.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub struct PortError(Box<dyn core::error::Error + Send + Sync>);

impl PortError {
    /// The port's error, boxed.
    pub fn new(e: impl core::error::Error + Send + Sync + 'static) -> Self {
        Self(Box::new(e))
    }

    /// The port's error, to downcast.
    pub fn into_inner(self) -> Box<dyn core::error::Error + Send + Sync> {
        self.0
    }
}

/// A port's result.
pub type PortResult<T> = Result<T, PortError>;

/// Git's histogram diff of two images, for a line map's alignment. Its error
/// is the line maps' own, which their alignment passes on.
pub trait Differ {
    /// The hunks that take `old` to `new`.
    ///
    /// # Errors
    ///
    /// The images' reads and the diff's.
    fn histogram(
        &mut self,
        old: &dyn Image,
        new: &dyn Image,
    ) -> Result<Vec<Hunk>, agentfs_lines::Error>;
}

/// A commit's entries being laid out, as edits of its parent's tree.
pub trait Entries {
    /// `range` of `image` as a blob at `at`.
    ///
    /// # Errors
    ///
    /// The image's read, or the store's write.
    fn put_image(
        &mut self,
        at: Place<'_>,
        image: &dyn Image,
        range: Range<u64>,
    ) -> PortResult<BlobId>;
    /// A blob this layout already holds, at `at`.
    fn put_blob(&mut self, at: Place<'_>, id: BlobId);
    /// The entry at `at` deleted; with no `within`, everything under the name.
    fn delete(&mut self, at: Place<'_>);
    /// The entry at `at` (with no `within`, everything under the name) as
    /// the commit this layout builds on holds it, whatever the layout
    /// emptied before: how a layout keeps entries of bytes it does not hold.
    /// Fails, loudly, where that commit lacks them.
    fn carry(&mut self, at: Place<'_>);
}

/// A commit read back.
pub trait Commit {
    /// The blob at `at`, or `None` where the commit has none.
    ///
    /// # Errors
    ///
    /// The store's read.
    fn blob(&self, at: Place<'_>) -> PortResult<Option<Box<dyn Image + Send + Sync>>>;
}

/// A tree's private checkout, written for the views.
pub trait Checkout {
    /// A whole folder of the commit checked out (lines: `files/`, as today).
    ///
    /// # Errors
    ///
    /// The checkout's write.
    fn tree(&mut self, folder: Folder) -> PortResult<()>;
    /// One file's bytes checked out at its name.
    ///
    /// # Errors
    ///
    /// The checkout's write.
    fn file(&mut self, name: &str, image: &dyn Image) -> PortResult<()>;
}
