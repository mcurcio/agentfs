//! The phase machine of one remote-backed volume's cache on one node, pure
//! (docs/csi.md): [`step`] takes the phase the record holds and one
//! event, and answers the next phase, the effects the host carries out in
//! order, and the answer the plugin gets. The host feeds each effect's
//! result back as an event, so this crate never depends on Replication:
//! functional core, imperative shell. Every (phase, event) pair is decided:
//! an event that cannot happen in a phase is [`Refused`], never ignored.
//!
//! What the host does with the effects:
//!
//! - [`Effect::Take`], [`Effect::Stage`] and [`Effect::Release`] each
//!   prepare a line commit and record the phase with it as its pending
//!   (`PhaseStore::record`); the [`Effect::Send`] that follows sends that
//!   recorded pending and feeds [`PhaseEvent::Written`]. A send's or a
//!   judge's failure is fed as [`PhaseEvent::Failed`], and the host retries
//!   the effect.
//! - A pending is resolved before anything else is written: an Unpublish
//!   while a take or a stage is pending answers `Aborted` and changes
//!   nothing, and the kubelet's retry finds the write resolved. So a
//!   `Leaving` cache's pending is always its release.
//! - A restarted `Serving` cache opens its views before its line is judged
//!   or confirmed: its record proves the stage landed, so a home that is
//!   down holds no view.
//! - [`Effect::CloseView`] and [`Effect::OpenView`] are idempotent. A
//!   `Leaving` cache waits on [`PhaseEvent::Built`], which the host feeds
//!   once the view is closed and the journal built through its last record;
//!   a fork still live when the release is prepared is fed as
//!   `Failed(Blocked::ForksLive)`, and its end as [`PhaseEvent::ForkEnded`].
//! - In `Serving`, each [`PhaseEvent::Built`] with no write pending stages
//!   the new tips; one built while a stage is pending waits for the next,
//!   and the release carries every tip in the end.
//! - A line that is an older value of this cache's own hold
//!   ([`Judgment::Behind`]: the home lost writes) is where it goes on: the
//!   pending, which can no longer land, is dropped, and the cache's tips are
//!   staged, or released, again from that value. A stop therefore settles
//!   only once the home holds everything again.
//! - A cache that settles is kept on its node: the step that settles
//!   answers `Settled` with the line it settled at and [`Effect::Keep`],
//!   and the host ends. A Publish from `Settled` lays out with that line as
//!   `kept`: a take whose previous value is `kept` (the home's line read as
//!   it) emits [`Effect::Reopen`], the state area served as it is; any other
//!   lays out anew over the kept history, so its fetch brings only the
//!   difference. Only an eviction ([`PhaseEvent::Evict`]) removes it.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use agentfs_contracts::caps::TakeGrant;
use agentfs_contracts::name::Label;
use agentfs_contracts::phase::{Answer, Blocked, Judgment, LineSummary, Phase, WriteOutcome};
use agentfs_contracts::replication::line::LineValue;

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
    /// The plugin evicts a settled cache; or its host does, at once, when
    /// the cache settled at a line with no state area laid out (an
    /// Unpublish after the take landed, before the lay-out finished), so
    /// there is nothing to reopen.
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
    /// Reopen a kept cache at the take that followed its settled line: its
    /// state area staged as it is, nothing fetched.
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
    /// End the host with the cache kept on this node, its record
    /// `Settled`: nothing removed.
    Keep,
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
    let decided = match now {
        None => from_none(event),
        Some(
            at @ Phase::LayingOut {
                pod,
                line,
                pending,
                kept,
            },
        ) => laying_out(at, pod, (*line, *pending, *kept), event),
        Some(
            at @ Phase::Serving {
                hold,
                line,
                pending,
            },
        ) => serving(at, hold, *line, *pending, event),
        Some(
            at @ Phase::Leaving {
                hold,
                line,
                pending,
                blocked,
            },
        ) => leaving(
            at,
            &Leaving {
                hold,
                line: *line,
                pending: *pending,
                blocked: *blocked,
            },
            event,
        ),
        Some(at @ Phase::Settled { line }) => settled(at, *line, event),
        Some(
            at @ Phase::Fenced {
                hold,
                view_open,
                saved,
            },
        ) => fenced(at, hold, *view_open, *saved, event),
        Some(Phase::Removing) => removing(event),
    };
    decided.map_err(|event| Refused {
        phase: now.cloned().map(Box::new),
        event: Box::new(event),
    })
}

