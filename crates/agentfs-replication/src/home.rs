//! A remote-backed volume's mirror of its home (docs/remotes.md, "Homes"):
//! the one judge of a home attempt. The home's `holder` says whose the line
//! is; its `line` is the line's snapshot, leased by every push. A writer
//! whose hold is `holder`'s pod, held, pushes its carried refs and a new
//! `line` in one atomic push leased at the snapshot it last landed or
//! fetched; any other writer is fenced, and saves only what the line lacks
//! under `fenced/<its hold>/`. Every outcome is one [`Outcome`]: `Held`,
//! `Fenced`, `LineMoved`, `HeldBy` or `Failed`.

use alloc::string::String;
use alloc::vec::Vec;

use agentfs_contracts::name::{Label, PublishedName, RemoteName};
use agentfs_contracts::replication::{
    Applied, BuiltPoint, Carried, CarriedRef, CommitId, Divergence, Holder, HolderRecord,
    HolderState, Home, HomeSeen, LinePushed, LineSnapshot, Outcome, Prefix, PublishedMiss,
    PushFailureKind, PushReport, PushSettled, RefPush, RemoteError, RemoteRef, RetrySchedule, Rule,
    TipOwner,
};
use agentfs_contracts::volume::VolumeIdentity;

use crate::mirror::{Book, Offered, Wait, Woke};

/// How many times one attempt reads the home again after a lease it sent
/// was lost (another writer moved the line or the holder between its read
/// and its push), before it ends as a failure retried on the schedule.
const LEASE_TRIES: u32 = 3;

/// The mirror of a remote-backed volume's home, over the port `H`, as the
/// hold `hold`.
pub struct HomeMirror<H> {
    volume: VolumeIdentity,
    prefix: Prefix,
    hold: Label,
    home: H,
    /// The branch the root is also published as, after the line.
    published: Option<PublishedName>,
    book: Book,
    /// The line this hold last landed, or fetched: what its next push
    /// leases. None until the first attempt reads it.
    snapshot: Option<LineSnapshot>,
    /// A start's stage, laid out from the snapshot given at `new`, not yet
    /// on the line: a stage that finds another holder saves nothing, since
    /// its cache was never served.
    staging: bool,
    /// The last built point an attempt found the line holding, once this
    /// hold's stage is on it ([`HomeMirror::line_held`]).
    line_held: Option<BuiltPoint>,
}

impl<H: Home> HomeMirror<H> {
    /// The mirror of `volume`'s home `remote_name`, reached through `home`,
    /// as the hold `hold` (the pod uid of the cache's stage), its first push
    /// leased at `snapshot` (a start's lay-out; none: read at the first
    /// attempt), its root also published as `published` once the line
    /// holds it, failing attempts retried on `retry`.
    pub fn new(
        remote_name: RemoteName,
        volume: VolumeIdentity,
        hold: Label,
        retry: RetrySchedule,
        home: H,
        snapshot: Option<LineSnapshot>,
        published: Option<PublishedName>,
    ) -> Self {
        let prefix = Prefix::of(&volume.name);
        Self {
            volume,
            prefix,
            hold,
            home,
            published,
            book: Book::new(remote_name, retry).every_value(),
            staging: snapshot.is_some(),
            snapshot,
            line_held: None,
        }
    }

    /// What the driver waits for next.
    pub fn wait(&self) -> Wait {
        self.book.wait()
    }

    /// `carried` offered: one attempt if due (as a mirror's), else none.
    pub fn offer(&mut self, carried: &Carried, woke: Woke) -> Option<Offered> {
        let due = self.book.due(carried, woke);
        self.attempt_if(due, carried)
    }

    /// A stop's last attempt that does not release the line: one attempt
    /// unless the last carried the same values and held them.
    pub fn finish(&mut self, carried: &Carried) -> Option<Offered> {
        let due = self.book.finish_due(carried);
        self.attempt_if(due, carried)
    }

    /// One attempt at `carried` when `due`. When not, `carried` holds the
    /// values of the last attempt (a home's book is due at any change):
    /// held by it, the line holds them at `carried.at` too.
    fn attempt_if(&mut self, due: bool, carried: &Carried) -> Option<Offered> {
        if due {
            return Some(self.attempt(carried, false));
        }
        let held = matches!(
            self.book.last.as_ref().map(|last| &last.outcome),
            Some(Outcome::Held { .. })
        );
        if held && !self.staging {
            self.line_held = self.line_held.max(Some(carried.at));
        }
        None
    }

