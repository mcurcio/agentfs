//! Rule L on a remote-backed volume's home, one plain method per question
//! (docs/target-architecture/future/remote-backed-rework.md, "Rule L"): every
//! write moves `line`, leased at the value this writer last landed, in one
//! atomic push with every tip it changes, each sent plain. One pending at a
//! time: a send takes only a [`Recorded`] pending, durable before it goes,
//! and a write that does not report landed is judged by reading `line`
//! again, never by git's text. A next value is built only from a [`Landed`]
//! one, which only this module makes.
//!
//! The interface is frozen by slice S1a; slice S1b writes the bodies.
#![allow(
    unused_variables,
    dead_code,
    reason = "slice S1a froze the interface; slice S1b writes the bodies"
)]

use alloc::boxed::Box;
use alloc::vec::Vec;

use agentfs_contracts::caps::TakeGrant;
use agentfs_contracts::name::Label;
use agentfs_contracts::phase::Recorded;
use agentfs_contracts::remote::{AlarmLabel, LineObjects, LocalFailure, Remote, RemoteFailure};
use agentfs_contracts::replication::line::{LineCommit, LineSeen, LineValue, PendingLine};
use agentfs_contracts::replication::{Carried, Divergence, Prefix, RemoteRef};
use agentfs_contracts::volume::{VolumeId, VolumeIdentity};

/// A line value this writer landed, or read back as its own: the only value
/// a next write is built from (invariant I1). Fields are private: only
/// [`HomeLease`] makes one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Landed {
    value: LineValue,
    line: Box<LineCommit>,
}

impl Landed {
    pub fn value(&self) -> &LineValue {
        &self.value
    }

    pub fn line(&self) -> &LineCommit {
        &self.line
    }
}

/// What one send of the pending line did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteResult {
    /// Every ref reported landed: `line` is the pending value. The only feed
    /// of followers (invariant I2). `diverged`: the tips another writer moved,
    /// each saved under `diverged/`, create or forward.
    Landed {
        line: Landed,
        diverged: Vec<Divergence>,
    },
    /// No landed report: [`HomeLease::judge`] reads `line` next. Never
    /// retried blind.
    JudgeNext {
        label: AlarmLabel,
        message: alloc::string::String,
    },
}

/// What `line` showed when read after a send, or at a restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Judged {
    /// `line` is the value: landed.
    Landed(Landed),
    /// `line` is still the pending's previous value: send the same pending
    /// again.
    NotLanded,
    /// `line` is anything else: another hold, `by`, wrote it.
    Overtaken { by: Option<Label> },
}

/// Why a volume could not be made on its home.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreateRefused {
    /// The home's receive-pack does not advertise `atomic`.
    NoAtomic,
    /// The prefix holds a line of another volume.
    OtherVolume {
        found: VolumeId,
    },
    /// The prefix holds refs but no line agentfs wrote.
    Unmarked,
    Remote(RemoteFailure),
    Local(LocalFailure),
}

/// Why a take was not prepared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TakeRefused {
    /// The line is held by `held_by`, and the grant does not take it from
    /// that hold.
    NotGranted {
        held_by: Label,
    },
    /// The grant is for another pod than this lease's hold.
    OtherPod {
        granted: Label,
    },
    /// The line names another volume (invariant I5).
    OtherVolume {
        found: VolumeId,
    },
    Local(LocalFailure),
}

/// Why a read of the home reached no result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaseError {
    Remote(RemoteFailure),
    Local(LocalFailure),
    /// `line` names another volume (invariant I5).
    OtherVolume {
        found: VolumeId,
    },
}

/// One writer's lease on one home, over the ports `R`, as the hold `hold`.
pub struct HomeLease<R> {
    remote: R,
    volume: VolumeIdentity,
    prefix: Prefix,
    hold: Label,
}

impl<R: Remote + LineObjects> HomeLease<R> {
    /// The lease of `volume`'s home reached through `remote`, as `hold` (the
    /// pod uid of the cache's stage).
    pub fn new(remote: R, volume: VolumeIdentity, hold: Label) -> Self {
        let prefix = Prefix::of(&volume.name);
        Self {
            remote,
            volume,
            prefix,
            hold,
        }
    }

    pub fn hold(&self) -> &Label {
        &self.hold
    }

    /// The ports, for the service's other uses of the same remote.
    pub fn remote(&mut self) -> &mut R {
        &mut self.remote
    }

