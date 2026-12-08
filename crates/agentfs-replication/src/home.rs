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
    HolderState, Home, HomeSeen, LinePushed, LineSnapshot, Outcome, Prefix, PushFailureKind,
    PushReport, PushSettled, RefPush, RemoteError, RemoteRef, RetrySchedule, Rule, TipOwner,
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
            book: Book::new(remote_name, retry),
            snapshot,
        }
    }

    /// What the driver waits for next.
    pub fn wait(&self) -> Wait {
        self.book.wait()
    }

    /// `carried` offered: one attempt if due (as a mirror's), else none.
    pub fn offer(&mut self, carried: &Carried, woke: Woke) -> Option<Offered> {
        self.book
            .due(carried, woke)
            .then(|| self.attempt(carried, false))
    }

    /// A stop's last attempt that does not release the line: one attempt
    /// unless the last carried the same values and held them.
    pub fn finish(&mut self, carried: &Carried) -> Option<Offered> {
        self.book
            .finish_due(carried)
            .then(|| self.attempt(carried, false))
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
        self.book.record(carried, judged)
    }

    /// One attempt: the home read; another volume's prefix is `HeldBy`; a
    /// `holder` that is not this hold, held, fences the writer
    /// ([`HomeMirror::fenced`]); else the line pushed leased at its
    /// snapshot ([`HomeMirror::held`]). A lost lease reads the home again,
    /// at most [`LEASE_TRIES`] times.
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
            let snapshot = match self.snapshot.take() {
                Some(snapshot) if snapshot.value == state.line => snapshot,
                _ => self.home.fetch_line()?,
            };
            match self.held(carried, snapshot, release.then_some(&holder))? {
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

    /// This hold's push of the line: each carried value must be on the
    /// snapshot's line (the snapshot's tip, or past it), else `LineMoved`
    /// with nothing sent. Nothing changed and no release: `Held` with
    /// nothing sent. Else one push leased at the snapshot, releasing the
    /// line with `release`'s record. None: a lease was lost (read again).
    fn held(
        &mut self,
        carried: &Carried,
        snapshot: LineSnapshot,
        release: Option<&Holder>,
    ) -> Result<Option<Outcome>, RemoteError> {
        let pushes = self.pushes(carried);
        let mut moved = Vec::new();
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
            self.snapshot = Some(snapshot);
            return Ok(Some(Outcome::LineMoved { refs: moved }));
        }
        let unchanged = pushes
            .iter()
            .all(|push| snapshot.tip(&push.name) == Some(push.new));
        if unchanged && release.is_none() {
            let line = snapshot.value;
            self.snapshot = Some(snapshot);
            return Ok(Some(Outcome::Held {
                line,
                released: false,
                published: None,
            }));
        }
        let record = release.map(|holder| {
            (
                HolderRecord {
                    volume: self.volume.id,
                    pod: self.hold.clone(),
                    state: HolderState::Released,
                    from: Some((self.hold.clone(), HolderState::Held)),
                    node: holder.record.node.clone(),
                },
                holder.value,
            )
        });
        let landed = self.home.push_line(
            &pushes,
            &snapshot,
            record.as_ref().map(|(record, value)| (record, *value)),
        )?;
        match landed {
            LinePushed::Landed(line) => {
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
                    released: release.is_some(),
                    published: None,
                }))
            }
            LinePushed::LeaseLost => Ok(None),
            LinePushed::Refused(message) => Err(failed(PushFailureKind::Refused, &message)),
        }
    }

    /// A fenced writer's attempt: `holder` (none: absent) is not this hold,
    /// held. The line fetched; every carried value it lacks is saved under
    /// `fenced/<hold>/` in one push, each save leased at the value listed;
    /// the line is never touched. A `holder` this hold released, with the
    /// line holding every value, is this stop's own release found again:
    /// `Held`, released, with nothing sent.
    fn fenced(
        &mut self,
        carried: &Carried,
        holder: Option<&Holder>,
    ) -> Result<Outcome, RemoteError> {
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
        let by = holder
            .filter(|holder| holder.record.state == HolderState::Held)
            .map(|holder| holder.record.pod.clone());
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
    /// the line, so someone else's commit there (a merged pull request) never
    /// holds the home back. Found moved, it is left as it is and reported in
    /// `Held`'s `published`.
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
        let published = match self.home.push(&[push])? {
            PushReport::Sent(sent) => {
                if let Some((_, Applied::Refused(message))) = sent.first() {
                    let mut text = String::from(at.as_str());
                    text.push_str(": ");
                    text.push_str(message);
                    return Err(failed(PushFailureKind::Refused, &text));
                }
                None
            }
            PushReport::Stopped(stopped) => stopped.first().map(|(_, found)| Divergence {
                at: at.clone(),
                found: *found,
                saved_as: None,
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

fn failed(kind: PushFailureKind, message: &str) -> RemoteError {
    RemoteError::Failed {
        kind,
        message: String::from(message),
    }
}

#[cfg(test)]
mod tests;
