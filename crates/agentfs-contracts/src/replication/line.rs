//! A home's `line` as a commit (docs/target-architecture/future/remote-backed-rework.md,
//! "Rule L"): the lock every write to a home moves, leased, and the snapshot
//! of the volume's tips. One commit with the empty tree, its fields in
//! trailers; its parents are the tips' commits, but a take's one parent is
//! the value it replaced, so a take can be built from a line fetched at
//! depth 1. This module is the codec, the one reader and writer of that
//! message; [`LineValue`], the fencing token, is made only from a message
//! it decoded.

use std::fmt;

use serde::{Deserialize, Serialize};

use super::{BuiltPoint, Carried, CarriedRef, CommitId, RowRef};
use crate::name::Label;
use crate::tree::{ForkId, TreeId};
use crate::volume::{VOLUME_ID_TRAILER, VolumeId};

/// What every line commit's subject starts with; its kind follows.
pub const SUBJECT: &str = "agentfs line";
/// `create`, `take`, `stage` or `release`.
pub const KIND_TRAILER: &str = "Agentfs-Line-Kind";
/// `held` or `released`, as the kind implies; written for readers of the
/// commit, checked when decoded.
pub const STATE_TRAILER: &str = "Agentfs-Line-State";
/// The pod uid holding the line; absent only at create.
pub const HOLD_TRAILER: &str = "Agentfs-Line-Hold";
/// The line value this one replaced; absent only at create.
pub const PREVIOUS_TRAILER: &str = "Agentfs-Line-Previous";
/// A take's: the hold it replaced; absent when the line was released or new.
pub const FROM_TRAILER: &str = "Agentfs-Line-From";
/// The writer's built point the tips were carried at.
pub const BUILT_TRAILER: &str = "Agentfs-Line-Built";
/// One tip: its path under the volume's prefix and its commit, as
/// `<path> <commit>`. Paths: `root`, `rows/volume`, `rows/trees/fork/<n>`,
/// `rows/clients/<tree>`, `rows/patches`, `collisions/<tree>/<loser>`,
/// `verify`, `verify-evidence`.
pub const TIP_TRAILER: &str = "Agentfs-Line-Tip";

/// A `line` commit's id, known to be one: the fencing token every write to a
/// home leases. Made only by the codec, from a message it decoded (the
/// commit's own, or the `previous` that message names), or read back from
/// the phase record its own writer wrote. JSON: the commit's 40 hex digits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct LineValue(CommitId);

impl LineValue {
    /// The line commit `at`, whose message is `message`: its value and what
    /// it says.
    ///
    /// # Errors
    ///
    /// [`NotALine`]: the message is not a line commit's ([`decode`]).
    pub fn decoded(at: CommitId, message: &str) -> Result<(Self, LineCommit), NotALine> {
        decode(message).map(|line| (Self(at), line))
    }

    /// The commit this value is.
    pub fn commit(&self) -> CommitId {
        self.0
    }
}

/// The commit's 40 hex digits.
impl fmt::Display for LineValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Which write made a line commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LineKind {
    /// The volume made on its home: released, held by no one.
    Create,
    /// A hold took the line, its tips unchanged.
    Take,
    /// The holder's stage: new tips.
    Stage,
    /// The holder's planned stop: its last tips, released.
    Release,
}

impl LineKind {
    /// `create`, `take`, `stage` or `release`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Take => "take",
            Self::Stage => "stage",
            Self::Release => "release",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        [Self::Create, Self::Take, Self::Stage, Self::Release]
            .into_iter()
            .find(|kind| kind.as_str() == text)
    }

    /// The state a line of this kind is in: held after a take or a stage,
    /// released after a create or a release.
    pub fn state(self) -> LineState {
        match self {
            Self::Take | Self::Stage => LineState::Held,
            Self::Create | Self::Release => LineState::Released,
        }
    }
}

/// Whether a hold holds the line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LineState {
    Held,
    Released,
}

impl LineState {
    /// `held` or `released`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Held => "held",
            Self::Released => "released",
        }
    }
}

