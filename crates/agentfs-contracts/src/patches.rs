//! The Patches domain's contract (docs/patches.md): the queue's values, its row
//! on `refs/agentfs/patches` and the events that move it. A patch is one
//! commit in the volume's layout whose parent is on the root's line; it is
//! taken as a keyed fork made at that parent, holding one Apply step, and
//! landed by the ordinary fork rules. The order and the verdicts are
//! `agentfs-patches`'s; the row's step is the store's (`ports::PatchStore`).

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::paths::TreeName;
use crate::replication::CommitId;

/// The trailer key that asks for live landing: `Agentfs-Land: live` on a
/// patch's tip (ledger R19), and on the Apply step that writes it into its
/// fork, which the root's take reads.
pub const LIVE_TRAILER: &str = "Agentfs-Land";

/// [`LIVE_TRAILER`]'s one value.
pub const LIVE_VALUE: &str = "live";

/// Whether a commit `message` carries `Agentfs-Land: live` among its
/// trailers (the key case-insensitive, as git reads trailers).
pub fn is_live(message: &str) -> bool {
    trailers(message)
        .any(|(key, value)| key.eq_ignore_ascii_case(LIVE_TRAILER) && value.trim() == LIVE_VALUE)
}

/// The `Key: value` lines of a message's last paragraph, git's trailer
/// block, read plainly.
fn trailers(message: &str) -> impl Iterator<Item = (&str, &str)> {
    let body = message.trim_end();
    let last = body.rsplit("\n\n").next().unwrap_or("");
    let block = if last.lines().all(|line| line.contains(": ")) {
        last
    } else {
        ""
    };
    block
        .lines()
        .filter_map(|line| line.split_once(": "))
        .map(|(key, value)| (key.trim(), value))
}

/// The most paths one patch may change.
pub const MAX_PATCH_PATHS: usize = 1 << 17;

/// A patch's number in the inbox, from 1: ten zero-padded digits in a ref
/// name (`inbox/0000000001`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "u64", into = "u64")]
pub struct PatchNumber(u64);

/// Digits of a patch number in a ref name.
pub const PATCH_DIGITS: usize = 10;

impl PatchNumber {
    /// The first number a queue takes.
    pub const FIRST: Self = Self(1);

    /// `None` for 0 or a number past ten digits.
    pub const fn new(n: u64) -> Option<Self> {
        if n == 0 || n > 9_999_999_999 {
            None
        } else {
            Some(Self(n))
        }
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Ten digits, zero-padded.
impl fmt::Display for PatchNumber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:0width$}", self.0, width = PATCH_DIGITS)
    }
}

/// A ref's last component that is no patch number: anything but exactly ten
/// ASCII digits naming at least 1.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0:?} is not a patch number: ten digits, at least 0000000001")]
pub struct NotAPatchNumber(pub String);

/// Exactly ten ASCII digits, at least 1.
impl FromStr for PatchNumber {
    type Err = NotAPatchNumber;

    fn from_str(text: &str) -> Result<Self, NotAPatchNumber> {
        let refused = || NotAPatchNumber(text.to_owned());
        if text.len() != PATCH_DIGITS || !text.bytes().all(|b| b.is_ascii_digit()) {
            return Err(refused());
        }
        text.parse::<u64>()
            .ok()
            .and_then(Self::new)
            .ok_or_else(refused)
    }
}

impl TryFrom<u64> for PatchNumber {
    type Error = NotAPatchNumber;

    fn try_from(n: u64) -> Result<Self, NotAPatchNumber> {
        Self::new(n).ok_or_else(|| NotAPatchNumber(n.to_string()))
    }
}

impl From<PatchNumber> for u64 {
    fn from(n: PatchNumber) -> Self {
        n.0
    }
}

/// A patch tip's author, as git records it: the Apply step's commit is
/// authored by it, committed by agentfs.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PatchAuthor {
    pub name: String,
    pub email: String,
    /// Seconds since the Unix epoch.
    pub seconds: i64,
    /// The author's offset from UTC, in minutes.
    pub offset_minutes: i32,
}

/// Why a patch cannot be applied whatever the volume holds: read from its
/// commit alone, by the inbox's reader.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Unfit {
    /// More than one parent.
    MergeCommit,
    /// More than [`MAX_PATCH_PATHS`] paths differ from its parent.
    TooLarge { paths: u64 },
    /// No parent, or an entry outside `files/` and `dirs/`, or a keyed path
    /// (`keyed-*`): each such path named.
    Unsupported { paths: Vec<String> },
}

/// One patch as the volume's inbox holds it: the facts the queue's order is
/// decided from.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct InboxPatch {
    pub number: PatchNumber,
    pub tip: CommitId,
    /// The tip's one parent, the commit it was written against; `None` for
    /// a root commit or a merge commit (then `unfit` says which).
    pub base: Option<CommitId>,
    pub author: PatchAuthor,
    /// The tip carries `Agentfs-Barrier: yes`: held, it holds every later
    /// patch until it is replaced or skipped.
    pub barrier: bool,
    /// The tip carries `Agentfs-Land: live` ([`LIVE_TRAILER`]): a live
    /// patch, which lands while the volume serves, only as a fast-forward of
    /// the root from its parent, or is held [`HoldReason::Moved`] (ledger
    /// R19). Any other patch is an at-start patch.
    pub live: bool,
    /// It differs from its parent nowhere (`patch submit --skip`).
    pub empty: bool,
    pub unfit: Option<Unfit>,
}