/// A decision, or the event given back to be refused.
type Decided = Result<Stepped, PhaseEvent>;

fn to(next: Phase, effects: Vec<Effect>, answer: Option<Answer>) -> Decided {
    Ok(Stepped {
        next: Some(next),
        effects,
        answer,
    })
}

fn stay(now: &Phase, effects: Vec<Effect>, answer: Option<Answer>) -> Decided {
    to(now.clone(), effects, answer)
}

/// The cache holds nothing the home lacks: kept on this node, settled at
/// `line`, and its host ends.
fn settle(line: Option<LineValue>, answer: Option<Answer>) -> Decided {
    to(Phase::Settled { line }, vec![Effect::Keep], answer)
}

fn remove(answer: Option<Answer>) -> Decided {
    to(Phase::Removing, vec![Effect::Remove], answer)
}

/// A lay-out for `pod` begins, from the cache kept at `kept` if any: read
/// `line` at depth 1.
fn lay_out(pod: Label, kept: Option<LineValue>) -> Decided {
    to(
        Phase::LayingOut {
            pod,
            line: None,
            pending: None,
            kept,
        },
        vec![Effect::Read],
        Some(Answer::Unavailable(None)),
    )
}

fn from_none(event: PhaseEvent) -> Decided {
    match event {
        PhaseEvent::Published { pod, .. } => lay_out(pod, None),
        PhaseEvent::Unpublished => Ok(Stepped {
            next: None,
            effects: Vec::new(),
            answer: Some(Answer::Ok),
        }),
        PhaseEvent::Resumed => Ok(Stepped {
            next: None,
            effects: Vec::new(),
            answer: None,
        }),
        other => Err(other),
    }
}

/// What a lay-out takes the cache from: a kept cache is reopened as it
/// is, any other laid out from the landed line's full history.
fn from_take(kept: Option<LineValue>) -> Vec<Effect> {
    match kept {
        Some(_) => vec![Effect::Reopen],
        None => vec![Effect::FetchHistory, Effect::LayOut],
    }
}

