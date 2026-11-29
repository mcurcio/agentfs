//! One remote's mirror of one volume: when an attempt is due, what it sends
//! (the carried refs under the volume's prefix, and the root as the
//! published branch where one is set), how it judges what the remote holds
//! (another volume's prefix, a moved ref) and what its driver waits for next
//! (docs/remotes.md). The driver, a thread of the service, only waits and
//! offers: every decision is here.
//!
//! Bodies marked unimplemented are filled by M4's slice S1
//! (`.claude/handoff/m4-pages.md`).

use alloc::collections::BTreeMap;
use core::time::Duration;

use agentfs_contracts::name::{PublishedName, RemoteName};
use agentfs_contracts::replication::{
    BuiltPoint, Carried, CommitId, Prefix, PushSettled, Remote, RetrySchedule, TipOwner,
};
use agentfs_contracts::volume::VolumeIdentity;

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
    remote_name: RemoteName,
    published: Option<PublishedName>,
    volume: VolumeIdentity,
    prefix: Prefix,
    retry: RetrySchedule,
    remote: R,
    /// Consecutive attempts that reached no result.
    failures: u32,
    /// The last built point offered, attempted or not.
    seen: Option<BuiltPoint>,
    /// What the last attempt carried.
    attempted: Option<Carried>,
    last: Option<PushSettled>,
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
            remote_name,
            published,
            volume,
            prefix,
            retry,
            remote,
            failures: 0,
            seen: None,
            attempted: None,
            last: None,
            owners: BTreeMap::new(),
        }
    }

    /// What the driver waits for next: [`Wait::Retry`] with
    /// `retry.delay(failures)` after a failed attempt, else a built event
    /// past the last point offered (`BuiltPoint(0)` before the first).
    /// Unimplemented until S1.
    pub fn wait(&self) -> Wait {
        let _ = (self.retry, self.failures, self.seen);
        unimplemented!("M4 S1: Mirror::wait")
    }

    /// `carried` offered: one attempt if due, else none (the point is seen
    /// either way). Due: the first offer; after a failed attempt, only when
    /// `woke` is [`Woke::Retry`]; after a cancelled one, always; else when
    /// the carried root or collision refs differ from the last attempt's
    /// (rows and notes go with the next attempt: git-model §4, "a move of
    /// the root or a recorded collision makes a push due").
    ///
    /// An attempt is at most two pushes and the owner reads between them.
    /// The first sends the root to the prefix's root and, where set, to the
    /// published branch, every row chain and notes ref (`FastForward`) and
    /// every collision ref (`CreateOnly`). `Sent` ends it as `Pushed`.
    /// `Stopped`: the owner of each stopped ref's found commit under the
    /// prefix is read (memoized); another volume's ends it as `HeldBy` (the
    /// root's holder first) with nothing sent. Otherwise a second push sends
    /// the rest, each stopped fast-forward ref of the prefix saved under
    /// [`Prefix::diverged`], the stopped published branch, collision refs and
    /// saves only reported. A second push that is itself `Stopped` (the
    /// remote moved between the two) ends as `Failed` (`NonFastForward`),
    /// retried on the schedule. A call that reaches no result is `Failed`,
    /// its `retry_in` from `retry` and the consecutive failures; any result
    /// resets them. `RemoteError::Cancelled` is `Cancelled`. Unimplemented
    /// until S1.
    pub fn offer(&mut self, carried: &Carried, woke: Woke) -> Option<Offered> {
        let _ = (
            carried,
            woke,
            &self.published,
            &self.volume,
            &self.prefix,
            &mut self.remote,
            &mut self.attempted,
            &mut self.owners,
        );
        unimplemented!("M4 S1: Mirror::offer")
    }

    /// The stop's last attempt at `carried`: one attempt, never retried,
    /// unless the last one carried the same values (every field but `at`)
    /// and ended `Pushed` with nothing diverged or refused, or `HeldBy`.
    /// Unimplemented until S1.
    pub fn finish(&mut self, carried: &Carried) -> Option<Offered> {
        let _ = carried;
        unimplemented!("M4 S1: Mirror::finish")
    }

    /// The last attempt's result; none before the first.
    pub fn last(&self) -> Option<&PushSettled> {
        self.last.as_ref()
    }

    /// The last built point offered; none before the first offer.
    pub fn seen(&self) -> Option<BuiltPoint> {
        self.seen
    }

    /// The remote this mirror publishes to.
    pub fn remote(&self) -> &RemoteName {
        &self.remote_name
    }
}