/// `agentfs.patchAccept`: whether a patch the landing rules would land may
/// land. Only `CleanMerge` is built; under the others every patch is held
/// `NotJudged` until landing approvals are built.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PatchAccept {
    CleanMerge,
    Approval,
    Command,
}

/// Why a patch is held: not landed, the queue going on past it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldReason {
    /// The landing rules' loss: a line it writes was written over since its
    /// parent. Final for its tip.
    Conflict,
    /// Its parent is not on the root's line (Trees refused the fork's
    /// start). Final for its tip.
    ParentNotInHistory,
    MergeCommit,
    TooLarge,
    /// [`Unfit::Unsupported`], or an entry the volume's rules refuse (a group
    /// member, an untracked path). Final for its tip.
    Unsupported,
    /// `agentfs.patchAccept` is `approval` or `command`, which are not built.
    /// Judged again at every run.
    NotJudged,
    /// A live patch whose parent was not the root's head when its take ran
    /// (ledger R19.1): nothing written. Final for its tip; the producer
    /// sends a new one with `--replace N`.
    Moved,
    /// A live patch whose parent is the root's head, but whose change cannot
    /// land as a fast-forward: the crossing rules would take part of it out
    /// (`paths`, a nested repository's locks the root holds, which its fork's
    /// start left out). A live patch is never merged, so nothing is written.
    /// Final for its tip; the producer sends a new one with `--replace N`.
    NotFastForward,
    /// A live patch on a volume that takes none: its operator settings do
    /// not set `agentfs.livePatches` (docs/configuration.md). Nothing is
    /// written. Final for its tip.
    NotLive,
}

impl HoldReason {
    /// As `patch status` and the docs name it: `conflict`, `parent_not_in_history`,
    /// `merge_commit`, `too_large`, `unsupported`, `not_judged`, `moved`,
    /// `not_fast_forward`, `not_live`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Conflict => "conflict",
            Self::ParentNotInHistory => "parent_not_in_history",
            Self::MergeCommit => "merge_commit",
            Self::TooLarge => "too_large",
            Self::Unsupported => "unsupported",
            Self::NotJudged => "not_judged",
            Self::Moved => "moved",
            Self::NotFastForward => "not_fast_forward",
            Self::NotLive => "not_live",
        }
    }
}

/// What the queue decided about one patch.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Verdict {
    /// In the root: at the fast-forward or landing merge `at`.
    Landed { at: CommitId },
    /// Not landed; the paths involved (a conflict's lost paths, an
    /// unsupported patch's), if any.
    Held {
        reason: HoldReason,
        paths: Vec<TreeName>,
        /// For [`HoldReason::Moved`], the root's head the take found; none
        /// for every other hold.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        head: Option<CommitId>,
    },
    /// Behind held barrier `behind`, until its producer replaces or skips
    /// it. Judged again at every run.
    Waiting { behind: PatchNumber },
    /// The same tip as patch `of`: consumed, the row only, no commit.
    Duplicate { of: PatchNumber },
    /// It changes nothing (`--skip`): consumed, the row only, no commit.
    Skipped,
}

impl Verdict {
    /// `landed`, `held`, `waiting`, `duplicate` or `skipped`.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Landed { .. } => "landed",
            Self::Held { .. } => "held",
            Self::Waiting { .. } => "waiting",
            Self::Duplicate { .. } => "duplicate",
            Self::Skipped => "skipped",
        }
    }
}

/// One patch's record in the row: the tip judged and its verdict.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PatchRecord {
    pub tip: CommitId,
    pub verdict: Verdict,
}

/// Why a run stopped, the rest left queued.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StopReason {
    /// The number is missing while later ones are queued.
    Gap,
    /// A step the run needed failed: an Apply, a take, a fetch or the row.
    Failed { detail: String },
}

/// Where a run stopped.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct QueueStop {
    pub at: PatchNumber,
    pub reason: StopReason,
}

/// What one producer may do to a volume's inbox: `offer` a patch, place or
/// replace a `barrier`, ask for `live` landing. `agentfs serve-git` reads
/// them from its pusher's rights; the chart's git server gives a producer
/// login `offer`, and `live` when its repository allows live landing. What
/// the inbox's one judge (`agentfs_patches::admit::inbox`) checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProducerRights {
    pub offer: bool,
    pub barrier: bool,
    pub live: bool,
}

/// The Patches domain's row, `refs/agentfs/patches`: every patch judged and
/// where the last run stopped. Never shrinks: a patch's record is replaced
/// only by a later judgement of the same number.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PatchesRow {
    pub patches: BTreeMap<PatchNumber, PatchRecord>,
    pub stopped: Option<QueueStop>,
}

/// A `row.json` that is not the Patches row: why.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("not the patches row: {0}")]
pub struct NotARow(pub String);

