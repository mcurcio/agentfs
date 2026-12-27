//! Starting the `agentfs` children of the node's two agentfs pods
//! (docs/csi.md): the node plugin's `agentfs init` per CreateVolume (and per
//! static PV adopted), and the host keeper's `agentfs host` per volume in use
//! on the node, whose standard input is a listening control socket its
//! starter binds and hands over ([`ProcessSpec::control`]); the supervisor
//! connects to it ([`crate::host_client`]).
//!
//! Every child is spawned from one thread that lives as long as the
//! launcher, with `PR_SET_PDEATHSIG` set to SIGTERM: the signal comes when
//! the thread that forked a child ends, so a child never outlives its
//! launcher, and a tokio worker thread ending never takes a child with it.
//! Each child leads a session of its own, and an exit is reported only once
//! no process of that session is left, or [`LEFT_BEHIND`] after they were
//! killed: a host that was killed leaves its `git` children running, which
//! still write the volume's state.
//!
//! A child per volume follows the FUSE CSI drivers' practice (one FUSE
//! daemon per volume in its own process), so a crashed host never takes the
//! gRPC server down. The children's output is forwarded line by line to the
//! plugin's stderr with a `[host <volume>]` or `[init <handle>]` prefix; the
//! last [`RECENT_LINES`] are kept for error messages.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::fmt;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::Duration;

use agentfs_contracts::host::DroppedRemote;
use agentfs_contracts::name::{RemoteName, VolumeName};
use agentfs_contracts::volume::VolumeId;
use agentfs_os::listening_socket::Listener;
use rustix::process::{Pid, Signal};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::watch;

use crate::layout::Layout;
use crate::params::VolumeParams;

/// How many of a child's last output lines are kept.
pub const RECENT_LINES: usize = 20;

/// The launcher id the hosts record their clients under: what a restarted
/// host rebinds them by.
pub const LAUNCHER_ID: &str = "csi";

/// A child to start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessSpec {
    /// The log prefix, without brackets: `host <volume>`.
    pub label: String,
    /// Arguments after the program.
    pub args: Vec<OsString>,
    /// Variables set for the child, after every inherited `AGENTFS_*` one
    /// is removed.
    pub env: Vec<(OsString, OsString)>,
    /// A control socket to bind (a stale socket there removed first) and
    /// hand to the child as its standard input; none: `/dev/null`.
    pub control: Option<PathBuf>,
}

/// How a child ended. On the wire in the host keeper's exit events
/// (`crate::keeper_protocol::HostExited`): `{"code":0}`, `{"signal":9}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Exit {
    Code(i32),
    Signal(i32),
}

impl From<ExitStatus> for Exit {
    fn from(status: ExitStatus) -> Self {
        match (status.code(), status.signal()) {
            (Some(code), _) => Self::Code(code),
            (None, Some(signal)) => Self::Signal(signal),
            (None, None) => Self::Code(-1),
        }
    }
}

impl fmt::Display for Exit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Code(code) => write!(f, "exit code {code}"),
            Self::Signal(9) => f.write_str("killed by SIGKILL"),
            Self::Signal(15) => f.write_str("killed by SIGTERM"),
            Self::Signal(n) => write!(f, "killed by signal {n}"),
        }
    }
}

/// How long an exit waits for what its child left behind to end, once
/// killed: only a stalled disk keeps a killed process longer.
const LEFT_BEHIND: Duration = Duration::from_secs(10);

/// The last lines a child printed.
pub type RecentLog = Arc<Mutex<VecDeque<String>>>;

/// The recent output of a child, one line per line.
pub fn recent(log: &RecentLog) -> String {
    log.lock()
        .map(|l| l.iter().cloned().collect::<Vec<_>>().join("\n"))
        .unwrap_or_default()
}

/// A started child.
#[derive(Debug)]
pub struct Spawned {
    pub pid: u32,
    /// `Some` once the child has exited.
    pub exited: watch::Receiver<Option<Exit>>,
    pub recent_log: RecentLog,
}

