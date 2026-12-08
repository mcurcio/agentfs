//! One remote's mirror of one volume: when an attempt is due, what it sends
//! (the carried refs under the volume's prefix, and the root as the
//! published branch where one is set), how it judges what the remote holds
//! (another volume's prefix, a moved ref) and what its driver waits for next
//! (docs/remotes.md). The driver, a thread of the service, only waits and
//! offers: every decision is here.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use core::time::Duration;

use agentfs_contracts::name::{Label, PublishedName, RemoteName};
use agentfs_contracts::replication::{
    Applied, BuiltPoint, Carried, CarriedRef, CommitId, Divergence, Outcome, Prefix,
    PushFailureKind, PushReport, PushSettled, RefPush, Remote, RemoteError, RemoteRef,
    RetrySchedule, RowRef, Rule, TipOwner,
};
use agentfs_contracts::volume::{VolumeId, VolumeIdentity};

/// What a mirror's driver waits for before its next offer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wait {
    /// A built event past `after`.
    Built { after: BuiltPoint },
    /// The retry schedule's wait after a failed attempt. Built events that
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

/// One remote's mirror of one volume, over the port `R`.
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

impl<R: Remote> Mirror<R> {
    /// A mirror of `volume` on `remote_name`, reached through `remote`, its
    /// root also published as `published` there, failing attempts retried
    /// on `retry`.
    pub fn new(
        remote_name: RemoteName,
        published: Option<PublishedName>,
        volume: VolumeIdentity,
        retry: RetrySchedule,
        remote: R,
    ) -> Self {
        let prefix = Prefix::of(&volume.name);
        Self {
            published,
            volume,
            prefix,
            remote,
            book: Book::new(remote_name.clone(), retry),
            owners: BTreeMap::new(),
        }
    }

