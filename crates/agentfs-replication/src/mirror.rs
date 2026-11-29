//! One remote's mirror of one volume: each attempt sends the volume's record
//! under its prefix, and the root as the published branch where one is set;
//! it judges what the remote holds (another volume's prefix, a moved ref) and
//! what the next attempt waits for (docs/remotes.md).
//!
//! Bodies marked unimplemented are filled by M4's slice S1
//! (`.claude/handoff/m4-pages.md`).

use agentfs_contracts::name::{PublishedName, RemoteName};
use agentfs_contracts::replication::{Prefix, PushSettled, Record, Remote, RetrySchedule};
use agentfs_contracts::volume::VolumeIdentity;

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
    last: Option<PushSettled>,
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
            last: None,
        }
    }

    /// One attempt at `record`: at most two pushes and one owner read.
    ///
    /// The first push sends the root to the prefix's root and, where set, to
    /// the published branch, every row chain and notes ref
    /// ([`agentfs_contracts::replication::Rule::FastForward`]) and every
    /// collision ref (`CreateOnly`). `Sent` ends it as `Pushed`. `Stopped`:
    /// when the prefix's root holds a commit of another volume (its owner
    /// read once per commit, then remembered), `HeldBy` and nothing more is
    /// sent; otherwise a second push sends the rest, each stopped ref of the
    /// prefix's fast-forward refs saved under `Prefix::diverged(found)` and
    /// the stopped published branch and create-only refs only reported. A
    /// call that reaches no result is `Failed`, its `retry_in` from `retry`
    /// and the consecutive failures; any result resets them. Unimplemented
    /// until S1.
    pub fn attempt(&mut self, record: &Record) -> PushSettled {
        let _ = (
            record,
            &self.published,
            &self.volume,
            &self.prefix,
            self.retry,
            &mut self.remote,
            &mut self.failures,
        );
        unimplemented!("M4 S1: Mirror::attempt")
    }

    /// The last attempt's result; none before the first.
    pub fn last(&self) -> Option<&PushSettled> {
        self.last.as_ref()
    }

    /// The remote this mirror publishes to.
    pub fn remote(&self) -> &RemoteName {
        &self.remote_name
    }
}
