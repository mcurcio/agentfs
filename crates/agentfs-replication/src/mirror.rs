//! One remote's mirror of one volume: when an attempt is due, what it sends
//! (the carried refs under the volume's prefix, and the root as the
//! published branch where one is set), how it judges what the remote holds
//! (another volume's prefix, a moved ref) and what its driver waits for next
//! (docs/remotes.md). The driver, a thread of the service, only waits and
//! offers: every decision is here. The remote is reached through the ports
//! of `agentfs_contracts::remote`: what it holds is read by listing it, never
//! from a push's text.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use core::time::Duration;

use agentfs_contracts::name::{PublishedName, RemoteName};
use agentfs_contracts::remote::{
    AlarmLabel, Depth, LineObjects, LocalFailure, Pushed, RefUpdate, Remote, RemoteFailure,
};
use agentfs_contracts::replication::{
    BuiltPoint, Carried, CarriedRef, CommitId, Divergence, Outcome, Prefix, PushSettled, RemoteRef,
    RetrySchedule, RowRef, TipOwner,
};
use agentfs_contracts::volume::{VolumeId, VolumeIdentity};

use crate::pace::{Pace, Why};

/// What a mirror's driver waits for before its next offer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wait {
    /// A built event past `after`, then the mirror's [`Mirror::rest`], after
    /// which what is built by then is read.
    Built { after: BuiltPoint },
    /// The pace's wait after a failed attempt. Built events that
    /// come meanwhile are read after it, not before.
    Retry { at_most: Duration },
}

/// Why the driver offers: a built event came, or a [`Wait::Retry`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Woke {
    Built,
    Retry,
}

/// One attempt's result, and whether it differs from the last attempt's in
/// what an operator sees: another outcome kind, divergence, refusal or
/// holder. A grown `retry_in` or an advanced root is not a change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offered {
    pub settled: PushSettled,
    pub changed: bool,
}

/// Why an attempt reached no result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Failure {
    /// The stop cancelled a call before it started.
    Cancelled,
    /// No result was read: the alarm's label and what was said.
    Failed { label: AlarmLabel, message: String },
}

impl From<RemoteFailure> for Failure {
    fn from(failure: RemoteFailure) -> Self {
        match failure {
            RemoteFailure::Cancelled => Self::Cancelled,
            RemoteFailure::NotSent { label, message }
            | RemoteFailure::Unknown { label, message } => Self::Failed { label, message },
        }
    }
}

impl From<LocalFailure> for Failure {
    fn from(failure: LocalFailure) -> Self {
        Self::Failed {
            label: AlarmLabel::Local,
            message: failure.message,
        }
    }
}

/// What a carried ref is to an attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A fast-forward ref of the prefix.
    Carried(CarriedRef),
    /// The published branch: outside the prefix, never an owner read.
    Published,
    /// A collision ref: created once.
    Collision,
}

/// One ref an attempt wants the remote to hold.
struct Wanted {
    name: RemoteRef,
    to: CommitId,
    kind: Kind,
}

/// One remote's mirror of one volume, over the ports `R`.
pub struct Mirror<R> {
    published: Option<PublishedName>,
    volume: VolumeIdentity,
    prefix: Prefix,
    remote: R,
    book: Book,
    /// Each foreign commit's owner, read once: a commit's trailer never
    /// changes, so the memo never goes stale.
    owners: BTreeMap<CommitId, TipOwner>,
}

impl<R: Remote + LineObjects> Mirror<R> {
    /// A mirror of `volume` on `remote_name`, reached through `remote`, its
    /// root also published as `published` there, its attempts spaced at
    /// `pace` and failing ones retried on `retry`, never sooner than `pace`
    /// lets them.
    pub fn new(
        remote_name: RemoteName,
        published: Option<PublishedName>,
        volume: VolumeIdentity,
        pace: Pace,
        retry: RetrySchedule,
        remote: R,
    ) -> Self {
        let prefix = Prefix::of(&volume.name);
        Self {
            published,
            volume,
            prefix,
            remote,
            book: Book::new(remote_name.clone(), pace, retry),
            owners: BTreeMap::new(),
        }
    }

    /// What the driver waits for next ([`Book::wait`]).
    pub fn wait(&self) -> Wait {
        self.book.wait()
    }

    /// How long a built event waits before it is offered, so that attempts
    /// start at least the remote's interval apart: the last one started
    /// `since` ago, none before the first.
    pub fn rest(&self, since: Option<Duration>) -> Duration {
        self.book.pace.rest(since, Why::Changes)
    }

