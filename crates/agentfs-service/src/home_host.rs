//! The host of one remote-backed volume's cache on one node
//! (docs/target-architecture/future/remote-backed-rework.md, "The phase of one
//! cache on one node"): the phase record kept through the cache's
//! `PhaseStore`, each event fed to the Volume domain's `phase::step`, and the
//! effects it answers carried out in order: the home's reads and writes by
//! Rule L (`agentfs_replication::HomeLease` over the transport's
//! `GitProgram`, on a worker thread of its own, so the caller's loop never
//! waits on the network), the lay-out, the domains staged on the cache, the
//! followers gated on the landed line, and the cache removed. Three effects
//! are the caller's (`HostWork`): the patch queue's run and the views'
//! open and close. The plugin's Publish and Unpublish are named methods; the
//! engine's notifications and the host's own wakes come through
//! [`HomeHost::on`]. It mints nothing: a take grant is made on each Publish
//! from the `PublishCap` its caller's composition root handed it.
//!
//! Interface only: slice S3a of the remote-backed rework writes its bodies.
#![allow(
    unused_variables,
    clippy::needless_pass_by_value,
    clippy::unused_self,
    reason = "interface only until slice S3a of the remote-backed rework"
)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use agentfs_contracts::caps::PublishCap;
use agentfs_contracts::name::RemoteName;
use agentfs_contracts::phase::{Answer, PhaseRecord};
use agentfs_contracts::pod::PodContext;
use agentfs_contracts::volume::VolumeIdentity;
use agentfs_engine::cache::{CacheDir, CacheLock};
use agentfs_engine::operator_settings::OperatorSettings;

use crate::domains::Domains;
use crate::error::ServiceError;
use crate::launch::Launcher;

/// What one host's cache is: the volume as its claim names it, the remote of
/// its operator settings that is its home, and what a lay-out and a stop of
/// the cache take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeVolume {
    /// The volume's name and id, as its claim carries them: a record or a
    /// home line of another id is refused.
    pub identity: VolumeIdentity,
    /// The remote of the operator settings that is the volume's home; the
    /// settings' other remotes are its followers.
    pub home: RemoteName,
    /// The operator settings files a laid-out cache includes, as `init`'s
    /// `--include` writes them.
    pub includes: Vec<PathBuf>,
    /// The operator's `info/exclude` and `info/attributes` a laid-out cache
    /// installs before it reads each file's form.
    pub exclude: Option<PathBuf>,
    pub attributes: Option<PathBuf>,
    /// How long the followers' last push may take when the cache is
    /// removed; the home's writes have no deadline.
    pub push_grace: Duration,
}

/// What the plugin's Publish or Unpublish gets: the record after the step,
/// and the answer (the host protocol's `Phase` reply).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhaseAnswer {
    pub record: Option<PhaseRecord>,
    pub answer: Answer,
}

/// What one call left for its caller.
#[must_use = "a turn's work is the caller's, and an ended host serves nothing more"]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HomeTurn {
    /// The plugin's answer: for [`HomeHost::publish`] and
    /// [`HomeHost::unpublish`] only, before any effect that talks to the
    /// home has run.
    pub answer: Option<PhaseAnswer>,
    /// What the caller carries out now, in order, each reported back through
    /// [`HomeHost::on`].
    pub work: Vec<HostWork>,
    /// The cache was removed: nothing more is served; the caller ends the
    /// host.
    pub ended: bool,
}

/// An effect the caller carries out, because the views and the patch queue's
/// lines are its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HostWork {
    /// The domains were staged on a cache just laid out: finish what a kill
    /// left of an integrator's change and run the patch queue on
    /// [`HomeHost::domains`], then feed [`HomeEvent::PatchesRun`].
    RunPatches,
    /// Serve the views on [`HomeHost::domains`] (opens are answered from
    /// now), then feed [`HomeEvent::ViewOpened`] before any other call.
    OpenViews,
    /// Close every view and begin the drain (`Domains::unstage`); once every
    /// view has ended, the view host is stopped and Volume has released, feed
    /// [`HomeEvent::ViewClosed`]. Nothing outside the host then holds the
    /// volume.
    CloseViews,
}

