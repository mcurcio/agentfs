//! `agentfs host` (docs/library/filesystem.md, "The view host command"): one
//! tree volume's view host, run by a starter that hands it a listening Unix
//! stream socket as its standard input (socket activation), over which a
//! parent opens and closes views on it and creates and ends keyed forks, one
//! JSON object per line ([`agentfs_contracts::host`]). It boots as `mount`
//! does, then accepts one connection at a time, writes [`Hello`] on each
//! (the views it serves now), and answers each request by its id: at once,
//! unless a `close` whose view has not ended holds a resource the request
//! names, or an earlier waiting request names one of them (per resource, in
//! arrival order; a `reconcile` also waits for every open before it). A
//! `close` is answered once its view has ended and its client is detached;
//! then the waiting requests are looked at again, in order. A reply goes
//! only to the connection that asked: the end of a connection (EOF, a read
//! error, a failed write) leaves the host serving, and the requests of that
//! connection still waiting or closing are carried out, their replies
//! dropped. `stop`, SIGTERM or SIGINT stops it: with no view open it drains;
//! with a view open it exits at once, each view's mount left stale and its
//! client attached, as a crash leaves them, so the next host rebinds and
//! stacks over them (the views belong to pods the parent does not own). The
//! last view ending does not stop it. A remote-backed volume's host
//! (`--home`) serves its node's cache through [`super::home`]: it answers the
//! plugin's `publish` and `unpublish` with the cache's phase, holds the view
//! requests until its views are served and refuses them once they cannot be;
//! a node-homed host refuses `publish` and `unpublish`. Prior art: systemd's
//! socket activation, the LSP and MCP transports, Erlang ports.

use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead as _, BufReader, Write as _};
use std::net::Shutdown;
use std::os::fd::AsFd as _;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc;

use agentfs_contracts::TreeId;
use agentfs_contracts::caps::{IntegratorCap, LaunchCap, LaunchScope, Minter};
use agentfs_contracts::clients::{Access, ClientError, ClientSet};
use agentfs_contracts::host::{
    DroppedRemote, Envelope, HOST_PROTOCOL, Hello, Refusal, RefusalKind, Reply, Request, Resources,
    ServedView, TreeRef, ViewRequest,
};
use agentfs_contracts::name::{ClientLabel, ForkKey, LauncherId, VolumeName};
use agentfs_contracts::replication::Prefix;
use agentfs_contracts::trees::{ForkPhase, ForkSettings, TreeError};
use agentfs_contracts::views::{MountOptions, ViewError, ViewId};
use agentfs_contracts::volume::VolumeId;
use agentfs_engine::telemetry;
use agentfs_os::listening_socket::Listener;
use anyhow::{Context as _, Result};

use super::serving::{self, Driver, OpenError, Serving, Trigger};
use super::{context, found, guard, settings};
use crate::otel::Identity;
use crate::pod_args::PodArgs;

/// Exit status of a host given no listening control socket, or the
/// launcher name reserved for integrators.
const EXIT_USAGE: u8 = 2;

/// Exit status of a host stopped with views open: they are left stale for
/// the next host, and the volume is not released. The host has ended its
/// git children first ([`Serving::abandon`]), so the volume's lease is free
/// once it has exited. A remote-backed host stopped with a cache on its
/// node exits so too: its record and line are left for the next host.
pub(super) const EXIT_LEFT_OPEN: u8 = 3;

/// What `host --launcher integrator` says: that launcher is agentfs's own.
const RESERVED: &str = "--launcher integrator is reserved: it is the launcher of agentfs's own \
     restores, reverts and patches; give the host another launcher id";

