//! When a step is due: the triggers. The tree actor is their one caller: it
//! asks at every call the view makes of a tracked file, one named method per
//! event, and records what they answer with its `record_due`, the one
//! consumer of a [`Due`]. Pure and total, so no error union: a trigger never
//! appends, copies, fsyncs, reads bytes or locks
//! (docs/target-architecture/future/storage-forms.md).
//!
//! Each event is asked at a fixed moment of its call, stated on its method:
//! before the call changes the file ([`Trigger::writing`]) or after its
//! effect and before it returns (every other event). A point is the group's
//! bytes at the moment it is asked, so the moment is part of the contract: a
//! `-journal` cut to zero or unlinked is a rollback commit only once it is
//! gone.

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
    /// Before a write or a truncate changes the file's bytes or length: a
    /// step due here holds the file as it was (another writer's first write,
    /// the bytes past the byte trigger).
    fn writing(&self, s: &mut Self::State, w: &Write<'_>) -> Due;
    /// After a truncate took effect, before the call returns (a `-journal`
    /// cut to zero is a rollback commit).
    fn truncated(&self, s: &mut Self::State, t: &Truncated<'_>) -> Due;
    /// After the file's own sync (an fsync, an fdatasync, `msync(MS_SYNC)` or
    /// an `O_SYNC` write), before the call returns.
    fn synced(&self, s: &mut Self::State, f: &Synced<'_>) -> Due;
    /// After a write-open's release, before the call returns.
    fn closed(&self, s: &mut Self::State, c: &Closed<'_>) -> Due;
    /// After the file's name is gone, before the call returns.
    fn unlinked(&self, s: &mut Self::State, u: &Unlinked<'_>) -> Due;
    /// After a rename of the file's name took effect (into, out of or within
    /// its group), before the call returns.
    fn renamed(&self, s: &mut Self::State, r: &Renamed<'_>) -> Due;
    /// At a fork's step, before its base is recorded.
    fn forking(&self, s: &mut Self::State) -> Due;
    /// At the volume's stop, before its last step.
    fn stopping(&self, s: &mut Self::State) -> Due;
    /// At the volume's open after a stop that was not clean, before any call.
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

/// A write or a truncate of an object, before it runs. Slice DB2 adds the
/// facts `AtPoints` reads (the path and its role in a group); the actor is
/// the only constructor of every event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Write<'a> {
    pub object: u64,
    pub by: &'a WriterAt,
    pub what: Written,
}

/// A truncate of an object that took effect: its length is now `to`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Truncated<'a> {
    pub object: u64,
    pub by: &'a WriterAt,
    pub to: u64,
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

/// The dispatch's state for one file or group: [`Trigger::State`] of the
/// trigger its [`When`] names, so the state is the `When` and the two cannot
/// disagree. Made once, by [`TriggerState::new`], when a form is placed; a
/// form never changes while the state lives. Slice DB2 adds `Points`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TriggerState {
    /// [`AtClose`]'s: nothing.
    Close,
}

impl TriggerState {
    /// A fresh state for `when`.
    pub fn new(when: When) -> Self {
        match when {
            When::Close => Self::Close,
        }
    }

    /// The `When` this state is for.
    pub fn when(&self) -> When {
        match self {
            Self::Close => When::Close,
        }
    }
}

/// The one dispatch on [`When`]: each [`Trigger`] method, on the trigger the
/// state names. Total: every state is of one trigger.
#[derive(Clone, Debug, Default)]
pub struct Triggers {
    close: AtClose,
}

/// Each method is asked at the moment its [`Trigger`] method states.
impl Triggers {
    /// The dispatch over every trigger.
    pub fn new() -> Self {
        Self::default()
    }

    pub fn writing(&self, s: &mut TriggerState, w: &Write<'_>) -> Due {
        match s {
            TriggerState::Close => self.close.writing(&mut (), w),
        }
    }

    pub fn truncated(&self, s: &mut TriggerState, t: &Truncated<'_>) -> Due {
        match s {
            TriggerState::Close => self.close.truncated(&mut (), t),
        }
    }

    pub fn synced(&self, s: &mut TriggerState, f: &Synced<'_>) -> Due {
        match s {
            TriggerState::Close => self.close.synced(&mut (), f),
        }
    }

    pub fn closed(&self, s: &mut TriggerState, c: &Closed<'_>) -> Due {
        match s {
            TriggerState::Close => self.close.closed(&mut (), c),
        }
    }

    pub fn unlinked(&self, s: &mut TriggerState, u: &Unlinked<'_>) -> Due {
        match s {
            TriggerState::Close => self.close.unlinked(&mut (), u),
        }
    }

    pub fn renamed(&self, s: &mut TriggerState, r: &Renamed<'_>) -> Due {
        match s {
            TriggerState::Close => self.close.renamed(&mut (), r),
        }
    }

    pub fn forking(&self, s: &mut TriggerState) -> Due {
        match s {
            TriggerState::Close => self.close.forking(&mut ()),
        }
    }

    pub fn stopping(&self, s: &mut TriggerState) -> Due {
        match s {
            TriggerState::Close => self.close.stopping(&mut ()),
        }
    }

    pub fn recovering(&self, s: &mut TriggerState) -> Due {
        match s {
            TriggerState::Close => self.close.recovering(&mut ()),
        }
    }
}

/// Where a name of this form is served between steps: the one mapping, which
/// the session calls ([`When::Close`]: [`Serving::Journal`]).
pub fn serving(form: &Form) -> Serving {
    match form.when {
        When::Close => Serving::Journal,
    }
}