    /// `carried` offered: one attempt if due, else none (the point is seen
    /// either way). Due: the first offer; after a failed attempt, only when
    /// `woke` is [`Woke::Retry`]; after a cancelled one, always; else when
    /// the carried root, collision refs or volume row differ from the last
    /// attempt's (other rows and notes go with the next attempt: git-model
    /// §4, "a move of the root or a recorded collision makes a push due").
    /// The volume row moves only at a stage, a drain and a release, so a
    /// stage reaches every remote at once (docs/remotes.md, "When a push is
    /// due").
    ///
    /// An attempt lists the prefix and the published branch, then judges
    /// each carried ref (the root, also sent to the published branch where
    /// one is set, every row chain and notes ref, every collision ref): an
    /// absent ref is created (a collision ref) or forwarded; an equal one
    /// is left; a value its history reaches (`LineObjects::reaches`) is
    /// forwarded. Any other found commit under the prefix is read for its
    /// owner (memoized; fetched at depth 1 when the kept repository and
    /// the state area lack it): another volume's ends the attempt as
    /// `HeldBy` (the root's holder first) with nothing sent; else each such
    /// fast-forward ref is saved under [`Prefix::diverged`] (created or
    /// forwarded), the published branch and collision refs only reported.
    /// A save that itself diverged is only reported, its `saved_as` none.
    /// The rest go in one push, not atomic, and each ref's result is read
    /// by listing again, never from the push's text: a ref that holds its
    /// value landed; one another writer moved meanwhile ends the attempt as
    /// `Failed` (`NonFastForward`), retried on the schedule; any other is
    /// refused, with what the push said. A call that reaches no result is
    /// `Failed`, its `retry_in` from `retry` and the pace, and the consecutive failures;
    /// any result resets them. A cancel by the stop is `Cancelled`.
    pub fn offer(&mut self, carried: &Carried, woke: Woke) -> Option<Offered> {
        self.book.due(carried, woke).then(|| self.attempt(carried))
    }

    /// The stop's last attempt at `carried`: one attempt, never retried,
    /// unless the last one carried the same values (every field but `at`)
    /// and ended `Pushed` with nothing diverged or refused, or `HeldBy`.
    pub fn finish(&mut self, carried: &Carried) -> Option<Offered> {
        self.book.finish_due(carried).then(|| self.attempt(carried))
    }

    /// A settling stop's attempt at `carried`: one attempt unless the
    /// remote is [`Mirror::stop_may_end`] through `carried.at`. Unlike
    /// [`Mirror::finish`], a last `HeldBy` is attempted again: it does not
    /// settle.
    pub fn settle(&mut self, carried: &Carried) -> Option<Offered> {
        self.book.seen = Some(carried.at);
        (!self.stop_may_end(carried.at)).then(|| self.attempt(carried))
    }

    /// One attempt at `carried`, recorded as the last.
    fn attempt(&mut self, carried: &Carried) -> Offered {
        let judged = self.judge(carried);
        self.book.record(carried, judged)
    }

    /// The attempt: the listing, the owner reads, one push and the
    /// listing that judges it.
    fn judge(&mut self, carried: &Carried) -> Result<Outcome, Failure> {
        let wanted = self.wanted(carried);
        let patterns = self.patterns();
        let patterns: Vec<&str> = patterns.iter().map(String::as_str).collect();
        let listed = self.remote.list(&patterns)?;
        let mut updates = Vec::new();
        let mut strays = Vec::new();
        for want in &wanted {
            match listed.get(want.name.as_str()) {
                None if want.kind == Kind::Collision => {
                    updates.push(RefUpdate::create(want.name.clone(), want.to));
                }
                None => updates.push(RefUpdate::forward(want.name.clone(), want.to)),
                Some(found) if *found == want.to => {}
                Some(found)
                    if want.kind != Kind::Collision && self.remote.reaches(want.to, *found)? =>
                {
                    updates.push(RefUpdate::forward(want.name.clone(), want.to));
                }
                Some(found) => strays.push((want, *found)),
            }
        }
        if let Some(holder) = self.holder(&strays)? {
            return Ok(Outcome::HeldBy { holder });
        }
        let mut diverged = Vec::new();
        for (want, found) in strays {
            let saved_as = match want.kind {
                Kind::Carried(of) => {
                    let save = self.prefix.diverged(of, found);
                    match listed.get(save.as_str()) {
                        None => {
                            updates.push(RefUpdate::forward(save.clone(), want.to));
                            Some(save)
                        }
                        Some(held) if *held == want.to => Some(save),
                        Some(held) if self.remote.reaches(want.to, *held)? => {
                            updates.push(RefUpdate::forward(save.clone(), want.to));
                            Some(save)
                        }
                        // A save that itself diverged: left as it is.
                        Some(_) => None,
                    }
                }
                Kind::Published | Kind::Collision => None,
            };
            diverged.push(Divergence {
                at: want.name.clone(),
                found,
                saved_as,
            });
        }
        let root = self.prefix.carried(CarriedRef::Root);
        if updates.is_empty() {
            return Ok(Outcome::Pushed {
                root_held: listed.get(root.as_str()) == Some(&carried.root),
                diverged,
                refused: Vec::new(),
            });
        }
        let said = match self.remote.push(&updates, false)? {
            Pushed::Landed => None,
            Pushed::NotLanded { message, .. } => Some(message),
        };
        let held = self.remote.list(&patterns)?;
        let mut refused = Vec::new();
        let mut moved = Vec::new();
        for update in &updates {
            let name = update.name().as_str();
            let now = held.get(name);
            if now == Some(&update.to()) {
                continue;
            }
            if now != listed.get(name) {
                moved.push((update.name().clone(), now.copied()));
            } else {
                let message = said
                    .clone()
                    .unwrap_or_else(|| String::from("the remote does not hold it"));
                refused.push((update.name().clone(), message));
            }
        }
        if !moved.is_empty() {
            return Err(Self::moved(&moved));
        }
        Ok(Outcome::Pushed {
            root_held: held.get(root.as_str()) == Some(&carried.root),
            diverged,
            refused,
        })
    }