/// `agentfs host`'s flags.
#[derive(clap::Args)]
pub struct HostArgs {
    /// The launcher its clients and forks are recorded under (a launcher
    /// id): what a restarted host rebinds by. `integrator` is reserved
    /// (exit 2).
    #[arg(long)]
    pub launcher: String,
    /// A guard: refuse, before any write, a state area whose volume has
    /// another name.
    #[arg(long, env = "AGENTFS_VOLUME")]
    pub volume: String,
    /// How long a drained stop may spend on a last push of what is built
    /// to each mirrored remote that lacks it; 0s skips it. A stop with
    /// views open (exit 3) makes no last push.
    #[arg(long, default_value = "5s", value_parser = agentfs_contracts::units::duration_arg)]
    pub push_grace: std::time::Duration,
    /// A remote-backed volume: the remote of its settings (`--include`)
    /// that is its home. The host then serves the volume's cache under
    /// `--cache`, laid out from the home on the plugin's `publish` and
    /// removed on its `unpublish` once the home holds every recorded
    /// change; `--state` is not read.
    #[arg(long, value_name = "REMOTE", requires_all = ["volume_id", "cache"])]
    pub home: Option<String>,
    /// With `--home`: the volume's id, as its claim carries it.
    #[arg(long, value_name = "UUID", requires = "home")]
    pub volume_id: Option<String>,
    /// With `--home`: the plugin's node state directory (an absolute
    /// path), whose `caches/<id>/` is the volume's cache and `locks/<id>`
    /// its lock (exit 75 while another host holds it).
    #[arg(long, value_name = "ROOT", requires = "home")]
    pub cache: Option<PathBuf>,
    /// With `--home`: an operator settings file a laid-out cache includes
    /// (an absolute path); repeatable, as `init --include`.
    #[arg(long = "include", value_name = "FILE", requires = "home")]
    pub includes: Vec<PathBuf>,
    /// With `--home`: the operator's `info/exclude` a laid-out cache
    /// installs (as the CSI driver gives it from the claim's settings).
    #[arg(long, value_name = "FILE", requires = "home")]
    pub exclude: Option<PathBuf>,
    /// With `--home`: the operator's `info/attributes` a laid-out cache
    /// installs before it reads each file's form.
    #[arg(long, value_name = "FILE", requires = "home")]
    pub attributes: Option<PathBuf>,
    /// A mirror the starter left out of this start, its remote not read
    /// and no copy of it on the node, as `REMOTE=KIND` (the refusal's
    /// kind); repeatable. Each is exported as `agentfs.remote.dropped`
    /// for the host's life: the host records without it.
    #[arg(long = "dropped-remote", value_name = "REMOTE=KIND")]
    pub dropped_remotes: Vec<DroppedRemote>,
    /// The mark that says the state area's disk is mounted and may be
    /// opened: held until the host ends, and refused (exit 75, nothing read
    /// or written) where it is not there. A host given it ends by itself
    /// once recording has stopped, its views left stale (exit 1), so that
    /// its starter can mount the disk afresh. The CSI driver gives it for a
    /// volume on a disk of its own.
    #[arg(long, value_name = "FILE", conflicts_with = "home")]
    pub open_mark: Option<PathBuf>,
    #[command(flatten)]
    pub pod: PodArgs,
}

/// The host's own triggers: each connection to its control socket, and
/// each line read on it.
pub(super) enum Line {
    /// A connection accepted: the hello goes on it, and it is the one
    /// replies go to until it ends.
    Connected { conn: u64, stream: UnixStream },
    Request {
        conn: u64,
        request: Envelope<Request>,
    },
    /// The last line read on its connection: the host ends that
    /// connection and goes on serving.
    Malformed { conn: u64, error: String },
    /// The connection ended (EOF, a read error, or the host ended it after
    /// a failed write): the host goes on serving.
    Disconnected { conn: u64 },
}

/// The standard input, when it is a listening Unix stream socket: taken off
/// fd 0 by a close-on-exec copy, so no child of the host inherits it.
pub(super) fn control_listener() -> Option<Listener> {
    let stdin = std::io::stdin();
    let fd = stdin.as_fd().try_clone_to_owned().ok()?;
    Listener::from_inherited(fd).ok()
}

