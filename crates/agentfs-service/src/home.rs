//! A remote-backed volume composed (docs/remotes.md, "Homes"): the volume
//! made on its home (`init_on_home`), each start decided by the Volume
//! domain from the node's cache and the home's `holder` and `line`, and
//! carried out here (`Domains::start_from_home`: serve the cache, settle a
//! leaving, or take the line and lay a cache out from it), and the stop
//! that pushes until the home holds every recorded change and the line is
//! released (`Domains::stop_settled`). The home's mirror is
//! `agentfs_replication::HomeMirror` over the transport's `HomeRemote`, as
//! the cache's hold; the volume's other remotes stay mirrors, sent only
//! what the home's line held. The domains decide; this wires them.
//!
//! A start serves only once its claim is on the line (the owner,
//! 2026-12-08, "Q1. Wait"): it takes `holder`, fetches `line` by name with
//! full history ("Q2. Full history"), lays out from that one commit, and
//! serves once its stage push (`VolumeStaged`, the refs and a new `line`)
//! landed leased at that snapshot. A lay-out is bracketed by a marker beside
//! the state area, `<state>.laying-out`, written (durably) before the
//! lay-out begins and removed (durably) once the stage push landed: a start
//! that finds it knows the cache there was never served, so it holds
//! nothing of its own, and removes it before it decides.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use agentfs_contracts::TreeId;
use agentfs_contracts::name::{RemoteName, VolumeName};
use agentfs_contracts::pod::PodContext;
use agentfs_contracts::ports::{Found, StateArea as _};
use agentfs_contracts::replication::{
    Created, Holder, HolderRecord, HolderState, Home as _, HomeSeen, LineSnapshot, Outcome, Prefix,
    PushFailureKind, RemoteError, RemoteSpec, RetrySchedule, Taken,
};
use agentfs_contracts::trees::ForkPhase;
use agentfs_contracts::volume::{
    Cache as _, StartBlocked, StartDecision, StartFor, StartStep, VolumeError, VolumeId,
    VolumeIdentity, VolumeSpec,
};
use agentfs_engine::built_refs::BuiltRefs;
use agentfs_engine::operator_settings::{self, OperatorSettings};
use agentfs_engine::state_area::TreeStateArea;
use agentfs_transport::home::HomeRemote;
use agentfs_volume::start::{HomeRead, decide_start, hold_of};

use crate::domains::{Domains, HomeStage, served};
use crate::error::ServiceError;
use crate::launch::Launcher;
use crate::mirrors::{MirrorStatus, StopRefusal};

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
    /// A directory beside the state area where the start's home keeps its
    /// own repository (the line is fetched there, with full history), removed
    /// once the start is done.
    pub fetched: PathBuf,
}

/// How many times one start takes the line again after another take or a
/// release moved `holder` under it, before it waits.
const START_TRIES: u32 = 4;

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

/// What a read of the home answered, for `decide_start`; a failed read's
/// line printed.
fn home_read<'a>(start: &HomeStart, read: &'a Result<HomeSeen, RemoteError>) -> HomeRead<'a> {
    match read {
        Ok(seen) => HomeRead::Seen(seen),
        Err(e) => {
            eprintln!("tree HomeUnreachable: {}: {e}", start.home);
            HomeRead::Unreachable
        }
    }
}

/// Why a start waits after its stage push did not hold the line.
fn stage_blocked(outcome: Option<&Outcome>) -> StartBlocked {
    match outcome {
        Some(Outcome::Fenced { .. }) => StartBlocked::Fenced,
        Some(Outcome::HeldBy { holder }) => StartBlocked::OtherVolume(*holder),
        Some(Outcome::LineMoved { .. }) => StartBlocked::LineMoved,
        Some(Outcome::Failed {
            kind: PushFailureKind::Redirected,
            ..
        }) => StartBlocked::Redirected,
        _ => StartBlocked::Unreachable,
    }
}

/// Why a start waits after a call on its home reached no result, its line
/// printed: a redirect is named, so the CO is told to fix the URL.
fn unreached(start: &HomeStart, e: &RemoteError) -> ServiceError {
    eprintln!("tree HomeUnreachable: {}: {e}", start.home);
    ServiceError::StartWaits(match e {
        RemoteError::Failed {
            kind: PushFailureKind::Redirected,
            ..
        } => StartBlocked::Redirected,
        _ => StartBlocked::Unreachable,
    })
}

