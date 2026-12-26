//! The phase of one remote-backed volume's cache on one node
//! (docs/csi.md): the phase record beside the cache, the one port it is
//! kept through ([`PhaseStore`]), the answer a host gives the CSI plugin, and
//! the summaries of what a write to the home did that the Volume domain's
//! transition function reads. Only the host holding the cache's lock writes
//! the record; the plugin reads it, and its one rule is
//! [`PhaseRecord::settled`].

use serde::{Deserialize, Serialize};

use crate::audit::UnixNanos;
use crate::name::Label;
use crate::remote::{LineObjects, LineReadError};
use crate::replication::line::{LineSeen, LineState, LineValue, PendingLine};
use crate::volume::VolumeId;

/// Where one cache stands. Absent (no record): no cache on this node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Phase {
    /// Taking the line for `pod` and laying the cache out. `line`: the take
    /// this cache landed, none before; `pending`: a write sent and not
    /// resolved; `kept`: the line a settled cache kept on this node settled
    /// at, while a take from it may reopen it as it is (none once the home's
    /// line is read as another value: the lay-out then fetches only the
    /// difference into the kept history). Absent in a record: none.
    LayingOut {
        pod: Label,
        line: Option<LineValue>,
        pending: Option<LineValue>,
        #[serde(default)]
        kept: Option<LineValue>,
    },
    /// The view is open for `hold`, whose last landed write is `line`.
    Serving {
        hold: Label,
        line: LineValue,
        pending: Option<LineValue>,
    },
    /// A planned stop, pushing until the home holds everything and the line
    /// is released; `blocked` says why it waits, each an alarm.
    Leaving {
        hold: Label,
        line: LineValue,
        pending: Option<LineValue>,
        blocked: Option<Blocked>,
    },
    /// The cache holds nothing the home lacks, and is kept on this node
    /// until its volume is evicted. `line`: the value it settled at, which
    /// a take from it reopens; none when it never laid out whole.
    Settled { line: Option<LineValue> },
    /// Another hold took the line: this cache keeps recording and saves each
    /// record under `fenced/<hold>/`.
    Fenced {
        hold: Label,
        view_open: bool,
        saved: bool,
    },
    /// The cache is being removed; the record is the last file to go.
    Removing,
}

impl Phase {
    /// The write sent and not resolved, if any.
    pub fn pending(&self) -> Option<&LineValue> {
        match self {
            Self::LayingOut { pending, .. }
            | Self::Serving { pending, .. }
            | Self::Leaving { pending, .. } => pending.as_ref(),
            Self::Settled { .. } | Self::Fenced { .. } | Self::Removing => None,
        }
    }
}

/// Why a planned stop waits. Each is an alarm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Blocked {
    /// The journal is not yet built through its last record.
    Building,
    /// A fork's view is still open.
    ForksLive,
    /// The home could not be reached.
    HomeUnreachable,
    /// The home refused the write (a hook, a stale ref lock).
    Refused,
}

/// Who wrote a phase record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Writer {
    /// The `agentfs host` holding the cache's lock.
    Host,
    /// The plugin's eviction of a settled cache.
    Evict,
    /// An operator's command.
    Operator,
}

/// A phase record's audit stamp, written by the store adapter.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PhaseStamp {
    pub at: UnixNanos,
    pub node: Label,
    pub pid: u32,
    pub by: Writer,
}

/// `phase.json`: one cache's phase, with its audit fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PhaseRecord {
    /// [`PhaseRecord::VERSION`]; a store refuses any other.
    pub version: u32,
    pub volume: VolumeId,
    pub phase: Phase,
    /// The first write's stamp, kept on every later write.
    pub created: PhaseStamp,
    /// The latest write's stamp.
    pub changed: PhaseStamp,
}

impl PhaseRecord {
    /// The record's format.
    pub const VERSION: u32 = 1;

    /// Whether a cache whose record is `record` holds nothing the home
    /// lacks, so its node may be freed: no record, `Settled`, `Removing`, or
    /// `LayingOut` with no take landed or pending. The plugin's one rule
    /// (the NodeUnpublish table's OK row).
    pub fn settled(record: Option<&Self>) -> bool {
        match record.map(|r| &r.phase) {
            None | Some(Phase::Settled { .. } | Phase::Removing) => true,
            Some(Phase::LayingOut { line, pending, .. }) => line.is_none() && pending.is_none(),
            Some(Phase::Serving { .. } | Phase::Leaving { .. } | Phase::Fenced { .. }) => false,
        }
    }
}