/// One thread: accepts a connection, sends `Connected`, its lines, then
/// `Disconnected` at its end, and only then accepts the next. A malformed
/// line is the last one read on its connection, which ends; the host goes
/// on serving. A failed accept stops the host.
///
/// # Errors
///
/// The thread not started.
pub(super) fn serve_connections(
    listener: Listener,
    sender: mpsc::Sender<Trigger<Line>>,
) -> Result<()> {
    std::thread::Builder::new()
        .name("host-control".into())
        .spawn(move || {
            let mut conn: u64 = 0;
            loop {
                let stream = match listener.accept() {
                    Ok(Some(stream)) => stream,
                    Ok(None) => return,
                    Err(e) => {
                        eprintln!("error: accepting a control connection: {e}");
                        let _ = sender.send(Trigger::Stop);
                        return;
                    }
                };
                conn += 1;
                let reader = match stream.try_clone() {
                    Ok(reader) => reader,
                    Err(e) => {
                        eprintln!("error: a control connection: {e}");
                        continue;
                    }
                };
                // The receiver goes only once the loop has ended.
                if sender
                    .send(Trigger::Own(Line::Connected { conn, stream }))
                    .is_err()
                {
                    return;
                }
                for line in BufReader::new(reader).lines() {
                    let Ok(line) = line else { break };
                    let (trigger, last) = match serde_json::from_str::<Envelope<Request>>(&line) {
                        Ok(request) => (Line::Request { conn, request }, false),
                        Err(e) => (
                            Line::Malformed {
                                conn,
                                error: e.to_string(),
                            },
                            true,
                        ),
                    };
                    if sender.send(Trigger::Own(trigger)).is_err() {
                        return;
                    }
                    if last {
                        break;
                    }
                }
                if sender
                    .send(Trigger::Own(Line::Disconnected { conn }))
                    .is_err()
                {
                    return;
                }
            }
        })
        .context("starting the control thread")?;
    Ok(())
}

/// `agentfs host`: the control socket checked before the state area is
/// touched; then the volume checked, its operator settings logged, the
/// volume staged and its domains restored as `--launcher`, and the view
/// host started; then each connection served, [`Hello`] first, until a
/// stop. Exits 0 once the volume is released, 1 for a refusal at boot or a
/// stopped actor, 2 without a listening control socket,
/// 3 when stopped with views open (left stale), 75 while another process
/// holds the volume. At each status it makes itself (0, 1, 2, 3) the host
/// leaves no process holding the volume's lease, so the lease is free when
/// its exit is reaped (docs/library/filesystem.md, "Exit status").
///
/// # Errors
///
/// A refusal or failure, before or while serving.
pub fn host(state: &Path, args: HostArgs, minter: Minter) -> Result<ExitCode> {
    if args.launcher == IntegratorCap::LAUNCHER {
        eprintln!("error: {RESERVED}");
        return Ok(ExitCode::from(EXIT_USAGE));
    }
    let Some(control) = control_listener() else {
        eprintln!(
            "error: agentfs host is run by a starter that hands it a listening Unix stream \
             socket as its standard input, its control socket"
        );
        return Ok(ExitCode::from(EXIT_USAGE));
    };
    let at = context(&args.pod)?;
    let launcher = LauncherId::parse(&args.launcher).context("reading --launcher")?;
    if args.home.is_some() {
        return super::home::host(&args, control, launcher, at, minter);
    }
    if let Err(refused) = super::hold_open_mark(args.open_mark.as_deref()) {
        return Ok(refused);
    }
    let volume = match found(state)? {
        Ok(volume) => volume,
        Err(code) => return Ok(code),
    };
    guard(&volume.name, &args.volume)?;
    let boot = settings::at_boot(state, &[])?;
    let otel = crate::otel::init(volume.name.as_str(), &Identity::of_pod(&args.pod));
    telemetry::observe_process(otel.meter(), &boot.not_built);
    telemetry::observe_dropped_remotes(otel.meter(), &args.dropped_remotes);
    let by = IntegratorCap::mint(&minter);
    let cap = LaunchCap::mint(&minter, launcher, LaunchScope::Root);
    let launcher = super::launcher(minter, cap, at);
    let hold = serving::fetch_hold(args.open_mark.is_some());
    let staged =
        match serving::stage::<Line>(state, launcher, &by, &boot.settings, &hold, |domains| {
            super::observe_history(otel.meter(), domains);
        })? {
            Ok(staged) => staged,
            Err(code) => return Ok(code),
        };
    let _gauges = super::observe_volume(otel.meter(), &staged.domains, staged.patches.clone())?;
    let (mut serving, sender) = Serving::start(staged, state, None)?;
    super::inbox_watch::start(
        state,
        &Prefix::of(&volume.name),
        &boot.settings,
        sender.clone(),
    )?;
    let _files = super::observe_open_files(otel.meter(), serving.open_files());
    let mut driver = HostDriver::new(false, volume.name.clone(), volume.id);
    serve_connections(control, sender)?;
    if args.open_mark.is_some() {
        serving.leave_when_stopped();
    }
    serving.run(&mut driver)?;
    if serving.left() {
        let failed = serving.stopped();
        let open = serving.abandon();
        let why = if failed { "recording has " } else { "" };
        eprintln!(
            "{why}stopped with {open} view(s) open: each mount is left stale (ENOTCONN) and its \
             client attached, for the next host to rebind and stack over"
        );
        drop(otel);
        return Ok(if failed {
            ExitCode::FAILURE
        } else {
            ExitCode::from(EXIT_LEFT_OPEN)
        });
    }
    let finished = serving.finish(args.push_grace);
    drop(otel);
    finished?;
    Ok(ExitCode::SUCCESS)
}

