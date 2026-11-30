//! When a step is due: the triggers. The tree actor is their one caller: it
//! asks at every call the view makes of a tracked file, one named method per
//! event, and records what they answer with its `record_due`, the one
//! consumer of a [`Due`]. Pure and total, so no error union: a trigger never
//! appends, copies, fsyncs, reads bytes or locks
//! (docs/target-architecture/future/storage-forms.md).

mod at_close;

use core::ops::Range;

use agentfs_contracts::forms::{Form, Serving, When};
use agentfs_contracts::pod::WriterAt;

pub use at_close::AtClose;

use crate::sealed::Sealed;

/// The "when" half of a form: one named method per event, each giving what
/// is due. Sealed: [`AtClose`]; database groups add `AtPoints` (slice DB2).
pub trait Trigger: Sealed {
    /// Per write-open (`AtClose`) or per group (`AtPoints`). In memory only:
    /// after a restart, [`Trigger::recovering`] gives what is due.
    type State: Default;
    /// Before a write or a truncate of the file.
    fn writing(&self, s: &mut Self::State, w: &Write<'_>) -> Due;
    /// An fsync, an fdatasync, `msync(MS_SYNC)` or an `O_SYNC` write.
    fn synced(&self, s: &mut Self::State, f: &Synced<'_>) -> Due;
    /// A write-open's release.
    fn closed(&self, s: &mut Self::State, c: &Closed<'_>) -> Due;
    /// An unlink of the file's name.
    fn unlinked(&self, s: &mut Self::State, u: &Unlinked<'_>) -> Due;
    /// A rename of the file's name: into, out of or within its group.
    fn renamed(&self, s: &mut Self::State, r: &Renamed<'_>) -> Due;
    /// A fork made of the tree.
    fn forking(&self, s: &mut Self::State) -> Due;
    /// The volume stopping.
    fn stopping(&self, s: &mut Self::State) -> Due;
    /// The first event after a restart.
    fn recovering(&self, s: &mut Self::State) -> Due;
}

/// What a call makes due. Only the actor's `record_due` consumes one.
#[must_use = "a due step is recorded by the actor's `record_due`"]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Due {
    /// Nothing new: the answer waits on what is already appended.
    Nothing,
    /// The close's save, as today. Database groups add `Point` (slice DB2).
    Save,
}

/// What a write call changes, before it runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Written {
    /// Bytes written at this range.
    Range(Range<u64>),
    /// The file cut or extended to this length.
    Truncate { to: u64 },
}

/// A write or a truncate of an object. Slice DB2 adds the facts `AtPoints`
/// reads (the path and its role in a group); the actor is the only
/// constructor of every event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Write<'a> {
    pub object: u64,
    pub by: &'a WriterAt,
    pub what: Written,
}

/// An fsync of an object, or a write that syncs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Synced<'a> {
    pub object: u64,
    pub by: &'a WriterAt,
}

/// A write-open's release. `last`: no other write-open of the object is
/// left.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Closed<'a> {
    pub object: u64,
    pub by: &'a WriterAt,
    pub last: bool,
}

/// An unlink of an object's name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unlinked<'a> {
    pub object: u64,
    pub by: &'a WriterAt,
}

/// A rename of an object's name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Renamed<'a> {
    pub object: u64,
    pub by: &'a WriterAt,
}

/// The dispatch's state for one [`When`]: [`Trigger::State`] of the trigger
/// it names. Slice DB2 adds `Points`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TriggerState {
    /// [`AtClose`]'s: nothing.
    Close,
}

impl TriggerState {
    /// A fresh state for `when`.
    ///
    /// Skeleton: filled by slice R1.
    pub fn new(when: When) -> Self {
        let _ = when;
        unimplemented!("slice R1")
    }
}

/// The one dispatch on [`When`]: each [`Trigger`] method, given the file's
/// `When` and its state. A state of another `When` is first replaced by
/// [`TriggerState::new`], so every method is total.
#[derive(Clone, Debug, Default)]
pub struct Triggers {
    close: AtClose,
}

/// Skeleton: every method is filled by slice R1.
impl Triggers {
    /// The dispatch over every trigger.
    pub fn new() -> Self {
        Self::default()
    }

    pub fn writing(&self, when: When, s: &mut TriggerState, w: &Write<'_>) -> Due {
        let _ = (when, s, w, &self.close);
        unimplemented!("slice R1")
    }

    pub fn synced(&self, when: When, s: &mut TriggerState, f: &Synced<'_>) -> Due {
        let _ = (when, s, f);
        unimplemented!("slice R1")
    }

    pub fn closed(&self, when: When, s: &mut TriggerState, c: &Closed<'_>) -> Due {
        let _ = (when, s, c);
        unimplemented!("slice R1")
    }

    pub fn unlinked(&self, when: When, s: &mut TriggerState, u: &Unlinked<'_>) -> Due {
        let _ = (when, s, u);
        unimplemented!("slice R1")
    }

    pub fn renamed(&self, when: When, s: &mut TriggerState, r: &Renamed<'_>) -> Due {
        let _ = (when, s, r);
        unimplemented!("slice R1")
    }

    pub fn forking(&self, when: When, s: &mut TriggerState) -> Due {
        let _ = (when, s);
        unimplemented!("slice R1")
    }

    pub fn stopping(&self, when: When, s: &mut TriggerState) -> Due {
        let _ = (when, s);
        unimplemented!("slice R1")
    }

    pub fn recovering(&self, when: When, s: &mut TriggerState) -> Due {
        let _ = (when, s);
        unimplemented!("slice R1")
    }
}

/// Where a name of this form is served between steps: the one mapping, which
/// the session calls ([`When::Close`]: [`Serving::Journal`]).
///
/// Skeleton: filled by slice R1.
pub fn serving(form: &Form) -> Serving {
    let _ = form;
    unimplemented!("slice R1")
}