    /// Every ref the attempt wants the remote to hold, in the order sent:
    /// the root, the published branch, the rows and notes refs, then the
    /// collision refs.
    fn wanted(&self, carried: &Carried) -> Vec<Wanted> {
        let mut wanted: Vec<Wanted> = carried_refs(carried)
            .into_iter()
            .map(|(of, to)| Wanted {
                name: self.prefix.carried(of),
                to,
                kind: Kind::Carried(of),
            })
            .collect();
        if let Some(name) = &self.published {
            wanted.insert(
                1,
                Wanted {
                    name: RemoteRef::published(name),
                    to: carried.root,
                    kind: Kind::Published,
                },
            );
        }
        wanted.extend(carried.collisions.iter().map(|(tree, loser)| Wanted {
            name: self.prefix.collision(*tree, *loser),
            to: *loser,
            kind: Kind::Collision,
        }));
        wanted
    }

    /// What an attempt lists: the prefix's refs and notes refs, and the
    /// published branch.
    fn patterns(&self) -> Vec<String> {
        let mut patterns = alloc::vec![
            alloc::format!("{}*", self.prefix.refs()),
            alloc::format!("{}*", self.prefix.notes()),
        ];
        if let Some(name) = &self.published {
            patterns.push(String::from(RemoteRef::published(name).as_str()));
        }
        patterns
    }

    /// The failure of an attempt whose refs another writer `moved` during
    /// it (none: deleted).
    fn moved(moved: &[(RemoteRef, Option<CommitId>)]) -> Failure {
        Failure::Failed {
            label: AlarmLabel::NonFastForward,
            message: moved.iter().fold(
                String::from("moved on the remote during the attempt:"),
                |mut text, (at, found)| {
                    text.push(' ');
                    text.push_str(at.as_str());
                    text.push('=');
                    match found {
                        Some(found) => text.push_str(&alloc::format!("{found}")),
                        None => text.push_str("absent"),
                    }
                    text
                },
            ),
        }
    }

    /// Another volume whose commit one of the prefix's `strays` holds: the
    /// root's first. Each found commit's owner is read once: from the kept
    /// repository or the state area, else fetched at depth 1 first.
    fn holder(&mut self, strays: &[(&Wanted, CommitId)]) -> Result<Option<VolumeId>, Failure> {
        let under: Vec<&(&Wanted, CommitId)> = strays
            .iter()
            .filter(|(want, found)| {
                want.kind != Kind::Published && !self.owners.contains_key(found)
            })
            .collect();
        let mut unread = Vec::new();
        for (want, found) in &under {
            match self.remote.owner(*found) {
                Ok(owner) => {
                    self.owners.insert(*found, owner);
                }
                Err(_) => unread.push((want.name.clone(), *found)),
            }
        }
        if !unread.is_empty() {
            let refs: Vec<RemoteRef> = unread.iter().map(|(name, _)| name.clone()).collect();
            self.remote.fetch(&refs, Depth::One)?;
            for (name, found) in unread {
                let owner = self.remote.owner(found).map_err(|_| Failure::Failed {
                    label: AlarmLabel::NonFastForward,
                    message: alloc::format!("{} moved again on the remote", name.as_str()),
                })?;
                self.owners.insert(found, owner);
            }
        }
        let root = self.prefix.carried(CarriedRef::Root);
        let mut holders = Vec::new();
        for (want, found) in strays {
            if want.kind == Kind::Published {
                continue;
            }
            if let Some(TipOwner::Volume(holder)) = self.owners.get(found)
                && *holder != self.volume.id
            {
                holders.push((want.name != root, *holder));
            }
        }
        holders.sort_by_key(|(not_root, _)| *not_root);
        Ok(holders.first().map(|(_, holder)| *holder))
    }

