//! Rule L on a remote-backed volume's home, one plain method per question
//! (docs/remotes.md): every
//! write moves `line`, leased at the value this writer last landed, in one
//! atomic push with every tip it changes, each sent plain. One pending at a
//! time: a send takes only a [`Recorded`] pending, durable before it goes,
//! and a write that does not report landed is judged by reading `line`
//! again, never by git's text. A next value is built only from a [`Landed`]
//! one, which only this module makes. A line this hold itself wrote is never
//! a takeover: one that is neither the pending value nor its previous one
//! says the home lost writes, and is where this writer goes on.
//!
//! A send lists the prefix afresh and derives its refs from that listing:
//! each tip this write changes is sent plain where the home still holds the
//! line's value of it (or nothing), or an ancestor of this one (a home that
//! lost writes); where another writer moved it, the home's
//! value is kept and this one saved under `diverged/<ref>/<found>`, create
//! or forward, so every later write forwards the same save; a save there
//! that this one does not follow is kept the same way. A take from a
//! held line whose value is not a take also creates
//! `fenced/<that hold>/line` at that value, which the take's own history
//! would otherwise stop reaching at the next stage.

use alloc::borrow::ToOwned;
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use agentfs_contracts::caps::{GrantKind, TakeGrant};
use agentfs_contracts::name::Label;
use agentfs_contracts::phase::Recorded;
use agentfs_contracts::remote::{
    AlarmLabel, Depth, LineObjects, LineReadError, LocalFailure, Pushed, RefUpdate, Remote,
    RemoteFailure,
};
use agentfs_contracts::replication::line::{
    LineCommit, LineKind, LineSeen, LineState, LineValue, PendingLine, parents,
};
use agentfs_contracts::replication::{
    Carried, CarriedRef, CommitId, Divergence, HomeName, Prefix, RemoteRef,
};
use agentfs_contracts::tree::TreeId;
use agentfs_contracts::volume::{VolumeId, VolumeIdentity};

/// A line value this writer landed, or read back as its own: the only value
/// a next write is built from (invariant I1). Fields are private: only
/// [`HomeLease`] makes one from the home, and [`Landed::read_back`] from the
/// value a phase record says this hold landed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Landed {
    value: LineValue,
    line: Box<LineCommit>,
}