fn laying_out(
    now: &Phase,
    pod: &Label,
    (line, pending, kept): (Option<LineValue>, Option<LineValue>, Option<LineValue>),
    event: PhaseEvent,
) -> Decided {
    let with = |line: Option<LineValue>, kept: Option<LineValue>| Phase::LayingOut {
        pod: pod.clone(),
        line,
        pending: None,
        kept,
    };
    // The landed pending was the take when no take had landed, else the stage.
    let landed = |value: LineValue| match line {
        None => to(with(Some(value), kept), from_take(kept), None),
        Some(_) => to(with(Some(value), kept), vec![Effect::OpenView], None),
    };
    // Settled with nothing landed, the state area is the kept cache's as it
    // was; once a take landed, nothing laid out is kept whole.
    let settled_at = if line.is_none() { kept } else { None };
    match (event, line, pending) {
        (PhaseEvent::Published { .. }, _, _) => stay(now, vec![], Some(Answer::Unavailable(None))),
        (PhaseEvent::Unpublished, None, None) => settle(settled_at, Some(Answer::Ok)),
        (PhaseEvent::Unpublished, Some(line), None) => to(
            Phase::Leaving {
                hold: pod.clone(),
                line,
                pending: None,
                blocked: Some(Blocked::Building),
            },
            vec![Effect::CloseView],
            Some(Answer::Aborted(Some(Blocked::Building))),
        ),
        (PhaseEvent::Unpublished, _, Some(_)) => stay(now, vec![], Some(Answer::Aborted(None))),
        // No take is ever resumed from disk.
        (PhaseEvent::Resumed, None, None) => settle(settled_at, None),
        (PhaseEvent::Resumed, _, Some(_)) => stay(now, vec![Effect::Judge], None),
        (PhaseEvent::Resumed, Some(_), None) => stay(now, vec![Effect::Confirm], None),
        // The take's previous value is the line read: the kept cache is
        // reopened only when that is the line it settled at.
        (PhaseEvent::Read(Some(read)), None, None) => {
            let kept = kept.filter(|kept| *kept == read.value);
            to(with(None, kept), vec![Effect::Take, Effect::Send], None)
        }
        // The prefix has no line: nothing to take, nothing laid out. The
        // kubelet's next Publish starts again.
        (PhaseEvent::Read(None), None, None) => settle(settled_at, None),
        // No take landed: a settled lay-out holds nothing the home lacks.
        (PhaseEvent::Evict, None, None) => remove(None),
        (PhaseEvent::Written(WriteOutcome::Landed { line: value, .. }), _, Some(p))
            if value == p =>
        {
            landed(value)
        }
        (PhaseEvent::Written(WriteOutcome::JudgeNext), _, Some(_)) => {
            stay(now, vec![Effect::Judge], None)
        }
        (PhaseEvent::Judged(Judgment::Landed(value)), _, Some(p)) if value == p => landed(value),
        // A restart's confirm: the take (and any stage) is still this
        // cache's; lay out again, or reopen the kept cache again.
        (PhaseEvent::Judged(Judgment::Landed(value)), Some(l), None) if value == l => {
            stay(now, from_take(kept), None)
        }
        (PhaseEvent::Judged(Judgment::NotLanded), _, Some(_)) => {
            stay(now, vec![Effect::Send], None)
        }
        // The home lost writes after the take. The cache is laid out and its
        // stage pending: staged again from what the home holds. Not yet: laid
        // out from it, as nothing was served.
        (PhaseEvent::Judged(Judgment::Behind(value)), Some(_), Some(_)) => to(
            with(Some(value), kept),
            vec![Effect::Stage, Effect::Send],
            None,
        ),
        (PhaseEvent::Judged(Judgment::Behind(value)), Some(_), None) => {
            to(with(Some(value), kept), from_take(kept), None)
        }
        // Nothing was served: the cache holds nothing the home lacks. An
        // older value of this pod's own hold, with no take landed, is one an
        // earlier cache of it left: the next Publish reads it.
        (PhaseEvent::Judged(Judgment::Overtaken { .. } | Judgment::Behind(_)), l, p)
            if l.is_some() || p.is_some() =>
        {
            settle(settled_at, None)
        }
        // A fork ended (a settle after a take, a `fork end`) changes
        // nothing until the cache serves: it stays, as `Built` does.
        (PhaseEvent::Failed(_) | PhaseEvent::Built | PhaseEvent::ForkEnded, _, _) => {
            stay(now, vec![], None)
        }
        (PhaseEvent::LaidOut, Some(_), None) => stay(now, vec![Effect::RunPatches], None),
        (PhaseEvent::PatchesRun, Some(_), None) => {
            stay(now, vec![Effect::Stage, Effect::Send], None)
        }
        (PhaseEvent::ViewOpened, Some(line), None) => to(
            Phase::Serving {
                hold: pod.clone(),
                line,
                pending: None,
            },
            vec![],
            None,
        ),
        (other, _, _) => Err(other),
    }
}