    /// A planned stop's attempt at `carried`, once it may end: one attempt
    /// that releases the line with every value, unless the stop is
    /// [`HomeMirror::stop_may_end`] through `carried.at` already.
    pub fn settle(&mut self, carried: &Carried) -> Option<Offered> {
        self.book.seen = Some(carried.at);
        (!self.stop_may_end(carried.at)).then(|| self.attempt(carried, true))
    }

    /// Whether a planned stop may end through `through` (docs/remotes.md,
    /// "Settled"): the last attempt, at or past it, released the line with
    /// every value (settled), or, fenced, saved every value the line lacks
    /// under `fenced/<hold>/` (not settled: [`settles`](crate::settles)
    /// answers false, and the unsettled age keeps counting).
    pub fn stop_may_end(&self, through: BuiltPoint) -> bool {
        self.book.settled_by(through, |outcome| {
            matches!(
                outcome,
                Outcome::Held { released: true, .. } | Outcome::Fenced { .. }
            )
        })
    }

    /// The last attempt's result; none before the first.
    pub fn last(&self) -> Option<&PushSettled> {
        self.book.last.as_ref()
    }

    /// The last built point offered; none before the first offer.
    pub fn seen(&self) -> Option<BuiltPoint> {
        self.book.seen
    }

    /// The last built point whose values this hold's line held: the
    /// latest attempt `Held` at or past it once this start's stage is on
    /// the line, or a later offer of the values that attempt carried (no
    /// attempt due). None before. A stage not yet on the line holds nothing of
    /// its own, even when the line already holds every value it carried (a
    /// lay-out offered before its stage was built): the home has not taken
    /// this start, so its cache is not yet served. What a remote-backed
    /// volume's other mirrors may be sent (docs/remotes.md, "Homes").
    pub fn line_held(&self) -> Option<BuiltPoint> {
        self.line_held
    }

    /// The home's remote name.
    pub fn remote(&self) -> &RemoteName {
        &self.book.remote
    }

    /// The hold this mirror pushes as.
    pub fn hold(&self) -> &Label {
        &self.hold
    }

    /// The line this hold last landed or fetched, if any.
    pub fn snapshot(&self) -> Option<&LineSnapshot> {
        self.snapshot.as_ref()
    }

    fn attempt(&mut self, carried: &Carried, release: bool) -> Offered {
        let judged = self.judge(carried, release);
        if !self.staging && matches!(judged, Ok(Outcome::Held { .. })) {
            self.line_held = self.line_held.max(Some(carried.at));
        }
        self.book.record(carried, judged)
    }

    /// One attempt: the home read; another volume's prefix is `HeldBy`; a
    /// `holder` that is not this hold, held, fences the writer
    /// ([`HomeMirror::fenced`]); else the line pushed leased at its
    /// snapshot and at the `holder` read ([`HomeMirror::held`]). A listed
    /// line past the snapshot is fetched and judged against it: a ref it
    /// moved, or named new, is a moved line, never taken in. A lost lease
    /// reads the home again, at most [`LEASE_TRIES`] times.
    fn judge(&mut self, carried: &Carried, release: bool) -> Result<Outcome, RemoteError> {
        let mut tries = 0;
        loop {
            tries += 1;
            let state = match self.home.read()? {
                HomeSeen::NoPrefix => {
                    return Err(failed(
                        PushFailureKind::NonFastForward,
                        "the home holds no line for the volume",
                    ));
                }
                HomeSeen::Seen(state) => state,
            };
            match state.owner {
                TipOwner::Volume(owner) if owner != self.volume.id => {
                    return Ok(Outcome::HeldBy { holder: owner });
                }
                TipOwner::Volume(_) => {}
                TipOwner::Unmarked => {
                    return Err(failed(
                        PushFailureKind::Refused,
                        "the volume's prefix on the home holds refs no tree volume wrote",
                    ));
                }
            }
            let holder = match state.holder {
                Some(holder) if holder.record.held_by(&self.hold) => holder,
                other => return self.fenced(carried, other.as_ref()),
            };
            let (snapshot, known) = match self.snapshot.take() {
                Some(snapshot) if snapshot.value == state.line => (snapshot, None),
                known => (self.home.fetch_line()?, known),
            };
            match self.held(carried, snapshot, known, &holder, release)? {
                Some(outcome) => return self.publish(carried, outcome),
                None if tries < LEASE_TRIES => {}
                None => {
                    return Err(failed(
                        PushFailureKind::NonFastForward,
                        "the home's line or holder moved during every push; nothing landed",
                    ));
                }
            }
        }
    }