/// Starts and signals children. A trait so tests can fake processes.
pub trait Launcher: Send + Sync + 'static {
    /// Starts a child. Called within a tokio runtime. With
    /// [`ProcessSpec::control`], the child's standard input is a listening
    /// socket at that path: a connect made at once queues until the child
    /// accepts it.
    fn spawn(&self, spec: ProcessSpec) -> io::Result<Spawned>;
    /// Sends `signal` to a child.
    fn signal(&self, pid: u32, signal: Signal) -> io::Result<()>;
}

/// A command to start on the spawner thread, and where its child goes.
type SpawnRequest = (Command, mpsc::Sender<io::Result<Child>>);

/// Runs the `agentfs` binary.
#[derive(Debug, Clone)]
pub struct AgentfsLauncher {
    pub bin: PathBuf,
    /// The one thread every child is spawned from, made at the first spawn
    /// in the runtime of that call; it ends once every clone of the
    /// launcher is gone.
    spawner: Arc<OnceLock<mpsc::Sender<SpawnRequest>>>,
}

impl AgentfsLauncher {
    /// A launcher of `bin`.
    pub fn new(bin: impl Into<PathBuf>) -> Self {
        Self {
            bin: bin.into(),
            spawner: Arc::default(),
        }
    }

    /// Spawns `cmd` on the spawner thread, which enters this call's
    /// runtime, so the child is reaped by it.
    fn spawn_on_thread(&self, cmd: Command) -> io::Result<Child> {
        let spawner = match self.spawner.get() {
            Some(spawner) => spawner.clone(),
            None => {
                let (tx, rx) = mpsc::channel::<SpawnRequest>();
                let handle = tokio::runtime::Handle::current();
                std::thread::Builder::new()
                    .name("agentfs-spawner".into())
                    .spawn(move || {
                        let _entered = handle.enter();
                        for (mut cmd, reply) in rx {
                            let _ = reply.send(cmd.spawn());
                        }
                    })?;
                // Another call may have made one first: the loser's thread
                // ends at once, its sender dropped here.
                let _ = self.spawner.set(tx);
                self.spawner
                    .get()
                    .cloned()
                    .ok_or_else(|| io::Error::other("no spawner thread"))?
            }
        };
        let (reply, child) = mpsc::channel();
        spawner
            .send((cmd, reply))
            .map_err(|_| io::Error::other("the spawner thread ended"))?;
        child
            .recv()
            .map_err(|_| io::Error::other("the spawner thread ended"))?
    }
}

impl Launcher for AgentfsLauncher {
    fn spawn(&self, spec: ProcessSpec) -> io::Result<Spawned> {
        let mut cmd = Command::new(&self.bin);
        cmd.args(&spec.args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        match &spec.control {
            Some(path) => {
                match std::fs::remove_file(path) {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                    _ => {}
                }
                let listener: OwnedFd = Listener::bind(path)?.hand_over()?;
                cmd.stdin(Stdio::from(listener));
            }
            None => {
                cmd.stdin(Stdio::null());
            }
        }
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("AGENTFS_") {
                cmd.env_remove(key);
            }
        }
        cmd.envs(spec.env.iter().map(|(k, v)| (k, v)));
        let parent = rustix::process::getpid();
        // SAFETY: between fork and exec the closure makes three system calls
        // and allocates nothing.
        unsafe {
            cmd.pre_exec(move || {
                rustix::process::set_parent_process_death_signal(Some(Signal::TERM))?;
                // The parent gone before the signal was armed: never run
                // orphaned.
                if rustix::process::getppid() != Some(parent) {
                    return Err(io::Error::from(rustix::io::Errno::SRCH));
                }
                rustix::process::setsid()?;
                Ok(())
            });
        }
        // The listener's descriptor goes with `cmd`, dropped on the spawner
        // thread once the child is started: only the child holds it then.
        let mut child = self.spawn_on_thread(cmd)?;
        let pid = child.id().unwrap_or(0);
        let recent: RecentLog = Arc::new(Mutex::new(VecDeque::with_capacity(RECENT_LINES)));
        let label = Arc::new(spec.label);
        let mut readers = Vec::new();
        if let Some(out) = child.stdout.take() {
            readers.push(tokio::spawn(forward(out, label.clone(), recent.clone())));
        }
        if let Some(err) = child.stderr.take() {
            readers.push(tokio::spawn(forward(err, label.clone(), recent.clone())));
        }
        let (tx, rx) = watch::channel(None);
        tokio::spawn(async move {
            // Before the child is reaped, while its id still names its session.
            end_what_it_leaves(pid, &label).await;
            let exit = match child.wait().await {
                Ok(status) => Exit::from(status),
                Err(e) => {
                    eprintln!("[{label}] waiting for the process: {e}");
                    Exit::Code(-1)
                }
            };
            // Its last words before the exit is reported, when they come
            // promptly (a grandchild may hold the pipes open).
            for reader in readers {
                let _ = tokio::time::timeout(Duration::from_secs(1), reader).await;
            }
            let _ = tx.send(Some(exit));
        });
        Ok(Spawned {
            pid,
            exited: rx,
            recent_log: recent,
        })
    }