fn serving(
    now: &Phase,
    hold: &Label,
    line: LineValue,
    pending: Option<LineValue>,
    event: PhaseEvent,
) -> Decided {
    let staged = |value: LineValue, effects: Vec<Effect>| {
        to(
            Phase::Serving {
                hold: hold.clone(),
                line: value,
                pending: None,
            },
            effects,
            None,
        )
    };
    match (event, pending) {
        (PhaseEvent::Published { pod, .. }, _) => {
            let answer = if pod == *hold {
                Answer::Ok
            } else {
                Answer::Unavailable(None)
            };
            stay(now, vec![], Some(answer))
        }
        (PhaseEvent::Unpublished, None) => to(
            Phase::Leaving {
                hold: hold.clone(),
                line,
                pending: None,
                blocked: Some(Blocked::Building),
            },
            vec![Effect::CloseView],
            Some(Answer::Aborted(Some(Blocked::Building))),
        ),
        (PhaseEvent::Unpublished, Some(_)) => stay(now, vec![], Some(Answer::Aborted(None))),
        // The record proves the stage landed: the views are served at once,
        // whatever the home, and the line is judged meanwhile (overtaken, the
        // cache is fenced and keeps recording under `fenced/`).
        (PhaseEvent::Resumed, Some(_)) => stay(now, vec![Effect::OpenView, Effect::Judge], None),
        (PhaseEvent::Resumed, None) => stay(now, vec![Effect::OpenView, Effect::Confirm], None),
        (PhaseEvent::Written(WriteOutcome::Landed { line: value, .. }), Some(p)) if value == p => {
            staged(value, vec![])
        }
        (PhaseEvent::Written(WriteOutcome::JudgeNext), Some(_)) => {
            stay(now, vec![Effect::Judge], None)
        }
        // A judge follows a lost reply or a restart: open the view if a
        // restart closed it.
        (PhaseEvent::Judged(Judgment::Landed(value)), Some(p)) if value == p => {
            staged(value, vec![Effect::OpenView])
        }
        (PhaseEvent::Judged(Judgment::Landed(value)), None) if value == line => {
            stay(now, vec![Effect::OpenView], None)
        }
        (PhaseEvent::Judged(Judgment::NotLanded), Some(_)) => stay(now, vec![Effect::Send], None),
        // The home lost writes: what the cache holds is staged again from
        // the value it has.
        (PhaseEvent::Judged(Judgment::Behind(value)), _) => {
            staged(value, vec![Effect::OpenView, Effect::Stage, Effect::Send])
        }
        (PhaseEvent::Judged(Judgment::Overtaken { .. }), _) => to(
            Phase::Fenced {
                hold: hold.clone(),
                view_open: true,
                saved: false,
            },
            vec![Effect::SaveFenced],
            None,
        ),
        (PhaseEvent::Built, None) => stay(now, vec![Effect::Stage, Effect::Send], None),
        (
            PhaseEvent::Built
            | PhaseEvent::Failed(_)
            | PhaseEvent::ViewOpened
            | PhaseEvent::ForkEnded,
            _,
        ) => stay(now, vec![], None),
        (other, _) => Err(other),
    }
}

/// A `Leaving` phase's fields.
struct Leaving<'a> {
    hold: &'a Label,
    line: LineValue,
    pending: Option<LineValue>,
    blocked: Option<Blocked>,
}

impl Leaving<'_> {
    fn building(&self) -> bool {
        self.blocked == Some(Blocked::Building)
    }

    fn with(&self, pending: Option<LineValue>, blocked: Option<Blocked>) -> Phase {
        Phase::Leaving {
            hold: self.hold.clone(),
            line: self.line,
            pending,
            blocked,
        }
    }

    /// The wait a resolved write clears: any but the journal's.
    fn cleared(&self) -> Option<Blocked> {
        if self.building() { self.blocked } else { None }
    }

    /// The release, prepared, recorded and sent.
    fn release(&self) -> Decided {
        to(
            self.with(None, None),
            vec![Effect::Release, Effect::Send],
            None,
        )
    }

    fn fence(&self) -> Decided {
        to(
            Phase::Fenced {
                hold: self.hold.clone(),
                view_open: false,
                saved: false,
            },
            vec![Effect::SaveFenced],
            None,
        )
    }
}