    /// This hold's push of the line at `snapshot`, fetched past `known`
    /// (the line this hold last landed or fetched; none: `snapshot` is
    /// what it knows): each carried value must be on the snapshot's line
    /// (the snapshot's tip, or past it), and no ref this push does not
    /// carry may differ from `known` (another writer's new client or fork
    /// row, which this cache never read), else `LineMoved` with nothing
    /// sent, and `known` is still what this hold knows. Nothing changed and
    /// no release: `Held` with nothing sent. Else one push leased at the
    /// snapshot and at `holder`, releasing the line when `release`. None: a
    /// lease was lost (read again).
    fn held(
        &mut self,
        carried: &Carried,
        snapshot: LineSnapshot,
        known: Option<LineSnapshot>,
        holder: &Holder,
        release: bool,
    ) -> Result<Option<Outcome>, RemoteError> {
        let pushes = self.pushes(carried);
        let mut moved: Vec<RemoteRef> = known
            .as_ref()
            .map(|known| moved_since(known, &snapshot))
            .unwrap_or_default();
        // A ref written past the known line that this push carries is
        // judged below as any carried ref is.
        moved.retain(|name| !pushes.iter().any(|push| push.name == *name));
        for push in &pushes {
            let Some(tip) = snapshot.tip(&push.name) else {
                continue;
            };
            let on_line = match push.rule {
                Rule::CreateOnly => tip == push.new,
                Rule::FastForward => self.home.holds(push.new, tip)?,
            };
            if !on_line {
                moved.push(push.name.clone());
            }
        }
        if !moved.is_empty() {
            self.snapshot = Some(known.unwrap_or(snapshot));
            return Ok(Some(Outcome::LineMoved { refs: moved }));
        }
        let unchanged = pushes
            .iter()
            .all(|push| snapshot.tip(&push.name) == Some(push.new));
        if unchanged && !release {
            let line = snapshot.value;
            self.snapshot = Some(snapshot);
            return Ok(Some(Outcome::Held {
                line,
                released: false,
                published: None,
            }));
        }
        let record = release.then(|| HolderRecord {
            volume: self.volume.id,
            pod: self.hold.clone(),
            state: HolderState::Released,
            from: Some((self.hold.clone(), HolderState::Held)),
            node: holder.record.node.clone(),
        });
        let landed = self
            .home
            .push_line(&pushes, &snapshot, holder.value, record.as_ref())?;
        match landed {
            LinePushed::Landed(line) => {
                self.staging = false;
                let mut carried_now = snapshot.carried;
                for push in pushes {
                    match carried_now.iter_mut().find(|(name, _)| *name == push.name) {
                        Some((_, tip)) => *tip = push.new,
                        None => carried_now.push((push.name, push.new)),
                    }
                }
                self.snapshot = Some(LineSnapshot {
                    value: line,
                    root: carried.root,
                    carried: carried_now,
                    ..snapshot
                });
                Ok(Some(Outcome::Held {
                    line,
                    released: release,
                    published: None,
                }))
            }
            LinePushed::LeaseLost => {
                self.snapshot = Some(known.unwrap_or(snapshot));
                Ok(None)
            }
            LinePushed::Refused(message) => Err(failed(PushFailureKind::Refused, &message)),
        }
    }

    /// A fenced writer's attempt: `holder` (none: absent) is not this hold,
    /// held. The line fetched; every carried value it lacks is saved under
    /// `fenced/<hold>/` in one push, each save leased at the value listed;
    /// the line is never touched. A `holder` this hold released, with the
    /// line holding every value, is this stop's own release found again:
    /// `Held`, released, with nothing sent. A stage not yet on the line
    /// sends nothing: its cache was never served, so it holds no change of
    /// its own.
    fn fenced(
        &mut self,
        carried: &Carried,
        holder: Option<&Holder>,
    ) -> Result<Outcome, RemoteError> {
        let by = holder
            .filter(|holder| holder.record.state == HolderState::Held)
            .map(|holder| holder.record.pod.clone());
        if self.staging {
            return Ok(Outcome::Fenced {
                by,
                saved: Vec::new(),
            });
        }
        let line = self.home.fetch_line()?;
        let mut saves = Vec::new();
        for (of, new) in self.refs_of(carried) {
            let held = match line.tip(&self.prefix.carried(of)) {
                Some(tip) => self.home.holds(tip, new)?,
                None => false,
            };
            if !held {
                saves.push(RefPush {
                    name: self.prefix.fenced(&self.hold, of),
                    new,
                    rule: Rule::FastForward,
                });
            }
        }
        for (tree, loser) in &carried.collisions {
            if line.tip(&self.prefix.collision(*tree, *loser)) != Some(*loser) {
                saves.push(RefPush {
                    name: self.prefix.fenced_collision(&self.hold, *tree, *loser),
                    new: *loser,
                    rule: Rule::CreateOnly,
                });
            }
        }
        let released_here = holder.is_some_and(|holder| {
            holder.record.pod == self.hold && holder.record.state == HolderState::Released
        });
        if saves.is_empty() && released_here {
            return Ok(Outcome::Held {
                line: line.value,
                released: true,
                published: None,
            });
        }
        if saves.is_empty() {
            return Ok(Outcome::Fenced {
                by,
                saved: Vec::new(),
            });
        }
        match self.home.push(&saves)? {
            PushReport::Sent(sent) => {
                if let Some((at, Applied::Refused(message))) = sent
                    .iter()
                    .find(|(_, applied)| matches!(applied, Applied::Refused(_)))
                {
                    let mut text = String::from(at.as_str());
                    text.push_str(": ");
                    text.push_str(message);
                    return Err(failed(PushFailureKind::Refused, &text));
                }
                Ok(Outcome::Fenced {
                    by,
                    saved: saves.into_iter().map(|save| save.name).collect(),
                })
            }
            PushReport::Stopped(stopped) => {
                let mut text = String::from("a save under fenced/ is not this hold's:");
                for (at, _) in &stopped {
                    text.push(' ');
                    text.push_str(at.as_str());
                }
                Err(failed(PushFailureKind::NonFastForward, &text))
            }
        }
    }

