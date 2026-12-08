//! A remote-backed volume composed (docs/remotes.md, "Homes"): the volume
//! made on its home (`init_on_home`), each start decided by the Volume
//! domain from the node's cache and the home's tips and carried out here
//! (`Domains::start_from_home`: serve the cache, push its tail then serve
//! it, save its tail then lay a new one out, or lay one out at the home's
//! root), and the stop that pushes until the home holds every recorded
//! change (`Domains::stop_settled`). The home's mirror pushes with the
//! transport's `HomeRemote`, one atomic push per push; the volume's other
//! remotes stay mirrors. The domains decide; this wires them.
//!
//! A lay-out is bracketed by a marker beside the state area,
//! `<state>.laying-out`, written (durably) before the lay-out begins and
//! removed (durably) once the new cache is staged: a start that finds it
//! knows the cache there was never staged, so it holds nothing of its own,
//! and removes it before it decides.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use agentfs_contracts::TreeId;
use agentfs_contracts::name::{RemoteName, VolumeName};
use agentfs_contracts::ports::{Found, StateArea as _};
use agentfs_contracts::replication::{
    Created, Home as _, HomeSeen, HomeTips, Outcome, Prefix, PushSettled, RemoteError, RemoteSpec,
    RetrySchedule,
};
use agentfs_contracts::trees::ForkPhase;
use agentfs_contracts::volume::{
    Cache as _, StartBlocked, StartDecision, StartFor, StartStep, VolumeError, VolumeId,
    VolumeIdentity, VolumeSpec,
};
use agentfs_engine::built_refs::BuiltRefs;
use agentfs_engine::operator_settings::{self, OperatorSettings};
use agentfs_engine::state_area::TreeStateArea;
use agentfs_replication::Mirror;
use agentfs_transport::home::HomeRemote;
use agentfs_volume::start::{HomeRead, decide_start};

use crate::domains::{Domains, HomeStage, served};
use crate::error::ServiceError;
use crate::launch::Launcher;
use crate::mirrors::{MirrorStatus, fenced_by};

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

/// How long a start that takes the line (a lay-out, `PushTailThenServe`)
/// waits for the home's first attempt before the caller serves: the
/// attempt's own network calls end it sooner; this only bounds a home that
/// never answers.
pub const TAIL_PUSH_WAIT: Duration = Duration::from_secs(60);

/// `<path>.<suffix>`: a path beside `path`, its whole file name kept, so
/// two state areas whose names share a stem (`v.1`, `v.2`) never share one.
pub fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".");
    name.push(suffix);
    PathBuf::from(name)
}

/// The lay-out marker beside `state`: `<state>.laying-out`.
fn laying_out(state: &Path) -> PathBuf {
    beside(state, "laying-out")
}

/// The lay-out marker written, and its directory synced: from here a start
/// that finds the state area takes it as never staged.
fn mark(state: &Path) -> Result<(), ServiceError> {
    let marker = laying_out(state);
    let written = File::create(&marker).and_then(|file| file.sync_all());
    written
        .and_then(|()| sync_parent(&marker))
        .map_err(|e| ServiceError::Cache(format!("writing {}: {e}", marker.display())))
}

/// The lay-out marker removed, and its directory synced: from here the
/// cache is a staged one, never removed at a start.
fn unmark(state: &Path) -> Result<(), ServiceError> {
    let marker = laying_out(state);
    match std::fs::remove_file(&marker) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            return Err(ServiceError::Cache(format!(
                "removing {}: {e}",
                marker.display()
            )));
        }
        _ => {}
    }
    sync_parent(&marker)
        .map_err(|e| ServiceError::Cache(format!("removing {}: {e}", marker.display())))
}

/// `path`'s directory synced, so an entry made or removed there is durable.
fn sync_parent(path: &Path) -> io::Result<()> {
    match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => File::open(dir)?.sync_all(),
        _ => Ok(()),
    }
}

/// The state area at `state` removed, whatever it holds; none is fine.
fn remove_cache(state: &Path) -> Result<(), ServiceError> {
    match std::fs::remove_dir_all(state) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(ServiceError::Cache(format!(
            "removing {}: {e}",
            state.display()
        ))),
        _ => Ok(()),
    }
}