/// A view the parent opened, by where it is mounted.
struct OpenView {
    view: ViewId,
    tree: TreeId,
    label: ClientLabel,
    access: Access,
    /// Its mount, client and keyed fork ([`Resources::of_view`] of the
    /// request that opened it): what it holds while its close is pending.
    holds: Resources,
}

/// A `close` whose view has not ended.
struct Closing {
    /// Each close of it asked, by connection and id: a close repeated on a
    /// later connection is answered there too.
    replies: Vec<(u64, u64)>,
    holds: Resources,
}

/// The host's part of the shared loop: each request answered by its id, on
/// the connection that asked. The ids in flight are those of `closing` and
/// `waiting`: every other request is answered within the trigger that
/// brought it.
pub(super) struct HostDriver {
    /// A remote-backed volume's host: `publish` and `unpublish` are its,
    /// and every stop leaves.
    home: bool,
    /// What each hello names.
    volume: VolumeName,
    id: VolumeId,
    /// The connection served now, by number: the one replies go to.
    current: Option<(u64, UnixStream)>,
    open: BTreeMap<PathBuf, OpenView>,
    /// Each close whose view has not ended: who asked and what the view
    /// holds.
    closing: BTreeMap<ViewId, Closing>,
    /// Requests waiting on a closing view's resources, in arrival order,
    /// each with its connection.
    waiting: VecDeque<(u64, Envelope<Request>)>,
    stopping: bool,
}

/// Whether a stop leaves the views mounted rather than draining: some view
/// is open and the actor still records (a stopped actor's views are closed,
/// as nothing more can be recorded through them).
fn leaves(home: bool, serving: &mut Serving<Line>) -> bool {
    home || (!serving.views.is_empty() && !serving.stopped())
}

/// Whether `request` is one of the views' (`open`, `close`, `reconcile`,
/// `fork_*`), which a remote-backed host answers only while it serves.
fn of_views(request: &Request) -> bool {
    !matches!(
        request,
        Request::Publish { .. } | Request::Unpublish | Request::Stop
    )
}

fn refused(kind: RefusalKind, message: impl ToString) -> Reply {
    Reply::Refused(Refusal {
        kind,
        message: message.to_string(),
    })
}

impl Driver<Line> for HostDriver {
    fn stopping(&mut self, serving: &mut Serving<Line>) {
        self.stopping = true;
        if leaves(self.home, serving) {
            serving.leave();
        }
    }

