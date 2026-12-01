//! The storage forms of agentfs's tree views, pure: when a tracked file is
//! recorded (`when`: the triggers, which answer a [`when::Due`] step) and how
//! history keeps it (`keep`: the stores, which derive, lay out, check out and
//! read back a file's value over the engine's [`ports`]). Lines and, with
//! database groups, pieces are implementations of the same two contracts;
//! the tree engine calls them through one dispatch each ([`when::Triggers`],
//! [`keep::Stores`]) and never matches a form itself. A form decides; the
//! journal records: nothing here appends, copies, fsyncs, locks or starts a
//! process, and outside its tests the crate is `no_std`, so its code cannot
//! name the file system, a process or the network.
//!
//! See docs/target-architecture/future/storage-forms.md.
//!
//! Skeleton: each body still marked `unimplemented!` names the slice that
//! fills it (`.claude/handoff/forms-pages.md`).
#![cfg_attr(not(test), no_std)]

extern crate alloc;

pub mod keep;
pub mod ports;
mod ranges;
pub mod when;

pub use ranges::Ranges;
pub use when::serving;

/// A part of a source image a decided file is made of: `len` bytes from
/// `offset` of source `source` (a take's or a sync's file, written without
/// holding its bytes).
pub type Part = agentfs_lines::Piece;

/// The seal of [`when::Trigger`] and [`keep::Store`]: the forms are a closed
/// set, compiled in, because every reader of history must know every store.
pub(crate) mod sealed {
    pub trait Sealed {}
}
