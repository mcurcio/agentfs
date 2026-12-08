//! What the service's calls refuse with (docs/library/service.md): the
//! failures its caller decides on. A busy state area is always
//! [`ServiceError::Volume`] with `VolumeError::Busy`, from every call, as
//! every call opens through the engine's state area.

use agentfs_contracts::TreeId;
use agentfs_contracts::name::RemoteName;
use agentfs_contracts::ports::StoreError;
use agentfs_contracts::replication::CreateError;
use agentfs_contracts::trees::{ForkPhase, TreeError};
use agentfs_contracts::volume::{StartBlocked, VolumeError};
use agentfs_engine::inbox::InboxError;
use agentfs_engine::operator_settings::SettingsError;
use agentfs_transport::home::HomeBindError;

#[derive(Debug, thiserror::Error)]
pub enum ServiceError {
    /// Volume's refusal or failure: `Busy` while another holds the state
    /// area, `OtherFormat`, `NotCreated`, ...
    #[error(transparent)]
    Volume(#[from] VolumeError),
    /// [`crate::init`]'s includes not written, or [`crate::Domains::stage`]'s
    /// overlay limit refused.
    #[error(transparent)]
    Settings(#[from] SettingsError),
    #[error("reading the forks' rows: {0}")]
    Forks(StoreError),
    #[error("reading the clients' rows: {0}")]
    Clients(StoreError),
    /// [`crate::Domains::run_patches`]: the patch queue's row not read or
    /// not recorded.
    #[error("the patch queue's row: {0}")]
    Patches(StoreError),
    /// [`crate::Domains::run_patches`]: the inbox not made or not read.
    #[error(transparent)]
    Inbox(#[from] InboxError),
    /// [`crate::end_fork`]'s refusal: `KeyUnknown`, ...
    #[error(transparent)]
    Fork(TreeError),
    /// [`crate::Domains::stage`] could not start a mirror's thread.
    #[error("starting a mirror's thread: {0}")]
    MirrorThread(#[source] std::io::Error),
    /// [`crate::Domains::stage`] could not start the take worker's thread.
    #[error("starting the take worker's thread: {0}")]
    TakeThread(#[source] std::io::Error),
    /// A remote-backed volume's home is no remote the operator settings
    /// mirror (absent, or left out).
    #[error("the home {0} is no remote the volume's settings mirror")]
    NoHome(RemoteName),
    /// The home cannot be bound (an SSH home, no `git` program, ...).
    #[error(transparent)]
    HomeBind(#[from] HomeBindError),
    /// [`crate::init_on_home`]: the volume not made on its home.
    #[error("making the volume on its home: {0}")]
    HomeCreate(#[from] CreateError),
    /// [`crate::Domains::start_from_home`] waits: nothing served or written.
    #[error("the start waits: {0:?}")]
    StartWaits(StartBlocked),
    /// [`crate::Domains::start_from_home`]: a node's cache, or the lay-out
    /// marker beside it, not removed or written.
    #[error("the node's cache of the volume: {0}")]
    Cache(String),
    /// [`crate::Domains::stop_settled`]: the stop ended (history stopped
    /// before its values were read) without the home holding every
    /// recorded change; the node's cache must be kept.
    #[error("the stop ended before the home held every recorded change; keep the cache")]
    HomeNotSettled,
    /// [`crate::Domains::stop_settled`]: forks that are not dropped (each
    /// tree and phase). A fork does not move with its volume, so the stop
    /// does not settle while one lives: the cache must be kept.
    #[error(
        "{} not dropped ({}): a fork does not move with its volume; end it (agentfs fork end) \
         and stop again; keep the cache",
        if .0.len() == 1 { "a fork is" } else { "forks are" },
        .0.iter().map(|(tree, phase)| format!("{tree} {phase:?}")).collect::<Vec<_>>().join(", ")
    )]
    ForksLive(Vec<(TreeId, ForkPhase)>),
}