    /// The published branch, where one is set, moved to the root after a
    /// `Held` attempt, in a push of its own: the branch is never leased with
    /// the line, so someone else's commit there (a merged pull request), a
    /// refusal (a protected branch) or an unreachable home never holds the
    /// home back. Found moved or refused, it is left as it is and reported
    /// in `Held`'s `published`; unreached, the attempt is still held.
    fn publish(&mut self, carried: &Carried, outcome: Outcome) -> Result<Outcome, RemoteError> {
        let (Some(branch), Outcome::Held { line, released, .. }) = (&self.published, &outcome)
        else {
            return Ok(outcome);
        };
        let (line, released) = (*line, *released);
        let at = RemoteRef::published(branch);
        let push = RefPush {
            name: at.clone(),
            new: carried.root,
            rule: Rule::FastForward,
        };
        let published = match self.home.push(&[push]) {
            Ok(PushReport::Sent(sent)) => {
                sent.into_iter().find_map(|(at, applied)| match applied {
                    Applied::Refused(message) => Some(PublishedMiss::NotPushed {
                        at,
                        kind: PushFailureKind::Refused,
                        message,
                    }),
                    _ => None,
                })
            }
            Ok(PushReport::Stopped(stopped)) => stopped.first().map(|(_, found)| {
                PublishedMiss::Diverged(Divergence {
                    at: at.clone(),
                    found: *found,
                    saved_as: None,
                })
            }),
            Err(RemoteError::Cancelled) => return Err(RemoteError::Cancelled),
            Err(RemoteError::Failed { kind, message }) => Some(PublishedMiss::NotPushed {
                at: at.clone(),
                kind,
                message,
            }),
        };
        Ok(Outcome::Held {
            line,
            released,
            published,
        })
    }

    /// Every carried ref `carried` holds, root first.
    fn refs_of(&self, carried: &Carried) -> Vec<(CarriedRef, CommitId)> {
        crate::mirror::carried_refs(carried)
    }

    /// The attempt's pushes: every carried ref (`FastForward`) and every
    /// collision ref (`CreateOnly`), at their names under the prefix. The
    /// published branch is never a home's.
    fn pushes(&self, carried: &Carried) -> Vec<RefPush> {
        let mut pushes: Vec<RefPush> = self
            .refs_of(carried)
            .into_iter()
            .map(|(of, new)| RefPush {
                name: self.prefix.carried(of),
                new,
                rule: Rule::FastForward,
            })
            .collect();
        pushes.extend(carried.collisions.iter().map(|(tree, loser)| RefPush {
            name: self.prefix.collision(*tree, *loser),
            new: *loser,
            rule: Rule::CreateOnly,
        }));
        pushes
    }
}

/// The refs `fetched` names at a value `known` does not, or names and
/// `known` does not: what another writer put on the line after this hold
/// last knew it.
fn moved_since(known: &LineSnapshot, fetched: &LineSnapshot) -> Vec<RemoteRef> {
    fetched
        .carried
        .iter()
        .filter(|(name, tip)| known.tip(name) != Some(*tip))
        .map(|(name, _)| name.clone())
        .collect()
}

fn failed(kind: PushFailureKind, message: &str) -> RemoteError {
    RemoteError::Failed {
        kind,
        message: String::from(message),
    }
}

#[cfg(test)]
mod tests;
