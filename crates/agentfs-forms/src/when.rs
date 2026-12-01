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
pub mod at_points;

use alloc::string::String;
use alloc::vec::Vec;
use core::ops::Range;

use agentfs_contracts::forms::{Form, Group, Role, Serving, When};
use agentfs_contracts::pod::WriterAt;

pub use at_close::AtClose;
pub use at_points::AtPoints;

use crate::Ranges;

use crate::sealed::Sealed;

/// The "when" half of a form: one named method per event, each giving what
/// is due. Sealed: [`AtClose`] and [`AtPoints`].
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
    /// The close's save, as today.
    Save,
    /// A point of a group: every member's bytes copied at one instant, one
    /// step, before the call returns.
    Point(PointPlan),
}

/// A point a group's trigger made due: what the actor copies and records.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PointPlan {
    /// The group's main path.
    pub group: GroupKey,
    /// Each member's written bytes since the last point, by object; `None`
    /// copies every member whole (the group's first point after an open, a
    /// recovery, a point after a failed copy). A member truncated but not
    /// written is listed with no ranges: its length is what changed.
    pub written: Option<Vec<(u64, Ranges)>>,
    /// Why it is due.
    pub reason: PointReason,
    /// The writer whose calls the point holds: every byte since the last
    /// point is one writer's (a point names one writer). `None` where no
    /// call wrote since (a recovery): the actor names its own.
    pub by: Option<WriterAt>,
}

/// A group's key: its main file's path in its tree.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GroupKey(pub String);

/// Why a point is due: one row of the trigger table
/// (docs/library/forms.md). Stored by its name in the point's record.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum PointReason {
    /// The `-journal` unlinked or cut to zero: a rollback commit.
    JournalGone,
    /// A member synced outside a hot `-journal`.
    Synced,
    /// The group's last write-open closed.
    LastClose,
    /// Another writer than the last point's is about to write.
    OtherWriter,
    /// A fork made of the tree.
    Fork,
    /// [`at_points::POINT_AFTER`] bytes written since the last point.
    Bytes,
    /// A rename into or out of the group's names.
    Renamed,
    /// The volume's stop.
    Stop,
    /// The open after a stop that was not clean.
    Recovery,
}

/// A member's facts, which only [`AtPoints`] reads: its path, its group's
/// main path and its part in the group. `None` on a file of no group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Member<'a> {
    pub main: &'a str,
    pub path: &'a str,
    pub role: Role,
}

/// What a write call changes, before it runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Written {
    /// Bytes written at this range.
    Range(Range<u64>),
    /// The file cut or extended to this length.
    Truncate { to: u64 },
}

/// A write or a truncate of an object, before it runs. The actor is the
/// only constructor of every event; `member` is a group member's facts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Write<'a> {
    pub object: u64,
    pub by: &'a WriterAt,
    pub what: Written,
    pub member: Option<Member<'a>>,
}

/// A truncate of an object that took effect: its length is now `to`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Truncated<'a> {
    pub object: u64,
    pub by: &'a WriterAt,
    pub to: u64,
    pub member: Option<Member<'a>>,
}

/// An fsync of an object, or a write that syncs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Synced<'a> {
    pub object: u64,
    pub by: &'a WriterAt,
    pub member: Option<Member<'a>>,
}

/// A write-open's release. `last`: no other write-open of the object is
/// left; of a member, no write-open of any member of its group.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Closed<'a> {
    pub object: u64,
    pub by: &'a WriterAt,
    pub last: bool,
    pub member: Option<Member<'a>>,
}

/// An unlink of an object's name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unlinked<'a> {
    pub object: u64,
    pub by: &'a WriterAt,
    pub member: Option<Member<'a>>,
}

/// A rename of an object's name. Of a group, asked for a rename into or
/// out of its names; `member` is the name's facts on the group's side.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Renamed<'a> {
    pub object: u64,
    pub by: &'a WriterAt,
    pub member: Option<Member<'a>>,
}