    fn signal(&self, pid: u32, signal: Signal) -> io::Result<()> {
        let pid = i32::try_from(pid)
            .ok()
            .and_then(Pid::from_raw)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "bad pid"))?;
        rustix::process::kill_process(pid, signal).map_err(io::Error::from)
    }
}

/// Waits for the exit of the child `pid`, unreaped, then ends every process
/// left in its session.
async fn end_what_it_leaves(pid: u32, label: &str) {
    let (done, ended) = tokio::sync::oneshot::channel();
    // A thread of its own: the wait lasts as long as the child, and must not
    // hold the runtime's end.
    let waiting = std::thread::Builder::new()
        .name("agentfs-exit".into())
        .spawn(move || {
            let left = agentfs_os::inherited_lock::exited(pid).and_then(|()| {
                let leader = i32::try_from(pid).ok().and_then(Pid::from_raw);
                leader.map_or(Ok(0), |leader| {
                    agentfs_os::session::end(leader, LEFT_BEHIND)
                })
            });
            let _ = done.send(left);
        });
    let left = match waiting {
        Ok(_) => ended.await.unwrap_or(Ok(0)),
        Err(e) => Err(e),
    };
    match left {
        Ok(0) => {}
        Ok(left) => eprintln!(
            "[{label}] {left} process(es) it started have not ended {} s after SIGKILL",
            LEFT_BEHIND.as_secs()
        ),
        Err(e) => eprintln!("[{label}] ending the processes it left: {e}"),
    }
}

async fn forward(stream: impl AsyncRead + Unpin, label: Arc<String>, recent: RecentLog) {
    let mut lines = BufReader::new(stream).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        eprintln!("[{label}] {line}");
        push_line(&recent, line);
    }
}

/// Keeps the last [`RECENT_LINES`] lines.
pub fn push_line(recent: &RecentLog, line: String) {
    if let Ok(mut recent) = recent.lock() {
        if recent.len() == RECENT_LINES {
            recent.pop_front();
        }
        recent.push_back(line);
    }
}

/// The identity of the pod that starts the children, from the downward API:
/// their `--namespace`, `--pod` and `--node` (the node plugin's for `agentfs
/// init`, the hosts pod's for `agentfs host`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginIdentity {
    pub namespace: String,
    pub pod: String,
    pub node: String,
}

fn os(s: impl Into<OsString>) -> OsString {
    s.into()
}

fn identity_args(plugin: &PluginIdentity) -> [OsString; 6] {
    [
        os("--namespace"),
        os(plugin.namespace.as_str()),
        os("--pod"),
        os(plugin.pod.as_str()),
        os("--node"),
        os(plugin.node.as_str()),
    ]
}

/// The state area of a volume: on its own disk, mounted at `disk`, or in
/// its volume directory.
pub fn state_of(layout: &Layout, volume: &str, disk: Option<&Path>) -> PathBuf {
    disk.map_or_else(|| layout.state(volume), |disk| disk.join("state"))
}

/// `--open-mark <disk>/agentfs.open` for a volume on a disk of its own.
fn open_mark(disk: Option<&Path>) -> Vec<OsString> {
    disk.map_or_else(Vec::new, |disk| {
        vec![
            os("--open-mark"),
            crate::helper::mark_of(disk).into_os_string(),
        ]
    })
}