    fn view_ended(&mut self, serving: &mut Serving<Line>, view: ViewId) {
        self.open.retain(|_, open| open.view != view);
        if let Some(closing) = self.closing.remove(&view) {
            for (conn, id) in closing.replies {
                self.write(serving, conn, id, Reply::Closed);
            }
            // Each waiting request again, in arrival order: answered now
            // unless it still waits.
            for (conn, request) in std::mem::take(&mut self.waiting) {
                self.arrive(serving, conn, request);
            }
        }
    }

    fn own(&mut self, serving: &mut Serving<Line>, trigger: Line) {
        match trigger {
            Line::Connected { conn, stream } => {
                self.current = Some((conn, stream));
                let hello = Hello {
                    v: HOST_PROTOCOL,
                    volume: self.volume.clone(),
                    id: self.id,
                    views: self.served(),
                };
                self.write_line(conn, &hello);
            }
            Line::Request { conn, .. } if !self.serves(conn) => {}
            Line::Request { conn, request } if self.in_flight(conn, request.id) => {
                self.end(conn, &format!("id {} is already in flight", request.id));
            }
            Line::Request { conn, request } => self.arrive(serving, conn, request),
            Line::Malformed { conn, error } => self.end(conn, &error),
            Line::Disconnected { conn } => {
                if self.current.as_ref().is_some_and(|(c, _)| *c == conn) {
                    self.current = None;
                }
            }
        }
    }

    /// A remote-backed host's views began, or can no longer be, served:
    /// the held requests again, in arrival order.
    fn serving_changed(&mut self, serving: &mut Serving<Line>) {
        if !self.waiting.is_empty() && (serving.serves() || serving.cannot_serve()) {
            for (conn, request) in std::mem::take(&mut self.waiting) {
                self.arrive(serving, conn, request);
            }
        }
    }
}

impl HostDriver {
    /// The driver of the host of `volume` (`id`); `home`: a remote-backed
    /// volume's. Writes the hello on each `Connected`; replies only to the
    /// connection that asked; a failed write ends that connection only.
    pub(super) fn new(home: bool, volume: VolumeName, id: VolumeId) -> Self {
        Self {
            home,
            volume,
            id,
            current: None,
            open: BTreeMap::new(),
            closing: BTreeMap::new(),
            waiting: VecDeque::new(),
            stopping: false,
        }
    }

    /// The views served now, as the hello lists them.
    fn served(&self) -> Vec<ServedView> {
        self.open
            .iter()
            .map(|(at, open)| ServedView {
                at: at.clone(),
                tree: open.tree,
                label: open.label.clone(),
                read_only: open.access == Access::ReadOnly,
            })
            .collect()
    }

    /// Whether `conn` is the connection served now: a request read on a
    /// connection the host has ended is not answered.
    fn serves(&self, conn: u64) -> bool {
        self.current.as_ref().is_some_and(|(c, _)| *c == conn)
    }