/// What one `line` commit says. Fields are private: each kind has one
/// constructor, so a line's hold, previous value and state always agree
/// with its kind, and [`decode`] refuses a message where they do not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineCommit {
    volume: VolumeId,
    kind: LineKind,
    hold: Option<Label>,
    previous: Option<LineValue>,
    from: Option<Label>,
    tips: Carried,
}

impl LineCommit {
    /// The first line of `volume`, released, naming `tips`.
    pub fn create(volume: VolumeId, tips: Carried) -> Self {
        Self {
            volume,
            kind: LineKind::Create,
            hold: None,
            previous: None,
            from: None,
            tips,
        }
    }

    /// `hold` takes the line from `previous`, whose hold was `from` (none:
    /// it was released), its tips unchanged.
    pub fn take(
        volume: VolumeId,
        hold: Label,
        previous: LineValue,
        from: Option<Label>,
        tips: Carried,
    ) -> Self {
        Self {
            volume,
            kind: LineKind::Take,
            hold: Some(hold),
            previous: Some(previous),
            from,
            tips,
        }
    }

    /// `hold`'s stage after `previous`: the line held, naming `tips`.
    pub fn stage(volume: VolumeId, hold: Label, previous: LineValue, tips: Carried) -> Self {
        Self {
            volume,
            kind: LineKind::Stage,
            hold: Some(hold),
            previous: Some(previous),
            from: None,
            tips,
        }
    }

    /// `hold`'s release after `previous`: the line released, naming `tips`.
    pub fn release(volume: VolumeId, hold: Label, previous: LineValue, tips: Carried) -> Self {
        Self {
            volume,
            kind: LineKind::Release,
            hold: Some(hold),
            previous: Some(previous),
            from: None,
            tips,
        }
    }

    pub fn volume(&self) -> VolumeId {
        self.volume
    }

    pub fn kind(&self) -> LineKind {
        self.kind
    }

    /// The kind's state ([`LineKind::state`]).
    pub fn state(&self) -> LineState {
        self.kind.state()
    }

    /// The pod uid holding, or that last held; none only at create.
    pub fn hold(&self) -> Option<&Label> {
        self.hold.as_ref()
    }

    /// The value this line replaced; none only at create.
    pub fn previous(&self) -> Option<&LineValue> {
        self.previous.as_ref()
    }

    /// A take's: the hold it replaced; none when the line was released.
    pub fn from(&self) -> Option<&Label> {
        self.from.as_ref()
    }

    pub fn tips(&self) -> &Carried {
        &self.tips
    }
}

/// A line listed on a home and read: its value and what it says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineSeen {
    pub value: LineValue,
    pub line: LineCommit,
}

/// A line written in the kept repository and not yet known to have landed:
/// its value is what the writer records as pending before it sends. The refs
/// that go with it are derived at each attempt from a fresh listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingLine {
    pub line: LineCommit,
    pub value: LineValue,
}

/// A message that is not a line commit's: what was wrong with it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("not a line commit: {0}")]
pub struct NotALine(pub String);

/// `line`'s message: the subject `agentfs line <kind>`, a blank line, then
/// one trailer per line in this order: the volume id, kind, state, hold,
/// previous, from, built point, then one tip per carried ref (root, rows,
/// collisions, verify, evidence, each list in its order).
pub fn encode(line: &LineCommit) -> String {
    let mut out = format!("{SUBJECT} {}\n\n", line.kind.as_str());
    let mut trailer = |name: &str, value: &dyn fmt::Display| {
        out.push_str(&format!("{name}: {value}\n"));
    };
    trailer(VOLUME_ID_TRAILER, &line.volume.0.hyphenated());
    trailer(KIND_TRAILER, &line.kind.as_str());
    trailer(STATE_TRAILER, &line.state().as_str());
    if let Some(hold) = &line.hold {
        trailer(HOLD_TRAILER, &hold.as_str());
    }
    if let Some(previous) = &line.previous {
        trailer(PREVIOUS_TRAILER, previous);
    }
    if let Some(from) = &line.from {
        trailer(FROM_TRAILER, &from.as_str());
    }
    trailer(BUILT_TRAILER, &line.tips.at.0);
    for (path, commit) in tip_paths(&line.tips) {
        trailer(TIP_TRAILER, &format_args!("{path} {commit}"));
    }
    out
}