/// A planned stop. Its pending, if any, is its release: a stage or a take
/// pending at the Unpublish holds the cache in its earlier phase.
fn leaving(now: &Phase, at: &Leaving<'_>, event: PhaseEvent) -> Decided {
    match (event, at.pending) {
        (PhaseEvent::Published { .. }, _) => {
            stay(now, vec![], Some(Answer::Unavailable(at.blocked)))
        }
        (PhaseEvent::Unpublished, _) => stay(now, vec![], Some(Answer::Aborted(at.blocked))),
        (PhaseEvent::Resumed, Some(_)) => stay(now, vec![Effect::Judge], None),
        (PhaseEvent::Resumed, None) => stay(now, vec![Effect::Confirm], None),
        // The release landed, its tips the cache's.
        (PhaseEvent::Written(WriteOutcome::Landed { line: value, .. }), Some(p)) if value == p => {
            settle(Some(value), None)
        }
        (PhaseEvent::Judged(Judgment::Landed(value)), Some(p)) if value == p => {
            settle(Some(value), None)
        }
        (PhaseEvent::Written(WriteOutcome::JudgeNext), Some(p)) => {
            to(at.with(Some(p), at.cleared()), vec![Effect::Judge], None)
        }
        (PhaseEvent::Judged(Judgment::NotLanded), Some(p)) => {
            to(at.with(Some(p), at.cleared()), vec![Effect::Send], None)
        }
        // A restart's confirm: still this cache's line.
        (PhaseEvent::Judged(Judgment::Landed(value)), None) if value == at.line => {
            if at.building() {
                stay(now, vec![Effect::CloseView], None)
            } else {
                at.release()
            }
        }
        // The home lost writes: the release is prepared again from the value
        // it has.
        (PhaseEvent::Judged(Judgment::Behind(line)), _) => {
            let at = Leaving {
                hold: at.hold,
                line,
                pending: None,
                blocked: at.blocked,
            };
            if at.building() {
                to(at.with(None, at.blocked), vec![Effect::CloseView], None)
            } else {
                at.release()
            }
        }
        (PhaseEvent::Judged(Judgment::Overtaken { .. }), _) => {
            to(at.with(None, at.blocked), vec![Effect::Reach], None)
        }
        // Overtaken: settles only built and reached; else fenced.
        (PhaseEvent::Reached(true), None) if !at.building() => settle(Some(at.line), None),
        (PhaseEvent::Reached(_), None) => at.fence(),
        (PhaseEvent::Failed(why), _) => {
            let blocked = if at.building() { at.blocked } else { Some(why) };
            to(at.with(at.pending, blocked), vec![], None)
        }
        (PhaseEvent::Built, None) if at.building() => at.release(),
        (PhaseEvent::ForkEnded, None) if at.blocked == Some(Blocked::ForksLive) => at.release(),
        (PhaseEvent::Built, _) if !at.building() => stay(now, vec![], None),
        (PhaseEvent::ViewClosed | PhaseEvent::ForkEnded, _) => stay(now, vec![], None),
        (other, _) => Err(other),
    }
}

/// A cache kept on this node. A host that resumes it waits for a Publish
/// (the plugin starts one only to publish); an Unpublish ends it; only an
/// eviction removes the cache.
fn settled(now: &Phase, line: Option<LineValue>, event: PhaseEvent) -> Decided {
    match event {
        PhaseEvent::Published { pod, .. } => lay_out(pod, line),
        PhaseEvent::Unpublished => stay(now, vec![Effect::Keep], Some(Answer::Ok)),
        PhaseEvent::Resumed => stay(now, vec![], None),
        PhaseEvent::Evict => remove(None),
        other => Err(other),
    }
}

fn fenced(now: &Phase, hold: &Label, view_open: bool, saved: bool, event: PhaseEvent) -> Decided {
    let fence = |view_open: bool, saved: bool, effects: Vec<Effect>| {
        to(
            Phase::Fenced {
                hold: hold.clone(),
                view_open,
                saved,
            },
            effects,
            None,
        )
    };
    match event {
        PhaseEvent::Published { .. } => stay(now, vec![], Some(Answer::Unavailable(None))),
        PhaseEvent::Unpublished if !view_open && saved => remove(Some(Answer::Ok)),
        PhaseEvent::Unpublished if view_open => {
            stay(now, vec![Effect::CloseView], Some(Answer::Aborted(None)))
        }
        PhaseEvent::Unpublished => stay(now, vec![], Some(Answer::Aborted(None))),
        PhaseEvent::Resumed if !view_open && saved => remove(None),
        PhaseEvent::Resumed => fence(view_open, false, vec![Effect::SaveFenced]),
        // Fenced keeps recording: each new record is saved.
        PhaseEvent::Built => fence(view_open, false, vec![Effect::SaveFenced]),
        PhaseEvent::ViewClosed => fence(false, false, vec![Effect::SaveFenced]),
        PhaseEvent::Saved if view_open => fence(true, true, vec![]),
        PhaseEvent::Saved => remove(None),
        PhaseEvent::Failed(_) | PhaseEvent::ForkEnded => stay(now, vec![], None),
        other => Err(other),
    }
}

fn removing(event: PhaseEvent) -> Decided {
    let now = Phase::Removing;
    match event {
        PhaseEvent::Published { .. } => stay(&now, vec![], Some(Answer::Unavailable(None))),
        PhaseEvent::Unpublished => stay(&now, vec![], Some(Answer::Ok)),
        // An eviction or a removal that stopped is carried out again.
        PhaseEvent::Resumed | PhaseEvent::Evict => remove(None),
        PhaseEvent::Failed(_) => stay(&now, vec![], None),
        other => Err(other),
    }
}

#[cfg(test)]
mod tests;