    /// Ends connection `conn` after a line the protocol refuses (`why`): a
    /// malformed line, or an id already in flight. The host goes on serving
    /// its views, and the next connection gets its hello; a request of
    /// `conn` already in flight is still carried out, its reply dropped.
    fn end(&mut self, conn: u64, why: &str) {
        eprintln!(
            "error: host request on connection {conn}: {why}; the connection is ended, the host \
             serves on"
        );
        if self.serves(conn)
            && let Some((_, stream)) = self.current.take()
        {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    /// Whether a request of connection `conn` with `id` is unanswered: its
    /// view closing, or it waiting.
    fn in_flight(&self, conn: u64, id: u64) -> bool {
        self.closing
            .values()
            .any(|closing| closing.replies.contains(&(conn, id)))
            || self
                .waiting
                .iter()
                .any(|(c, request)| *c == conn && request.id == id)
    }

    /// Whether `request` waits: a closing view holds a resource it names,
    /// or a request already waiting names one (each resource's requests in
    /// arrival order). A `reconcile` names nothing, but also waits for the
    /// opens before it: it ends the clients no live view uses, and a
    /// waiting open is about to bind one.
    /// A remote-backed host's view request waits too until its views are
    /// served, or can no longer be.
    fn waits(&self, serving: &Serving<Line>, request: &Request) -> bool {
        if of_views(request) && !serving.serves() && !serving.cannot_serve() {
            return true;
        }
        let names = request.names();
        self.closing
            .values()
            .any(|closing| names.overlaps(&closing.holds))
            || self.waiting.iter().any(|(_, earlier)| {
                names.overlaps(&earlier.body.names())
                    || (matches!(request, Request::Reconcile)
                        && matches!(earlier.body, Request::Open(_)))
            })
    }

    /// A request of connection `conn` that has arrived, or is looked at
    /// again: queued while it waits, else answered.
    fn arrive(&mut self, serving: &mut Serving<Line>, conn: u64, request: Envelope<Request>) {
        if self.waits(serving, &request.body) {
            self.waiting.push_back((conn, request));
        } else {
            self.handle(serving, conn, request);
        }
    }

    /// Writes one reply, with its request's id, to the connection that
    /// asked; a connection that has ended gets none.
    fn write(&mut self, _serving: &mut Serving<Line>, conn: u64, id: u64, body: Reply) {
        self.write_line(conn, &Envelope { id, body });
    }

    /// Writes one line to connection `conn`, if it is the one served now. A
    /// failed write ends that connection only: the reader then sees its end.
    fn write_line(&mut self, conn: u64, value: &impl serde::Serialize) {
        let Some((current, stream)) = self.current.as_mut() else {
            return;
        };
        if *current != conn {
            return;
        }
        let written = serde_json::to_string(value)
            .map_err(std::io::Error::from)
            .and_then(|line| writeln!(stream, "{line}"));
        if let Err(e) = written {
            eprintln!("error: host reply: {e}; the connection is ended, the host serves on");
            let _ = stream.shutdown(Shutdown::Both);
            self.current = None;
        }
    }

    /// A stop of the host's own: the `stop` request.
    fn stop(&mut self, serving: &mut Serving<Line>) {
        if !self.stopping {
            self.stopping = true;
            if leaves(self.home, serving) {
                serving.leave();
            } else {
                serving.stop();
            }
        }
    }

    /// Answers `request` on connection `conn`; a `close` of an open view
    /// answers once it ends; a `stop` answers `stopping`, then stops.
    fn handle(&mut self, serving: &mut Serving<Line>, conn: u64, request: Envelope<Request>) {
        let Envelope { id, body: request } = request;
        if matches!(request, Request::Stop) {
            self.write(serving, conn, id, Reply::Stopping);
            self.stop(serving);
            return;
        }
        if !of_views(&request) {
            return self.phase(serving, conn, id, request);
        }
        let reply = if self.stopping {
            Some(refused(
                RefusalKind::Draining,
                "the volume is draining: no more requests",
            ))
        } else if serving.cannot_serve() {
            Some(refused(
                RefusalKind::NotServing,
                "the volume's cache is leaving, fenced or removed: its views are not served",
            ))
        } else if serving.stopped() {
            self.stop(serving);
            Some(refused(
                RefusalKind::Stopped,
                "the volume has stopped after a recording failure; restart the host",
            ))
        } else {
            match request {
                Request::Open(request) => Some(self.open(serving, request)),
                Request::Close { at } => self.close(serving, conn, id, &at),
                Request::Reconcile => {
                    let live: ClientSet = serving.views.values().cloned().collect();
                    let ended = serving.domains().reconcile(&live);
                    serving.domains().settle();
                    self.fork_ended(serving);
                    Some(Reply::Reconciled { ended })
                }
                Request::ForkCreate {
                    upstream,
                    key,
                    settings,
                } => Some(fork_create(serving, &upstream, key, settings)),
                Request::ForkEnd { key } => Some(fork_end(serving, &key)),
                Request::Publish { .. } | Request::Unpublish | Request::Stop => None,
            }
        };
        let ended = matches!(reply, Some(Reply::Ended));
        if let Some(reply) = reply {
            self.write(serving, conn, id, reply);
        }
        if ended {
            self.fork_ended(serving);
        }
    }

    /// A remote-backed host told that a fork may have ended; its failure
    /// ends the loop.
    fn fork_ended(&mut self, serving: &mut Serving<Line>) {
        if let Err(e) = serving.fork_ended(self) {
            serving.fail(e);
        }
    }

    /// `publish` and `unpublish`: a remote-backed host's phase stepped and
    /// answered at once (`Reply::Phase`), then the step's work carried out;
    /// a node-homed host refuses them (`NotHome`). A host that failed ends
    /// the loop with no reply: the plugin restarts it.
    fn phase(&mut self, serving: &mut Serving<Line>, conn: u64, id: u64, request: Request) {
        if self.stopping {
            return self.write(
                serving,
                conn,
                id,
                refused(
                    RefusalKind::Draining,
                    "the volume is draining: no more requests",
                ),
            );
        }
        let Some(host) = serving.home_host() else {
            return self.write(
                serving,
                conn,
                id,
                refused(
                    RefusalKind::NotHome,
                    "this volume has no home: publish and unpublish are a remote-backed host's",
                ),
            );
        };
        let turn = match request {
            Request::Publish { pod } => host.publish(pod),
            _ => host.unpublish(),
        };
        let mut turn = match turn {
            Ok(turn) => turn,
            Err(e) => return serving.fail(anyhow::Error::new(e).context("the cache's phase")),
        };
        if let Some(answer) = turn.answer.take() {
            self.write(
                serving,
                conn,
                id,
                Reply::Phase {
                    record: answer.record.map(Box::new),
                    answer: answer.answer,
                },
            );
        }
        if let Err(e) = serving.home_turn(self, turn) {
            serving.fail(e);
        }
    }

    /// `open`: the view of an open tree at `at`, its client rebound or
    /// attached with the request's pod context, stacked over a stale mount
    /// of its own source.
    fn open(&mut self, serving: &mut Serving<Line>, request: ViewRequest) -> Reply {
        let tree = match resolve(serving, &request.tree) {
            Ok(tree) => tree,
            Err(refusal) => return refusal,
        };
        let access = if request.read_only {
            Access::ReadOnly
        } else {
            Access::ReadWrite
        };
        if let Some(open) = self.open.get(&request.at) {
            return if open.tree == tree && open.label == request.label && open.access == access {
                Reply::Opened {
                    tree,
                    stacked: false,
                }
            } else {
                refused(
                    RefusalKind::Occupied,
                    format!(
                        "a view of {} is open at {} with another label or access",
                        open.tree,
                        request.at.display()
                    ),
                )
            };
        }
        let binding =
            match serving
                .domains()
                .bind(tree, request.label.clone(), access, request.pod.clone())
            {
                Ok(binding) => binding,
                Err(refusal) => return client_refusal(&refusal),
            };
        let client = binding.client.clone();
        let holds = Resources::of_view(&request.at, &request.label, &request.tree);
        let options = MountOptions {
            allow_other: true,
            over_stale: true,
        };
        match serving.open(&request.at, binding, options) {
            Ok((view, stacked)) => {
                self.open.insert(
                    request.at,
                    OpenView {
                        view,
                        tree,
                        label: request.label,
                        access,
                        holds,
                    },
                );
                Reply::Opened { tree, stacked }
            }
            Err(e) => {
                serving.domains().detach_all(&[client]);
                let kind = match e {
                    OpenError::View(ViewError::Stale { .. }) => RefusalKind::Stale,
                    OpenError::View(ViewError::MountFailed(_) | ViewError::UnknownSession)
                    | OpenError::Credential(_) => RefusalKind::MountFailed,
                };
                refused(kind, format!("mounting {}: {e}", request.at.display()))
            }
        }
    }

    /// `close`: an unknown mount point is closed already; an open view's
    /// reply, with the request's `id` on `conn`, waits for its end, and the
    /// view's resources are held until then. A view already closing (its
    /// close asked on a connection that ended) is not closed again: this
    /// close is answered at its end too.
    fn close(
        &mut self,
        serving: &mut Serving<Line>,
        conn: u64,
        id: u64,
        at: &Path,
    ) -> Option<Reply> {
        let Some(open) = self.open.get(at) else {
            return Some(Reply::Closed);
        };
        if let Some(closing) = self.closing.get_mut(&open.view) {
            closing.replies.push((conn, id));
            return None;
        }
        self.closing.insert(
            open.view,
            Closing {
                replies: vec![(conn, id)],
                holds: open.holds.clone(),
            },
        );
        serving.close(open.view);
        None
    }
}

/// The tree a request names: the root, or the open fork under a key (never
/// made here).
fn resolve(serving: &mut Serving<Line>, tree: &TreeRef) -> Result<TreeId, Reply> {
    let key = match tree {
        TreeRef::Root => return Ok(TreeId::Root),
        TreeRef::Fork(key) => key,
    };
    match serving.domains().keyed(key) {
        Some((tree, ForkPhase::Open)) => Ok(tree),
        Some(_) => Err(refused(
            RefusalKind::KeyEnded,
            format!("the fork under {key} has ended; use a new key"),
        )),
        None => Err(refused(
            RefusalKind::KeyUnknown,
            format!("no fork under {key}"),
        )),
    }
}

/// `fork_create`: the open fork under `key`, or a new fork of `upstream`.
fn fork_create(
    serving: &mut Serving<Line>,
    upstream: &TreeRef,
    key: ForkKey,
    settings: ForkSettings,
) -> Reply {
    let upstream = match resolve(serving, upstream) {
        Ok(tree) => tree,
        Err(refusal) => return refusal,
    };
    match serving.domains().fork(upstream, Some(key), settings) {
        Ok(tree) => Reply::Forked { tree },
        Err(refusal) => tree_refusal(&refusal),
    }
}

/// `fork_end`: the keyed fork ends, and drops once nothing holds it.
fn fork_end(serving: &mut Serving<Line>, key: &ForkKey) -> Reply {
    match serving.domains().end_keyed(key) {
        Ok(()) => {
            serving.domains().settle();
            Reply::Ended
        }
        Err(refusal) => tree_refusal(&refusal),
    }
}

/// A Trees refusal as the parent reads it.
fn tree_refusal(refusal: &TreeError) -> Reply {
    let kind = match refusal {
        TreeError::NestedNotBuilt => RefusalKind::NestedNotBuilt,
        TreeError::ApprovalNotBuilt => RefusalKind::ApprovalNotBuilt,
        TreeError::Ended => RefusalKind::KeyEnded,
        TreeError::KeyUnknown | TreeError::UpstreamUnknown | TreeError::ForkUnknown => {
            RefusalKind::KeyUnknown
        }
        // A row that could not be recorded: nothing more is, until the
        // volume is reopened.
        TreeError::NotPermitted | TreeError::Io(_) | TreeError::Stopped => RefusalKind::Stopped,
        // `Trees::create_at`'s alone, which only the integrator calls: a
        // host's create never answers it.
        TreeError::NotOnLine(_) => RefusalKind::Stopped,
    };
    refused(kind, refusal)
}

/// A Clients refusal as the parent reads it.
fn client_refusal(refusal: &ClientError) -> Reply {
    let kind = match refusal {
        ClientError::ForkTaken => RefusalKind::ForkTaken,
        ClientError::TreeUnknown => RefusalKind::KeyEnded,
        ClientError::Draining => RefusalKind::Draining,
        ClientError::Stopped | ClientError::NotDurable(_) => RefusalKind::Stopped,
        // The view could not be served: no client was bound.
        ClientError::NotPermitted | ClientError::UnknownClient | ClientError::NotItsLauncher => {
            RefusalKind::MountFailed
        }
    };
    refused(kind, refusal)
}