/// The commits a line commit's parents are: a take's one parent is its
/// previous value (buildable from a depth-1 read); every other kind's are
/// its tips, in [`encode`]'s order, each once.
pub fn parents(line: &LineCommit) -> Vec<CommitId> {
    if let (LineKind::Take, Some(previous)) = (line.kind, &line.previous) {
        return vec![previous.commit()];
    }
    let mut out: Vec<CommitId> = Vec::new();
    for (_, commit) in tip_paths(&line.tips) {
        if !out.contains(&commit) {
            out.push(commit);
        }
    }
    out
}

/// The exact inverse of [`encode`].
///
/// # Errors
///
/// [`NotALine`]: another subject, a missing blank line, an unknown, repeated
/// or malformed trailer, a missing volume id, kind or root, a repeated tip,
/// or a hold, previous value, from or state that disagrees with the kind.
pub fn decode(message: &str) -> Result<LineCommit, NotALine> {
    let refused = |why: String| NotALine(why);
    let mut lines = message.lines();
    let subject = lines.next().unwrap_or_default();
    let kind_text = subject
        .strip_prefix(SUBJECT)
        .and_then(|rest| rest.strip_prefix(' '))
        .ok_or_else(|| refused(format!("subject {subject:?}")))?;
    let kind = LineKind::parse(kind_text).ok_or_else(|| refused(format!("kind {kind_text:?}")))?;
    if lines.next() != Some("") {
        return Err(refused("no blank line after the subject".to_owned()));
    }
    let mut fields = Fields::default();
    for text in lines {
        let (name, value) = text
            .split_once(": ")
            .ok_or_else(|| refused(format!("trailer {text:?}")))?;
        fields.take(name, value).map_err(refused)?;
    }
    fields.line(kind).map_err(refused)
}

/// The trailers read so far.
#[derive(Default)]
struct Fields {
    volume: Option<VolumeId>,
    kind: Option<LineKind>,
    state: Option<String>,
    hold: Option<Label>,
    previous: Option<LineValue>,
    from: Option<Label>,
    built: Option<BuiltPoint>,
    root: Option<CommitId>,
    rows: Vec<(RowRef, CommitId)>,
    collisions: Vec<(TreeId, CommitId)>,
    verify: Option<CommitId>,
    evidence: Option<CommitId>,
}

/// `slot` set to `value`, refused if it was set already.
fn once<T>(slot: &mut Option<T>, value: T, name: &str) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!("{name} repeated"));
    }
    *slot = Some(value);
    Ok(())
}

impl Fields {
    fn take(&mut self, name: &str, value: &str) -> Result<(), String> {
        let bad = |what: &str| format!("{name}: {what} {value:?}");
        let label = || Label::parse(value).map_err(|_| bad("not a label"));
        let commit = |text: &str| text.parse::<CommitId>().map_err(|_| bad("not a commit"));
        match name {
            VOLUME_ID_TRAILER => {
                let id = value.parse().map_err(|_| bad("not a volume id"))?;
                once(&mut self.volume, VolumeId(id), name)
            }
            KIND_TRAILER => {
                let kind = LineKind::parse(value).ok_or_else(|| bad("not a kind"))?;
                once(&mut self.kind, kind, name)
            }
            STATE_TRAILER => once(&mut self.state, value.to_owned(), name),
            HOLD_TRAILER => once(&mut self.hold, label()?, name),
            PREVIOUS_TRAILER => once(&mut self.previous, LineValue(commit(value)?), name),
            FROM_TRAILER => once(&mut self.from, label()?, name),
            BUILT_TRAILER => {
                let n = value.parse().map_err(|_| bad("not a built point"))?;
                once(&mut self.built, BuiltPoint(n), name)
            }
            TIP_TRAILER => {
                let (path, tip) = value.split_once(' ').ok_or_else(|| bad("not a tip"))?;
                self.tip(path, commit(tip)?)
                    .map_err(|why| format!("{name}: {why}"))
            }
            _ => Err(format!("unknown trailer {name}")),
        }
    }

