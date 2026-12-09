//! The phase machine of one remote-backed volume's cache on one node, pure
//! (docs/target-architecture/future/remote-backed-rework.md, "The phase of one
//! cache on one node"): [`step`] takes the phase the record holds and one
//! event, and answers the next phase, the effects the host carries out in
//! order, and the answer the plugin gets. The host feeds each effect's
//! result back as an event, so this crate never depends on Replication:
//! functional core, imperative shell. Every (phase, event) pair is decided:
//! an event that cannot happen in a phase is [`Refused`], never ignored.
//!
//! The interface is frozen by slice S1a; slice S2 writes the body.
#![allow(
    unused_variables,
    reason = "slice S1a froze the interface; slice S2 writes the body"
)]

use alloc::boxed::Box;
use alloc::vec::Vec;

use agentfs_contracts::caps::TakeGrant;
use agentfs_contracts::name::Label;
use agentfs_contracts::phase::{Answer, Blocked, Judgment, LineSummary, Phase, WriteOutcome};

/// One event the host feeds the machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PhaseEvent {
    /// The plugin's Publish for `pod`, with the grant the host minted from
    /// it.
    Published {
        pod: Label,
        grant: TakeGrant,
    },
    /// The plugin's Unpublish.
    Unpublished,
    /// A host started with no request (`--resume`, or the plugin's start).
    Resumed,
    /// [`Effect::Read`]'s answer: the home's `line`, none when the prefix
    /// has none.
    Read(Option<LineSummary>),
    /// [`Effect::Send`]'s answer.
    Written(WriteOutcome),
    /// [`Effect::Judge`]'s or [`Effect::Confirm`]'s answer.
    Judged(Judgment),
    /// [`Effect::Reach`]'s answer: whether the home's line reaches every
    /// cache tip.
    Reached(bool),
    /// An effect that talks to the home or the disk failed; the host retries
    /// it on the schedule.
    Failed(Blocked),
    LaidOut,
    PatchesRun,
    ViewOpened,
    ViewClosed,
    /// The journal is built through its last record.
    Built,
    /// A fork's view ended.
    ForkEnded,
    /// [`Effect::SaveFenced`] saved every recorded change under `fenced/`.
    Saved,
    /// The plugin evicts a settled cache.
    Evict,
}

/// One thing the host does, in the order [`Stepped::effects`] lists them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Effect {
    /// Read `line` at depth 1.
    Read,
    /// Prepare a take and record it as pending.
    Take,
    /// Send the recorded pending.
    Send,
    /// Read `line` to judge the pending.
    Judge,
    /// Read `line` to confirm the last landed value (a restart with nothing
    /// pending).
    Confirm,
    /// Ask whether the home's line reaches every cache tip.
    Reach,
    /// Fetch the full history the landed line reaches.
    FetchHistory,
    /// Lay the cache out from the landed line.
    LayOut,
    /// Reopen a kept cache (slice S8).
    Reopen,
    /// Run the patch queue.
    RunPatches,
    /// Prepare a stage and record it as pending.
    Stage,
    OpenView,
    /// Prepare the release and record it as pending.
    Release,
    /// Save under `fenced/<hold>/` what the home lacks.
    SaveFenced,
    CloseView,
    /// Remove the cache, the record last.
    Remove,
}

/// What one step decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stepped {
    /// The phase to record; none once the cache is removed.
    pub next: Option<Phase>,
    pub effects: Vec<Effect>,
    /// What the plugin's request gets, when the event was one.
    pub answer: Option<Answer>,
}

/// An event that cannot happen in a phase: a bug in the host, reported, never
/// ignored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    pub phase: Option<Box<Phase>>,
    pub event: Box<PhaseEvent>,
}

/// The next phase from `now` (none: no record) on `event`.
///
/// # Errors
///
/// [`Refused`]: the event cannot happen in this phase.
pub fn step(now: Option<&Phase>, event: PhaseEvent) -> Result<Stepped, Refused> {
    todo!("slice S2")
}