    /// What the driver waits for next ([`Book::wait`]).
    pub fn wait(&self) -> Wait {
        self.book.wait()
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
    /// An attempt is at most three pushes; the owner reads follow the first.
    /// The first sends the root to the prefix's root and, where set, to the
    /// published branch, every row chain and notes ref (`FastForward`) and
    /// every collision ref (`CreateOnly`). `Sent` ends it as `Pushed`.
    /// `Stopped`: the owner of each stopped ref's found commit under the
    /// prefix is read (memoized); another volume's ends it as `HeldBy` (the
    /// root's holder first) with nothing sent. Otherwise a second push sends
    /// the rest, each stopped fast-forward ref of the prefix saved under
    /// [`Prefix::diverged`], the stopped published branch and collision refs
    /// only reported. A save that itself diverged (the second push
    /// stopped on saves alone) is only reported, its `saved_as` none, and a
    /// third push sends the rest. A later push stopped on any other ref (the
    /// remote moved between the pushes) ends as `Failed` (`NonFastForward`),
    /// retried on the schedule. A call that reaches no result is `Failed`,
    /// its `retry_in` from `retry` and the consecutive failures; any result
    /// resets them. `RemoteError::Cancelled` is `Cancelled`.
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

    /// The attempt's pushes and what the remote's answers settle: at most
    /// three pushes, the owner reads after the first.
    fn judge(&mut self, carried: &Carried) -> Result<Outcome, RemoteError> {
        let carried_refs = carried_refs(carried);
        let published = self.published.as_ref().map(RemoteRef::published);
        let mut pushes: Vec<RefPush> = carried_refs
            .iter()
            .map(|(of, new)| RefPush {
                name: self.prefix.carried(*of),
                new: *new,
                rule: Rule::FastForward,
            })
            .collect();
        if let Some(name) = &published {
            pushes.insert(
                1,
                RefPush {
                    name: name.clone(),
                    new: carried.root,
                    rule: Rule::FastForward,
                },
            );
        }
        pushes.extend(carried.collisions.iter().map(|(tree, loser)| RefPush {
            name: self.prefix.collision(*tree, *loser),
            new: *loser,
            rule: Rule::CreateOnly,
        }));
        let stopped = match self.remote.push(&pushes)? {
            PushReport::Sent(sent) => return Ok(self.pushed(&sent, Vec::new())),
            PushReport::Stopped(stopped) => stopped,
        };
        if let Some(holder) = self.holder(&stopped, published.as_ref())? {
            return Ok(Outcome::HeldBy { holder });
        }
        let (mut second, mut diverged) = self.saves(pushes, &carried_refs, &stopped);
        // A save that itself diverged is only reported: its value stays
        // unsent and the rest go in a third push. A stop of any other ref,
        // or of the third push, is a ref that moved between the pushes.
        let moved = match self.remote.push(&second)? {
            PushReport::Sent(sent) => return Ok(self.pushed(&sent, diverged)),
            PushReport::Stopped(moved) => moved,
        };
        let saves_only = moved
            .iter()
            .all(|(at, _)| diverged.iter().any(|d| d.saved_as.as_ref() == Some(at)));
        if !saves_only {
            return Err(Self::moved(&moved));
        }
        for divergence in &mut diverged {
            if moved
                .iter()
                .any(|(at, _)| divergence.saved_as.as_ref() == Some(at))
            {
                divergence.saved_as = None;
            }
        }
        second.retain(|push| !moved.iter().any(|(at, _)| *at == push.name));
        match self.remote.push(&second)? {
            PushReport::Sent(sent) => Ok(self.pushed(&sent, diverged)),
            PushReport::Stopped(moved) => Err(Self::moved(&moved)),
        }
    }

    /// The second push of an attempt whose first stopped: the rest as they
    /// are, each stopped fast-forward ref
    /// of the prefix as its save, the stopped published branch and
    /// collision refs only reported.
    fn saves(
        &self,
        pushes: Vec<RefPush>,
        carried_refs: &[(CarriedRef, CommitId)],
        stopped: &[(RemoteRef, CommitId)],
    ) -> (Vec<RefPush>, Vec<Divergence>) {
        let mut second = Vec::new();
        let mut diverged = Vec::new();
        for push in pushes {
            let Some((_, found)) = stopped.iter().find(|(at, _)| *at == push.name) else {
                second.push(push);
                continue;
            };
            let of = carried_refs
                .iter()
                .map(|(of, _)| *of)
                .find(|of| self.prefix.carried(*of) == push.name);
            let saved_as = of.map(|of| self.prefix.diverged(of, *found));
            if let Some(save) = &saved_as {
                second.push(RefPush {
                    name: save.clone(),
                    new: push.new,
                    rule: Rule::FastForward,
                });
            }
            diverged.push(Divergence {
                at: push.name,
                found: *found,
                saved_as,
            });
        }
        (second, diverged)
    }

    /// The failure of an attempt whose later push found `moved` refs moved
    /// since its first.
    fn moved(moved: &[(RemoteRef, CommitId)]) -> RemoteError {
        RemoteError::Failed {
            kind: PushFailureKind::NonFastForward,
            message: moved.iter().fold(
                String::from("moved on the remote during the attempt:"),
                |mut text, (at, found)| {
                    text.push(' ');
                    text.push_str(at.as_str());
                    text.push('=');
                    text.push_str(&alloc::format!("{found}"));
                    text
                },
            ),
        }
    }

    /// `Pushed` from a sent push's answers: the root held unless the root's
    /// claim failed (`diverged`) or the remote refused it.
    fn pushed(&self, sent: &[(RemoteRef, Applied)], diverged: Vec<Divergence>) -> Outcome {
        let root = self.prefix.carried(CarriedRef::Root);
        let refused: Vec<(RemoteRef, String)> = sent
            .iter()
            .filter_map(|(at, applied)| match applied {
                Applied::Refused(message) => Some((at.clone(), message.clone())),
                _ => None,
            })
            .collect();
        let root_held =
            sent.iter().any(|(at, _)| *at == root) && !refused.iter().any(|(at, _)| *at == root);
        Outcome::Pushed {
            root_held,
            diverged,
            refused,
        }
    }

    /// Another volume whose commit one of the prefix's stopped refs holds:
    /// the root's first. Each found commit's owner is read once.
    fn holder(
        &mut self,
        stopped: &[(RemoteRef, CommitId)],
        published: Option<&RemoteRef>,
    ) -> Result<Option<VolumeId>, RemoteError> {
        let root = self.prefix.carried(CarriedRef::Root);
        let mut holders = Vec::new();
        for (at, found) in stopped {
            if Some(at) == published {
                continue;
            }
            let owner = match self.owners.get(found) {
                Some(owner) => *owner,
                None => {
                    let owner = self.remote.owner_of(at, *found)?;
                    self.owners.insert(*found, owner);
                    owner
                }
            };
            if let TipOwner::Volume(holder) = owner
                && holder != self.volume.id
            {
                holders.push((*at != root, holder));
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
    retry: RetrySchedule,
    /// Consecutive attempts that reached no result.
    failures: u32,
    /// The last built point offered, attempted or not.
    pub(crate) seen: Option<BuiltPoint>,
    /// What the last attempt carried.
    attempted: Option<Carried>,
    pub(crate) last: Option<PushSettled>,
    /// An attempt is due when any carried value changed (a home, whose line
    /// must hold every one), not only the root, the collision refs or the
    /// volume row (a mirror).
    every_value: bool,
}

impl Book {
    pub(crate) fn new(remote: RemoteName, retry: RetrySchedule) -> Self {
        Self {
            remote,
            retry,
            failures: 0,
            seen: None,
            attempted: None,
            last: None,
            every_value: false,
        }
    }

    /// The book of a home: an attempt is due at any carried value's change.
    pub(crate) fn every_value(self) -> Self {
        Self {
            every_value: true,
            ..self
        }
    }

    /// What the driver waits for next: [`Wait::Retry`] with
    /// `retry.delay(failures)` after a failed attempt or a moved line, else
    /// a built event past the last point offered (`BuiltPoint(0)` before
    /// the first).
    pub(crate) fn wait(&self) -> Wait {
        match self.last.as_ref().map(|last| &last.outcome) {
            Some(Outcome::Failed { .. } | Outcome::LineMoved { .. }) => Wait::Retry {
                at_most: self.retry.delay(self.failures.max(1)),
            },
            _ => Wait::Built {
                after: self.seen.unwrap_or(BuiltPoint(0)),
            },
        }
    }

    /// `carried` seen, and whether an attempt at it is due: the first
    /// offer; after a failed attempt or a moved line, only when `woke` is
    /// [`Woke::Retry`]; after a cancelled one, always; else when the carried
    /// root, collision refs or volume row differ from the last attempt's
    /// (for a home's book, any carried value).
    pub(crate) fn due(&mut self, carried: &Carried, woke: Woke) -> bool {
        self.seen = Some(carried.at);
        match (self.last.as_ref(), self.attempted.as_ref()) {
            (None, _) | (_, None) => true,
            (Some(last), Some(attempted)) => match last.outcome {
                Outcome::Failed { .. } | Outcome::LineMoved { .. } => woke == Woke::Retry,
                Outcome::Cancelled => true,
                Outcome::Pushed { .. }
                | Outcome::HeldBy { .. }
                | Outcome::Held { .. }
                | Outcome::Fenced { .. } => {
                    if self.every_value {
                        return Carried {
                            at: carried.at,
                            ..attempted.clone()
                        } != *carried;
                    }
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
            Outcome::HeldBy { .. } | Outcome::Held { .. } => true,
            Outcome::Failed { .. }
            | Outcome::Cancelled
            | Outcome::Fenced { .. }
            | Outcome::LineMoved { .. } => false,
        });
        !(same && settled)
    }

    /// One attempt at `carried` that `judged`, recorded as the last: a call
    /// that reached no result is `Failed`, its `retry_in` from the schedule
    /// and the consecutive failures; any result resets them.
    /// `RemoteError::Cancelled` is `Cancelled`.
    pub(crate) fn record(
        &mut self,
        carried: &Carried,
        judged: Result<Outcome, RemoteError>,
    ) -> Offered {
        let outcome = match judged {
            Ok(outcome) => {
                self.failures = match outcome {
                    // A moved line is retried on the schedule as a failure is.
                    Outcome::LineMoved { .. } => self.failures.saturating_add(1),
                    _ => 0,
                };
                outcome
            }
            Err(RemoteError::Cancelled) => Outcome::Cancelled,
            Err(RemoteError::Failed { kind, message }) => {
                self.failures = self.failures.saturating_add(1);
                Outcome::Failed {
                    kind,
                    message,
                    retry_in: self.retry.delay(self.failures),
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
/// never counts. A home: its line holds them (`Held`). An unsaved
/// divergence of a carried or collision ref, a holder, a fenced writer, a
/// moved line, a failure or a cancel does not.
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
        Outcome::Held { .. } => true,
        Outcome::HeldBy { .. }
        | Outcome::Failed { .. }
        | Outcome::Cancelled
        | Outcome::Fenced { .. }
        | Outcome::LineMoved { .. } => false,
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
        kind: PushFailureKind,
        message: String,
    },
    Fenced {
        by: Option<Label>,
        saved: Vec<RemoteRef>,
    },
    LineMoved(Vec<RemoteRef>),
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
            Outcome::Failed { kind, message, .. } => Self::Failed {
                kind: *kind,
                message: message.clone(),
            },
            // A held line is clean, released or not.
            Outcome::Held { .. } => Self::Clean,
            Outcome::Fenced { by, saved } => Self::Fenced {
                by: by.clone(),
                saved: saved.clone(),
            },
            Outcome::LineMoved { refs } => Self::LineMoved(refs.clone()),
            Outcome::Cancelled => return None,
        })
    }
}

#[cfg(test)]
mod tests;
