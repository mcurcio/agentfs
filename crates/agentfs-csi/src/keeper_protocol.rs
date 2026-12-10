//! The host keeper's protocol (docs/target-architecture/future/csi-hosts-pod.md):
//! what the node plugin's supervisor and the host keeper (`agentfs-csi
//! hosts`, in the hosts pod) say on `<node-state>/run/keeper.sock`. Pure
//! values, no I/O.
//!
//! The wire is one JSON object per line (`'\n'`), as the host protocol's
//! ([`agentfs_contracts::host`]). The keeper writes [`KeeperHello`] first on
//! every connection. The supervisor then writes each [`KeeperRequest`] in an
//! [`Envelope`] with an id of its choosing, unique among its requests in
//! flight; the keeper writes, in any order, each [`KeeperReply`] in an
//! envelope that echoes its id, and a [`HostExited`] for every host that
//! exits while the connection lives ([`FromKeeper`]). An exit while no
//! supervisor is connected is not kept: the next hello does not list the
//! host, and that is how the next supervisor learns of it.
//!
//! The keeper serves one connection at a time and takes the next only once
//! the current one has ended. A keeper of another release is refused by the
//! supervisor on its hello ([`Release`]): the plugin and the hosts are
//! always one release (the owner, 2026-12-09, "Q3. no", in
//! OWNER-GUIDANCE.md).
//!
//! ```text
//! {"release":"5e0c…","hosts":[{"volume":"0123…","generation":7,"control":"/var/lib/agentfs-csi/node/run/hosts/7.sock"}]}
//! {"id":1,"body":{"op":"start","volume":"0123…","name":"apps.data.pvc-1","home":null}}
//! {"reply":{"id":1,"body":{"started":{"volume":"0123…","generation":8,"control":"…/run/hosts/8.sock"}}}}
//! {"exited":{"volume":"0123…","generation":7,"exit":{"signal":9},"recent":["…"]}}
//! ```
//!
//! The interface is frozen by the hosts pod's interface commit; slice S2
//! writes the bodies and the tests that pin each line.
#![allow(
    dead_code,
    unused_variables,
    reason = "the hosts pod's interface commit froze the interface; slice S2 writes the bodies"
)]

use std::io;
use std::path::PathBuf;

pub use agentfs_contracts::host::Envelope;
use serde::{Deserialize, Serialize};

use crate::hosts::{Generation, HostSpec};
use crate::launcher::Exit;

/// One agentfs release: the hex SHA-256 of the running `agentfs-csi`
/// binary. The plugin and the keeper run one image, so one release has one
/// value; a re-tagged image keeps it, and any rebuilt binary changes it. No
/// build step stamps it, so a local build has one too.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Release(pub String);

impl Release {
    /// This process's release: its executable (`/proc/self/exe`) hashed,
    /// once per process.
    ///
    /// # Errors
    ///
    /// The executable unreadable.
    pub fn of_this_binary() -> io::Result<Self> {
        todo!("slice S2")
    }
}

/// The keeper's first line on every connection. Unknown fields are allowed
/// and none is required beyond `release`, so a supervisor reads another
/// release's hello and refuses it by its release, not as a malformed line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeeperHello {
    pub release: Release,
    /// Every host alive now.
    #[serde(default)]
    pub hosts: Vec<RunningHost>,
}

/// A host the keeper runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunningHost {
    /// The volume's handle.
    pub volume: String,
    pub generation: Generation,
    /// Its control socket (`crate::layout::Layout::host_socket`).
    pub control: PathBuf,
}

/// What the supervisor asks the keeper. An unknown op or field is an error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum KeeperRequest {
    /// Start the volume's host, or answer the one running.
    Start(HostSpec),
}

/// The keeper's answer to one request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeeperReply {
    /// The host runs: started now, or found running.
    Started(RunningHost),
    Refused(KeeperRefusal),
}

/// A start the keeper did not make.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeeperRefusal {
    pub kind: KeeperRefusalKind,
    pub message: String,
}

/// Why a start was refused. Exhaustive on purpose: the supervisor maps
/// every kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeeperRefusalKind {
    /// The spec's volume is no valid handle.
    BadHandle,
    /// The control socket not bound, or the process not spawned.
    Spawn,
    /// The keeper is stopping (its pod is being deleted): it starts nothing
    /// more.
    Stopping,
}

/// A host's exit, pushed to the connected supervisor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostExited {
    pub volume: String,
    pub generation: Generation,
    pub exit: Exit,
    /// Its last lines (`crate::launcher::RECENT_LINES`): what the
    /// supervisor tells the CO when a start failed before its hello.
    pub recent: Vec<String>,
}

/// One line the keeper writes after its hello.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FromKeeper {
    Reply(Envelope<KeeperReply>),
    Exited(HostExited),
}