/// The dispatch's state for one file or group: [`Trigger::State`] of the
/// trigger its [`When`] names, so the state is the `When` and the two cannot
/// disagree. Made once, by [`TriggerState::new`] (a write-open's) or
/// [`TriggerState::group`] (a group's), when a form is placed; a form never
/// changes while the state lives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TriggerState {
    /// [`AtClose`]'s: nothing.
    Close,
    /// [`AtPoints`]'s: one group's, shared by every member's calls.
    Points(at_points::GroupState),
}

impl TriggerState {
    /// A fresh state of a write-open for `when`, or `None` for
    /// [`When::Points`]: a member's state is its group's, made once by
    /// [`TriggerState::group`] with the group's key.
    pub fn new(when: When) -> Option<Self> {
        match when {
            When::Close => Some(Self::Close),
            When::Points(_) => None,
        }
    }

    /// A fresh state of the group `group` whose main path is `key`.
    pub fn group(group: Group, key: GroupKey) -> Self {
        Self::Points(at_points::GroupState::new(group, key))
    }

    /// The `When` this state is for.
    pub fn when(&self) -> When {
        match self {
            Self::Close => When::Close,
            Self::Points(s) => When::Points(s.group()),
        }
    }
}

/// The one dispatch on [`When`]: each [`Trigger`] method, on the trigger the
/// state names. Total: every state is of one trigger.
#[derive(Clone, Debug, Default)]
pub struct Triggers {
    close: AtClose,
    points: AtPoints,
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
            TriggerState::Points(g) => self.points.writing(g, w),
        }
    }

    pub fn truncated(&self, s: &mut TriggerState, t: &Truncated<'_>) -> Due {
        match s {
            TriggerState::Close => self.close.truncated(&mut (), t),
            TriggerState::Points(g) => self.points.truncated(g, t),
        }
    }

    pub fn synced(&self, s: &mut TriggerState, f: &Synced<'_>) -> Due {
        match s {
            TriggerState::Close => self.close.synced(&mut (), f),
            TriggerState::Points(g) => self.points.synced(g, f),
        }
    }

    pub fn closed(&self, s: &mut TriggerState, c: &Closed<'_>) -> Due {
        match s {
            TriggerState::Close => self.close.closed(&mut (), c),
            TriggerState::Points(g) => self.points.closed(g, c),
        }
    }

    pub fn unlinked(&self, s: &mut TriggerState, u: &Unlinked<'_>) -> Due {
        match s {
            TriggerState::Close => self.close.unlinked(&mut (), u),
            TriggerState::Points(g) => self.points.unlinked(g, u),
        }
    }

    pub fn renamed(&self, s: &mut TriggerState, r: &Renamed<'_>) -> Due {
        match s {
            TriggerState::Close => self.close.renamed(&mut (), r),
            TriggerState::Points(g) => self.points.renamed(g, r),
        }
    }

    pub fn forking(&self, s: &mut TriggerState) -> Due {
        match s {
            TriggerState::Close => self.close.forking(&mut ()),
            TriggerState::Points(g) => self.points.forking(g),
        }
    }

    pub fn stopping(&self, s: &mut TriggerState) -> Due {
        match s {
            TriggerState::Close => self.close.stopping(&mut ()),
            TriggerState::Points(g) => self.points.stopping(g),
        }
    }

    pub fn recovering(&self, s: &mut TriggerState) -> Due {
        match s {
            TriggerState::Close => self.close.recovering(&mut ()),
            TriggerState::Points(g) => self.points.recovering(g),
        }
    }

    /// A due point was not recorded (its copy failed): the next point
    /// copies every member whole. Nothing for a state that makes no point.
    pub fn point_lost(&self, s: &mut TriggerState) {
        match s {
            TriggerState::Close => {}
            TriggerState::Points(g) => g.lost(),
        }
    }
}

/// Where a name of this form is served between steps: the one mapping, which
/// the session calls ([`When::Close`]: [`Serving::Journal`];
/// [`When::Points`]: [`Serving::Reported`]).
pub fn serving(form: &Form) -> Serving {
    match form.when {
        When::Close => Serving::Journal,
        When::Points(_) => Serving::Reported,
    }
}