    /// The volume made on the home: every tip and the first `line`, created,
    /// in one atomic push. A prefix whose `line` names this volume already
    /// (a retried create, on any node) is adopted, and nothing is sent.
    ///
    /// # Errors
    ///
    /// [`CreateRefused`].
    pub fn create(&mut self, tips: &Carried) -> Result<Landed, CreateRefused> {
        todo!("slice S1b")
    }

    /// `line` listed and read at depth 1; none when the prefix has no line.
    ///
    /// # Errors
    ///
    /// [`LeaseError`]: no result, or another volume's line.
    pub fn read(&mut self) -> Result<Option<LineSeen>, LeaseError> {
        todo!("slice S1b")
    }

    /// A take of `seen` under `grant`, written in the kept repository; the
    /// caller records it before [`HomeLease::send`]. From `Released`, any
    /// grant for this hold; from `Held` by A, an `Attached` grant for this
    /// hold, or an `Operator` grant naming A.
    ///
    /// # Errors
    ///
    /// [`TakeRefused`].
    pub fn prepare_take(
        &mut self,
        seen: &LineSeen,
        grant: &TakeGrant,
    ) -> Result<PendingLine, TakeRefused> {
        todo!("slice S1b")
    }

    /// This hold's stage after `from`, naming `tips`, written in the kept
    /// repository.
    ///
    /// # Errors
    ///
    /// [`LocalFailure`]: it could not be written.
    pub fn prepare_stage(
        &mut self,
        from: &Landed,
        tips: &Carried,
    ) -> Result<PendingLine, LocalFailure> {
        todo!("slice S1b")
    }

    /// This hold's release after `from`, naming `tips`, written in the kept
    /// repository.
    ///
    /// # Errors
    ///
    /// [`LocalFailure`]: it could not be written.
    pub fn prepare_release(
        &mut self,
        from: &Landed,
        tips: &Carried,
    ) -> Result<PendingLine, LocalFailure> {
        todo!("slice S1b")
    }

    /// One send of `pending`: the prefix listed afresh; `line` leased at the
    /// pending's previous value; each changed tip sent plain, or, where
    /// another writer moved it, kept and this value saved under `diverged/`;
    /// a take from a held line that was not a take also creates
    /// `fenced/<that hold>/line`. One atomic push.
    pub fn send(&mut self, pending: &Recorded<PendingLine>) -> WriteResult {
        todo!("slice S1b")
    }

    /// `line` read after a send of `pending` that did not report landed:
    /// the pending value, landed; its previous value, not landed; anything
    /// else, overtaken.
    ///
    /// # Errors
    ///
    /// [`LeaseError`].
    pub fn judge(&mut self, pending: &Recorded<PendingLine>) -> Result<Judged, LeaseError> {
        todo!("slice S1b")
    }

    /// `line` read at a restart with nothing pending: `last`, the value the
    /// record says this hold landed, still there is `Landed`; anything else
    /// is `Overtaken`. Never `NotLanded`.
    ///
    /// # Errors
    ///
    /// [`LeaseError`].
    pub fn confirm(&mut self, last: &LineValue) -> Result<Judged, LeaseError> {
        todo!("slice S1b")
    }

    /// Whether the home's `line`, fetched, reaches every one of `tips`: an
    /// overtaken cache that lost nothing settles.
    ///
    /// # Errors
    ///
    /// [`LeaseError`].
    pub fn reaches_all(&mut self, tips: &Carried) -> Result<bool, LeaseError> {
        todo!("slice S1b")
    }

    /// The full history `at` reaches fetched into the state area, only what
    /// it lacks (G3).
    ///
    /// # Errors
    ///
    /// [`LeaseError`].
    pub fn fetch_history(&mut self, at: &Landed) -> Result<(), LeaseError> {
        todo!("slice S1b")
    }

    /// Each of `tips` the home's `line` lacks, saved under
    /// `fenced/<hold>/`, create or forward: the refs written.
    ///
    /// # Errors
    ///
    /// [`LeaseError`].
    pub fn save_fenced(&mut self, tips: &Carried) -> Result<Vec<RemoteRef>, LeaseError> {
        todo!("slice S1b")
    }

    /// Every `fenced/*` and `diverged/*` ref under the prefix: the alarm's
    /// source until an operator resolves them.
    ///
    /// # Errors
    ///
    /// [`LeaseError`].
    pub fn exceptions(&mut self) -> Result<Vec<RemoteRef>, LeaseError> {
        todo!("slice S1b")
    }
}