/// The home's tips fetched into `start.fetched` (a scratch repository
/// beside it bound for the read, then removed): the outer error a bind
/// that failed, the inner what the read answered.
fn fetch_home(
    spec: &RemoteSpec,
    start: &HomeStart,
) -> Result<Result<HomeSeen, RemoteError>, ServiceError> {
    let scratch = beside(&start.fetched, "scratch");
    let mut home = HomeRemote::bind(None, &scratch, spec, Prefix::of(&start.name))?;
    let fetched = home.fetch_tips(&start.fetched);
    let _ = std::fs::remove_dir_all(&scratch);
    if let Err(e) = &fetched {
        eprintln!("tree HomeUnreachable: {}: {e}", start.home);
    }
    Ok(fetched)
}

/// What a read of the home answered, for `decide_start`.
fn home_read(fetched: &Result<HomeSeen, RemoteError>) -> HomeRead<'_> {
    match fetched {
        Ok(seen) => HomeRead::Seen(seen),
        Err(_) => HomeRead::Unreachable,
    }
}

/// `SaveTailThenLayOut`'s save: every record of the cache `area` opened
/// built, then one attempt at the home settled through the last
/// (`Mirror::settle`). Where another start holds the line, Replication
/// sends it as saves under `diverged/` (a stopped volume row diverges the
/// whole attempt); a home whose volume row is still on the cache's history
/// (a cache whose own `VolumeStaged` never reached it, or whose last row
/// event is a release) takes it at its own names, moving the home's root
/// and volume row. Either way the tips read before the save are stale: the
/// caller reads the home again before it lays out.
///
/// # Errors
///
/// [`ServiceError::StartWaits`]: the home does not hold the tail
/// (`OtherVolume` for a holder, else `Unreachable`): the cache is kept and
/// the start is asked again.
fn save_tail(
    state: &Path,
    area: &TreeStateArea,
    spec: &RemoteSpec,
    start: &HomeStart,
    retry: RetrySchedule,
) -> Result<(), ServiceError> {
    let recording = served(area);
    let source = BuiltRefs::new(&recording);
    let carried = source
        .built_all()
        .map_err(|e| ServiceError::Volume(VolumeError::Unreadable(e.to_string())))?;
    let remote = HomeRemote::bind(
        Some(&source.store()),
        &state.join("replication"),
        spec,
        Prefix::of(&start.name),
    )?;
    let identity = VolumeIdentity {
        name: start.name.clone(),
        id: start.id,
    };
    let mut mirror = Mirror::new(
        spec.name.clone(),
        spec.published.clone(),
        identity,
        retry,
        remote,
    );
    let outcome = mirror
        .settle(&carried)
        .map(|offered| offered.settled.outcome);
    if mirror.settled(carried.at) {
        let saved = match &outcome {
            Some(Outcome::Pushed { diverged, .. }) => diverged.len(),
            _ => 0,
        };
        eprintln!(
            "tree CacheTailSaved: {}: the home {} holds the cache's tail through {} ({saved} \
             ref(s) saved under diverged/); the cache is removed and laid out again",
            start.name, start.home, carried.at.0
        );
        return Ok(());
    }
    let why = outcome
        .as_ref()
        .map_or_else(|| "not attempted".to_owned(), describe);
    eprintln!(
        "tree CacheTailNotSaved: {}: the home {} does not hold the cache's tail ({why}); the \
         cache is kept",
        start.name, start.home
    );
    Err(ServiceError::StartWaits(match outcome {
        Some(Outcome::HeldBy { holder }) => StartBlocked::OtherVolume(holder),
        _ => StartBlocked::Unreachable,
    }))
}

/// One attempt's outcome, for a start's line.
fn describe(outcome: &Outcome) -> String {
    match outcome {
        Outcome::Pushed {
            diverged, refused, ..
        } => format!(
            "pushed; {} diverged, {} saved, {} refused",
            diverged.len(),
            diverged.iter().filter(|d| d.saved_as.is_some()).count(),
            refused.len()
        ),
        Outcome::HeldBy { holder } => format!("held by volume {}", holder.0),
        Outcome::Failed { kind, message, .. } => format!("failed: {kind}: {message}"),
        Outcome::Cancelled => "cancelled".to_owned(),
    }
}