/// `agentfs --state <base>/<h>/state init --volume <name> --volume-id <id>
/// [--open-mark <file>] [--include <file>]... --namespace .. --pod ..
/// --node ..`, label `init <h>`: every volume is created with its claim's
/// id and its includes in order
/// (`crate::supervisor::Supervisor::prepare`); on its own disk when it has
/// one, mounted at `disk` ([`state_of`]).
pub fn init_spec(
    layout: &Layout,
    handle: &str,
    disk: Option<&Path>,
    name: &VolumeName,
    id: VolumeId,
    includes: &[PathBuf],
    plugin: &PluginIdentity,
) -> ProcessSpec {
    let mut args = vec![
        os("--state"),
        state_of(layout, handle, disk).into_os_string(),
        os("init"),
        os("--volume"),
        os(name.as_str()),
        os("--volume-id"),
        os(id.0.hyphenated().to_string()),
    ];
    args.extend(open_mark(disk));
    for include in includes {
        args.extend([os("--include"), include.clone().into_os_string()]);
    }
    args.extend(identity_args(plugin));
    ProcessSpec {
        label: format!("init {handle}"),
        args,
        env: Vec::new(),
        control: None,
    }
}

/// `agentfs --state <base>/<v>/state host --launcher csi --volume <name>
/// [--open-mark <file>] [--dropped-remote <remote>=<kind>]... --namespace .. --pod .. --node ..`,
/// label `host <v>`, its standard input the listening socket `control`:
/// one `--dropped-remote` for each mirror the start leaves out. A volume
/// with a disk of its own is served from it, mounted at `disk`.
pub fn host_spec(
    layout: &Layout,
    volume: &str,
    disk: Option<&Path>,
    name: &VolumeName,
    plugin: &PluginIdentity,
    dropped: &[DroppedRemote],
    control: PathBuf,
) -> ProcessSpec {
    let mut args = vec![
        os("--state"),
        state_of(layout, volume, disk).into_os_string(),
        os("host"),
        os("--launcher"),
        os(LAUNCHER_ID),
        os("--volume"),
        os(name.as_str()),
    ];
    args.extend(open_mark(disk));
    for remote in dropped {
        args.extend([os("--dropped-remote"), os(remote.to_string())]);
    }
    args.extend(identity_args(plugin));
    ProcessSpec {
        label: format!("host {volume}"),
        args,
        env: Vec::new(),
        control: Some(control),
    }
}

/// `init_spec` for a remote-backed volume (`homeRemote`): the same
/// arguments (`--volume-id` the claim's id, its includes: on the chart's
/// git server the volume's own settings first) and `--home <remote>`, so
/// `agentfs init` makes the volume on its home and prints `home created
/// <id>`; the caller removes `<base>/<h>` after it.
pub fn home_init_spec(
    layout: &Layout,
    handle: &str,
    params: &VolumeParams,
    home: &RemoteName,
    plugin: &PluginIdentity,
    includes: &[PathBuf],
) -> ProcessSpec {
    let mut spec = init_spec(
        layout,
        handle,
        None,
        params.name(),
        params.id(),
        includes,
        plugin,
    );
    spec.args.extend([os("--home"), os(home.as_str())]);
    spec
}

/// A remote-backed volume's host: what its start needs, from its claim
/// record. On the wire in the host keeper's start request
/// (`crate::hosts::HostSpec`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HomeHost {
    pub home: RemoteName,
    pub id: VolumeId,
    /// What a laid-out cache includes, in order: on the chart's git server
    /// the volume's own settings, then the home's and each mirror's remote
    /// definition, then `volume.config`.
    pub includes: Vec<PathBuf>,
    /// The claim's composed `exclude` and `attributes`: the rules a
    /// laid-out cache is written with.
    pub exclude: Option<PathBuf>,
    pub attributes: Option<PathBuf>,
}

