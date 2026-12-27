//! `agentfs host --home` (docs/library/filesystem.md, "The view host
//! command"): the one host of a remote-backed volume's cache on this node,
//! under the plugin's `--cache` root. It takes the cache's lock (exit 75
//! while another host holds it), opens the cache's [`HomeHost`] (its record
//! resumed), writes [`Hello`] on each connection, from before any lay-out,
//! and then serves
//! the shared loop ([`super::serving`]) on the host's staged domains, one
//! connection to its control socket at a time, each opened by its hello: the
//! plugin's `publish` and `unpublish` step the cache's phase, the host's
//! work (the patch run, opening and closing the views) is carried out as it
//! asks, and the view requests wait until the views are served. The end of a
//! connection leaves it serving. `stop` or a signal abandons the host
//! ([`HomeHost::abandon`]): the record
//! and the line stay for the next host, and it exits 3 while the node
//! holds a cache, 0 when it holds none. Only `unpublish` releases the
//! line; once the cache is removed the host exits 0.

use std::process::ExitCode;
use std::sync::Arc;

use agentfs_contracts::caps::{IntegratorCap, LaunchCap, LaunchScope, Minter, PublishCap};
use agentfs_contracts::name::{Label, LauncherId, RemoteName, VolumeName};
use agentfs_contracts::pod::PodContext;
use agentfs_contracts::replication::Prefix;
use agentfs_contracts::volume::{VolumeId, VolumeIdentity};
use agentfs_engine::cache::CacheDir;
use agentfs_engine::operator_settings::write_includes;
use agentfs_engine::telemetry;
use agentfs_service::{FetchHold, HomeHost, HomeNotify, HomeVolume};
use anyhow::{Context as _, Result, bail};

use super::host::{EXIT_LEFT_OPEN, HostArgs, HostDriver, Line, serve_connections};
use super::serving::{self, HomeServing, Serving, Trigger};
use super::settings;
use crate::otel::Identity;
use agentfs_os::listening_socket::Listener;

/// The node a cache's records are stamped with when the pod flags name
/// none.
const NO_NODE: &str = "unnamed-node";

/// The host of `args.volume_id`'s cache under `args.cache`, controlled over
/// the connections to `control`, its clients recorded under `launcher` at
/// `at`.
///
/// # Errors
///
/// A flag that does not parse, a cache that cannot be read, the host's
/// refusal at its open, or its failure while serving.
pub(super) fn host(
    args: &HostArgs,
    control: Listener,
    launcher: LauncherId,
    at: PodContext,
    minter: Minter,
) -> Result<ExitCode> {
    let home =
        RemoteName::parse(args.home.as_deref().unwrap_or_default()).context("reading --home")?;
    let id = args
        .volume_id
        .as_deref()
        .context("--home needs --volume-id")?
        .parse::<VolumeId>()
        .context("reading --volume-id")?;
    let root = args.cache.as_deref().context("--home needs --cache")?;
    for path in std::iter::once(root)
        .chain(args.includes.iter().map(std::path::PathBuf::as_path))
        .chain(args.exclude.as_deref())
        .chain(args.attributes.as_deref())
    {
        if !path.is_absolute() {
            bail!("{}: give an absolute path", path.display());
        }
    }
    let identity = VolumeIdentity {
        name: VolumeName::parse(&args.volume).context("reading --volume")?,
        id,
    };
    let node = match &at.node {
        Some(node) => node.clone(),
        None => Label::parse(NO_NODE)?,
    };
    let cache = CacheDir::at(root, id, node);
    let Some(lock) = cache.try_lock()? else {
        eprintln!(
            "error: another host holds the cache of volume {} under {}",
            id.0,
            root.display()
        );
        return Ok(super::busy());
    };
    let state = cache.state();
    // The settings are the cache's once it is laid out; before, they are
    // read as a laid-out cache's will be, from its includes.
    let unlaid = tempfile::tempdir().context("making the settings' directory")?;
    let settings_at = if state.join("history.git").exists() {
        state.clone()
    } else {
        write_includes(unlaid.path(), &args.includes).context("writing the settings")?;
        unlaid.path().to_path_buf()
    };
    let boot = settings::at_boot(&settings_at, &[])?;
    drop(unlaid);
    let otel = crate::otel::init(identity.name.as_str(), &Identity::of_pod(&args.pod));
    telemetry::observe_process(otel.meter(), &boot.not_built);
    telemetry::observe_dropped_remotes(otel.meter(), &args.dropped_remotes);
    // The composition root's capabilities: the integrator, the grant of
    // each Publish, the launcher.
    let by = IntegratorCap::mint(&minter);
    let publish = PublishCap::mint(&minter);
    let cap = LaunchCap::mint(&minter, launcher, LaunchScope::Root);
    let launcher = super::launcher(minter, cap, at);
    let (sender, triggers) = std::sync::mpsc::channel::<Trigger<Line>>();
    // Its cache is laid out from the home remote: its start may wait for the
    // patches too, however long they take.
    let hold = FetchHold::default();
    serving::stop_on_signals(sender.clone(), Arc::clone(&hold.stop))?;
    let notify: HomeNotify = {
        let sender = sender.clone();
        Arc::new(move |event| {
            // The receiver goes only once the loop has ended.
            let _ = sender.send(Trigger::Home(event));
        })
    };
    let watched = home.clone();
    let volume = HomeVolume {
        identity: identity.clone(),
        home,
        includes: args.includes.clone(),
        exclude: args.exclude.clone(),
        attributes: args.attributes.clone(),
        push_grace: args.push_grace,
    };
    let (host, turn) = HomeHost::open(
        cache,
        lock,
        volume,
        boot.settings.clone(),
        launcher,
        publish,
        notify,
    )
    .context("opening the volume's cache")?;
    let _home_gauge = super::observe_home(otel.meter(), host.watch());
    let _phase_gauge = super::observe_host_phase(otel.meter(), host.watch());
    let meter = otel.meter().clone();
    let observe_history: serving::ObserveHistory = {
        let meter = meter.clone();
        Box::new(move |domains| super::observe_history(&meter, domains))
    };
    let observe: serving::Observe = Box::new(move |domains, patches| {
        super::observe_volume(&meter, domains, patches)
            .ok()
            .map(|gauges| Box::new(gauges) as Box<dyn std::any::Any>)
    });
    super::inbox_watch::start_home(
        &Prefix::of(&identity.name),
        &boot.settings,
        &watched,
        sender.clone(),
    )?;
    let home = HomeServing::new(
        host,
        by,
        boot.settings,
        hold,
        state,
        observe,
        observe_history,
    );
    let mut serving = Serving::home(home, sender.clone(), triggers);
    let _files = super::observe_open_files(otel.meter(), serving.open_files());
    let mut driver = HostDriver::new(true, identity.name.clone(), id);
    serve_connections(control, sender)?;
    let served = serving
        .home_turn(&mut driver, turn)
        .and_then(|()| serving.run(&mut driver));
    if let Err(e) = served {
        // The record is as the host last wrote it: the next host resumes.
        let _ = serving.abandon();
        drop(otel);
        return Err(e);
    }
    if serving.left() {
        let held = serving
            .home_host()
            .is_some_and(|host| host.record().is_some());
        let open = serving.abandon();
        if held {
            eprintln!(
                "stopped with the cache on this node ({open} view(s) open): its record and line \
                 are left for the next host"
            );
        }
        drop(otel);
        return Ok(ExitCode::from(if held { EXIT_LEFT_OPEN } else { 0 }));
    }
    let finished = serving.finish(args.push_grace);
    drop(otel);
    finished?;
    Ok(ExitCode::SUCCESS)
}
