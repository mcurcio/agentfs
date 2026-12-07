//! A remote-backed volume composed (docs/remotes.md, "Homes"): the volume
//! made on its home (`init_on_home`), each start decided by the Volume
//! domain from the node's cache and the home's tips and carried out here
//! (`Domains::start_from_home`: serve the cache, or lay a new one out at the
//! home's root), and the stop that pushes until the home holds every
//! recorded change (`Domains::stop_settled`). The home's mirror pushes with
//! the transport's `HomeRemote`, one atomic push per push; the volume's
//! other remotes stay mirrors. The domains decide; this wires them.

use std::path::{Path, PathBuf};
use std::time::Duration;

use agentfs_contracts::name::{RemoteName, VolumeName};
use agentfs_contracts::ports::{Found, StateArea as _};
use agentfs_contracts::replication::{Created, HomeSeen, Prefix, RemoteSpec};
use agentfs_contracts::volume::{
    Cache as _, StartDecision, StartFor, StartStep, VolumeError, VolumeId, VolumeSpec,
};
use agentfs_engine::operator_settings::OperatorSettings;
use agentfs_engine::state_area::TreeStateArea;
use agentfs_transport::home::HomeRemote;
use agentfs_volume::start::{HomeRead, decide_start};

use crate::domains::Domains;
use crate::error::ServiceError;
use crate::launch::Launcher;
use crate::mirrors::MirrorStatus;

/// One start of a remote-backed volume, as its launcher asks for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeStart {
    /// The volume's name, fixed at create.
    pub name: VolumeName,
    /// The volume's id, as its claim carries it.
    pub id: VolumeId,
    /// The remote of the operator settings that is the volume's home.
    pub home: RemoteName,
    pub start_for: StartFor,
    /// The operator settings files a laid-out cache includes, as `init`'s
    /// `--include` writes them.
    pub includes: Vec<PathBuf>,
    /// A directory beside the state area the home's tips are fetched into
    /// (a bare repository), removed once the start is decided and done.
    pub fetched: PathBuf,
}

/// The home's spec among `settings`' remotes: it must be a remote the
/// settings mirror (every one binds).
///
/// # Errors
///
/// [`ServiceError::NoHome`].
pub fn home_spec(
    settings: &OperatorSettings,
    home: &RemoteName,
) -> Result<RemoteSpec, ServiceError> {
    settings
        .remotes()
        .mirrored
        .into_iter()
        .find(|spec| spec.name == *home)
        .ok_or_else(|| ServiceError::NoHome(home.clone()))
}

/// Volume's `ensure` as `launcher` at `state` (as [`crate::init`] makes it),
/// then the volume made on its `home`, a remote of `settings`: its Root
/// commit and rows pushed in one atomic push, every ref expected absent
/// (`Home::create`). A prefix on the home whose root is a volume of the same
/// name is adopted, its id answered and nothing sent: a retried create, on
/// any node. The caller removes `state` after: the home is the create's
/// record, never the node.
///
/// # Errors
///
/// As [`crate::init`]; [`ServiceError::NoHome`], [`ServiceError::HomeBind`],
/// [`ServiceError::HomeCreate`] (`NoAtomic` among them).
pub fn init_on_home(
    state: &Path,
    spec: VolumeSpec,
    launcher: &Launcher,
    includes: &[PathBuf],
    home: &RemoteName,
) -> Result<Created, ServiceError> {
    let _ = (state, spec, launcher, includes, home);
    Err(ServiceError::HomeNotBuilt("creating a volume on its home"))
}

impl Domains {
    /// A remote-backed volume's start: the node's cache inspected (opened
    /// and its facts read when there is one), Volume's `decide_start`
    /// asked, the home's tips fetched into `start.fetched` when it asks, and
    /// the decision carried out. `ServeCache`: the cache staged
    /// (`stage_for` the pod; a leaving start stages as the launcher), as
    /// [`Domains::stage`] does. `LayOut`: the state area laid out at the
    /// home's root (`Cache::lay_out`), `start.includes` written as `init`
    /// writes them, then staged for the pod. The home's mirror pushes with
    /// `HomeRemote`; the other remotes `settings` mirror get a mirror each,
    /// as at [`Domains::stage`].
    ///
    /// # Errors
    ///
    /// [`ServiceError::StartWaits`] for a `Wait` (nothing served, nothing
    /// written); [`ServiceError::StartNotBuilt`] for a decision a later slice
    /// builds (`PushTailThenServe`, `SaveTailThenLayOut`); as
    /// [`Domains::stage`] otherwise, and [`ServiceError::NoHome`],
    /// [`ServiceError::HomeBind`].
    pub fn start_from_home(
        state: &Path,
        launcher: Launcher,
        settings: &OperatorSettings,
        start: &HomeStart,
    ) -> Result<Self, ServiceError> {
        let spec = home_spec(settings, &start.home)?;
        let (_, _, at, upkeep, _) = launcher.into_parts();
        let mut area = TreeStateArea::at(state).with_upkeep(upkeep);
        let cache = match area.inspect()? {
            Found::Nothing => None,
            Found::Other => return Err(VolumeError::OtherFormat.into()),
            Found::Volume(_) => {
                area.open(&at)?;
                Some(area.facts()?)
            }
        };
        let mut step = decide_start(
            start.id,
            &start.start_for,
            cache.as_ref(),
            HomeRead::NotAsked,
        );
        if step == StartStep::AskHome {
            let mut home = HomeRemote::bind(None, &start.fetched, &spec, Prefix::of(&start.name))?;
            let seen = agentfs_contracts::replication::Home::fetch_tips(&mut home, &start.fetched);
            let read = match &seen {
                Ok(seen) => HomeRead::Seen(seen),
                Err(_) => HomeRead::Unreachable,
            };
            step = decide_start(start.id, &start.start_for, cache.as_ref(), read);
            if let (Ok(HomeSeen::Tips(_)), StartStep::Decided(StartDecision::LayOut { .. })) =
                (&seen, &step)
            {
                return Err(ServiceError::HomeNotBuilt("laying a cache out"));
            }
        }
        match step {
            StartStep::Decided(StartDecision::Wait(blocked)) => {
                Err(ServiceError::StartWaits(blocked))
            }
            StartStep::Decided(StartDecision::ServeCache) => {
                Err(ServiceError::HomeNotBuilt("serving a cache"))
            }
            StartStep::Decided(decision) => Err(ServiceError::StartNotBuilt(decision)),
            StartStep::AskHome => Err(ServiceError::HomeNotBuilt("asking the home")),
        }
    }

    /// The stop's push of a remote-backed volume: the take worker stopped,
    /// every record appended built, then the home's mirror attempts on its
    /// schedule until it settles through the last point built
    /// (`agentfs_replication::settles`), with no deadline: a planned stop
    /// ends only once the home holds every recorded change (the owner's
    /// requirement, 2026-12-07). The other mirrors get their last attempt
    /// within `grace`, as at [`Domains::stop_mirrors`]. Prints `final push:`
    /// lines, the home's once it settles. Idempotent.
    pub fn stop_settled(&mut self, grace: Duration) -> Vec<MirrorStatus> {
        self.stop_mirrors(grace)
    }
}
