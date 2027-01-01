//! What the service's calls refuse with (docs/library/service.md): the
//! failures its caller decides on. A busy state area is always
//! [`ServiceError::Volume`] with `VolumeError::Busy`, from every call, as
//! every call opens through the engine's state area.

use agentfs_contracts::name::RemoteName;
use agentfs_contracts::ports::StoreError;
use agentfs_contracts::remote::LocalFailure;
use agentfs_contracts::remote::{AlarmLabel, RemoteFailure};
use agentfs_contracts::trees::TreeError;
use agentfs_contracts::volume::VolumeError;
use agentfs_engine::cache::CacheError;
use agentfs_engine::inbox::InboxError;
use agentfs_engine::operator_settings::SettingsError;
use agentfs_replication::CreateRefused;
use agentfs_transport::program::BindError;
use agentfs_volume::phase::Refused;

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
    /// [`crate::Domains::stage`] was given a files branch whose patterns
    /// the operator settings refuse.
    #[error("a files branch's patterns: {0}")]
    BranchPatterns(String),
    /// [`crate::Domains::follow_branches`] could not start a files branch's thread.
    #[error("starting a files branch's thread: {0}")]
    BranchThread(#[source] std::io::Error),
    /// [`crate::Domains::stage`] could not start the take worker's thread.
    #[error("starting the take worker's thread: {0}")]
    TakeThread(#[source] std::io::Error),
    /// The volume stopped before anything was served.
    #[error("serving the volume: {0}")]
    Serve(#[source] agentfs_engine::tree_actor::Error),
    /// A remote-backed volume's home is no remote the operator settings
    /// mirror (absent, or left out).
    #[error("the home {0} is no remote the volume's settings mirror")]
    NoHome(RemoteName),
    /// [`crate::init_on_home`]: the volume not made on its home (Rule L's
    /// create: no atomic push, another volume's line, refs no volume wrote,
    /// no result reached).
    #[error("making the volume on its home: {}", create_refused(.0))]
    HomeCreate(CreateRefused),
    /// [`crate::HomeHost::open`]: the home not bound through the `git`
    /// program (a login over `http://`, no `git`, the kept repository not
    /// made, ...).
    #[error("binding the home: {0}")]
    HomeProgram(#[from] BindError),
    /// [`crate::HomeHost`]: the cache's directory, lock or phase record not
    /// used (unreadable, another volume's, not written).
    #[error(transparent)]
    CacheDir(#[from] CacheError),
    /// [`crate::HomeHost`]: the phase machine refused an event in the
    /// record's phase, a bug in the host; the record is left as it was.
    #[error("the phase machine refused {:?} in {:?}: a bug in the host", .0.event, .0.phase)]
    PhaseRefused(Box<Refused>),
    /// [`crate::HomeHost::publish`]: a Publish whose pod context names no
    /// pod uid, so no grant can name its hold.
    #[error("a Publish whose pod context names no pod uid")]
    NoPod,
    /// [`crate::HomeHost`]: the cache's own objects failed (a line value not
    /// written or read back): the host ends, and the next one resumes from
    /// the record.
    #[error("the cache's own objects: {0}")]
    HomeLocal(LocalFailure),
}

/// What a refused create says, in the words an operator acts on: a redirect
/// names the fix, and no remote's text is a verdict.
fn create_refused(refused: &CreateRefused) -> String {
    match refused {
        CreateRefused::NoAtomic => {
            "the remote does not advertise atomic pushes, so it cannot be a volume's home".into()
        }
        CreateRefused::OtherVolume { found } => format!(
            "the volume's prefix on the home belongs to another volume (id {}); nothing was \
             adopted",
            found.0.hyphenated()
        ),
        CreateRefused::Unmarked => {
            "the volume's prefix on the home holds refs no tree volume wrote".into()
        }
        CreateRefused::Remote(RemoteFailure::Cancelled) => "the create was cancelled".into(),
        CreateRefused::Remote(
            RemoteFailure::NotSent { label, message } | RemoteFailure::Unknown { label, message },
        ) if *label == AlarmLabel::Redirected => format!(
            "the home redirected to another URL, which is never followed: set the home remote's \
             URL to the one it redirects to: {message}"
        ),
        CreateRefused::Remote(
            RemoteFailure::NotSent { label, message } | RemoteFailure::Unknown { label, message },
        ) => format!("{label:?}: {message}"),
        CreateRefused::Local(failure) => format!("the volume's own objects: {}", failure.message),
    }
}