impl PatchesRow {
    /// The row a commit of the chain `rows/patches` holds in its
    /// `row.json`, stamped as every row is (`Audited`): what a remote's
    /// hook reads the verdicts from, where no state area is.
    ///
    /// # Errors
    ///
    /// [`NotARow`]: the text is not that row's JSON.
    pub fn from_row_json(text: &str) -> Result<Self, NotARow> {
        serde_json::from_str::<crate::audit::Audited<Self>>(text)
            .map(|row| row.value)
            .map_err(|e| NotARow(e.to_string()))
    }

    /// Whether patch `number` landed at a tip other than `tip`: a verdict
    /// of `tip` is then superseded, and never replaces the landing (ledger
    /// R19: a landed number is never judged again).
    pub fn superseded(&self, number: PatchNumber, tip: CommitId) -> bool {
        self.patches.get(&number).is_some_and(|record| {
            record.tip != tip && matches!(record.verdict, Verdict::Landed { .. })
        })
    }

    /// `event` applied to the row: a judgement replaces its number's record
    /// and clears the stop, a stop is set, a clear clears it. `false`, the
    /// row unchanged, for a judgement whose tip is
    /// [superseded](PatchesRow::superseded). Each writer of the row (a
    /// run's judgement, a live take's verdict) applies its event to the row
    /// as the store holds it, under the store's lock, so neither drops the
    /// other's record.
    pub fn apply(&mut self, event: &PatchesEvent) -> bool {
        match event {
            PatchesEvent::PatchJudged {
                number,
                tip,
                verdict,
            } => {
                if self.superseded(*number, *tip) {
                    return false;
                }
                self.patches.insert(
                    *number,
                    PatchRecord {
                        tip: *tip,
                        verdict: verdict.clone(),
                    },
                );
                self.stopped = None;
            }
            PatchesEvent::QueueStopped(stop) => self.stopped = Some(stop.clone()),
            PatchesEvent::QueueCleared => self.stopped = None,
        }
        true
    }
}

/// How the queue stands after a run, what the gauges
/// `agentfs.patch.queue_depth`, `agentfs.patch.held` and
/// `agentfs.patch.blocked` read (docs/telemetry.md).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct QueueCounts {
    /// Inbox patches whose tip has no final verdict in the row (none,
    /// `not_judged`, or waiting behind a barrier).
    pub queued: u64,
    /// Patches held for their tip as the inbox lists it (`not_judged`
    /// among them).
    pub held: u64,
    /// The row's last run stopped (a gap, or a failure).
    pub blocked: bool,
}

/// Published by the Patches domain, each once its row step is durable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatchesEvent {
    PatchJudged {
        number: PatchNumber,
        tip: CommitId,
        verdict: Verdict,
    },
    QueueStopped(QueueStop),
    /// A run reached its end with no stop while the row held one: the stop
    /// is cleared.
    QueueCleared,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each event applied to the row: a judgement replaces its number's
    /// record and clears the stop, unless its number landed at another tip
    /// (R19: `false`, the row unchanged); a stop is set and a clear clears.
    #[test]
    fn an_event_applied_keeps_a_landing_of_another_tip() {
        let one = PatchNumber::FIRST;
        let (a, b) = (CommitId::from_bytes([1; 20]), CommitId::from_bytes([2; 20]));
        let mut row = PatchesRow::default();
        let stop = QueueStop {
            at: one,
            reason: StopReason::Gap,
        };
        assert!(row.apply(&PatchesEvent::QueueStopped(stop.clone())));
        assert_eq!(row.stopped, Some(stop));
        let landed = Verdict::Landed { at: a };
        assert!(row.apply(&PatchesEvent::PatchJudged {
            number: one,
            tip: a,
            verdict: landed.clone(),
        }));
        assert_eq!(row.stopped, None, "a judgement clears the stop");
        let before = row.clone();
        assert!(!row.apply(&PatchesEvent::PatchJudged {
            number: one,
            tip: b,
            verdict: Verdict::Skipped,
        }));
        assert_eq!(row, before, "the landing is kept");
        assert!(row.apply(&PatchesEvent::QueueCleared));
    }

    /// `Agentfs-Land: live` is read from the message's trailer block only,
    /// the key in any case; a line in the body or another value is not.
    #[test]
    fn the_live_trailer_is_read_from_the_trailer_block() {
        assert!(is_live("subject\n\nAgentfs-Land: live\n"));
        assert!(is_live(
            "subject\n\nbody\n\nSigned-off-by: a\nagentfs-land: live"
        ));
        assert!(!is_live("subject\n\nAgentfs-Land: later\n"));
        assert!(!is_live(
            "subject\n\nAgentfs-Land: live\nsays more\n\nbody\n"
        ));
        assert!(!is_live(
            "Agentfs-Land: live is asked in the body\n\nAnd: x\n"
        ));
        assert_eq!(HoldReason::Moved.as_str(), "moved");
        assert_eq!(HoldReason::NotFastForward.as_str(), "not_fast_forward");
        assert_eq!(HoldReason::NotLive.as_str(), "not_live");
    }
}
