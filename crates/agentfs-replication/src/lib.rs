//! The Replication domain (docs/remotes.md): when a volume's carried refs
//! are due at a remote, what one attempt sends, and how it judges what the
//! remote answers. Pure, over the `Remote` port in
//! `agentfs_contracts::replication`; the transport (`agentfs-transport`)
//! talks to the remote, and the service runs one mirror per remote on its
//! own thread, which only waits and offers. A remote-backed volume's home
//! has a mirror of its own (`HomeMirror`), over the `Home` port: the one
//! judge of whose the line is.
#![cfg_attr(not(test), no_std)]

extern crate alloc;

mod home;
mod lease;
mod mirror;

pub use home::HomeMirror;
pub use lease::{CreateRefused, HomeLease, Judged, Landed, LeaseError, TakeRefused, WriteResult};
pub use mirror::{Mirror, Offered, Wait, Woke, settles};

use agentfs_contracts::name::RemoteName;
use agentfs_contracts::replication::{BuiltPoint, Carried, Home, PushSettled, Remote};

/// What the service's driver asks of one remote's mirror, a mirror's or a
/// home's alike: it waits as the mirror says and offers what is built.
pub trait Replica {
    /// What the driver waits for next.
    fn wait(&self) -> Wait;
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
    /// A home's: the last built point its line held as this hold's
    /// ([`HomeMirror::line_held`]); none for a mirror, which has no line.
    fn line_held(&self) -> Option<BuiltPoint>;
    /// The remote's name.
    fn remote(&self) -> &RemoteName;
}

/// A mirror's [`Replica::line_held`]: it has no line.
fn no_line<T>(_: &T) -> Option<BuiltPoint> {
    None
}

macro_rules! replica {
    ($mirror:ident, $port:ident, $line_held:path) => {
        impl<R: $port> Replica for $mirror<R> {
            fn wait(&self) -> Wait {
                $mirror::wait(self)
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
            fn line_held(&self) -> Option<BuiltPoint> {
                $line_held(self)
            }
            fn remote(&self) -> &RemoteName {
                $mirror::remote(self)
            }
        }
    };
}

replica!(Mirror, Remote, no_line);
replica!(HomeMirror, Home, HomeMirror::line_held);