    fn tip(&mut self, path: &str, commit: CommitId) -> Result<(), String> {
        let repeated = || format!("tip {path} repeated");
        match path {
            "root" => once(&mut self.root, commit, path),
            "verify" => once(&mut self.verify, commit, path),
            "verify-evidence" => once(&mut self.evidence, commit, path),
            _ => {
                if let Some(rest) = path.strip_prefix("rows/") {
                    let row = row_of(rest).ok_or_else(|| format!("no row {path:?}"))?;
                    if self.rows.iter().any(|(r, _)| *r == row) {
                        return Err(repeated());
                    }
                    self.rows.push((row, commit));
                    return Ok(());
                }
                let rest = path
                    .strip_prefix("collisions/")
                    .ok_or_else(|| format!("no tip {path:?}"))?;
                let (tree, loser) = rest
                    .rsplit_once('/')
                    .ok_or_else(|| format!("no collision {path:?}"))?;
                let tree: TreeId = tree.parse().map_err(|_| format!("no tree in {path:?}"))?;
                let loser: CommitId = loser.parse().map_err(|_| format!("no loser in {path:?}"))?;
                if commit != loser {
                    return Err(format!("collision {path:?} names {commit}"));
                }
                if self.collisions.contains(&(tree, loser)) {
                    return Err(repeated());
                }
                self.collisions.push((tree, loser));
                Ok(())
            }
        }
    }

    fn line(self, kind: LineKind) -> Result<LineCommit, String> {
        if self.kind != Some(kind) {
            return Err(format!(
                "the kind trailer {:?} is not the subject's",
                self.kind
            ));
        }
        if self.state.as_deref() != Some(kind.state().as_str()) {
            return Err(format!(
                "state {:?} for a {} line",
                self.state,
                kind.as_str()
            ));
        }
        let volume = self.volume.ok_or("no volume id")?;
        let tips = Carried {
            at: self.built.ok_or("no built point")?,
            root: self.root.ok_or("no root tip")?,
            collisions: self.collisions,
            rows: self.rows,
            verify: self.verify,
            evidence: self.evidence,
        };
        let created = kind == LineKind::Create;
        if self.hold.is_some() == created || self.previous.is_some() == created {
            return Err(format!(
                "a {} line {} a hold and a previous value",
                kind.as_str(),
                if created { "has" } else { "lacks" }
            ));
        }
        if self.from.is_some() && kind != LineKind::Take {
            return Err(format!(
                "a {} line names a hold it took from",
                kind.as_str()
            ));
        }
        Ok(LineCommit {
            volume,
            kind,
            hold: self.hold,
            previous: self.previous,
            from: self.from,
            tips,
        })
    }
}

/// A row chain's path under `rows/`, as [`RowRef`]'s path writes it.
fn row_of(path: &str) -> Option<RowRef> {
    match path {
        "volume" => Some(RowRef::Volume),
        "patches" => Some(RowRef::Patches),
        _ => {
            if let Some(tree) = path.strip_prefix("clients/") {
                return tree.parse().ok().map(RowRef::Clients);
            }
            let fork = path.strip_prefix("trees/")?.parse::<TreeId>().ok()?;
            fork.fork().map(|ForkId(n)| RowRef::Trees(ForkId(n)))
        }
    }
}

/// Each tip's path under the prefix and its commit, in [`encode`]'s order.
fn tip_paths(tips: &Carried) -> Vec<(String, CommitId)> {
    let mut out = vec![(CarriedRef::Root.path(), tips.root)];
    out.extend(
        tips.rows
            .iter()
            .map(|(row, commit)| (CarriedRef::Row(*row).path(), *commit)),
    );
    out.extend(
        tips.collisions
            .iter()
            .map(|(tree, loser)| (format!("collisions/{tree}/{loser}"), *loser)),
    );
    if let Some(verify) = tips.verify {
        out.push((CarriedRef::Verify.path(), verify));
    }
    if let Some(evidence) = tips.evidence {
        out.push((CarriedRef::Evidence.path(), evidence));
    }
    out
}

#[cfg(test)]
mod tests;