/// What the caller feeds [`HomeHost::on`]: the result of its own work, an
/// engine notification it saw, or one of the host's own wakes.
#[derive(Debug)]
pub enum HomeEvent {
    /// [`HostWork::RunPatches`] is done.
    PatchesRun,
    /// [`HostWork::OpenViews`] is done.
    ViewOpened,
    /// [`HostWork::CloseViews`] is done.
    ViewClosed,
    /// A call on [`HomeHost::domains`] may have ended a fork (a `fork_end`,
    /// a settle after a take): a stop held by a live fork is judged again.
    ForkEnded,
    /// The host's own: a worker's result, a new built point, a retry due.
    /// Made only by the host, handed to the caller through the
    /// [`HomeNotify`] given at [`HomeHost::open`].
    Woke(HomeWoke),
}

/// One of the host's own wakes, opaque to its caller.
#[derive(Debug)]
pub struct HomeWoke {
    _private: (),
}

/// How the host hands its own wakes to the caller's loop: called from the
/// host's threads, never on the caller's.
pub type HomeNotify = Arc<dyn Fn(HomeEvent) + Send + Sync>;

/// The one host of a remote-backed volume's cache on this node. Not `Send`:
/// it holds the volume's domains once staged, which live on the caller's
/// thread.
pub struct HomeHost {
    _private: (),
}

impl HomeHost {
    /// The host of `cache`, whose lock the caller took: the home bound
    /// through the `git` program (`volume.home` among `settings`' remotes),
    /// and the record, if any, resumed (`PhaseEvent::Resumed`: a pending
    /// judged, a landed value confirmed, a cache with no take settled; never
    /// a take). `launcher` stages the domains when an effect first needs
    /// them; `publish` mints the grant of each Publish; `notify` carries the
    /// host's own wakes. The turn is the resume's: a removed cache answers
    /// `ended`.
    ///
    /// # Errors
    ///
    /// [`ServiceError::NoHome`], [`ServiceError::HomeProgram`],
    /// [`ServiceError::CacheDir`] (the record unreadable or of another
    /// volume), [`ServiceError::PhaseRefused`].
    pub fn open(
        cache: CacheDir,
        lock: CacheLock,
        volume: HomeVolume,
        settings: OperatorSettings,
        launcher: Launcher,
        publish: PublishCap,
        notify: HomeNotify,
    ) -> Result<(Self, HomeTurn), ServiceError> {
        todo!("slice S3a of the remote-backed rework")
    }

    /// The plugin's Publish for `pod`: a `TakeGrant::attached` minted for its
    /// uid and `PhaseEvent::Published` stepped. The answer is the step's, at
    /// once: a lay-out goes on through the host's wakes.
    ///
    /// # Errors
    ///
    /// [`ServiceError::NoPod`]: `pod` names no uid;
    /// [`ServiceError::CacheDir`]: the record not written;
    /// [`ServiceError::PhaseRefused`].
    pub fn publish(&mut self, pod: PodContext) -> Result<HomeTurn, ServiceError> {
        todo!("slice S3a of the remote-backed rework")
    }

    /// The plugin's Unpublish: `PhaseEvent::Unpublished` stepped, its answer
    /// by the NodeUnpublish table.
    ///
    /// # Errors
    ///
    /// As [`HomeHost::publish`], but for `NoPod`.
    pub fn unpublish(&mut self) -> Result<HomeTurn, ServiceError> {
        todo!("slice S3a of the remote-backed rework")
    }

    /// One event: the caller's work done, an engine notification, or one of
    /// the host's own wakes, stepped and its effects carried out.
    ///
    /// # Errors
    ///
    /// [`ServiceError::CacheDir`]; [`ServiceError::HomeLocal`]: the cache's
    /// own objects failed (the host ends; the next one resumes from the
    /// record); [`ServiceError::PhaseRefused`]; as `Domains::stage` while
    /// staging.
    pub fn on(&mut self, event: HomeEvent) -> Result<HomeTurn, ServiceError> {
        todo!("slice S3a of the remote-backed rework")
    }

    /// The record as last written; none: no cache on this node.
    pub fn record(&self) -> Option<&PhaseRecord> {
        todo!("slice S3a of the remote-backed rework")
    }

    /// The volume's domains, from the first effect that stages them until
    /// the cache is removed; none before and after.
    pub fn domains(&mut self) -> Option<&mut Domains> {
        todo!("slice S3a of the remote-backed rework")
    }

    /// The stop with nothing stepped (end of input, a signal): the worker
    /// cancelled (a push to a path home runs to its end), the domains
    /// abandoned (`Domains::abandon`), the record left as it is for the next
    /// host to resume. Never releases the line.
    ///
    /// # Errors
    ///
    /// As `Domains::abandon`.
    pub fn abandon(self) -> std::io::Result<()> {
        todo!("slice S3a of the remote-backed rework")
    }
}