/// Volume's `ensure` as `launcher` at `state` (as [`crate::init`] makes it),
/// then the volume made on its `home`, a remote of the settings `includes`
/// give it: its Root commit and rows pushed in one atomic push, every ref
/// expected absent (`Home::create`). A prefix on the home whose root names
/// the create's volume id (`--volume-id`) is adopted, its id answered and
/// nothing sent: a retried create, on any node. One of another id is
/// refused (`CreateError::OtherVolume`). The caller removes `state` after: the home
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
    /// the decision carried out. A cache whose lay-out never reached its
    /// stage (its `<state>.laying-out` marker still there) is removed
    /// first, and the start decides as with none (`tree CacheNeverStaged`).
    /// `ServeCache`: the cache staged (`stage_for` the pod; a leaving start
    /// stages as the launcher), as [`Domains::stage`] does.
    /// `PushTailThenServe`: staged the same way, then the home's first
    /// attempt, which carries the cache's tail and the new `VolumeStaged` in
    /// one atomic push, waited for at most [`TAIL_PUSH_WAIT`] before the
    /// caller serves (`tree CacheTailPushed`, or `CacheTailNotPushed` and
    /// pushed again on the mirror's schedule). `SaveTailThenLayOut`: every
    /// record built, one attempt at the home settled through it (where a
    /// start elsewhere holds the line Replication sends it as saves under
    /// `diverged/`, else it lands on the line; `tree CacheTailSaved`), the
    /// home read again, the cache removed, then as `LayOut` at what the
    /// home holds now; a tail the home does not hold waits and keeps the
    /// cache. A start that stages anew waits for the home's first attempt:
    /// fenced, its cache is removed and it waits (`StartBlocked::Fenced`).
    /// `LayOut`: the state area laid out at the home's root with `start`'s
    /// rule files (`Cache::lay_out`), `start.includes` written as `init`
    /// writes them, then staged for the pod. The home's mirror pushes with
    /// `HomeRemote`; the other remotes `settings` mirror get a mirror each,
    /// as at [`Domains::stage`].
    ///
    /// # Errors
    ///
    /// [`ServiceError::StartWaits`] for a `Wait`, or a tail the home did not
    /// take (nothing served; nothing written but a never-staged cache
    /// removed); [`ServiceError::Cache`] for a cache or marker not removed
    /// or written; as [`Domains::stage`] otherwise, and
    /// [`ServiceError::NoHome`], [`ServiceError::HomeBind`].
    pub fn start_from_home(
        state: &Path,
        launcher: Launcher,
        settings: &OperatorSettings,
        start: &HomeStart,
    ) -> Result<Self, ServiceError> {
        let spec = home_spec(settings, &start.home)?;
        let (minter, cap, at, upkeep, retry) = launcher.into_parts();
        let fresh = || {
            TreeStateArea::at(state)
                .with_upkeep(upkeep.clone())
                .with_rules(start.exclude.clone(), start.attributes.clone())
        };
        if laying_out(state).exists() {
            // A lay-out that never reached its stage: nothing of its own.
            remove_cache(state)?;
            unmark(state)?;
            eprintln!(
                "tree CacheNeverStaged: {}: the cache at {} was laid out and never staged; \
                 removed",
                start.name,
                state.display()
            );
        }
        let mut area = fresh();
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
            let fetched = fetch_home(&spec, start)?;
            step = decide_start(
                start.id,
                &start.start_for,
                cache.as_ref(),
                home_read(&fetched),
            );
            seen = fetched.ok();
        }
        let pod = match &start.start_for {
            StartFor::Pod(pod) => Some(pod.clone()),
            StartFor::Leaving => None,
        };
        let decision = match step {
            StartStep::Decided(decision) => decision,
            // The home is asked once: a second ask is the decision's bug.
            StartStep::AskHome => StartDecision::Wait(StartBlocked::Unreachable),
        };
        let parts = (minter, cap, at.clone(), retry);
        let home = |anew| {
            Some(HomeStage {
                home: &start.home,
                pod: pod.as_ref(),
                anew,
            })
        };
        let tips = match &seen {
            Some(HomeSeen::Tips(tips)) => Some(tips),
            _ => None,
        };
        let domains = match decision {
            StartDecision::ServeCache => {
                Self::stage_area(state, area, parts, settings, home(false))
            }
            // A new pod on the cache's own line: its `VolumeStaged` moves the
            // volume row, and goes with the tail in one atomic push.
            StartDecision::PushTailThenServe => {
                Self::stage_area(state, area, parts, settings, home(true))
                    .and_then(|domains| domains.push_tail(state, start))
            }
            StartDecision::SaveTailThenLayOut => match tips {
                Some(_) => save_tail(state, &area, &spec, start, retry).and_then(|()| {
                    // The save may have moved the home's line (its volume
                    // row was on the cache's history): lay out at what the
                    // home holds now, never at the tips read before it.
                    let again = fetch_home(&spec, start)?;
                    let tips = match (
                        decide_start(start.id, &start.start_for, None, home_read(&again)),
                        &again,
                    ) {
                        (
                            StartStep::Decided(StartDecision::LayOut { .. }),
                            Ok(HomeSeen::Tips(tips)),
                        ) => tips,
                        (StartStep::Decided(StartDecision::Wait(blocked)), _) => {
                            return Err(ServiceError::StartWaits(blocked));
                        }
                        _ => return Err(ServiceError::StartWaits(StartBlocked::Unreachable)),
                    };
                    drop(area);
                    mark(state)?;
                    remove_cache(state)?;
                    Self::lay_out_and_stage(state, fresh(), parts, settings, start, tips)
                }),
                None => Err(ServiceError::StartWaits(StartBlocked::Lost)),
            },
            StartDecision::LayOut { .. } => match tips {
                Some(tips) => mark(state).and_then(|()| {
                    Self::lay_out_and_stage(state, area, parts, settings, start, tips)
                }),
                None => Err(ServiceError::StartWaits(StartBlocked::Lost)),
            },
            StartDecision::Wait(blocked) => Err(ServiceError::StartWaits(blocked)),
        };
        let _ = std::fs::remove_dir_all(&start.fetched);
        domains
    }

    /// `area`, with no state area yet and the lay-out marker written, laid
    /// out at the home's `tips` with `start`'s rule files and includes,
    /// then staged for `start`'s pod; the marker removed once it is.
    fn lay_out_and_stage(
        state: &Path,
        mut area: TreeStateArea,
        parts: (
            agentfs_contracts::caps::Minter,
            agentfs_contracts::caps::LaunchCap,
            agentfs_contracts::pod::PodContext,
            RetrySchedule,
        ),
        settings: &OperatorSettings,
        start: &HomeStart,
        tips: &HomeTips,
    ) -> Result<Self, ServiceError> {
        let identity = VolumeIdentity {
            name: start.name.clone(),
            id: start.id,
        };
        area.lay_out(&identity, tips, &start.fetched, &parts.2)?;
        if !start.includes.is_empty() {
            operator_settings::write_includes(state, &start.includes)?;
        }
        eprintln!(
            "tree CacheLaidOut: {}: at {} of the home {}",
            start.name, tips.root, start.home
        );
        let pod = match &start.start_for {
            StartFor::Pod(pod) => Some(pod),
            StartFor::Leaving => None,
        };
        // Every lay-out takes the line: the row laid out may be `Staged` for
        // a holder that died, and this start's `VolumeStaged` fences it.
        let stage = HomeStage {
            home: &start.home,
            pod,
            anew: true,
        };
        let domains = Self::stage_area(state, area, parts, settings, Some(stage))?;
        // The cache holds nothing of the pod's yet: a start that lost the
        // line to another (its `VolumeStaged` fenced) removes it, the
        // marker still there, and is asked again.
        if let Some(line) = domains.line_lost(start) {
            eprintln!(
                "tree StartFenced: {}: the home {}'s volume row moved to {line} after this \
                 start read it; the cache, never served, is removed and the start is asked again",
                start.name, start.home
            );
            drop(domains);
            remove_cache(state)?;
            unmark(state)?;
            return Err(ServiceError::StartWaits(StartBlocked::Fenced));
        }
        // Staged and on the line: the cache holds its own `VolumeStaged`
        // from here, and is never removed as never staged.
        unmark(state)?;
        Ok(domains)
    }

    /// The home's first attempt after a start that takes the line, waited
    /// for at most [`TAIL_PUSH_WAIT`]; none when it did not end in time.
    fn first_settled(&self, start: &HomeStart) -> Option<PushSettled> {
        self.settle_mirrors(TAIL_PUSH_WAIT)
            .into_iter()
            .find(|status| status.remote == start.home)
            .and_then(|status| status.last)
    }

    /// The volume row another start holds, when this start's `VolumeStaged`
    /// was fenced by it at the home (`first_settled`); none when it took
    /// the line or the home did not answer in time.
    fn line_lost(&self, start: &HomeStart) -> Option<agentfs_contracts::replication::CommitId> {
        let last = self.first_settled(start)?;
        fenced_by(&Prefix::of(&start.name), &last.outcome)
    }

    /// `PushTailThenServe`'s push: the home's first attempt, which carries
    /// the cache's tail and its new `VolumeStaged`, waited for at most
    /// [`TAIL_PUSH_WAIT`]; a line says whether the home holds it. Fenced (another start took the line after this one
    /// read it), with the tail saved under `diverged/`: the cache is
    /// removed and the start is asked again, so the pod is never served off
    /// the line.
    fn push_tail(self, state: &Path, start: &HomeStart) -> Result<Self, ServiceError> {
        let last = self.first_settled(start);
        let fenced = last
            .as_ref()
            .and_then(|last| fenced_by(&Prefix::of(&start.name), &last.outcome));
        match (&last, fenced) {
            (Some(last), Some(line)) if agentfs_replication::settles(&last.outcome) => {
                eprintln!(
                    "tree StartFenced: {}: the home {}'s volume row moved to {line} after this \
                     start read it; the cache's tail is saved under diverged/, the cache is \
                     removed and the start is asked again",
                    start.name, start.home
                );
                drop(self);
                mark(state)?;
                remove_cache(state)?;
                unmark(state)?;
                return Err(ServiceError::StartWaits(StartBlocked::Fenced));
            }
            (Some(last), None) if agentfs_replication::settles(&last.outcome) => eprintln!(
                "tree CacheTailPushed: {}: the home {} holds the cache's tail through {}",
                start.name, start.home, last.at.0
            ),
            (last, _) => eprintln!(
                "tree CacheTailNotPushed: {}: the home {} does not hold the cache's tail yet \
                 ({}); served, and pushed again on the mirror's schedule",
                start.name,
                start.home,
                last.as_ref()
                    .map_or_else(|| "not attempted".to_owned(), |l| describe(&l.outcome))
            ),
        }
        Ok(self)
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
    /// A fork that is not dropped once the take worker has stopped keeps the
    /// stop from settling: forks do not move with their volume, so the
    /// cache, which holds the fork's changes, must stay. The stop still
    /// pushes what it has, then prints `tree ForksLive:` and refuses.
    ///
    /// # Errors
    ///
    /// [`ServiceError::ForksLive`] for forks not dropped;
    /// [`ServiceError::HomeNotSettled`] when the stop ended without the
    /// home settled (history stopped before the stop's values were read):
    /// either way the caller keeps the cache and stops again.
    pub fn stop_settled(&mut self, grace: Duration) -> Result<Vec<MirrorStatus>, ServiceError> {
        self.takes.stop(true);
        let live: Vec<(TreeId, ForkPhase)> = self
            .trees
            .get_mut()
            .all()
            .filter(|facts| facts.phase != ForkPhase::Dropped)
            .map(|facts| (TreeId::from(facts.fork), facts.phase))
            .collect();
        let statuses = self.mirrors.stop(grace, true, true);
        if !live.is_empty() {
            let refused = ServiceError::ForksLive(live);
            eprintln!("tree ForksLive: {refused}");
            return Err(refused);
        }
        if self.mirrors.home_settled() {
            Ok(statuses)
        } else {
            Err(ServiceError::HomeNotSettled)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two state areas whose names share a stem keep paths of their own: a
    /// marker beside one never names the other's.
    #[test]
    fn paths_beside_a_state_area_keep_its_whole_name() {
        let one = Path::new("/n/vol.1");
        let two = Path::new("/n/vol.2");
        assert_ne!(laying_out(one), laying_out(two));
        assert_eq!(laying_out(one), Path::new("/n/vol.1.laying-out"));
        assert_eq!(
            beside(Path::new("/n/state"), "fetch"),
            Path::new("/n/state.fetch")
        );
    }
}