/// One attempt's outcome, for a start's line.
fn describe(outcome: &Outcome) -> String {
    match outcome {
        Outcome::Pushed {
            diverged, refused, ..
        } => format!(
            "pushed; {} diverged, {} refused",
            diverged.len(),
            refused.len()
        ),
        Outcome::HeldBy { holder } => format!("held by volume {}", holder.0),
        Outcome::Failed { kind, message, .. } => format!("failed: {kind}: {message}"),
        Outcome::Cancelled => "cancelled".to_owned(),
        Outcome::Held { line, .. } => format!("held at {line}"),
        Outcome::Fenced { by, .. } => format!(
            "fenced by {}",
            by.as_ref()
                .map_or_else(|| "a release".to_owned(), |by| format!("pod {by}"))
        ),
        Outcome::LineMoved { refs } => format!("{} ref(s) moved under the holder", refs.len()),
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
    /// asked, the home read when it asks, and the decision carried out. A
    /// cache whose lay-out never reached its stage push (its
    /// `<state>.laying-out` marker still there) is removed first, and the
    /// start decides as with none (`tree CacheNeverStaged`).
    ///
    /// `ServeCache`: the cache staged for the pod, as [`Domains::stage`]
    /// does. `Settle`: the cache staged for its own hold (a leaving, whose
    /// host only stops). `Take`: `holder` written for this pod, leased at
    /// the value read (`tree LineTaken`); a lost lease reads the home again.
    /// Then, as `LayOut`: `line` fetched by name with full history, the
    /// marker written, the state area laid out from that snapshot with
    /// `start`'s rule files (`Cache::lay_out`), `start.includes` written as
    /// `init` writes them, staged for the pod, and served only once the
    /// home's mirror landed its stage push leased at the snapshot (`tree
    /// CacheLaidOut`): no timer stands in for it. A stage push that did not
    /// land (the line moved by an old holder's last attempt, fenced by
    /// another take, refused or unanswered) removes the cache and waits:
    /// the next start, finding `holder` still this pod's, lays out again
    /// without taking. At most [`START_TRIES`] takes per start.
    ///
    /// # Errors
    ///
    /// [`ServiceError::StartWaits`] for a `Wait`, a stage push that did not
    /// land, or a home that could not be read, taken or fetched (nothing
    /// served; nothing kept but the home's `holder`);
    /// [`ServiceError::Cache`] for a cache or marker not removed or
    /// written; as [`Domains::stage`] otherwise, and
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
            // A lay-out whose stage push never landed: nothing of its own.
            remove_cache(state)?;
            unmark(state)?;
            eprintln!(
                "tree CacheNeverStaged: {}: the cache at {} was laid out and never served; \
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
        let parts = (minter, cap, at, retry);
        let started = match decide_start(
            start.id,
            &start.start_for,
            cache.as_ref(),
            HomeRead::NotAsked,
        ) {
            StartStep::Decided(StartDecision::ServeCache) => {
                let StartFor::Pod(pod) = &start.start_for else {
                    return Err(ServiceError::StartWaits(StartBlocked::NoHold));
                };
                let hold = hold_of(&start.start_for)
                    .cloned()
                    .ok_or(ServiceError::StartWaits(StartBlocked::NoHold))?;
                let stage = HomeStage {
                    home: &start.home,
                    pod,
                    anew: false,
                    hold,
                    line: None,
                    resume: None,
                    led: false,
                };
                Self::stage_area(state, area, parts, settings, Some(stage))
            }
            StartStep::Decided(StartDecision::Settle { hold }) => {
                let pod = PodContext {
                    pod_uid: Some(hold.clone()),
                    ..PodContext::default()
                };
                let stage = HomeStage {
                    home: &start.home,
                    pod: &pod,
                    anew: false,
                    hold,
                    line: None,
                    resume: cache.as_ref().map(|facts| facts.state),
                    led: false,
                };
                Self::stage_area(state, area, parts, settings, Some(stage))
            }
            StartStep::Decided(StartDecision::Wait(blocked)) => {
                Err(ServiceError::StartWaits(blocked))
            }
            // No cache: the home decides. A decision that needs the home
            // with a cache is the decision's bug.
            StartStep::AskHome
            | StartStep::Decided(StartDecision::Take { .. } | StartDecision::LayOut) => {
                drop(area);
                Self::take_and_lay_out(state, fresh, parts, settings, start, &spec)
            }
        };
        let _ = std::fs::remove_dir_all(&start.fetched);
        started
    }

    /// A start with no cache: the home read and the line taken for the
    /// pod (a lost lease read again, at most [`START_TRIES`] times), then
    /// laid out and staged, served once the stage push lands.
    fn take_and_lay_out(
        state: &Path,
        fresh: impl Fn() -> TreeStateArea,
        parts: (
            agentfs_contracts::caps::Minter,
            agentfs_contracts::caps::LaunchCap,
            PodContext,
            RetrySchedule,
        ),
        settings: &OperatorSettings,
        start: &HomeStart,
        spec: &RemoteSpec,
    ) -> Result<Self, ServiceError> {
        let StartFor::Pod(pod) = &start.start_for else {
            return Err(ServiceError::StartWaits(StartBlocked::NoCache));
        };
        let hold = hold_of(&start.start_for)
            .cloned()
            .ok_or(ServiceError::StartWaits(StartBlocked::NoHold))?;
        let mut home = HomeRemote::bind(None, &start.fetched, spec, Prefix::of(&start.name))?;
        let mut tries = 0;
        loop {
            tries += 1;
            if tries > START_TRIES {
                eprintln!(
                    "tree StartRaced: {}: the home {}'s holder or line moved under every one of \
                     {START_TRIES} tries; the start waits",
                    start.name, start.home
                );
                return Err(ServiceError::StartWaits(StartBlocked::Raced));
            }
            let read = home.read();
            if let Err(e) = &read
                && matches!(
                    e,
                    RemoteError::Failed {
                        kind: PushFailureKind::Redirected,
                        ..
                    }
                )
            {
                return Err(unreached(start, e));
            }
            let seen = match &read {
                Ok(HomeSeen::Seen(state)) => Some(state.clone()),
                _ => None,
            };
            let decision =
                match decide_start(start.id, &start.start_for, None, home_read(start, &read)) {
                    StartStep::Decided(decision) => decision,
                    // The home is asked once a try: a second ask is the
                    // decision's bug.
                    StartStep::AskHome => StartDecision::Wait(StartBlocked::Unreachable),
                };
            match decision {
                StartDecision::Take { expect } => {
                    let from = seen
                        .as_ref()
                        .and_then(|state| state.holder.as_ref())
                        .map(|holder: &Holder| (holder.record.pod.clone(), holder.record.state));
                    let record = HolderRecord {
                        volume: start.id,
                        pod: hold.clone(),
                        state: HolderState::Held,
                        from: from.clone(),
                        node: pod.node.clone(),
                    };
                    match home.take(expect, &record) {
                        Ok(Taken::Taken(value)) => eprintln!(
                            "tree LineTaken: {}: the home {}'s holder names pod {hold} at {value}{}",
                            start.name,
                            start.home,
                            match &from {
                                Some((pod, HolderState::Held)) => {
                                    format!(", taken from pod {pod}, which held it (a forced move)")
                                }
                                Some((pod, HolderState::Released)) => {
                                    format!(", after pod {pod} released it")
                                }
                                None => String::new(),
                            }
                        ),
                        // Another take or a release got there first: read
                        // again.
                        Ok(Taken::LeaseLost) => continue,
                        Err(e) => return Err(unreached(start, &e)),
                    }
                }
                StartDecision::LayOut => {}
                StartDecision::Wait(blocked) => return Err(ServiceError::StartWaits(blocked)),
                StartDecision::ServeCache | StartDecision::Settle { .. } => {
                    return Err(ServiceError::StartWaits(StartBlocked::Unreachable));
                }
            }
            let line = match home.fetch_line() {
                Ok(line) => line,
                Err(e) => return Err(unreached(start, &e)),
            };
            mark(state)?;
            let staged = Self::lay_out_and_stage(
                state,
                fresh(),
                parts,
                settings,
                start,
                &line,
                home.work(),
                pod,
                &hold,
            )?;
            let landed = staged.mirrors.home_stage();
            match landed.as_ref().map(|last| &last.outcome) {
                Some(Outcome::Held { .. }) => {
                    // On the line: the cache holds its own `VolumeStaged`
                    // from here, and is never removed as never served.
                    unmark(state)?;
                    eprintln!(
                        "tree CacheLaidOut: {}: at {} of the home {}; its stage is on the line",
                        start.name, line.root, start.home
                    );
                    return Ok(staged);
                }
                outcome => {
                    // Never served: removed. A line the old holder's last
                    // attempt moved after this start read it is laid out
                    // again at the next start, which finds `holder` still
                    // its own and takes nothing again.
                    let why = outcome.map_or_else(|| "not attempted".to_owned(), describe);
                    let blocked = stage_blocked(outcome);
                    // An attempt still in flight (a fenced one fetches into
                    // the cache's `replication/`) ends before the removal,
                    // so nothing is written under the state area after it.
                    let mut staged = staged;
                    staged.mirrors.stop_and_join();
                    drop(staged);
                    remove_cache(state)?;
                    unmark(state)?;
                    eprintln!(
                        "tree StageNotLanded: {}: the home {} did not take this start's stage \
                         ({why}); the cache, never served, is removed and the start waits",
                        start.name, start.home
                    );
                    return Err(ServiceError::StartWaits(blocked));
                }
            }
        }
    }

    /// The state area at `state`, with the lay-out marker written, laid out
    /// at the home's `line` from the objects of `objects` with `start`'s
    /// rule files and includes, then staged for `pod`, its home's mirror
    /// pushing as `hold`, its first push leased at `line`.
    #[allow(clippy::too_many_arguments)]
    fn lay_out_and_stage(
        state: &Path,
        mut area: TreeStateArea,
        parts: (
            agentfs_contracts::caps::Minter,
            agentfs_contracts::caps::LaunchCap,
            PodContext,
            RetrySchedule,
        ),
        settings: &OperatorSettings,
        start: &HomeStart,
        line: &LineSnapshot,
        objects: &Path,
        pod: &PodContext,
        hold: &agentfs_contracts::name::Label,
    ) -> Result<Self, ServiceError> {
        let identity = VolumeIdentity {
            name: start.name.clone(),
            id: start.id,
        };
        let laid = area.lay_out(&identity, line, objects, &parts.2)?;
        if !start.includes.is_empty() {
            operator_settings::write_includes(state, &start.includes)?;
        }
        let stage = HomeStage {
            home: &start.home,
            pod,
            anew: true,
            hold: hold.clone(),
            line: Some(line.clone()),
            resume: None,
            led: false,
        };
        let staged = Self::stage_area(state, area, parts, settings, Some(stage))?;
        staged
            .mirrors
            .left_on_home(u64::try_from(laid.forks_left.len()).unwrap_or(u64::MAX));
        Ok(staged)
    }

    /// The stop's push of a remote-backed volume: the take worker stopped,
    /// every record appended built, then the home's mirror attempts on its
    /// schedule, with no deadline, until its last attempt released the line
    /// with every value through the last point built (`holder` written
    /// `{hold, released}`, leased at `{hold, held}`): a planned stop ends only
    /// once the home holds every recorded change (the owner's requirement,
    /// 2026-12-07). A hold another start fenced ends once every value the
    /// line lacks is saved under `fenced/<hold>/` (`final push: ... fenced`).
    /// The other mirrors get their last attempt within `grace`, as at
    /// [`Domains::stop_mirrors`]. Prints `final push:` lines: the home's
    /// `settled` only once it is. Idempotent.
    ///
    /// A fork that is not dropped once the take worker has stopped keeps the
    /// stop from settling: forks do not move with their volume, so the
    /// cache, which holds the fork's changes, must stay. The stop still
    /// pushes what it has, never releasing the line, then prints `tree
    /// ForksLive:` and refuses.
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
        if !live.is_empty() {
            self.mirrors.stop(grace, true, false);
            self.mirrors.refused(StopRefusal::ForksLive);
            let refused = ServiceError::ForksLive(live);
            eprintln!("tree ForksLive: {refused}");
            return Err(refused);
        }
        let statuses = self.mirrors.stop(grace, true, true);
        if self.mirrors.home_stop_ended() {
            Ok(statuses)
        } else {
            self.mirrors.refused(StopRefusal::Unsettled);
            Err(ServiceError::HomeNotSettled)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A redirect is its own wait, so the CO is told to fix the home's URL;
    /// any other failure is unreachable.
    #[test]
    fn a_redirect_is_its_own_wait() {
        let start = HomeStart {
            name: VolumeName::parse("vol").unwrap(),
            id: "00000000-0000-0000-0000-000000000001".parse().unwrap(),
            home: RemoteName::parse("home").unwrap(),
            start_for: StartFor::Leaving,
            includes: Vec::new(),
            exclude: None,
            attributes: None,
            fetched: PathBuf::from("/n/fetch"),
        };
        let failed = |kind| RemoteError::Failed {
            kind,
            message: "no".to_owned(),
        };
        assert!(matches!(
            unreached(&start, &failed(PushFailureKind::Redirected)),
            ServiceError::StartWaits(StartBlocked::Redirected)
        ));
        assert!(matches!(
            unreached(&start, &failed(PushFailureKind::Unreachable)),
            ServiceError::StartWaits(StartBlocked::Unreachable)
        ));
        let redirected = Outcome::Failed {
            kind: PushFailureKind::Redirected,
            message: "no".to_owned(),
            retry_in: Duration::ZERO,
        };
        assert_eq!(stage_blocked(Some(&redirected)), StartBlocked::Redirected);
        assert_eq!(stage_blocked(None), StartBlocked::Unreachable);
    }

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
