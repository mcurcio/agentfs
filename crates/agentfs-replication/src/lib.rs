//! The Replication domain (docs/remotes.md): when a volume's carried refs
//! are due at a remote, what one attempt sends, and how it judges what the
//! remote answers. Pure, over the ports `Remote` and `LineObjects` in
//! `agentfs_contracts::remote`; the transport (`agentfs-transport`)
//! talks to the remote, and the service runs one mirror per remote on its
//! own thread, which only waits and offers. A remote-backed volume's home
//! is written by Rule L (`HomeLease`): every write moves the home's `line`,
//! leased at the value its writer last landed.
#![cfg_attr(not(test), no_std)]

extern crate alloc;

pub mod admit;
pub mod branch;
mod lease;
mod mirror;
mod pace;
pub mod status;

pub use lease::{CreateRefused, HomeLease, Judged, Landed, LeaseError, TakeRefused, WriteResult};
pub use mirror::{Mirror, Offered, Wait, Woke, settles};
pub use pace::{Pace, Why};

use core::time::Duration;

use agentfs_contracts::name::RemoteName;
use agentfs_contracts::remote::{LineObjects, Remote};
use agentfs_contracts::replication::{BuiltPoint, Carried, PushSettled};

/// What the service's driver asks of one remote's mirror: it waits as the
/// mirror says and offers what is built.
pub trait Replica {
    /// What the driver waits for next.
    fn wait(&self) -> Wait;
    /// How long a built event waits before it is offered, the last attempt
    /// having started `since` ago.
    fn rest(&self, since: Option<Duration>) -> Duration;
    /// `carried` offered: one attempt if due.
    fn offer(&mut self, carried: &Carried, woke: Woke) -> Option<Offered>;
    /// The stop's last attempt.
    fn finish(&mut self, carried: &Carried) -> Option<Offered>;
    /// A settling stop's attempt, unless settled through `carried.at`.
    fn settle(&mut self, carried: &Carried) -> Option<Offered>;
    /// Whether a settling stop may end through `through`.
    fn stop_may_end(&self, through: BuiltPoint) -> bool;
    /// The last attempt's result; none before the first.
    fn last(&self) -> Option<&PushSettled>;
    /// The last built point offered.
    fn seen(&self) -> Option<BuiltPoint>;
    /// The remote's name.
    fn remote(&self) -> &RemoteName;
}

macro_rules! replica {
    ($mirror:ident, $($port:path),+) => {
        impl<R: $($port +)+> Replica for $mirror<R> {
            fn wait(&self) -> Wait {
                $mirror::wait(self)
            }
            fn rest(&self, since: Option<Duration>) -> Duration {
                $mirror::rest(self, since)
            }
            fn offer(&mut self, carried: &Carried, woke: Woke) -> Option<Offered> {
                $mirror::offer(self, carried, woke)
            }
            fn finish(&mut self, carried: &Carried) -> Option<Offered> {
                $mirror::finish(self, carried)
            }
            fn settle(&mut self, carried: &Carried) -> Option<Offered> {
                $mirror::settle(self, carried)
            }
            fn stop_may_end(&self, through: BuiltPoint) -> bool {
                $mirror::stop_may_end(self, through)
            }
            fn last(&self) -> Option<&PushSettled> {
                $mirror::last(self)
            }
            fn seen(&self) -> Option<BuiltPoint> {
                $mirror::seen(self)
            }
            fn remote(&self) -> &RemoteName {
                $mirror::remote(self)
            }
        }
    };
}

replica!(Mirror, Remote, LineObjects);
