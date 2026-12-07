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
use agentfs_contracts::replication::{Created, Home as _, HomeSeen, Prefix, RemoteSpec};
use agentfs_contracts::volume::{
    Cache as _, StartDecision, StartFor, StartStep, VolumeError, VolumeId, VolumeIdentity,
    VolumeSpec,
};
use agentfs_engine::built_refs::BuiltRefs;
use agentfs_engine::operator_settings::{self, OperatorSettings};
use agentfs_engine::state_area::TreeStateArea;
use agentfs_transport::home::HomeRemote;
use agentfs_volume::start::{HomeRead, decide_start};

use crate::domains::{Domains, served};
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
    /// The operator's `info/exclude` and `info/attributes` a laid-out cache
    /// installs before it reads each file's form.
    pub exclude: Option<PathBuf>,
    pub attributes: Option<PathBuf>,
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
/// then the volume made on its `home`, a remote of the settings `includes`
/// give it: its Root commit and rows pushed in one atomic push, every ref
/// expected absent (`Home::create`). A prefix on the home whose root is a
/// volume of the same name is adopted, its id answered and nothing sent: a
/// retried create, on any node. The caller removes `state` after: the home
/// is the create's record, never the node.
///
/// # Errors
///
/// As [`crate::init`]; [`ServiceError::Settings`],
/// [`ServiceError::NoHome`], [`ServiceError::HomeBind`],
/// [`ServiceError::HomeCreate`] (`NoAtomic` among them).
pub fn init_on_home(
    state: &Path,
    spec: VolumeSpec,
    launcher: &Launcher,
    includes: &[PathBuf],
    home: &RemoteName,
) -> Result<Created, ServiceError> {
    let name = spec.name.clone();
    let ensured = crate::init(state, spec, launcher, includes)?;
    let settings = OperatorSettings::read(state)?;
    let home_spec = home_spec(&settings, home)?;
    let mut area = launcher.area(state);
    area.open(&launcher.at)?;
    let recording = served(&area);
    let source = BuiltRefs::new(&recording);
    let carried = source
        .built_all()
        .map_err(|e| ServiceError::Volume(VolumeError::Unreadable(e.to_string())))?;
    let mut remote = HomeRemote::bind(
        Some(&source.store()),
        &state.join("replication"),
        &home_spec,
        Prefix::of(&name),
    )?;
    let created = remote.create(&carried, ensured.id)?;
    drop(recording);
    drop(area);
    Ok(created)
}

impl Domains {
    /// A remote-backed volume's start: the node's cache inspected (opened
    /// and its facts read when there is one), Volume's `decide_start`
    /// asked, the home's tips fetched into `start.fetched` when it asks, and
    /// the decision carried out. `ServeCache`: the cache staged
    /// (`stage_for` the pod; a leaving start stages as the launcher), as
    /// [`Domains::stage`] does. `LayOut`: the state area laid out at the
    /// home's root with `start`'s rule files (`Cache::lay_out`),
    /// `start.includes` written as `init` writes them, then staged for the
    /// pod. The home's mirror pushes with `HomeRemote`; the other remotes
    /// `settings` mirror get a mirror each, as at [`Domains::stage`].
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
        let (minter, cap, at, upkeep, retry) = launcher.into_parts();
        let mut area = TreeStateArea::at(state)
            .with_upkeep(upkeep)
            .with_rules(start.exclude.clone(), start.attributes.clone());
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
        let mut seen = None;
        if step == StartStep::AskHome {
            let scratch = start.fetched.with_extension("scratch");
            let mut home = HomeRemote::bind(None, &scratch, &spec, Prefix::of(&start.name))?;
            let fetched = home.fetch_tips(&start.fetched);
            let _ = std::fs::remove_dir_all(&scratch);
            let read = match &fetched {
                Ok(seen) => HomeRead::Seen(seen),
                Err(e) => {
                    eprintln!("tree HomeUnreachable: {}: {e}", start.home);
                    HomeRead::Unreachable
                }
            };
            step = decide_start(start.id, &start.start_for, cache.as_ref(), read);
            seen = fetched.ok();
        }
        let pod = match &start.start_for {
            StartFor::Pod(pod) => Some(pod.clone()),
            StartFor::Leaving => None,
        };
        let decision = match step {
            StartStep::Decided(decision) => decision,
            // The home is asked once: a second ask is the decision's bug.
            StartStep::AskHome => {
                StartDecision::Wait(agentfs_contracts::volume::StartBlocked::Unreachable)
            }
        };
        let parts = (minter, cap, at.clone(), retry);
        let domains = match decision {
            StartDecision::ServeCache => Self::stage_area(
                state,
                area,
                parts,
                settings,
                Some((&start.home, pod.as_ref())),
            ),
            StartDecision::LayOut { .. } => {
                let Some(HomeSeen::Tips(tips)) = &seen else {
                    return Err(ServiceError::StartWaits(
                        agentfs_contracts::volume::StartBlocked::Lost,
                    ));
                };
                let identity = VolumeIdentity {
                    name: start.name.clone(),
                    id: start.id,
                };
                area.lay_out(&identity, tips, &start.fetched, &at)?;
                if !start.includes.is_empty() {
                    operator_settings::write_includes(state, &start.includes)?;
                }
                eprintln!(
                    "tree CacheLaidOut: {}: at {} of the home {}",
                    start.name, tips.root, start.home
                );
                Self::stage_area(
                    state,
                    area,
                    parts,
                    settings,
                    Some((&start.home, pod.as_ref())),
                )
            }
            StartDecision::Wait(blocked) => Err(ServiceError::StartWaits(blocked)),
            decision => Err(ServiceError::StartNotBuilt(decision)),
        };
        let _ = std::fs::remove_dir_all(&start.fetched);
        domains
    }

    /// The stop's push of a remote-backed volume: the take worker stopped,
    /// every record appended built, then the home's mirror attempts on its
    /// schedule until it settles through the last point built
    /// (`agentfs_replication::settles`), with no deadline: a planned stop
    /// ends only once the home holds every recorded change (the owner's
    /// requirement, 2026-12-07). The other mirrors get their last attempt
    /// within `grace`, as at [`Domains::stop_mirrors`]. Prints `final push:`
    /// lines: the home's `settled` only once it is. Idempotent.
    ///
    /// # Errors
    ///
    /// [`ServiceError::HomeNotSettled`] when the stop ended without the
    /// home settled (history stopped before the stop's values were read):
    /// the caller keeps the cache and stops again.
    pub fn stop_settled(&mut self, grace: Duration) -> Result<Vec<MirrorStatus>, ServiceError> {
        self.takes.stop(true);
        let statuses = self.mirrors.stop(grace, true, true);
        if self.mirrors.home_settled() {
            Ok(statuses)
        } else {
            Err(ServiceError::HomeNotSettled)
        }
    }
}