    /// Whether a settling stop may end through `through`: the remote is
    /// settled through it, the last attempt having carried a built point at
    /// or past it and [`settles`].
    pub fn stop_may_end(&self, through: BuiltPoint) -> bool {
        self.book.settled_by(through, settles)
    }

    /// The last attempt's result; none before the first.
    pub fn last(&self) -> Option<&PushSettled> {
        self.book.last.as_ref()
    }

    /// The last built point offered; none before the first offer.
    pub fn seen(&self) -> Option<BuiltPoint> {
        self.book.seen
    }

    /// The remote this mirror publishes to.
    pub fn remote(&self) -> &RemoteName {
        &self.book.remote
    }
}

/// What every mirror keeps of its attempts, and the rules they share: when
/// one is due, what the driver waits for, and whether a result changed what
/// an operator sees.
pub(crate) struct Book {
    pub(crate) remote: RemoteName,
    pace: Pace,
    retry: RetrySchedule,
    /// Consecutive attempts that reached no result.
    failures: u32,
    /// The last built point offered, attempted or not.
    pub(crate) seen: Option<BuiltPoint>,
    /// What the last attempt carried.
    attempted: Option<Carried>,
    pub(crate) last: Option<PushSettled>,
}

impl Book {
    pub(crate) fn new(remote: RemoteName, pace: Pace, retry: RetrySchedule) -> Self {
        Self {
            remote,
            pace,
            retry,
            failures: 0,
            seen: None,
            attempted: None,
            last: None,
        }
    }

    /// The wait after `failures` failed attempts in a row.
    fn again(&self, failures: u32) -> Duration {
        self.pace.again(self.retry.delay(failures))
    }

    /// What the driver waits for next: [`Wait::Retry`] with
    /// `again(failures)` after a failed attempt or a moved line, else
    /// a built event past the last point offered (`BuiltPoint(0)` before
    /// the first).
    pub(crate) fn wait(&self) -> Wait {
        match self.last.as_ref().map(|last| &last.outcome) {
            Some(Outcome::Failed { .. }) => Wait::Retry {
                at_most: self.again(self.failures.max(1)),
            },
            _ => Wait::Built {
                after: self.seen.unwrap_or(BuiltPoint(0)),
            },
        }
    }

    /// `carried` seen, and whether an attempt at it is due: the first
    /// offer; after a failed attempt or a moved line, only when `woke` is
    /// [`Woke::Retry`]; after a cancelled one, always; else when the carried
    /// root, collision refs or volume row differ from the last attempt's.
    pub(crate) fn due(&mut self, carried: &Carried, woke: Woke) -> bool {
        self.seen = Some(carried.at);
        match (self.last.as_ref(), self.attempted.as_ref()) {
            (None, _) | (_, None) => true,
            (Some(last), Some(attempted)) => match last.outcome {
                Outcome::Failed { .. } => woke == Woke::Retry,
                Outcome::Cancelled => true,
                Outcome::Pushed { .. } | Outcome::HeldBy { .. } => {
                    attempted.root != carried.root
                        || attempted.collisions != carried.collisions
                        || volume_row(attempted) != volume_row(carried)
                }
            },
        }
    }

    /// `carried` seen at a stop, and whether its last attempt is due: unless
    /// the last one carried the same values (every field but `at`) and
    /// ended clean (pushed with nothing diverged or refused, or held), or
    /// `HeldBy`.
    pub(crate) fn finish_due(&mut self, carried: &Carried) -> bool {
        self.seen = Some(carried.at);
        let same = self.attempted.as_ref().is_some_and(|attempted| {
            Carried {
                at: carried.at,
                ..attempted.clone()
            } == *carried
        });
        let settled = self.last.as_ref().is_some_and(|last| match &last.outcome {
            Outcome::Pushed {
                diverged, refused, ..
            } => diverged.is_empty() && refused.is_empty(),
            Outcome::HeldBy { .. } => true,
            Outcome::Failed { .. } | Outcome::Cancelled => false,
        });
        !(same && settled)
    }