impl Landed {
    /// The value a phase record says this hold last landed, read back from
    /// the cache's own `objects`: what a restarted host builds its next
    /// write from, as it is the record, not memory, that holds it. Its
    /// line commit was written there when it was prepared.
    ///
    /// # Errors
    ///
    /// [`LineReadError`]: no such commit, or it is not a line commit.
    pub fn read_back(
        objects: &mut dyn LineObjects,
        value: &LineValue,
    ) -> Result<Self, LineReadError> {
        let (value, line) = objects.read_line(value.commit())?;
        Ok(landed(value, line))
    }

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
    /// `line` is another value this hold wrote: the home lost the writes after
    /// it. The next write is built from it; the pending can no longer land,
    /// leased at a value the home does not hold.
    Behind(Landed),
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
    /// The home's history, fetched for a parent the cache lacks, was not
    /// read: retried.
    Remote(RemoteFailure),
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
        let listed = self.listed().map_err(CreateRefused::Remote)?;
        if listed.contains_key(self.prefix.line().as_str()) {
            if let Some(landed) = self.adopt()? {
                return Ok(landed);
            }
        } else if listed
            .keys()
            .any(|name| self.prefix.classify(name) != Some(HomeName::Step))
        {
            // A create cut short after a step left only its steps.
            return Err(CreateRefused::Unmarked);
        }
        let line = LineCommit::create(self.volume.id, tips.clone());
        let value = self.write(&line).map_err(|e| match e {
            LeaseError::Remote(failure) => CreateRefused::Remote(failure),
            LeaseError::Local(failure) => CreateRefused::Local(failure),
            LeaseError::OtherVolume { found } => CreateRefused::OtherVolume { found },
        })?;
        let mut updates: Vec<RefUpdate> = tip_refs(&self.prefix, tips)
            .into_iter()
            .map(|tip| RefUpdate::create(tip.name, tip.commit))
            .collect();
        updates.push(RefUpdate::line(&self.prefix, &value, None));
        let (label, message) = match self.remote.push(&updates, true) {
            Ok(Pushed::Landed) => return Ok(landed(value, line)),
            Ok(Pushed::NotLanded { label, message })
            | Err(RemoteFailure::NotSent { label, message }) => (label, message),
            Err(failure) => return Err(CreateRefused::Remote(failure)),
        };
        if label == AlarmLabel::NoAtomic {
            return Err(CreateRefused::NoAtomic);
        }
        // Another create of this volume may have landed first.
        if let Some(landed) = self.adopt()? {
            return Ok(landed);
        }
        Err(CreateRefused::Remote(RemoteFailure::NotSent {
            label,
            message,
        }))
    }

    /// The home's line, when it names this volume: a retried create's.
    fn adopt(&mut self) -> Result<Option<Landed>, CreateRefused> {
        match self.read() {
            Ok(seen) => Ok(seen.map(|seen| landed(seen.value, seen.line))),
            Err(LeaseError::OtherVolume { found }) => Err(CreateRefused::OtherVolume { found }),
            Err(LeaseError::Remote(failure)) => Err(CreateRefused::Remote(failure)),
            Err(LeaseError::Local(failure)) => Err(CreateRefused::Local(failure)),
        }
    }

    /// `line` listed and read at depth 1; none when the prefix has no line.
    ///
    /// # Errors
    ///
    /// [`LeaseError`]: no result, or another volume's line.
    pub fn read(&mut self) -> Result<Option<LineSeen>, LeaseError> {
        // The line may move between the listing and the fetch: the value
        // listed is then not the one fetched, and the read is made again.
        let mut last = None;
        for _ in 0..3 {
            let Some(at) = self.line_now()? else {
                return Ok(None);
            };
            self.remote
                .fetch(&[self.prefix.line()], Depth::One)
                .map_err(LeaseError::Remote)?;
            match self.remote.read_line(at) {
                Ok((value, line)) => {
                    if line.volume() != self.volume.id {
                        return Err(LeaseError::OtherVolume {
                            found: line.volume(),
                        });
                    }
                    return Ok(Some(LineSeen { value, line }));
                }
                Err(e) => last = Some(e),
            }
        }
        Err(LeaseError::Local(last.map_or_else(
            || local("the line could not be read"),
            read_failure,
        )))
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
        if seen.line.volume() != self.volume.id {
            return Err(TakeRefused::OtherVolume {
                found: seen.line.volume(),
            });
        }
        let held_by = match seen.line.state() {
            LineState::Held => seen.line.hold().cloned(),
            LineState::Released => None,
        };
        match (grant.kind(), &held_by) {
            (GrantKind::Attached { pod }, _) if *pod != self.hold => {
                return Err(TakeRefused::OtherPod {
                    granted: pod.clone(),
                });
            }
            (GrantKind::Operator { from }, Some(holder)) if from != holder => {
                return Err(TakeRefused::NotGranted {
                    held_by: holder.clone(),
                });
            }
            _ => {}
        }
        let line = LineCommit::take(
            self.volume.id,
            self.hold.clone(),
            seen.value,
            held_by,
            seen.line.tips().clone(),
        );
        let value = self.write(&line).map_err(|e| match e {
            LeaseError::Remote(failure) => TakeRefused::Remote(failure),
            LeaseError::Local(failure) => TakeRefused::Local(failure),
            LeaseError::OtherVolume { found } => TakeRefused::OtherVolume { found },
        })?;
        Ok(PendingLine { line, value })
    }

    /// This hold's stage after `from`, naming `tips`, written in the kept
    /// repository.
    ///
    /// # Errors
    ///
    /// [`LeaseError`]: the home's history a tip needs was not fetched, or
    /// the line could not be written.
    pub fn prepare_stage(
        &mut self,
        from: &Landed,
        tips: &Carried,
    ) -> Result<PendingLine, LeaseError> {
        let line = LineCommit::stage(self.volume.id, self.hold.clone(), from.value, tips.clone());
        let value = self.write(&line)?;
        Ok(PendingLine { line, value })
    }

    /// This hold's release after `from`, naming `tips`, written in the kept
    /// repository.
    ///
    /// # Errors
    ///
    /// [`LeaseError`]: the home's history a tip needs was not fetched, or
    /// the line could not be written.
    pub fn prepare_release(
        &mut self,
        from: &Landed,
        tips: &Carried,
    ) -> Result<PendingLine, LeaseError> {
        let line = LineCommit::release(self.volume.id, self.hold.clone(), from.value, tips.clone());
        let value = self.write(&line)?;
        Ok(PendingLine { line, value })
    }

    /// One send of `pending`: the prefix listed afresh; `line` leased at the
    /// pending's previous value; each changed tip sent plain, or, where
    /// another writer moved it, kept and this value saved under `diverged/`;
    /// a take from a held line that was not a take also creates
    /// `fenced/<that hold>/line`. One atomic push.
    pub fn send(&mut self, pending: &Recorded<PendingLine>) -> WriteResult {
        match self.attempt(pending.get()) {
            Ok(result) => result,
            Err((label, message)) => WriteResult::JudgeNext { label, message },
        }
    }

    /// [`HomeLease::send`], its failures as a label and a message.
    fn attempt(&mut self, pending: &PendingLine) -> Result<WriteResult, (AlarmLabel, String)> {
        let listed = self.listed().map_err(failure)?;
        let previous = pending.line.previous().copied();
        let before = match previous {
            Some(value) => Some(
                self.remote
                    .read_line(value.commit())
                    .map_err(|e| (AlarmLabel::Local, read_failure(e).message))?
                    .1,
            ),
            None => None,
        };
        let mut updates = Vec::new();
        let mut diverged = Vec::new();
        for tip in tip_refs(&self.prefix, pending.line.tips()) {
            let was = before.as_ref().and_then(|b| value_of(b.tips(), &tip));
            let home = listed.get(tip.name.as_str()).copied();
            if home == Some(tip.commit) {
                continue;
            }
            // Behind this value: the line's own, or, on a home that lost
            // writes, an older one.
            let behind = match home {
                Some(found) => was == Some(found) || self.precedes(found, tip.commit)?,
                None => true,
            };
            if was == Some(tip.commit) && !behind {
                // Not this write's, and another writer moved it.
                continue;
            }
            match tip.kind {
                // Created once, named by its commit: there or not.
                TipKind::Collision(_) => {
                    if home.is_none() {
                        updates.push(RefUpdate::create(tip.name, tip.commit));
                    }
                }
                TipKind::Carried(of) => match home {
                    Some(found) if !behind => {
                        let saved = self.save_beside(&listed, of, found, tip.commit)?;
                        if listed.get(saved.as_str()) != Some(&tip.commit) {
                            updates.push(RefUpdate::forward(saved.clone(), tip.commit));
                        }
                        diverged.push(Divergence {
                            at: tip.name,
                            found,
                            saved_as: Some(saved),
                        });
                    }
                    _ => updates.push(RefUpdate::forward(tip.name, tip.commit)),
                },
            }
        }
        if let (LineKind::Take, Some(from), Some(before), Some(previous)) =
            (pending.line.kind(), pending.line.from(), &before, previous)
            && before.kind() != LineKind::Take
        {
            let name = self.prefix.fenced_line(from);
            if !listed.contains_key(name.as_str()) {
                updates.push(RefUpdate::create(name, previous.commit()));
            }
        }
        updates.push(RefUpdate::line(
            &self.prefix,
            &pending.value,
            previous.as_ref(),
        ));
        match self.remote.push(&updates, true) {
            Ok(Pushed::Landed) => Ok(WriteResult::Landed {
                line: landed(pending.value, pending.line.clone()),
                diverged,
            }),
            Ok(Pushed::NotLanded { label, message }) => Err((label, message)),
            Err(e) => Err(failure(e)),
        }
    }

    /// Where `tip` is saved beside the ref `of`, which holds `found`:
    /// `diverged/<of>/<found>`, or, where a save this one does not follow is
    /// there already, beside that one.
    fn save_beside(
        &mut self,
        listed: &BTreeMap<String, CommitId>,
        of: CarriedRef,
        mut found: CommitId,
        tip: CommitId,
    ) -> Result<RemoteRef, (AlarmLabel, String)> {
        // Each save names the value beside it, so the walk ends within them.
        for _ in 0..=listed.len() {
            let saved = self.prefix.diverged(of, found);
            match listed.get(saved.as_str()) {
                Some(held) if *held != tip && !self.precedes(*held, tip)? => found = *held,
                _ => return Ok(saved),
            }
        }
        Err((
            AlarmLabel::Local,
            "the home's saves under diverged/ name each other in a ring".to_owned(),
        ))
    }

    /// Whether `of` is an ancestor of `tip`, in what the cache holds: a value
    /// this writer (or the one before it) sent.
    fn precedes(&mut self, of: CommitId, tip: CommitId) -> Result<bool, (AlarmLabel, String)> {
        self.remote
            .reaches(tip, of)
            .map_err(|e| (AlarmLabel::Local, e.message))
    }

    /// `line` read after a send of `pending` that did not report landed:
    /// the pending value, landed; its previous value, not landed; another
    /// value of this hold, behind; anything else, overtaken.
    ///
    /// # Errors
    ///
    /// [`LeaseError`].
    pub fn judge(&mut self, pending: &Recorded<PendingLine>) -> Result<Judged, LeaseError> {
        let pending = pending.get();
        let now = self.line_now()?;
        if now == Some(pending.value.commit()) {
            return Ok(Judged::Landed(landed(pending.value, pending.line.clone())));
        }
        if now == pending.line.previous().map(LineValue::commit) {
            return Ok(Judged::NotLanded);
        }
        let seen = self.read()?;
        Ok(self.other(seen))
    }

    /// `line` read with nothing pending: `last`, the value the record says
    /// this hold landed, still there is `Landed`; another value of this hold,
    /// `Behind`; anything else is `Overtaken`. Never `NotLanded`.
    ///
    /// # Errors
    ///
    /// [`LeaseError`].
    pub fn confirm(&mut self, last: &LineValue) -> Result<Judged, LeaseError> {
        match self.read()? {
            Some(seen) if seen.value == *last => Ok(Judged::Landed(landed(seen.value, seen.line))),
            seen => Ok(self.other(seen)),
        }
    }

    /// The home's line, not a value this writer expected: behind when this
    /// hold wrote it (one host holds the cache's lock, and a pod runs on one
    /// node, so nothing else writes as this hold), else overtaken.
    fn other(&self, seen: Option<LineSeen>) -> Judged {
        match seen {
            Some(seen) if seen.line.hold() == Some(&self.hold) => {
                Judged::Behind(landed(seen.value, seen.line))
            }
            seen => Judged::Overtaken {
                by: seen.and_then(|seen| seen.line.hold().cloned()),
            },
        }
    }

    /// Whether the home's `line`, fetched, reaches every one of `tips`: an
    /// overtaken cache that lost nothing settles.
    ///
    /// # Errors
    ///
    /// [`LeaseError`].
    pub fn reaches_all(&mut self, tips: &Carried) -> Result<bool, LeaseError> {
        let Some(seen) = self.read()? else {
            return Ok(false);
        };
        self.remote
            .fetch(&[self.prefix.line()], Depth::Full)
            .map_err(LeaseError::Remote)?;
        for tip in tip_refs(&self.prefix, tips) {
            if !self
                .remote
                .reaches(seen.value.commit(), tip.commit)
                .map_err(LeaseError::Local)?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The full history `at` reaches fetched into the state area, only what
    /// it lacks (G3).
    ///
    /// # Errors
    ///
    /// [`LeaseError`].
    pub fn fetch_history(&mut self, at: &Landed) -> Result<(), LeaseError> {
        self.remote
            .fetch(&[self.prefix.line()], Depth::Full)
            .map_err(LeaseError::Remote)?;
        if self
            .remote
            .reaches(at.value.commit(), at.line.tips().root)
            .map_err(LeaseError::Local)?
        {
            Ok(())
        } else {
            Err(LeaseError::Local(local(&format!(
                "the home's history does not reach line {}",
                at.value
            ))))
        }
    }

    /// Each of `tips` the home's `line` lacks, saved under
    /// `fenced/<hold>/`, create or forward: the refs written.
    ///
    /// # Errors
    ///
    /// [`LeaseError`].
    pub fn save_fenced(&mut self, tips: &Carried) -> Result<Vec<RemoteRef>, LeaseError> {
        let seen = self.read()?;
        if seen.is_some() {
            self.remote
                .fetch(&[self.prefix.line()], Depth::Full)
                .map_err(LeaseError::Remote)?;
        }
        let listed = self.listed().map_err(LeaseError::Remote)?;
        let mut written = Vec::new();
        let mut updates = Vec::new();
        for tip in tip_refs(&self.prefix, tips) {
            if let Some(seen) = &seen
                && self
                    .remote
                    .reaches(seen.value.commit(), tip.commit)
                    .map_err(LeaseError::Local)?
            {
                continue;
            }
            let name = match tip.kind {
                TipKind::Carried(of) => self.prefix.fenced(&self.hold, of),
                TipKind::Collision(tree) => {
                    self.prefix.fenced_collision(&self.hold, tree, tip.commit)
                }
            };
            written.push(name.clone());
            if listed.get(name.as_str()) == Some(&tip.commit) {
                continue;
            }
            updates.push(match tip.kind {
                TipKind::Carried(_) => RefUpdate::forward(name, tip.commit),
                TipKind::Collision(_) => RefUpdate::create(name, tip.commit),
            });
        }
        match self.remote.push(&updates, true) {
            Ok(Pushed::Landed) => Ok(written),
            Ok(Pushed::NotLanded { label, message }) => {
                Err(LeaseError::Remote(RemoteFailure::NotSent {
                    label,
                    message,
                }))
            }
            Err(e) => Err(LeaseError::Remote(e)),
        }
    }

    /// Every `fenced/*` and `diverged/*` ref under the prefix: the alarm's
    /// source until an operator resolves them.
    ///
    /// # Errors
    ///
    /// [`LeaseError`].
    pub fn exceptions(&mut self) -> Result<Vec<RemoteRef>, LeaseError> {
        let listed = self.listed().map_err(LeaseError::Remote)?;
        let (refs, notes) = (self.prefix.refs(), self.prefix.notes());
        Ok(listed
            .keys()
            .filter(|name| {
                let rest = name
                    .strip_prefix(refs.as_str())
                    .or_else(|| name.strip_prefix(notes.as_str()))
                    .unwrap_or_default();
                rest.starts_with("fenced/") || rest.starts_with("diverged/")
            })
            .filter_map(|name| self.prefix.under(name))
            .collect())
    }

    /// `line` written in the kept repository, the one way a line commit is
    /// made: every parent it names held first. A parent the cache lacks (a
    /// tip only the home's history holds, as a take's are until its
    /// lay-out's fetch) is fetched with the line's full history, only what
    /// the cache lacks; a fetch that reaches no result is a remote failure,
    /// retried, never a line commit written over a missing object. With no
    /// line on the home there is nothing to fetch it from: the cache lost a
    /// commit of its own (a create's tips), a local failure.
    ///
    /// # Errors
    ///
    /// [`LeaseError`]: the listing or the fetch reached no result, the home
    /// has no line, the fetched history still lacks a parent, or the commit
    /// could not be written.
    fn write(&mut self, line: &LineCommit) -> Result<LineValue, LeaseError> {
        if self.lacks_a_parent(line)? {
            if self.line_now()?.is_none() {
                return Err(LeaseError::Local(local(
                    "the cache lacks a commit the line names, and the home has no line to fetch \
                     it from",
                )));
            }
            self.remote
                .fetch(&[self.prefix.line()], Depth::Full)
                .map_err(LeaseError::Remote)?;
            if self.lacks_a_parent(line)? {
                return Err(LeaseError::Local(local(
                    "the home's history lacks a commit the line names",
                )));
            }
        }
        self.remote.write_line(line).map_err(LeaseError::Local)
    }

    /// Whether the cache lacks a parent of `line` (a commit is its own
    /// ancestor only where it is held).
    fn lacks_a_parent(&mut self, line: &LineCommit) -> Result<bool, LeaseError> {
        for parent in parents(line) {
            if !self
                .remote
                .reaches(parent, parent)
                .map_err(LeaseError::Local)?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Every ref under the prefix, its refs and its notes refs.
    fn listed(&mut self) -> Result<BTreeMap<String, CommitId>, RemoteFailure> {
        let refs = format!("{}*", self.prefix.refs());
        let notes = format!("{}*", self.prefix.notes());
        self.remote.list(&[refs.as_str(), notes.as_str()])
    }

    /// The commit the home's `line` is at; none when it has none.
    fn line_now(&mut self) -> Result<Option<CommitId>, LeaseError> {
        let line = self.prefix.line();
        let listed = self
            .remote
            .list(&[line.as_str()])
            .map_err(LeaseError::Remote)?;
        Ok(listed.get(line.as_str()).copied())
    }
}

/// A landed value, made only here.
fn landed(value: LineValue, line: LineCommit) -> Landed {
    Landed {
        value,
        line: Box::new(line),
    }
}

/// A call that reached no answer, as a send's label and message.
fn failure(failure: RemoteFailure) -> (AlarmLabel, String) {
    match failure {
        RemoteFailure::NotSent { label, message } | RemoteFailure::Unknown { label, message } => {
            (label, message)
        }
        RemoteFailure::Cancelled => (AlarmLabel::Local, "cancelled by the stop".to_owned()),
    }
}

fn local(message: &str) -> LocalFailure {
    LocalFailure {
        message: message.to_owned(),
    }
}

/// A line commit that could not be read, as a local failure.
fn read_failure(e: LineReadError) -> LocalFailure {
    match e {
        LineReadError::Local(failure) => failure,
        LineReadError::NotALine(not) => local(&format!("{not}")),
    }
}

/// What one tip ref is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TipKind {
    /// A fast-forward ref.
    Carried(CarriedRef),
    /// A collision ref of this tree, created once.
    Collision(TreeId),
}

/// One tip of a line, as a ref under the prefix.
struct TipRef {
    name: RemoteRef,
    commit: CommitId,
    kind: TipKind,
}

/// Every tip of `tips`, each as its ref under `prefix`.
fn tip_refs(prefix: &Prefix, tips: &Carried) -> Vec<TipRef> {
    let carried = |of: CarriedRef, commit: CommitId| TipRef {
        name: prefix.carried(of),
        commit,
        kind: TipKind::Carried(of),
    };
    let mut out = Vec::from([carried(CarriedRef::Root, tips.root)]);
    out.extend(
        tips.rows
            .iter()
            .map(|(row, commit)| carried(CarriedRef::Row(*row), *commit)),
    );
    out.extend(tips.collisions.iter().map(|(tree, loser)| TipRef {
        name: prefix.collision(*tree, *loser),
        commit: *loser,
        kind: TipKind::Collision(*tree),
    }));
    out.extend(tips.verify.map(|v| carried(CarriedRef::Verify, v)));
    out.extend(tips.evidence.map(|e| carried(CarriedRef::Evidence, e)));
    out
}

/// The value `tips` gives `tip`'s ref; none when they lack it.
fn value_of(tips: &Carried, tip: &TipRef) -> Option<CommitId> {
    match tip.kind {
        TipKind::Carried(CarriedRef::Root) => Some(tips.root),
        TipKind::Carried(CarriedRef::Row(row)) => tips
            .rows
            .iter()
            .find(|(r, _)| *r == row)
            .map(|(_, commit)| *commit),
        TipKind::Carried(CarriedRef::Verify) => tips.verify,
        TipKind::Carried(CarriedRef::Evidence) => tips.evidence,
        TipKind::Collision(tree) => tips
            .collisions
            .iter()
            .find(|(t, loser)| *t == tree && *loser == tip.commit)
            .map(|(_, loser)| *loser),
    }
}

#[cfg(test)]
mod tests;
