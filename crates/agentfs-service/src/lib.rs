//! One tree volume, composed: the Volume, Trees and Clients domains wired
//! onto the engine's store as one launcher, the one queue that hands each
//! domain event to its consumers after the call that caused it returns, and
//! the drain at a stop until Volume releases the volume, its take worker
//! (the takes that land each fork in its upstream and sync it), and its mirrors:
//! one thread per remote the operator settings mirror, each driving the
//! Replication domain's `Mirror` over the transport's `GitRemote`. It is the one place
//! a volume is composed: the `agentfs` binary serves its views on it, and a
//! consumer of the library crate `agentfs` reaches it as `agentfs::service`.
//! It mints nothing: its caller's composition root hands it the
//! capabilities. It wires domains to adapters; the domains decide. From M6,
//! integrators' changes: a restore at the root's head, a revert or a patch
//! as a keyed fork made at its base ([`Integrated`]), and the patch queue's
//! run ([`QueueRun`]). A remote-backed volume is made on its home
//! ([`init_on_home`], on the home's lease), and its cache on a node is
//! served by the one [`HomeHost`] holding the cache's lock: laid out on a
//! publish (or reopened, when it was kept at the line its home still
//! holds), its line held, and kept on the node on an unpublish once its
//! home holds every recorded change, until [`evict`] removes it. And the
//! producer-side client of a volume's history, the files bridge's volume
//! side ([`bridge`]): a root and its rows read from a remote, a patch tip
//! and a projection built.
//!
//! See docs/library/service.md.

pub mod bridge;
mod domains;
mod error;
mod events;
mod home;
mod home_host;
mod hooks;
mod integrate;
mod launch;
mod mirrors;
mod patches;
mod recover;
mod shared;
mod takes;

pub use self::domains::{Domains, Unstaged};
pub use self::error::ServiceError;
pub use self::home::{home_spec, init_on_home};
pub use self::home_host::{
    Evicted, HomeEvent, HomeHost, HomeNotify, HomeTurn, HomeVolume, HomeWatch, HomeWoke, HostNow,
    HostWork, PhaseAnswer, StopsRefused, evict,
};
pub use self::hooks::{HookRefusal, inbox_pre_receive, server_pre_receive};
pub use self::integrate::{IntegrateError, Integrated, TakeFailing};
pub use self::launch::{Launcher, end_fork, init};
pub use self::mirrors::{CredentialUnderView, MirrorStatus, credentials_under};
pub use self::patches::{Fetch, QueueRun, fetch_inbox, queue_status};
pub use self::recover::{RecoverError, Restored, revert_key};
pub use self::takes::{TakeEvent, TakeObserver};