    /// One attempt at `carried` that `judged`, recorded as the last: a call
    /// that reached no result is `Failed`, its `retry_in` from the pace
    /// and the consecutive failures; any result resets them. A cancel is
    /// `Cancelled`.
    pub(crate) fn record(
        &mut self,
        carried: &Carried,
        judged: Result<Outcome, Failure>,
    ) -> Offered {
        let outcome = match judged {
            Ok(outcome) => {
                self.failures = 0;
                outcome
            }
            Err(Failure::Cancelled) => Outcome::Cancelled,
            Err(Failure::Failed { label, message }) => {
                self.failures = self.failures.saturating_add(1);
                Outcome::Failed {
                    label,
                    message,
                    retry_in: self.again(self.failures),
                }
            }
        };
        let changed = match View::of(&outcome) {
            None => false,
            Some(view) => {
                let before = self
                    .last
                    .as_ref()
                    .and_then(|last| View::of(&last.outcome))
                    .unwrap_or(View::Clean);
                view != before
            }
        };
        let settled = PushSettled {
            remote: self.remote.clone(),
            at: carried.at,
            outcome,
        };
        self.attempted = Some(carried.clone());
        self.last = Some(settled.clone());
        Offered { settled, changed }
    }

    /// Whether the last attempt carried a built point at or past `through`
    /// and its outcome is one `settles` accepts.
    pub(crate) fn settled_by(&self, through: BuiltPoint, settles: fn(&Outcome) -> bool) -> bool {
        self.last
            .as_ref()
            .is_some_and(|last| last.at >= through && settles(&last.outcome))
    }
}

/// Every fast-forward ref of a prefix `carried` holds, root first.
pub(crate) fn carried_refs(carried: &Carried) -> Vec<(CarriedRef, CommitId)> {
    let mut refs = alloc::vec![(CarriedRef::Root, carried.root)];
    refs.extend(
        carried
            .rows
            .iter()
            .map(|(row, tip)| (CarriedRef::Row(*row), *tip)),
    );
    refs.extend(carried.verify.map(|tip| (CarriedRef::Verify, tip)));
    refs.extend(carried.evidence.map(|tip| (CarriedRef::Evidence, tip)));
    refs
}

/// `carried`'s volume row tip, if it carries one.
fn volume_row(carried: &Carried) -> Option<CommitId> {
    carried
        .rows
        .iter()
        .find(|(row, _)| *row == RowRef::Volume)
        .map(|(_, tip)| *tip)
}

/// Whether an attempt's outcome leaves the remote holding every carried
/// ref's value (docs/remotes.md, "Settled"). A mirror: pushed, nothing
/// refused, and every divergence saved but the published branch's, which
/// never counts. An unsaved divergence of a carried or collision ref, a
/// holder, a failure or a cancel does not.
pub fn settles(outcome: &Outcome) -> bool {
    match outcome {
        Outcome::Pushed {
            diverged, refused, ..
        } => {
            refused.is_empty()
                && diverged
                    .iter()
                    .all(|d| d.saved_as.is_some() || d.at.is_published())
        }
        Outcome::HeldBy { .. } | Outcome::Failed { .. } | Outcome::Cancelled => false,
    }
}

/// What an operator sees of one outcome: [`Offered::changed`] compares two.
/// A cancel shows nothing.
#[derive(Debug, PartialEq, Eq)]
enum View {
    /// Pushed, nothing diverged or refused.
    Clean,
    Pushed {
        diverged: Vec<Divergence>,
        refused: Vec<(RemoteRef, String)>,
    },
    HeldBy(VolumeId),
    Failed {
        label: AlarmLabel,
        message: String,
    },
}

impl View {
    fn of(outcome: &Outcome) -> Option<Self> {
        Some(match outcome {
            Outcome::Pushed {
                diverged, refused, ..
            } if diverged.is_empty() && refused.is_empty() => Self::Clean,
            Outcome::Pushed {
                diverged, refused, ..
            } => Self::Pushed {
                diverged: diverged.clone(),
                refused: refused.clone(),
            },
            Outcome::HeldBy { holder } => Self::HeldBy(*holder),
            Outcome::Failed { label, message, .. } => Self::Failed {
                label: *label,
                message: message.clone(),
            },
            Outcome::Cancelled => return None,
        })
    }
}

#[cfg(test)]
mod tests;