/// `host_spec` for a remote-backed volume: the same arguments (its
/// `--state` is not read) and `--home <remote> --volume-id <id> --cache
/// <node-state>`, an `--include` for each of its includes, and the
/// claim's `--exclude` and `--attributes`. The cache's phase
/// record decides what the host resumes; the plugin's `publish` names the
/// pod.
pub fn home_host_spec(
    layout: &Layout,
    volume: &str,
    name: &VolumeName,
    plugin: &PluginIdentity,
    home: &HomeHost,
    dropped: &[DroppedRemote],
    control: PathBuf,
) -> ProcessSpec {
    let mut spec = host_spec(layout, volume, None, name, plugin, dropped, control);
    spec.args.extend([
        os("--home"),
        os(home.home.as_str()),
        os("--volume-id"),
        os(home.id.0.hyphenated().to_string()),
        os("--cache"),
        layout.cache_root().as_os_str().to_os_string(),
    ]);
    for include in &home.includes {
        spec.args
            .extend([os("--include"), include.clone().into_os_string()]);
    }
    for (flag, file) in [
        ("--exclude", &home.exclude),
        ("--attributes", &home.attributes),
    ] {
        if let Some(file) = file {
            spec.args.extend([os(flag), file.clone().into_os_string()]);
        }
    }
    spec
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncWriteExt as _;

    use super::*;

    fn layout() -> Layout {
        Layout {
            base: "/b".into(),
            node_state: "/n".into(),
        }
    }

    fn strings(spec: &ProcessSpec) -> Vec<String> {
        spec.args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    fn plugin() -> PluginIdentity {
        PluginIdentity {
            namespace: "agentfs-csi".into(),
            pod: "agentfs-csi-node-x".into(),
            node: "n1".into(),
        }
    }

    /// A claim `pvc-1`, homed on `home`.
    fn params(home: Option<&str>) -> VolumeParams {
        let mut parameters = std::collections::HashMap::from([(
            "volumeName".to_owned(),
            "apps.data.{pvName}".to_owned(),
        )]);
        if let Some(home) = home {
            parameters.insert("homeRemote".into(), home.into());
        }
        VolumeParams::from_create("pvc-1", &parameters, None, Default::default()).unwrap()
    }

    /// Every volume is created with its claim's id.
    #[test]
    fn init_arguments() {
        let params = params(None);
        let id = params.handle();
        let includes = [
            PathBuf::from("/r/origin"),
            format!("/b/{id}/volume.config").into(),
        ];
        let spec = init_spec(
            &layout(),
            &id,
            None,
            params.name(),
            params.id(),
            &includes,
            &plugin(),
        );
        assert_eq!(spec.label, format!("init {id}"));
        assert!(spec.control.is_none());
        assert!(spec.env.is_empty());
        assert_eq!(
            strings(&spec).join(" "),
            format!(
                "--state /b/{id}/state init --volume apps.data.pvc-1 --volume-id {id} --include \
                 /r/origin --include /b/{id}/volume.config --namespace agentfs-csi --pod \
                 agentfs-csi-node-x --node n1"
            )
        );
    }

    #[test]
    fn host_arguments() {
        let name = VolumeName::parse("apps.data.pvc-1").unwrap();
        let spec = host_spec(
            &layout(),
            "pvc-1",
            None,
            &name,
            &plugin(),
            &[],
            "/n/run/hosts/1.sock".into(),
        );
        assert_eq!(spec.label, "host pvc-1");
        assert_eq!(spec.control, Some(PathBuf::from("/n/run/hosts/1.sock")));
        assert!(spec.env.is_empty());
        assert_eq!(
            strings(&spec).join(" "),
            "--state /b/pvc-1/state host --launcher csi --volume apps.data.pvc-1 --namespace \
             agentfs-csi --pod agentfs-csi-node-x --node n1"
        );
        // Each mirror the start leaves out, by its refusal's kind.
        let dropped = [
            DroppedRemote::new(RemoteName::parse("backup").unwrap(), "missing").unwrap(),
            DroppedRemote::new(RemoteName::parse("audit").unwrap(), "unreached").unwrap(),
        ];
        let spec = host_spec(
            &layout(),
            "pvc-1",
            None,
            &name,
            &plugin(),
            &dropped,
            "/s".into(),
        );
        assert!(
            strings(&spec).join(" ").contains(
                "--volume apps.data.pvc-1 --dropped-remote backup=missing --dropped-remote \
                 audit=unreached --namespace"
            ),
            "{:?}",
            strings(&spec)
        );
    }

    /// A volume on a disk of its own is made and served there, and nowhere
    /// but behind the disk's open mark.
    #[test]
    fn disk_arguments() {
        let name = VolumeName::parse("n").unwrap();
        let disk = Some(Path::new("/k/mount"));
        let id = VolumeId(uuid::Uuid::from_u128(1));
        let init = init_spec(&layout(), "pvc-1", disk, &name, id, &[], &plugin());
        assert!(
            strings(&init).join(" ").starts_with(&format!(
                "--state /k/mount/state init --volume n --volume-id {} --open-mark \
                 /k/mount/agentfs.open --namespace",
                id.0.hyphenated()
            )),
            "{:?}",
            strings(&init)
        );
        let host = host_spec(&layout(), "pvc-1", disk, &name, &plugin(), &[], "/s".into());
        assert!(
            strings(&host).join(" ").starts_with(
                "--state /k/mount/state host --launcher csi --volume n --open-mark \
                 /k/mount/agentfs.open --namespace"
            ),
            "{:?}",
            strings(&host)
        );
    }

    /// A remote-backed volume's children: `--home`, and the host's id,
    /// cache root and includes.
    #[test]
    fn home_arguments() {
        let name = VolumeName::parse("apps.data.pvc-1").unwrap();
        let params = params(Some("server"));
        let home = RemoteName::parse("server").unwrap();
        let init = home_init_spec(&layout(), "pvc-1", &params, &home, &plugin(), &[]);
        let args = strings(&init).join(" ");
        assert!(args.ends_with("--node n1 --home server"), "{args}");
        assert!(
            args.contains(&format!("--volume-id {}", params.handle())),
            "{args}"
        );
        let mut host = HomeHost {
            home,
            id: VolumeId(uuid::Uuid::from_u128(1)),
            includes: vec!["/r/server".into()],
            exclude: None,
            attributes: Some("/b/pvc-1/rules/attributes".into()),
        };
        let spec = home_host_spec(
            &layout(),
            "pvc-1",
            &name,
            &plugin(),
            &host,
            &[],
            "/s".into(),
        );
        assert!(spec.control.is_some());
        assert!(
            strings(&spec).join(" ").ends_with(
                "--node n1 --home server --volume-id 00000000-0000-0000-0000-000000000001 \
                 --cache /n --include /r/server --attributes /b/pvc-1/rules/attributes"
            ),
            "{:?}",
            strings(&spec)
        );
        // On the chart's git server the volume's own settings come first.
        host.includes.insert(0, "/n/homes/pvc-1.config".into());
        let spec = home_host_spec(
            &layout(),
            "pvc-1",
            &name,
            &plugin(),
            &host,
            &[],
            "/s".into(),
        );
        assert!(
            strings(&spec)
                .join(" ")
                .contains("--include /n/homes/pvc-1.config --include /r/server"),
            "{:?}",
            strings(&spec)
        );
        let init = home_init_spec(
            &layout(),
            "pvc-1",
            &params,
            &home_name(),
            &plugin(),
            &["/s/home.config".into(), "/s/volume.config".into()],
        );
        let args = strings(&init).join(" ");
        assert!(
            args.contains("--include /s/home.config --include /s/volume.config"),
            "{args}"
        );
        assert!(args.ends_with("--home agentfs-server"), "{args}");
    }

    fn home_name() -> RemoteName {
        RemoteName::parse("agentfs-server").unwrap()
    }

    #[test]
    fn exits_display() {
        assert_eq!(Exit::Code(3).to_string(), "exit code 3");
        assert_eq!(Exit::Signal(9).to_string(), "killed by SIGKILL");
        assert_eq!(Exit::Signal(6).to_string(), "killed by signal 6");
    }

    #[test]
    fn the_recent_log_keeps_the_last_lines() {
        let log: RecentLog = Arc::default();
        for i in 0..RECENT_LINES + 5 {
            push_line(&log, i.to_string());
        }
        assert_eq!(log.lock().unwrap().len(), RECENT_LINES);
        assert!(recent(&log).starts_with("5\n6"));
    }

    #[tokio::test]
    async fn a_real_child_reports_its_output_exit_and_signals() {
        // AGENTFS_* in the parent must not reach it.
        let launcher = AgentfsLauncher::new("sh");
        let spawned = launcher
            .spawn(ProcessSpec {
                label: "test".into(),
                args: vec![
                    os("-c"),
                    os("echo out; echo err >&2; echo \"v=${AGENTFS_X:-unset} y=$Y\"; exit 7"),
                ],
                env: vec![(os("Y"), os("set"))],
                control: None,
            })
            .unwrap();
        let mut exited = spawned.exited.clone();
        let exit = *exited.wait_for(Option::is_some).await.unwrap();
        assert_eq!(exit, Some(Exit::Code(7)));
        let text = recent(&spawned.recent_log);
        assert!(text.contains("out") && text.contains("err"), "{text}");
        assert!(text.contains("v=unset y=set"), "{text}");

        let sleeper = launcher
            .spawn(ProcessSpec {
                label: "sleep".into(),
                args: vec![os("-c"), os("exec sleep 30")],
                env: Vec::new(),
                control: None,
            })
            .unwrap();
        launcher.signal(sleeper.pid, Signal::KILL).unwrap();
        let mut exited = sleeper.exited.clone();
        let exit = *exited.wait_for(Option::is_some).await.unwrap();
        assert_eq!(exit, Some(Exit::Signal(9)));
    }

    /// The control socket is the child's standard input, listening: a
    /// connect made at once queues until the child accepts it, and what the
    /// child writes on the connection the parent reads.
    /// A host killed while its git runs in a process group of its own, as
    /// `PushStop::run` starts it: the exit is told once that git has ended.
    #[tokio::test]
    async fn a_killed_childs_own_children_end_before_its_exit_is_told() {
        let launcher = AgentfsLauncher::new("sh");
        let spawned = launcher
            .spawn(ProcessSpec {
                label: "killed".into(),
                args: vec![
                    os("-c"),
                    os("set -m; sleep 600 >/dev/null 2>&1 & echo \"left $!\"; wait"),
                ],
                env: Vec::new(),
                control: None,
            })
            .unwrap();
        let left = loop {
            let text = recent(&spawned.recent_log);
            // The shell may first say that it has no terminal.
            if let Some(pid) = text.lines().find_map(|line| line.strip_prefix("left ")) {
                break pid.parse::<i32>().unwrap();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        assert!(std::path::Path::new(&format!("/proc/{left}")).exists());
        launcher.signal(spawned.pid, Signal::KILL).unwrap();
        let mut exited = spawned.exited.clone();
        let exit = *exited.wait_for(Option::is_some).await.unwrap();
        assert_eq!(exit, Some(Exit::Signal(9)));
        // Gone, or a zombie its new parent has not reaped yet.
        let stat = std::fs::read_to_string(format!("/proc/{left}/stat")).unwrap_or_default();
        assert!(stat.is_empty() || stat.contains(") Z "), "{stat}");
    }

    #[tokio::test]
    async fn the_control_socket_is_the_childs_stdin() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("c.sock");
        std::fs::write(&socket, "stale").unwrap();
        let launcher = AgentfsLauncher::new("python3");
        let script = "import socket,sys\n\
            s=socket.socket(fileno=0)\n\
            c,_=s.accept()\n\
            c.sendall(b'got '+c.recv(64))\n";
        let spawned = launcher
            .spawn(ProcessSpec {
                label: "echo".into(),
                args: vec![os("-c"), os(script)],
                env: Vec::new(),
                control: Some(socket.clone()),
            })
            .unwrap();
        let mut control = tokio::net::UnixStream::connect(&socket).await.unwrap();
        control.write_all(b"hello\n").await.unwrap();
        let mut lines = tokio::io::BufReader::new(control).lines();
        assert_eq!(
            lines.next_line().await.unwrap().as_deref(),
            Some("got hello")
        );
        let mut exited = spawned.exited.clone();
        let exit = *exited.wait_for(Option::is_some).await.unwrap();
        assert_eq!(exit, Some(Exit::Code(0)));
    }

    /// A child gets SIGTERM once its launcher's spawner thread ends with
    /// the launcher.
    #[tokio::test]
    async fn a_child_ends_with_its_launcher() {
        let launcher = AgentfsLauncher::new("sh");
        let spawned = launcher
            .spawn(ProcessSpec {
                label: "sleep".into(),
                args: vec![os("-c"), os("exec sleep 30")],
                env: Vec::new(),
                control: None,
            })
            .unwrap();
        drop(launcher);
        let mut exited = spawned.exited.clone();
        let exit = *exited.wait_for(Option::is_some).await.unwrap();
        assert_eq!(exit, Some(Exit::Signal(15)));
    }
}