/// What a host answers the plugin's Publish or Unpublish.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Answer {
    /// Done: serving (Publish), or settled (Unpublish).
    Ok,
    /// Unpublish: the node may not be freed yet (R1); asked again.
    Aborted(Option<Blocked>),
    /// Publish: not serving yet; asked again.
    Unavailable(Option<Blocked>),
}

/// A value recorded durably in the phase record. Made only by
/// [`PhaseStore`]'s provided methods, after the record holding it was
/// written: a send that takes a `Recorded` cannot run before its pending is
/// durable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recorded<T>(T);

impl<T> Recorded<T> {
    pub fn get(&self) -> &T {
        &self.0
    }

    pub fn into_inner(self) -> T {
        self.0
    }
}

/// Why a phase record could not be read or written.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StoreError {
    #[error("the phase record could not be written or read: {message}")]
    Io { message: String },
    /// The record is there and cannot be read: another version, or not
    /// JSON. Never overwritten.
    #[error("the phase record is unreadable: {message}")]
    Unreadable { message: String },
    /// The record names another volume.
    #[error("the phase record is volume {}'s", found.0.hyphenated())]
    OtherVolume { found: VolumeId },
    /// [`PhaseStore::record`] was given a phase whose pending is not the
    /// line it records.
    #[error("the phase does not hold the pending line it records")]
    NotPending,
    /// The pending line the record names could not be read back.
    #[error(transparent)]
    Line(#[from] LineReadError),
}

/// The repository of one cache's phase record. `engine::cache` is its
/// adapter: a rename makes each write whole and durable, so `read` needs no
/// lock.
pub trait PhaseStore {
    /// The cache's lock, which only the record's one writer holds.
    type Lock;

    /// The record, if there is one.
    ///
    /// # Errors
    ///
    /// [`StoreError`]: it could not be read, or is unreadable.
    fn read(&self) -> Result<Option<PhaseRecord>, StoreError>;

    /// `phase` written as the record, durably, stamped `by` (the adapter
    /// fills the time, node and process).
    ///
    /// # Errors
    ///
    /// [`StoreError`]: it could not be written durably.
    fn write(
        &mut self,
        phase: Phase,
        by: Writer,
        lock: &Self::Lock,
    ) -> Result<PhaseRecord, StoreError>;

    /// `phase`, which holds `pending`'s value as its pending, written by the
    /// host; then `pending`, recorded.
    ///
    /// # Errors
    ///
    /// [`StoreError::NotPending`]: `phase`'s pending is not `pending`'s
    /// value; else as [`PhaseStore::write`].
    fn record(
        &mut self,
        phase: Phase,
        pending: PendingLine,
        lock: &Self::Lock,
    ) -> Result<Recorded<PendingLine>, StoreError> {
        if phase.pending() != Some(&pending.value) {
            return Err(StoreError::NotPending);
        }
        self.write(phase, Writer::Host, lock)?;
        Ok(Recorded(pending))
    }

    /// The pending line the record holds, read back from `objects`: what a
    /// restarted host resolves before anything else.
    ///
    /// # Errors
    ///
    /// [`StoreError`]: the record could not be read, or its pending line not
    /// read back as that value.
    fn recorded(
        &self,
        objects: &mut dyn LineObjects,
    ) -> Result<Option<Recorded<PendingLine>>, StoreError> {
        let Some(record) = self.read()? else {
            return Ok(None);
        };
        let Some(value) = record.phase.pending() else {
            return Ok(None);
        };
        let (read, line) = objects.read_line(value.commit())?;
        if read != *value {
            return Err(StoreError::NotPending);
        }
        Ok(Some(Recorded(PendingLine { line, value: read })))
    }
}

/// What a read of the home's `line` found, as the transition function reads
/// it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineSummary {
    pub value: LineValue,
    pub hold: Option<Label>,
    pub state: LineState,
}

impl LineSummary {
    pub fn of(seen: &LineSeen) -> Self {
        Self {
            value: seen.value,
            hold: seen.line.hold().cloned(),
            state: seen.line.state(),
        }
    }
}

/// What a send of the pending line did, as the transition function reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteOutcome {
    /// It landed; `diverged` refs went to saves.
    Landed { line: LineValue, diverged: usize },
    /// No landed report: the line must be read to judge.
    JudgeNext,
}

/// What a read of `line` after an unresolved send found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Judgment {
    /// `line` is the pending value.
    Landed(LineValue),
    /// `line` is still the pending's previous value: send the same pending
    /// again.
    NotLanded,
    /// `line` is another value this same hold wrote: the home lost the
    /// writes after it, and the next one is built from it.
    Behind(LineValue),
    /// `line` is anything else: another hold, `by`, wrote.
    Overtaken { by: Option<Label> },
}

#[cfg(test)]
mod tests;
