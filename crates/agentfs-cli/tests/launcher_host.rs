//! `agentfs host` driven as its starter drives it (docs/library/filesystem.md,
//! "The view host command"): the real binary, a listening Unix socket handed
//! over as its standard input, one connection at a time, one JSON line per
//! request and reply. Without root: the control socket's check, the hello,
//! keyed forks and their refusals, reconcile, a dropped connection that
//! leaves the host serving, the drain at `stop`, a busy volume, the name
//! guard, the
//! not-built log, and a remote-backed volume's host (`--home`) on a home on
//! real git, from `publish` to its cache's removal (a remote's pushes and the host's refusals of a view where
//! one's credentials are: tests/cli/launcher_mirror.rs). With root and /dev/fuse (ignored by default; run by
//! ci/fuse-tests.sh with sudo): views opened with a pod context, closed,
//! landed from a fork, rebound and stacked after a kill, a fork's one
//! writer, a close held open by a file waiting alone while the requests
//! that name nothing it holds are answered by id, a view kept through a
//! dropped connection and listed by the next hello, a reply of an ended
//! connection dropped, and a stopped host's lease free once its end
//! returns.

use std::io::{BufRead, BufReader, Write as _};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread::JoinHandle;

use agentfs_contracts::host::{
    Envelope, HOST_PROTOCOL, Hello, Refusal, RefusalKind, Reply, Request, TreeRef, ViewRequest,
};
use agentfs_contracts::name::{ClientLabel, ForkKey, Label};
use agentfs_contracts::phase::{Answer, Phase};
use agentfs_contracts::pod::PodContext;
use agentfs_contracts::ports::ForkStore as _;
use agentfs_contracts::replication::line::{LineKind, LineState};
use agentfs_contracts::tree::TreeId;
use agentfs_contracts::trees::{ForkSettings, Landing};
use agentfs_engine::store::TreeStore;
use agentfs_engine::tree_actor::Recording;
use agentfs_fuse::stale::{MountState, mount_state};
use agentfs_os::file_lock::{FileLock, Mode};
use agentfs_os::listening_socket::Listener;

/// Each host's control socket gets a name of its own.
static SOCKETS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

struct Volume {
    dir: tempfile::TempDir,
    /// The id `init` printed.
    id: String,
}

impl Volume {
    /// A tree volume `t`, made by `agentfs init`.
    fn new() -> Self {
        Self::with_init(&[])
    }

    fn with_init(extra: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut v = Self {
            dir,
            id: String::new(),
        };
        let out = v
            .command()
            .args(["init", "--volume", "t"])
            .args(extra)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
        let printed = text(&out.stdout);
        let fields: Vec<&str> = printed.split_whitespace().collect();
        assert_eq!(fields.first(), Some(&"t"), "{printed}");
        v.id = fields[1].to_owned();
        v
    }

    /// A tree volume `t` for the root tests, or `None` (with a message)
    /// without root and FUSE.
    fn mounted() -> Option<Self> {
        if !rustix::process::geteuid().is_root() || !Path::new("/dev/fuse").exists() {
            eprintln!("skipped: needs root and /dev/fuse (ci/fuse-tests.sh)");
            return None;
        }
        Some(Self::new())
    }

    fn p(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    fn state(&self) -> PathBuf {
        self.p("state")
    }

    fn command(&self) -> Command {
        self.command_at(&self.state())
    }

    /// The binary, its OTEL and AGENTFS variables removed, at `state`.
    fn command_at(&self, state: &Path) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentfs"));
        for (name, _) in std::env::vars_os() {
            let n = name.to_string_lossy();
            if n.starts_with("OTEL_") || n.starts_with("AGENTFS_") {
                cmd.env_remove(name);
            }
        }
        cmd.arg("--state").arg(state);
        cmd
    }

    /// A listening control socket in the volume's directory, handed over:
    /// its path and the descriptor a host's standard input takes.
    fn control(&self) -> (PathBuf, OwnedFd) {
        let n = SOCKETS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = self.p(&format!("host-{n}.sock"));
        let fd = Listener::bind(&path).unwrap().hand_over().unwrap();
        (path, fd)
    }

    /// `agentfs host --launcher csi --volume t [EXTRA]`, its standard input
    /// a listening socket this test connects to.
    fn host(&self, extra: &[&str]) -> Host {
        self.host_at(&self.state(), extra)
    }

    /// [`Volume::host`] on the volume whose state area is `state`.
    fn host_at(&self, state: &Path, extra: &[&str]) -> Host {
        let (socket, listener) = self.control();
        let mut cmd = self.command_at(state);
        cmd.args(["host", "--launcher", "csi", "--volume", "t"])
            .args(extra)
            .stdin(Stdio::from(listener))
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        // Queued until the host accepts it. A host that ended at once (busy,
        // refused) shut its listener down: the connection is one that
        // reads EOF.
        let ours = UnixStream::connect(&socket).unwrap_or_else(|_| UnixStream::pair().unwrap().0);
        let stderr = child.stderr.take().unwrap();
        let (logging, logged) = std::sync::mpsc::channel();
        let log = std::thread::spawn(move || {
            let mut all = String::new();
            let mut stderr = BufReader::new(stderr);
            let mut bytes = Vec::new();
            while stderr.read_until(b'\n', &mut bytes).is_ok_and(|n| n > 0) {
                let line = String::from_utf8_lossy(&bytes).into_owned();
                all.push_str(&line);
                let _ = logging.send(line);
                bytes.clear();
            }
            all
        });
        Host {
            child,
            socket,
            reader: BufReader::new(ours.try_clone().unwrap()),
            control: Some(ours),
            log: Some(log),
            logged,
            next: 1,
            lease: state.join("actor.lock"),
            ended: false,
        }
    }

    /// The volume's lease file, `actor.lock` in its state area.
    fn lease_path(&self) -> PathBuf {
        self.p("state/actor.lock")
    }

    /// The volume's lease, taken once whoever holds it lets go. End every
    /// host that may hold it before taking this guard: a host's end checks
    /// or waits for the lease ([`Host::wait`]), which fails or never comes
    /// while the guard lives.
    fn lease(&self) -> FileLock {
        lease(&self.lease_path()).unwrap()
    }

    /// SIGKILL to `host`, which leaves its views stale, and the lease free:
    /// the next host of this volume is not busy.
    fn kill(&self, mut host: Host) {
        host.kill();
    }

    /// Every file under the state area with its size and modification time.
    fn snapshot(&self) -> Vec<(PathBuf, u64, std::time::SystemTime)> {
        fn walk(dir: &Path, out: &mut Vec<(PathBuf, u64, std::time::SystemTime)>) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for entry in entries {
                let entry = entry.unwrap();
                let meta = entry.metadata().unwrap();
                out.push((entry.path(), meta.len(), meta.modified().unwrap()));
                if meta.is_dir() {
                    walk(&entry.path(), out);
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.state(), &mut out);
        out.sort();
        out
    }

    /// Every commit message of the root's history that touched `path`.
    fn messages(&self, path: &str) -> String {
        let hash = Command::new("git")
            .args(["hash-object", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .and_then(|mut git| {
                git.stdin.take().unwrap().write_all(path.as_bytes())?;
                git.wait_with_output()
            })
            .unwrap();
        let hex = text(&hash.stdout).trim().to_owned();
        let out = Command::new("git")
            .arg("--git-dir")
            .arg(self.p("state/history.git"))
            .args(["log", "--format=%B", "root", "--"])
            .arg(format!("files/{}/{}/{path}", &hex[..2], &hex[2..4]))
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
        text(&out.stdout)
    }
}

/// A running host and this test's connection to its control socket.
struct Host {
    child: Child,
    /// The host's control socket.
    socket: PathBuf,
    control: Option<UnixStream>,
    reader: BufReader<UnixStream>,
    log: Option<JoinHandle<String>>,
    /// Each line the host logs, as it logs it ([`Host::logs`]).
    logged: std::sync::mpsc::Receiver<String>,
    /// The next request's id.
    next: u64,
    /// The volume's lease file.
    lease: PathBuf,
    /// Whether [`Host::wait`] has reaped the host.
    ended: bool,
}

/// The exit status of a host that found the volume held by another process
/// (docs/library/filesystem.md, "Exit status"): it never took the lease.
const BUSY: i32 = 75;

impl Host {
    /// The next line, or `None` at EOF (or a reset: a host that exits with
    /// a request unread resets the connection).
    fn line(&mut self) -> Option<String> {
        self.line_or_end()
    }

    /// The host's hello. A host that ended before it wrote one fails the
    /// test with its exit status and what it logged.
    fn hello(&mut self) -> Hello {
        let Some(line) = self.line() else {
            let (status, log) = self.wait();
            panic!("the host wrote no hello: {status}: {log}");
        };
        serde_json::from_str(&line).unwrap()
    }

    /// Sends `request` and reads the next line: its reply.
    fn ask(&mut self, request: &Request) -> Reply {
        let id = self.send(request);
        self.reply_to(id)
    }

    /// Sends `request` with the next id, and returns the id.
    fn send(&mut self, request: &Request) -> u64 {
        let id = self.next;
        self.next += 1;
        self.send_as(id, request);
        id
    }

    fn send_as(&mut self, id: u64, request: &Request) {
        let line = serde_json::to_string(&Envelope {
            id,
            body: request.clone(),
        })
        .unwrap();
        let control = self.control.as_mut().expect("the channel is open");
        writeln!(control, "{line}").unwrap();
    }

    /// The next line: a reply and the id it answers.
    fn reply(&mut self) -> Envelope<Reply> {
        let line = self.line().expect("the host ended before it replied");
        serde_json::from_str(&line).unwrap()
    }

    /// The next line, which must answer `id`.
    fn reply_to(&mut self, id: u64) -> Reply {
        let reply = self.reply();
        assert_eq!(reply.id, id, "the next reply answers another request");
        reply.body
    }

    /// `stop`, its `stopping` read (other replies before it skipped): the
    /// host drains, or leaves its views stale. Returns once it has exited
    /// ([`Host::wait`]). A host that has ended already is only waited for.
    fn stop(&mut self) -> (ExitStatus, String) {
        self.send_stop();
        self.wait()
    }

    /// `stop`, as [`Host::stop`] asks it, without waiting for the host's
    /// exit: once it is answered `stopping`, or the host has ended.
    fn send_stop(&mut self) {
        let id = self.next;
        self.next += 1;
        let line = serde_json::to_string(&Envelope {
            id,
            body: Request::Stop,
        })
        .unwrap();
        let Some(control) = self.control.as_mut() else {
            return;
        };
        if writeln!(control, "{line}").is_err() {
            return;
        }
        while let Some(line) = self.line_or_end() {
            let reply: Envelope<Reply> = serde_json::from_str(&line).unwrap();
            if reply.id == id {
                assert_eq!(reply.body, Reply::Stopping);
                return;
            }
        }
    }

    /// The next line; `None` at EOF or when the host reset the connection.
    fn line_or_end(&mut self) -> Option<String> {
        let mut line = String::new();
        match self.reader.read_line(&mut line) {
            Ok(n) if n > 0 => Some(line),
            _ => None,
        }
    }

    /// Ends this test's connection and opens a new one: the host, which
    /// goes on serving, accepts it and writes its hello on it.
    fn reconnect(&mut self) -> Hello {
        if let Some(control) = self.control.take() {
            control.shutdown(std::net::Shutdown::Both).unwrap();
        }
        let ours = UnixStream::connect(&self.socket).unwrap();
        self.reader = BufReader::new(ours.try_clone().unwrap());
        self.control = Some(ours);
        self.hello()
    }

    /// Returns once the host has logged a line holding `text`, while it
    /// still runs: `false` if it ended its log first.
    fn logs(&self, text: &str) -> bool {
        self.logged.iter().any(|line| line.contains(text))
    }

    /// SIGKILL: the host's views are left stale. Returns once its lease is
    /// free ([`Host::wait`]).
    fn kill(&mut self) {
        self.child.kill().unwrap();
        self.wait();
    }

    /// Reaps the host and returns its exit status and what it logged.
    /// Every end of a host in this harness comes here.
    ///
    /// At each status the host makes itself (0, 1, 2, 3) it has ended every
    /// process that shares its lease, so the lease is free the moment it is
    /// reaped (docs/library/filesystem.md, "Exit status"): taken at once,
    /// or the test fails. One that exited 75 ([`BUSY`]) never took it, and
    /// is not checked. A host that died of a signal (a kill) or a panic
    /// (101) ended nothing: its tree Git children keep the lease until each
    /// dies of its parent-death signal, so the lease is waited for.
    fn wait(&mut self) -> (ExitStatus, String) {
        let status = self.child.wait().unwrap();
        self.ended = true;
        match status.code() {
            Some(BUSY) => {}
            Some(0..=3) => {
                let free = FileLock::try_take(&self.lease, Mode::Exclusive).unwrap();
                if free.is_none() {
                    let log = self.log.take().unwrap().join().unwrap();
                    panic!("the host exited {status} with its lease held: {log}");
                }
            }
            _ => drop(lease(&self.lease).unwrap()),
        }
        (status, self.log.take().unwrap().join().unwrap())
    }
}

impl Drop for Host {
    /// Kills a host the test did not end and waits for its lease, as
    /// [`Host::wait`] does, so its Git children are gone before the volume's
    /// directory is. No panic in a drop: a lease that cannot be opened is
    /// not waited for. While the test panics the wait is skipped, so a lease
    /// guard the failing test still holds cannot hang it.
    fn drop(&mut self) {
        if self.ended {
            return;
        }
        let _ = self.child.kill();
        let busy = self
            .child
            .wait()
            .is_ok_and(|status| status.code() == Some(BUSY));
        if !busy && !std::thread::panicking() {
            let _ = lease(&self.lease);
        }
    }
}

/// The lease file at `path`, taken once whoever holds it lets go.
fn lease(path: &Path) -> std::io::Result<FileLock> {
    FileLock::wait(FileLock::open(path)?, Mode::Exclusive)
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn key(text: &str) -> ForkKey {
    ForkKey::parse(text).unwrap()
}

fn fork_create(upstream: TreeRef, k: &str, landing: Landing) -> Request {
    Request::ForkCreate {
        upstream,
        key: key(k),
        settings: ForkSettings { landing },
    }
}

fn kind(reply: &Reply) -> Option<RefusalKind> {
    match reply {
        Reply::Refused(Refusal { kind, .. }) => Some(*kind),
        _ => None,
    }
}

fn forked(reply: &Reply) -> TreeId {
    match reply {
        Reply::Forked { tree } => *tree,
        other => panic!("not forked: {other:?}"),
    }
}

fn pod(namespace: &str, name: &str, uid: &str) -> PodContext {
    PodContext {
        namespace: Some(Label::parse(namespace).unwrap()),
        pod: Some(Label::parse(name).unwrap()),
        pod_uid: Some(Label::parse(uid).unwrap()),
        node: None,
    }
}

fn open(tree: TreeRef, at: &Path, label: &str, pod: PodContext) -> Request {
    Request::Open(ViewRequest {
        tree,
        at: at.to_path_buf(),
        label: ClientLabel::parse(label).unwrap(),
        read_only: false,
        pod,
    })
}

fn close(at: &Path) -> Request {
    Request::Close {
        at: at.to_path_buf(),
    }
}

fn mkdir(v: &Volume, name: &str) -> PathBuf {
    let at = v.p(name);
    std::fs::create_dir(&at).unwrap();
    at
}

/// (a) A pipe, or a connected socket, as the standard input exits 2, and
/// the state area is untouched: one never made stays absent, and a
/// volume's files are as they were. Only a listening socket is a control
/// socket.
///
/// Mutation: `control_listener` accepts any stream socket.
#[test]
fn a_pipe_or_a_connected_socket_is_no_control_socket() {
    let v = Volume::new();
    let before = v.snapshot();
    for state in [v.state(), v.p("none")] {
        for connected in [false, true] {
            let (_ours, theirs) = UnixStream::pair().unwrap();
            let stdin = if connected {
                Stdio::from(OwnedFd::from(theirs))
            } else {
                Stdio::piped()
            };
            let out = v
                .command_at(&state)
                .args(["host", "--launcher", "csi", "--volume", "t"])
                .stdin(stdin)
                .output()
                .unwrap();
            assert_eq!(out.status.code(), Some(2), "{}", text(&out.stderr));
            assert!(
                text(&out.stderr).contains(
                    "error: agentfs host is run by a starter that hands it a listening Unix \
                     stream socket as its standard input, its control socket"
                ),
                "{}",
                text(&out.stderr)
            );
        }
    }
    assert!(!v.p("none").exists());
    assert_eq!(v.snapshot(), before, "the state area was touched");
}

/// (b), (c), (d), (e): the hello; keyed forks and their refusals; reconcile;
/// EOF drains the host to exit 0, and the volume is free.
#[test]
fn forks_by_key_and_the_drain() {
    let v = Volume::new();
    let mut host = v.host(&[]);
    let hello = host.hello();
    assert_eq!(hello.v, HOST_PROTOCOL);
    assert_eq!(hello.volume.as_str(), "t");
    assert_eq!(hello.id.0.hyphenated().to_string(), v.id);

    let one = forked(&host.ask(&fork_create(TreeRef::Root, "k1", Landing::Automatic)));
    assert!(matches!(one, TreeId::Fork(_)), "{one}");
    assert_eq!(
        host.ask(&fork_create(TreeRef::Root, "k1", Landing::Automatic)),
        Reply::Forked { tree: one },
        "the same key, the same fork"
    );
    let nested = host.ask(&fork_create(
        TreeRef::Fork(key("k1")),
        "k2",
        Landing::Automatic,
    ));
    assert_eq!(
        kind(&nested),
        Some(RefusalKind::NestedNotBuilt),
        "{nested:?}"
    );
    let approval = host.ask(&fork_create(TreeRef::Root, "k3", Landing::Approval));
    assert_eq!(
        kind(&approval),
        Some(RefusalKind::ApprovalNotBuilt),
        "{approval:?}"
    );
    let two = forked(&host.ask(&fork_create(TreeRef::Root, "k4", Landing::Automatic)));
    assert_ne!(one, two);

    assert_eq!(host.ask(&Request::ForkEnd { key: key("k1") }), Reply::Ended);
    assert_eq!(
        host.ask(&Request::ForkEnd { key: key("k1") }),
        Reply::Ended,
        "idempotent"
    );
    let unknown = host.ask(&Request::ForkEnd { key: key("nope") });
    assert_eq!(kind(&unknown), Some(RefusalKind::KeyUnknown), "{unknown:?}");
    let ended = host.ask(&fork_create(TreeRef::Root, "k1", Landing::Automatic));
    assert_eq!(kind(&ended), Some(RefusalKind::KeyEnded), "{ended:?}");
    let at = mkdir(&v, "nowhere");
    let missing = host.ask(&open(
        TreeRef::Fork(key("nope")),
        &at,
        "w",
        PodContext::default(),
    ));
    assert_eq!(kind(&missing), Some(RefusalKind::KeyUnknown), "{missing:?}");
    assert_eq!(mount_state(&at).unwrap(), MountState::NotMounted);
    let missing = host.ask(&open(
        TreeRef::Fork(key("nope")),
        &at,
        "w",
        PodContext::default(),
    ));
    assert_eq!(
        kind(&missing),
        Some(RefusalKind::KeyUnknown),
        "an open never makes a fork"
    );

    assert_eq!(
        host.ask(&Request::Reconcile),
        Reply::Reconciled { ended: 0 }
    );

    let (status, log) = host.stop();
    assert_eq!(status.code(), Some(0), "{log}");
    let out = v
        .command()
        .args(["fork", "end", "--fork-key", "k4"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));

    // The refused creates wrote nothing: the forks' rows, dropped ones
    // included, are k1's and k4's. (A fork's number is its step's record
    // number, which a built point's switch record also takes, at a time
    // the builder decides: numbers do not show what a refusal wrote.)
    let recording = Recording::open(&v.state(), &PodContext::default()).unwrap();
    let mut keys: Vec<Option<ForkKey>> = TreeStore::new(recording)
        .load()
        .unwrap()
        .into_iter()
        .map(|row| row.value.key)
        .collect();
    keys.sort();
    assert_eq!(keys, [Some(key("k1")), Some(key("k4"))], "{keys:?}");
}

/// (f2) A killed host's lease outlives it while a process that shares it
/// lives (a Git child of its builder). A host started then exits 75 before
/// its hello, and one started once the lease is free serves.
#[test]
fn a_host_started_under_a_killed_hosts_lease_is_busy() {
    let v = Volume::new();
    let mut killed = v.host(&[]);
    killed.hello();
    killed.kill();
    // The lease as a child that outlived the kill holds it.
    let held = v.lease();
    let mut early = v.host(&[]);
    let (status, log) = early.stop();
    assert_eq!(status.code(), Some(75), "{log}");
    drop(held);
    let mut later = v.host(&[]);
    later.hello();
    let (status, log) = later.stop();
    assert_eq!(status.code(), Some(0), "{log}");
}

/// (f) A second host while one serves the volume exits 75.
#[test]
fn a_second_host_is_busy() {
    let v = Volume::new();
    let mut first = v.host(&[]);
    first.hello();
    let mut second = v.host(&[]);
    let (status, log) = second.stop();
    assert_eq!(status.code(), Some(75), "{log}");
    assert_eq!(
        first.ask(&Request::Reconcile),
        Reply::Reconciled { ended: 0 }
    );
    let (status, log) = first.stop();
    assert_eq!(status.code(), Some(0), "{log}");
}

/// (g) Another volume's name exits 1 before the hello, writing nothing.
#[test]
fn another_name_is_refused_before_any_write() {
    let v = Volume::new();
    let before = v.snapshot();
    let (socket, listener) = v.control();
    let ours = UnixStream::connect(&socket).unwrap();
    let out = v
        .command()
        .args(["host", "--launcher", "csi", "--volume", "other"])
        .stdin(Stdio::from(listener))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("nothing was written"),
        "{}",
        text(&out.stderr)
    );
    // Never accepted: EOF, or a reset once the host's listener is shut.
    let mut written = String::new();
    let _ = BufReader::new(ours).read_line(&mut written);
    assert_eq!(written, "", "a hello was written");
    assert_eq!(v.snapshot(), before, "the state area was touched");
}

/// (h) A mirrored remote in the operator settings is logged at boot with
/// capability `alarms` (its pushes run, its failures are only logged), and
/// `agentfs.pushInterval` as not built (`push`).
#[test]
fn not_built_settings_are_logged() {
    let dir = tempfile::tempdir().unwrap();
    let include = dir.path().join("operator.conf");
    std::fs::write(
        &include,
        format!(
            "[agentfs]\n\tpushInterval = 60s\n[remote \"origin\"]\n\turl = {}\n",
            dir.path().join("absent.git").display()
        ),
    )
    .unwrap();
    let v = Volume::with_init(&["--include", include.to_str().unwrap()]);
    let mut host = v.host(&["--push-grace", "0s"]);
    host.hello();
    let (status, log) = host.stop();
    assert_eq!(status.code(), Some(0), "{log}");
    assert!(
        log.contains("not built: remote.origin.url (alarms): pushes run"),
        "{log}"
    );
    assert!(
        log.contains("not built: agentfs.pushinterval (push): "),
        "{log}"
    );
}

/// (i) A view of the root opened at a directory with a pod context: a live
/// mount of `agentfs:t`; `close` answers once the view has ended and its
/// client is detached, so another view may open there at once; the host
/// serves on with no view; the commit holding the write names the pod.
#[test]
#[ignore = "needs root and /dev/fuse: ci/fuse-tests.sh"]
fn a_view_opens_with_its_pod_and_closes() {
    let Some(v) = Volume::mounted() else { return };
    let a = mkdir(&v, "a");
    let mut host = v.host(&[]);
    host.hello();
    assert_eq!(
        host.ask(&open(TreeRef::Root, &a, "a", pod("ns", "p1", "u1"))),
        Reply::Opened {
            tree: TreeId::Root,
            stacked: false
        }
    );
    assert_eq!(
        mount_state(&a).unwrap(),
        MountState::Live {
            source: "agentfs:t".into()
        }
    );
    // The kernel names the filesystem by its subtype, as libfuse's mounts do.
    let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
    let entry = mountinfo
        .lines()
        .find(|line| line.split(' ').nth(4) == Some(a.to_str().unwrap()))
        .unwrap_or_else(|| panic!("no mount at {a:?} in {mountinfo}"));
    assert!(entry.contains(" - fuse.agentfs agentfs:t "), "{entry}");
    assert_eq!(
        host.ask(&open(TreeRef::Root, &a, "a", pod("ns", "p1", "u1"))),
        Reply::Opened {
            tree: TreeId::Root,
            stacked: false
        },
        "the same view again"
    );
    let occupied = host.ask(&open(TreeRef::Root, &a, "other", PodContext::default()));
    assert_eq!(kind(&occupied), Some(RefusalKind::Occupied), "{occupied:?}");
    std::fs::write(a.join("f"), "f\n").unwrap();
    // A file held open across the close keeps the view's session alive
    // after its mount has left the namespace: `closed` waits for its end.
    let held = std::fs::File::open(a.join("f")).unwrap();
    let id = host.send(&close(&a));
    drop(held);
    assert_eq!(host.reply_to(id), Reply::Closed);
    assert_eq!(mount_state(&a).unwrap(), MountState::NotMounted);
    // `closed` came once the view had ended and its client was detached:
    // the place is free for another view at once.
    assert_eq!(
        host.ask(&open(TreeRef::Root, &a, "a2", pod("ns", "p3", "u3"))),
        Reply::Opened {
            tree: TreeId::Root,
            stacked: false
        }
    );
    assert_eq!(host.ask(&close(&a)), Reply::Closed);
    assert_eq!(host.ask(&close(&a)), Reply::Closed, "closed already");
    // The last view gone, the host serves on.
    assert_eq!(
        host.ask(&Request::Reconcile),
        Reply::Reconciled { ended: 0 }
    );
    let (status, log) = host.stop();
    assert_eq!(status.code(), Some(0), "{log}");
    let messages = v.messages("f");
    assert!(messages.contains("Agentfs-Pod: p1"), "{messages}");
    assert!(messages.contains("Agentfs-Namespace: ns"), "{messages}");
}

/// (j) A fork's view, opened beside the root's with its own pod: its write
/// lands in the root, with that pod's trailers. The drain at EOF (no view
/// open) releases only with every queue empty, so the exit is the landing's
/// event.
#[test]
#[ignore = "needs root and /dev/fuse: ci/fuse-tests.sh"]
fn a_fork_view_lands_in_the_root() {
    let Some(v) = Volume::mounted() else { return };
    let (a, b) = (mkdir(&v, "a"), mkdir(&v, "b"));
    let mut host = v.host(&[]);
    host.hello();
    assert!(matches!(
        host.ask(&open(TreeRef::Root, &a, "a", pod("ns", "p1", "u1"))),
        Reply::Opened { .. }
    ));
    let fork = forked(&host.ask(&fork_create(TreeRef::Root, "k", Landing::Automatic)));
    assert_eq!(
        host.ask(&open(
            TreeRef::Fork(key("k")),
            &b,
            "b",
            pod("ns", "p2", "u2")
        )),
        Reply::Opened {
            tree: fork,
            stacked: false
        }
    );
    assert_eq!(
        mount_state(&b).unwrap(),
        MountState::Live {
            source: format!("agentfs:t:{fork}")
        }
    );
    std::fs::write(b.join("g"), "g\n").unwrap();
    assert_eq!(host.ask(&close(&b)), Reply::Closed);
    assert_eq!(host.ask(&close(&a)), Reply::Closed);
    let (status, log) = host.stop();
    assert_eq!(status.code(), Some(0), "{log}");
    let messages = v.messages("g");
    assert!(messages.contains("Agentfs-Pod: p2"), "{messages}");
    // Through the root's view, after a restart.
    let mut host = v.host(&[]);
    host.hello();
    assert!(matches!(
        host.ask(&open(TreeRef::Root, &a, "a", pod("ns", "p1", "u1"))),
        Reply::Opened { .. }
    ));
    assert_eq!(std::fs::read_to_string(a.join("g")).unwrap(), "g\n");
    assert_eq!(host.ask(&close(&a)), Reply::Closed);
    let (status, log) = host.stop();
    assert_eq!(status.code(), Some(0), "{log}");
}

/// (k) After a kill, a new host opens both views with the same labels: each
/// rebinds its client (so the fork's one writer is not taken) and stacks
/// over its stale mount; reconcile ends nothing; closed, nothing is left
/// mounted.
#[test]
#[ignore = "needs root and /dev/fuse: ci/fuse-tests.sh"]
fn a_restarted_host_rebinds_and_stacks() {
    let Some(v) = Volume::mounted() else { return };
    let (a, b) = (mkdir(&v, "a"), mkdir(&v, "b"));
    let mut host = v.host(&[]);
    host.hello();
    assert!(matches!(
        host.ask(&open(TreeRef::Root, &a, "a", pod("ns", "p1", "u1"))),
        Reply::Opened { .. }
    ));
    let fork = forked(&host.ask(&fork_create(TreeRef::Root, "k", Landing::Automatic)));
    assert!(matches!(
        host.ask(&open(
            TreeRef::Fork(key("k")),
            &b,
            "b",
            pod("ns", "p2", "u2")
        )),
        Reply::Opened { .. }
    ));
    std::fs::write(a.join("f"), "f\n").unwrap();
    std::fs::write(b.join("g"), "g\n").unwrap();
    v.kill(host);
    assert!(matches!(mount_state(&a).unwrap(), MountState::Stale { .. }));
    assert!(matches!(mount_state(&b).unwrap(), MountState::Stale { .. }));

    let mut host = v.host(&[]);
    host.hello();
    assert_eq!(
        host.ask(&open(TreeRef::Root, &a, "a", pod("ns", "p1", "u1"))),
        Reply::Opened {
            tree: TreeId::Root,
            stacked: true
        }
    );
    assert_eq!(
        host.ask(&open(
            TreeRef::Fork(key("k")),
            &b,
            "b",
            pod("ns", "p2", "u2")
        )),
        Reply::Opened {
            tree: fork,
            stacked: true
        }
    );
    assert_eq!(
        host.ask(&Request::Reconcile),
        Reply::Reconciled { ended: 0 }
    );
    assert_eq!(std::fs::read_to_string(a.join("f")).unwrap(), "f\n");
    assert_eq!(std::fs::read_to_string(b.join("g")).unwrap(), "g\n");
    std::fs::write(b.join("h"), "after the restart\n").unwrap();
    assert_eq!(host.ask(&close(&a)), Reply::Closed);
    assert_eq!(host.ask(&close(&b)), Reply::Closed);
    let (status, log) = host.stop();
    assert_eq!(status.code(), Some(0), "{log}");
    assert!(
        log.contains(&format!(
            "stacked over a stale mount at {} left by a crashed daemon",
            a.display()
        )),
        "{log}"
    );
    for at in [&a, &b] {
        assert_eq!(mount_state(at).unwrap(), MountState::NotMounted, "{at:?}");
        assert_eq!(agentfs_fuse::stale::agentfs_layers(at).unwrap(), 0);
    }
}

/// (m) A stop with views open (the parent gone: EOF) drains nothing: the
/// host exits 3, each mount left stale and its client attached, as at a
/// crash. The next host rebinds both clients, so the fork claim keeps its
/// one writer, and stacks over both mounts; what the views wrote is there.
#[test]
#[ignore = "needs root and /dev/fuse: ci/fuse-tests.sh"]
fn a_stop_with_views_open_leaves_them_for_the_next_host() {
    let Some(v) = Volume::mounted() else { return };
    let (a, b) = (mkdir(&v, "a"), mkdir(&v, "b"));
    let mut host = v.host(&[]);
    host.hello();
    assert!(matches!(
        host.ask(&open(TreeRef::Root, &a, "a", pod("ns", "p1", "u1"))),
        Reply::Opened { .. }
    ));
    let fork = forked(&host.ask(&fork_create(TreeRef::Root, "k", Landing::Automatic)));
    assert!(matches!(
        host.ask(&open(
            TreeRef::Fork(key("k")),
            &b,
            "b",
            pod("ns", "p2", "u2")
        )),
        Reply::Opened { .. }
    ));
    std::fs::write(a.join("f"), "f\n").unwrap();
    std::fs::write(b.join("g"), "g\n").unwrap();
    let (status, log) = host.stop();
    assert_eq!(status.code(), Some(3), "{log}");
    assert!(log.contains("stopped with 2 view(s) open"), "{log}");
    for at in [&a, &b] {
        assert!(
            matches!(mount_state(at).unwrap(), MountState::Stale { .. }),
            "{at:?}"
        );
    }

    let mut host = v.host(&[]);
    host.hello();
    assert_eq!(
        host.ask(&open(TreeRef::Root, &a, "a", pod("ns", "p1", "u1"))),
        Reply::Opened {
            tree: TreeId::Root,
            stacked: true
        }
    );
    assert_eq!(
        host.ask(&open(
            TreeRef::Fork(key("k")),
            &b,
            "b",
            pod("ns", "p2", "u2")
        )),
        Reply::Opened {
            tree: fork,
            stacked: true
        },
        "the fork claim's writer is rebound, not taken"
    );
    assert_eq!(
        host.ask(&Request::Reconcile),
        Reply::Reconciled { ended: 0 }
    );
    assert_eq!(std::fs::read_to_string(a.join("f")).unwrap(), "f\n");
    assert_eq!(std::fs::read_to_string(b.join("g")).unwrap(), "g\n");
    assert_eq!(host.ask(&close(&a)), Reply::Closed);
    assert_eq!(host.ask(&close(&b)), Reply::Closed);
    let (status, log) = host.stop();
    assert_eq!(status.code(), Some(0), "{log}");
    for at in [&a, &b] {
        assert_eq!(mount_state(at).unwrap(), MountState::NotMounted, "{at:?}");
        assert_eq!(agentfs_fuse::stale::agentfs_layers(at).unwrap(), 0);
    }
    assert!(v.messages("f").contains("Agentfs-Pod: p1"));
}

/// A child of `host` that holds the volume's lease (an fd of it links to
/// `lock`), stopped (SIGSTOP), by its pidfd: none while no such child runs.
/// The pidfd is taken before its fds are read, and the stop through it
/// succeeds only while that process lives, so the fds read were its own.
/// Only a child past its exec (a git): one between its fork and its exec
/// is still the host's image, and holds every fd of the host's; stopped
/// there, it would hold the host's spawn, which waits for that exec, and
/// with it the host's end of its children (`InheritedLock::spawn_with`).
fn stop_a_holder(host: u32, lock: &Path) -> Option<OwnedFd> {
    let image = std::fs::read_link(format!("/proc/{host}/exe")).ok()?;
    let tasks = std::fs::read_dir(format!("/proc/{host}/task")).ok()?;
    for task in tasks.flatten() {
        let children = std::fs::read_to_string(task.path().join("children")).unwrap_or_default();
        for pid in children.split_whitespace().filter_map(|p| p.parse().ok()) {
            let Some(pid) = rustix::process::Pid::from_raw(pid) else {
                continue;
            };
            let Ok(pidfd) = rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty())
            else {
                continue;
            };
            // An exec is one way: a child seen past it stays past it.
            let exe = std::fs::read_link(format!("/proc/{}/exe", pid.as_raw_nonzero()));
            if exe.is_err() || exe.is_ok_and(|exe| exe == image) {
                continue;
            }
            let Ok(fds) = std::fs::read_dir(format!("/proc/{}/fd", pid.as_raw_nonzero())) else {
                continue;
            };
            let holds = fds
                .flatten()
                .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|to| to == lock));
            if holds
                && rustix::process::pidfd_send_signal(&pidfd, rustix::process::Signal::STOP).is_ok()
            {
                return Some(pidfd);
            }
        }
    }
    None
}

/// Detaches the stale layer at its path when dropped, so a round that fails
/// (in [`Host::wait`] too) leaves no mount.
struct Detach<'a>(&'a Path);

impl Drop for Detach<'_> {
    fn drop(&mut self) {
        let _ = agentfs_fuse::stale::detach_stale_layers(self.0, 1);
    }
}

/// Whether the process of `pidfd` has exited: its pidfd reads ready.
fn has_exited(pidfd: &OwnedFd) -> bool {
    let mut poll = libc::pollfd {
        fd: std::os::fd::AsRawFd::as_raw_fd(pidfd),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd, and no wait.
    let ready = unsafe { libc::poll(&raw mut poll, 1, 0) };
    assert!(ready >= 0, "{}", std::io::Error::last_os_error());
    ready == 1
}

/// (m) A host stopped with a view open ends every process that shares its
/// lease before it exits 3, so the lease is free the moment it is reaped
/// ([`Host::wait`] checks it), and calls none of what that end kills a
/// failure. Each round, on one volume, stops a host while one of its git
/// children holds the lease, stopped (SIGSTOP) so it cannot end on its own:
/// once the host logs that it stopped with views open, while it still
/// runs, that child has exited, which only the host's end of its children
/// does (its parent-death signal comes only at the host's exit). Every file
/// each round wrote is in history once a last host has drained.
#[test]
#[ignore = "needs root and /dev/fuse: ci/fuse-tests.sh"]
fn a_stopped_hosts_lease_is_free_when_its_end_returns() {
    const ROUNDS: usize = 10;
    /// Files a round writes, at most, before one of the host's git children
    /// is found holding the lease.
    const MAX_FILES: usize = 10_000;
    let Some(v) = Volume::mounted() else {
        return;
    };
    let lock = std::fs::canonicalize(v.lease_path()).unwrap();
    let data = vec![b'x'; 64 << 10];
    // How many files each round wrote.
    let mut written = Vec::with_capacity(ROUNDS);
    for round in 0..ROUNDS {
        let at = mkdir(&v, &format!("r{round}"));
        let mut host = v.host(&[]);
        host.hello();
        let (label, name, uid) = (
            format!("a{round}"),
            format!("p{round}"),
            format!("u{round}"),
        );
        assert!(matches!(
            host.ask(&open(TreeRef::Root, &at, &label, pod("ns", &name, &uid))),
            Reply::Opened { .. }
        ));
        let _detach = Detach(&at);
        let stopped = (0..MAX_FILES).find_map(|i| {
            std::fs::write(at.join(format!("f{round}-{i}")), &data).unwrap();
            stop_a_holder(host.child.id(), &lock).map(|holder| (i + 1, holder))
        });
        let Some((files, holder)) = stopped else {
            panic!("round {round}: no git child held the lease in {MAX_FILES} writes");
        };
        written.push(files);
        host.send_stop();
        assert!(
            host.logs("stopped with 1 view(s) open"),
            "round {round}: the host did not stop with its view open"
        );
        let ended = has_exited(&holder);
        let (status, log) = host.wait();
        let detached = agentfs_fuse::stale::detach_stale_layers(&at, 1);
        assert!(
            ended,
            "round {round}: a git child still held the lease once the host had stopped: {log}"
        );
        assert_eq!(status.code(), Some(3), "round {round}: {log}");
        for alarm in ["HistoryBuildFailed", "RepackFailed"] {
            assert!(
                !log.contains(alarm),
                "round {round}: the end raised {alarm}: {log}"
            );
        }
        assert_eq!(detached.unwrap(), 1, "round {round}");
    }
    let mut host = v.host(&[]);
    host.hello();
    let (status, log) = host.stop();
    assert_eq!(status.code(), Some(0), "{log}");
    for (round, files) in written.iter().enumerate() {
        for i in 0..*files {
            assert!(
                !v.messages(&format!("f{round}-{i}")).is_empty(),
                "round {round}'s file {i} is not in history"
            );
        }
    }
}

/// (n) A host killed with a view open leaves its client attached. A new
/// host stopped before any open or reconcile still releases: its drain ends
/// every client of its launcher, not only its views'.
#[test]
#[ignore = "needs root and /dev/fuse: ci/fuse-tests.sh"]
fn a_drain_ends_a_crashed_hosts_clients() {
    let Some(v) = Volume::mounted() else { return };
    let a = mkdir(&v, "a");
    let mut host = v.host(&[]);
    host.hello();
    assert!(matches!(
        host.ask(&open(TreeRef::Root, &a, "a", pod("ns", "p1", "u1"))),
        Reply::Opened { .. }
    ));
    v.kill(host);
    let mut host = v.host(&[]);
    host.hello();
    let (status, log) = host.stop();
    assert_eq!(status.code(), Some(0), "{log}");
    assert!(!log.contains("DrainBlocked"), "{log}");
    agentfs_fuse::stale::detach_stale_layers(&a, 4).unwrap();
}

/// (l) A fork has one writer for life: once its view closed cleanly, a view
/// with a new label is refused.
#[test]
#[ignore = "needs root and /dev/fuse: ci/fuse-tests.sh"]
fn a_fork_has_one_writer() {
    let Some(v) = Volume::mounted() else { return };
    let b = mkdir(&v, "b");
    let mut host = v.host(&[]);
    host.hello();
    forked(&host.ask(&fork_create(TreeRef::Root, "k", Landing::Automatic)));
    assert!(matches!(
        host.ask(&open(
            TreeRef::Fork(key("k")),
            &b,
            "w1",
            PodContext::default()
        )),
        Reply::Opened { .. }
    ));
    std::fs::write(b.join("x"), "x\n").unwrap();
    assert_eq!(host.ask(&close(&b)), Reply::Closed);
    let taken = host.ask(&open(
        TreeRef::Fork(key("k")),
        &b,
        "w2",
        PodContext::default(),
    ));
    assert_eq!(kind(&taken), Some(RefusalKind::ForkTaken), "{taken:?}");
    assert_eq!(mount_state(&b).unwrap(), MountState::NotMounted);
    let (status, log) = host.stop();
    assert_eq!(status.code(), Some(0), "{log}");
}

/// (o) A file held open keeps fork view a's close pending. Requests that
/// name nothing a holds are answered by id before it: an open elsewhere,
/// another view's close, a reconcile. An open at a's mount, the end of a's
/// fork, and a reconcile behind that open wait, each in arrival order, and
/// are answered once a has ended and its `closed` is written. So is an open
/// at d that names nothing a holds but shares a label with the waiting open
/// at a's mount: a resource's requests are answered in arrival order. Each
/// check is the next line read: the socket's read timeout only guards a
/// hang.
#[test]
#[ignore = "needs root and /dev/fuse: ci/fuse-tests.sh"]
fn a_held_close_waits_alone() {
    let Some(v) = Volume::mounted() else { return };
    let (a, b, c, d) = (
        mkdir(&v, "a"),
        mkdir(&v, "b"),
        mkdir(&v, "c"),
        mkdir(&v, "d"),
    );
    let mut host = v.host(&[]);
    host.reader
        .get_ref()
        .set_read_timeout(Some(std::time::Duration::from_secs(60)))
        .unwrap();
    host.hello();
    forked(&host.ask(&fork_create(TreeRef::Root, "k", Landing::Automatic)));
    assert!(matches!(
        host.ask(&open(
            TreeRef::Fork(key("k")),
            &a,
            "a",
            PodContext::default()
        )),
        Reply::Opened { .. }
    ));
    assert!(matches!(
        host.ask(&open(TreeRef::Root, &b, "b", PodContext::default())),
        Reply::Opened { .. }
    ));
    std::fs::write(a.join("f"), "f\n").unwrap();
    let held = std::fs::File::open(a.join("f")).unwrap();
    let close_a = host.send(&close(&a));
    assert!(matches!(
        host.ask(&open(TreeRef::Root, &c, "c", PodContext::default())),
        Reply::Opened { .. }
    ));
    assert_eq!(host.ask(&close(&b)), Reply::Closed);
    assert!(matches!(
        host.ask(&Request::Reconcile),
        Reply::Reconciled { .. }
    ));
    // Each of these names something a holds, or waits behind one that does.
    let reopen = host.send(&open(TreeRef::Root, &a, "a2", PodContext::default()));
    // Behind the open at a's mount only: they share the label a2.
    let chained = host.send(&open(TreeRef::Root, &d, "a2", PodContext::default()));
    let end = host.send(&Request::ForkEnd { key: key("k") });
    let reconcile = host.send(&Request::Reconcile);
    assert_eq!(
        host.ask(&close(&v.p("nowhere"))),
        Reply::Closed,
        "answered before every waiting request"
    );
    drop(held);
    assert_eq!(host.reply_to(close_a), Reply::Closed, "a's close first");
    assert_eq!(
        host.reply_to(reopen),
        Reply::Opened {
            tree: TreeId::Root,
            stacked: false
        }
    );
    let at_d = host.reply_to(chained);
    assert_eq!(host.reply_to(end), Reply::Ended);
    assert!(matches!(host.reply_to(reconcile), Reply::Reconciled { .. }));
    assert_eq!(host.ask(&close(&a)), Reply::Closed);
    assert_eq!(host.ask(&close(&c)), Reply::Closed);
    if matches!(at_d, Reply::Opened { .. }) {
        assert_eq!(host.ask(&close(&d)), Reply::Closed);
    }
    let (status, log) = host.stop();
    assert_eq!(status.code(), Some(0), "{log}");
}

/// (p) An id already in flight ends its connection, not the host: the
/// close in flight is still carried out, a new connection's hello comes,
/// and its close of the view answers `closed` (safe to repeat).
///
/// Mutation: the host stops on an id in flight, as in v3 → red.
#[test]
#[ignore = "needs root and /dev/fuse: ci/fuse-tests.sh"]
fn a_duplicate_id_in_flight_ends_its_connection() {
    let Some(v) = Volume::mounted() else { return };
    let a = mkdir(&v, "a");
    let mut host = v.host(&[]);
    // Only guards a hang: a host that does not end the connection answers
    // nothing here.
    host.reader
        .get_ref()
        .set_read_timeout(Some(std::time::Duration::from_secs(60)))
        .unwrap();
    host.hello();
    assert!(matches!(
        host.ask(&open(TreeRef::Root, &a, "a", PodContext::default())),
        Reply::Opened { .. }
    ));
    std::fs::write(a.join("f"), "f\n").unwrap();
    let held = std::fs::File::open(a.join("f")).unwrap();
    host.send_as(5, &close(&a));
    host.send_as(5, &Request::Reconcile);
    assert_eq!(host.line(), None, "no reply: the connection is ended");
    assert!(host.logs("id 5 is already in flight"));
    drop(held);
    host.reconnect();
    assert_eq!(host.ask(&close(&a)), Reply::Closed);
    let (status, log) = host.stop();
    assert_eq!(status.code(), Some(0), "{log}");
}

/// (p) An id a waiting request holds is in flight too: its connection
/// ends, so no two replies carry one id; the waiting open is still carried
/// out, and repeated on a new connection it answers as the first.
///
/// Mutation: the host stops on an id in flight, as in v3 → red.
#[test]
#[ignore = "needs root and /dev/fuse: ci/fuse-tests.sh"]
fn a_duplicate_of_a_waiting_id_ends_its_connection() {
    let Some(v) = Volume::mounted() else { return };
    let a = mkdir(&v, "a");
    let mut host = v.host(&[]);
    // Only guards a hang: a host that does not end the connection answers
    // nothing here.
    host.reader
        .get_ref()
        .set_read_timeout(Some(std::time::Duration::from_secs(60)))
        .unwrap();
    host.hello();
    assert!(matches!(
        host.ask(&open(TreeRef::Root, &a, "a", PodContext::default())),
        Reply::Opened { .. }
    ));
    std::fs::write(a.join("f"), "f\n").unwrap();
    let held = std::fs::File::open(a.join("f")).unwrap();
    host.send_as(5, &close(&a));
    // Waits behind a's close: it names a's mount.
    host.send_as(6, &open(TreeRef::Root, &a, "a2", PodContext::default()));
    host.send_as(6, &Request::Reconcile);
    assert_eq!(host.line(), None, "no reply: the connection is ended");
    assert!(host.logs("id 6 is already in flight"));
    drop(held);
    host.reconnect();
    assert!(matches!(
        host.ask(&open(TreeRef::Root, &a, "a2", PodContext::default())),
        Reply::Opened { .. }
    ));
    assert_eq!(host.ask(&close(&a)), Reply::Closed);
    let (status, log) = host.stop();
    assert_eq!(status.code(), Some(0), "{log}");
}

/// (q) An id may be used again once its reply is written. A line without
/// one is malformed: its connection ends and the host serves on, as it
/// does when its writer dies mid-line (an unterminated last line).
///
/// Mutation: the host stops on a malformed line, as in v3 → red.
#[test]
fn ids_are_answered_and_a_malformed_line_ends_only_its_connection() {
    let v = Volume::new();
    let mut host = v.host(&[]);
    host.reader
        .get_ref()
        .set_read_timeout(Some(std::time::Duration::from_secs(60)))
        .unwrap();
    host.hello();
    for _ in 0..2 {
        host.send_as(9, &Request::Reconcile);
        assert_eq!(host.reply_to(9), Reply::Reconciled { ended: 0 });
    }
    let control = host.control.as_mut().unwrap();
    writeln!(control, r#"{{"op":"reconcile"}}"#).unwrap();
    assert_eq!(host.line_or_end(), None, "the connection is ended");
    assert!(host.logs("the connection is ended, the host serves on"));
    assert_eq!(host.reconnect().views.len(), 0);
    let control = host.control.as_mut().unwrap();
    write!(control, r#"{{"id":3,"body":{{"op":"rec"#).unwrap();
    host.reconnect();
    assert_eq!(
        host.ask(&Request::Reconcile),
        Reply::Reconciled { ended: 0 }
    );
    let (status, log) = host.stop();
    assert_eq!(status.code(), Some(0), "{log}");
}

/// The end of a connection is not a stop: the host goes on serving, and a
/// new connection gets a hello and its answers. The keyed fork made on the
/// first connection is answered as made on the next (`fork_create` is safe
/// to repeat). `stop` is answered `stopping`, and the host with no view
/// open drains to exit 0.
///
/// Mutation: the reader sends a stop at EOF, as in v3.
#[test]
fn a_dropped_connection_leaves_the_host_serving() {
    let v = Volume::new();
    let mut host = v.host(&[]);
    host.reader
        .get_ref()
        .set_read_timeout(Some(std::time::Duration::from_secs(60)))
        .unwrap();
    let hello = host.hello();
    assert_eq!((hello.v, hello.views.len()), (HOST_PROTOCOL, 0));
    let first = forked(&host.ask(&fork_create(TreeRef::Root, "k1", Landing::Automatic)));
    let hello = host.reconnect();
    assert_eq!(hello.volume.as_str(), "t");
    assert_eq!(
        forked(&host.ask(&fork_create(TreeRef::Root, "k1", Landing::Automatic))),
        first,
        "a fork_create repeated on a new connection answers its fork"
    );
    assert_eq!(
        host.ask(&Request::Reconcile),
        Reply::Reconciled { ended: 0 }
    );
    assert_eq!(host.ask(&Request::Stop), Reply::Stopping);
    let (status, log) = host.wait();
    assert_eq!(status.code(), Some(0), "{log}");
}

/// With root: a view opened on one connection is served through its end;
/// the next connection's hello lists it, and the file written through it
/// reads. A close held open by a file is asked on connection A, which
/// ends; connection B reuses id 1 for its own request and gets only its
/// own reply; B's close of the same view is answered once it ends.
///
/// Mutations: the reader sends a stop at EOF, as in v3; replies written to
/// the current connection whatever asked.
#[test]
#[ignore = "needs root and /dev/fuse: ci/fuse-tests.sh"]
fn a_view_outlives_its_connection_and_replies_go_to_who_asked() {
    let Some(v) = Volume::mounted() else { return };
    let a = mkdir(&v, "a");
    let mut host = v.host(&[]);
    host.reader
        .get_ref()
        .set_read_timeout(Some(std::time::Duration::from_secs(60)))
        .unwrap();
    host.hello();
    assert!(matches!(
        host.ask(&open(TreeRef::Root, &a, "a", PodContext::default())),
        Reply::Opened { .. }
    ));
    std::fs::write(a.join("f"), "f\n").unwrap();
    let hello = host.reconnect();
    assert_eq!(hello.views.len(), 1, "{hello:?}");
    assert_eq!(hello.views[0].at, a);
    assert_eq!(hello.views[0].label.as_str(), "a");
    assert!(!hello.views[0].read_only);
    assert_eq!(std::fs::read_to_string(a.join("f")).unwrap(), "f\n");
    assert!(
        matches!(
            host.ask(&open(TreeRef::Root, &a, "a", PodContext::default())),
            Reply::Opened { stacked: false, .. }
        ),
        "an open repeated answers the view served"
    );
    let held = std::fs::File::open(a.join("f")).unwrap();
    host.send_as(1, &close(&a));
    let hello = host.reconnect();
    assert_eq!(hello.views.len(), 1, "the closing view is still served");
    host.send_as(1, &Request::Reconcile);
    assert_eq!(host.reply_to(1), Reply::Reconciled { ended: 0 });
    host.send_as(2, &close(&a));
    drop(held);
    assert_eq!(
        host.reply_to(2),
        Reply::Closed,
        "only B's own replies reach B"
    );
    let (status, log) = host.stop();
    assert_eq!(status.code(), Some(0), "{log}");
}

/// The git program in `dir`, with no system or global config: its output.
fn git_at(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", text(&out.stderr));
    text(&out.stdout)
}

/// The id of the remote-backed volume these tests make.
const HOME_ID: &str = "0b1c2d3e-4f50-4617-8293-a4b5c6d7e8f9";

/// How long a home host may take to serve or settle before a test fails.
const HOME_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// The remote-backed volume `t`, made on a new `TestHome` by `init --home`
/// in a state area then removed, and one node's cache root.
struct OnHome {
    home: agentfs_test_home::TestHome,
    node: Volume,
    conf: PathBuf,
}

impl OnHome {
    fn new() -> Self {
        let home = agentfs_test_home::TestHome::new().unwrap();
        let node = Volume {
            dir: tempfile::tempdir().unwrap(),
            id: String::new(),
        };
        let conf = node.p("home.conf");
        std::fs::write(
            &conf,
            format!("[remote \"home\"]\n\turl = {}\n", home.url()),
        )
        .unwrap();
        let made = node.p("made");
        let out = node
            .command_at(&made)
            .args(["init", "--volume", "t", "--include"])
            .arg(&conf)
            .args(["--home", "home", "--volume-id", HOME_ID])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
        assert_eq!(text(&out.stdout).trim(), format!("home created {HOME_ID}"));
        std::fs::remove_dir_all(&made).unwrap();
        Self { home, node, conf }
    }

    fn root(&self) -> PathBuf {
        self.node.p("node")
    }

    fn id(&self) -> agentfs_contracts::volume::VolumeId {
        HOME_ID.parse().unwrap()
    }

    /// `agentfs host --home home --volume-id .. --cache .. --include ..`;
    /// its end checks the cache's lock is free.
    fn host(&self) -> Host {
        let root = self.root();
        let conf = self.conf.to_str().unwrap();
        let mut host = self.node.host(&[
            "--home",
            "home",
            "--volume-id",
            HOME_ID,
            "--cache",
            root.to_str().unwrap(),
            "--include",
            conf,
            "--node",
            "node-1",
        ]);
        host.lease = root.join("locks").join(HOME_ID);
        host
    }

    fn cache(&self) -> PathBuf {
        self.root().join("caches").join(HOME_ID)
    }

    /// The cache's phase, from its record.
    fn phase(&self) -> Option<agentfs_contracts::phase::Phase> {
        agentfs_engine::cache::CacheDir::read_phase(&self.root(), self.id())
            .unwrap()
            .map(|record| record.phase)
    }

    /// What the home's `line` says.
    fn line(&self) -> agentfs_contracts::replication::line::LineCommit {
        let line = agentfs_contracts::replication::Prefix::of(
            &agentfs_contracts::name::VolumeName::parse("t").unwrap(),
        )
        .line();
        let refs = self.home.refs().unwrap();
        let at = refs.get(line.as_str()).expect("the home holds a line");
        let commit = git_at(self.home.path(), &["cat-file", "commit", at]);
        let message = commit.split_once("\n\n").map_or("", |(_, m)| m);
        agentfs_contracts::replication::line::decode(message).unwrap()
    }
}

/// Sends `request` until the host answers it `want` (the kubelet's retry of
/// NodePublish and NodeUnpublish), and returns every answer before it. A
/// reply to another id (a held request's) is kept in `others`.
fn ask_until(
    host: &mut Host,
    request: &Request,
    want: Answer,
    others: &mut Vec<Envelope<Reply>>,
) -> Vec<Answer> {
    let deadline = std::time::Instant::now() + HOME_WAIT;
    let mut before = Vec::new();
    loop {
        let id = host.send(request);
        let answer = loop {
            let reply = host.reply();
            if reply.id != id {
                others.push(reply);
                continue;
            }
            match reply.body {
                Reply::Phase { answer, .. } => break answer,
                other => panic!("{request:?} answered {other:?}"),
            }
        };
        if answer == want {
            return before;
        }
        before.push(answer);
        assert!(
            std::time::Instant::now() < deadline,
            "{request:?} never answered {want:?}: {before:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Sends `unpublish` until the host answers `ok`, or ends: once its cache
/// is removed it exits, so a retry may find it gone (the plugin then reads
/// the cache's record, which is gone too). Returns every answer before.
fn unpublish_until_settled(host: &mut Host) -> Vec<Answer> {
    let deadline = std::time::Instant::now() + HOME_WAIT;
    let mut before = Vec::new();
    loop {
        let line = serde_json::to_string(&Envelope {
            id: host.next,
            body: Request::Unpublish,
        })
        .unwrap();
        host.next += 1;
        let control = host.control.as_mut().expect("the channel is open");
        if writeln!(control, "{line}").is_err() {
            return before;
        }
        let Some(line) = host.line() else {
            return before;
        };
        match serde_json::from_str::<Envelope<Reply>>(&line).unwrap().body {
            Reply::Phase {
                answer: Answer::Ok, ..
            } => return before,
            Reply::Phase { answer, .. } => before.push(answer),
            other => panic!("unpublish answered {other:?}"),
        }
        assert!(
            std::time::Instant::now() < deadline,
            "unpublish never settled: {before:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

fn publish_of(uid: &str) -> Request {
    Request::Publish {
        pod: pod("ns", "p", uid),
    }
}

/// The tracer (the real binary, no FUSE): the host's hello comes before
/// anything is laid out; `publish` answers `unavailable` while it lays the
/// cache out, then `ok`, its record `Serving` and the home's line a stage
/// held by the pod; `unpublish` answers `aborted` until the release lands,
/// then `ok` (or the host has ended by the next ask: it exits once its cache
/// is settled); the host exits 0, the cache is kept on the node, settled,
/// and the line is released.
///
/// Mutation: answer `Unpublish` OK at `Serving`.
#[test]
fn home_host_from_publish_to_removal() {
    let on = OnHome::new();
    let mut host = on.host();
    assert_eq!(host.hello().id, on.id());
    assert!(!on.cache().join("state").exists(), "the hello comes first");
    let mut others = Vec::new();
    let waited = ask_until(&mut host, &publish_of("uid-1"), Answer::Ok, &mut others);
    assert!(
        matches!(waited.first(), Some(Answer::Unavailable(_))),
        "{waited:?}"
    );
    assert!(
        matches!(on.phase(), Some(Phase::Serving { ref hold, .. }) if hold.as_str() == "uid-1"),
        "{:?}",
        on.phase()
    );
    let line = on.line();
    assert_eq!(line.kind(), LineKind::Stage);
    assert_eq!(line.hold().map(Label::as_str), Some("uid-1"));
    let waited = unpublish_until_settled(&mut host);
    assert!(
        matches!(waited.first(), Some(Answer::Aborted(_))),
        "{waited:?}"
    );
    assert!(others.is_empty(), "{others:?}");
    let (status, log) = host.stop();
    assert_eq!(status.code(), Some(0), "{log}");
    assert!(
        matches!(on.phase(), Some(Phase::Settled { line: Some(_) })),
        "the cache is kept, settled: {:?} {log}",
        on.phase()
    );
    assert!(
        on.root().join("locks").join(HOME_ID).exists(),
        "its lock file is kept"
    );
    assert_eq!(on.line().state(), LineState::Released);
}

/// End of input at `Serving` (the plugin's shutdown) abandons the host: it
/// exits 3, and its record and its hold of the line stay for the next host.
///
/// Mutation: treat end of input as an unpublish.
#[test]
fn end_of_input_never_releases() {
    let on = OnHome::new();
    let mut host = on.host();
    host.hello();
    ask_until(&mut host, &publish_of("uid-1"), Answer::Ok, &mut Vec::new());
    let (status, log) = host.stop();
    assert_eq!(status.code(), Some(3), "{log}");
    assert!(matches!(on.phase(), Some(Phase::Serving { .. })), "{log}");
    let line = on.line();
    assert_eq!(line.state(), LineState::Held, "{line:?}");
    assert_eq!(line.hold().map(Label::as_str), Some("uid-1"));
}

/// An `open` sent before the `publish` waits while the cache is laid out,
/// and is answered once the host serves, never refused `not_serving`.
///
/// Mutation: answer it `NotServing` while laying out.
#[test]
fn opens_wait_until_serving() {
    let on = OnHome::new();
    let mut host = on.host();
    host.hello();
    let at = mkdir(&on.node, "view");
    let open_id = host.send(&open(TreeRef::Root, &at, "csi-a", pod("ns", "p", "uid-1")));
    let mut others = Vec::new();
    ask_until(&mut host, &publish_of("uid-1"), Answer::Ok, &mut others);
    let deadline = std::time::Instant::now() + HOME_WAIT;
    while !others.iter().any(|r| r.id == open_id) {
        assert!(
            std::time::Instant::now() < deadline,
            "the open is never answered"
        );
        others.push(host.reply());
    }
    let reply = others.into_iter().find(|r| r.id == open_id).unwrap().body;
    assert_ne!(kind(&reply), Some(RefusalKind::NotServing), "{reply:?}");
    if matches!(reply, Reply::Opened { .. }) {
        // With root and FUSE the view is mounted: it is closed first.
        assert_eq!(host.ask(&close(&at)), Reply::Closed);
    }
}

/// A node-homed host refuses `publish` and `unpublish` (`not_home`): they
/// are a remote-backed host's.
///
/// Mutation: serve a `Publish` on a node-homed host.
#[test]
fn a_node_homed_host_refuses_publish() {
    let v = Volume::new();
    let mut host = v.host(&[]);
    host.hello();
    for request in [publish_of("uid-1"), Request::Unpublish] {
        let reply = host.ask(&request);
        assert_eq!(kind(&reply), Some(RefusalKind::NotHome), "{reply:?}");
    }
    let (status, log) = host.stop();
    assert_eq!(status.code(), Some(0), "{log}");
}

/// `--open-mark`: refused where the mark is not there, by `init` and by
/// `host`, before anything is written; held for the host's life, so the
/// mark's keeper withdraws it only once the host has ended.
///
/// Mutation: open the state area before the mark is held; drop the mark
/// once the volume is staged.
#[test]
fn a_host_holds_its_disks_open_mark_until_it_ends() {
    let v = Volume::new();
    let mark = v.p("agentfs.open");
    let flag = ["--open-mark", mark.to_str().unwrap()];

    let other = v.p("other");
    let init = v
        .command_at(&other)
        .args(["init", "--volume", "t"])
        .args(flag)
        .output()
        .unwrap();
    assert_eq!(init.status.code(), Some(BUSY), "{}", text(&init.stderr));
    assert!(text(&init.stderr).contains("its disk is not mounted here"));
    assert!(!other.exists(), "init wrote beneath a missing mount");
    let before = v.snapshot();
    let (status, log) = v.host(&flag).wait();
    assert_eq!(status.code(), Some(BUSY), "{log}");
    assert_eq!(v.snapshot(), before);

    let kept = agentfs_os::open_mark::make(&mark).unwrap();
    let mut host = v.host(&flag);
    host.hello();
    let withdrawn = std::thread::spawn(move || kept.withdraw());
    // The withdrawal cannot end while the host lives: whichever way the
    // threads run, the mark is there now.
    assert!(matches!(
        host.ask(&Request::Reconcile),
        Reply::Reconciled { .. }
    ));
    assert!(mark.exists(), "the mark went with a host still open");
    let (status, log) = host.stop();
    assert_eq!(status.code(), Some(0), "{log}");
    withdrawn.join().unwrap().unwrap();
    assert!(!mark.exists());
}

/// A volume on a disk of its own whose patch remote accepts every connection
/// and never answers: its host serves all the same, asks again while it
/// serves, and a stop ends it at once, whether it serves or still starts.
///
/// Mutation: let no signal cancel the start's fetch, or never ask again.
#[test]
fn a_silent_patch_remote_holds_no_disk_volume() {
    use std::time::{Duration, Instant};
    const SOON: Duration = Duration::from_secs(15);
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/silent.git", silent.local_addr().unwrap());
    let (asking, asked) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut kept = Vec::new();
        for connection in silent.incoming() {
            kept.push(connection);
            if asking.send(()).is_err() {
                return;
            }
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let include = dir.path().join("operator.conf");
    let settings = |timeout: &str| {
        let text = format!(
            "[agentfs]\n\tpatchRemote = silent\n\tpatchFetchTimeout = {timeout}\n\
             [remote \"silent\"]\n\turl = {url}\n"
        );
        std::fs::write(&include, text).unwrap();
    };
    settings("10m");
    let v = Volume::with_init(&["--include", include.to_str().unwrap()]);
    let mark = v.p("agentfs.open");
    let _kept = agentfs_os::open_mark::make(&mark).unwrap();
    let flags = ["--open-mark", mark.to_str().unwrap(), "--push-grace", "1s"];

    let mut starting = v.host(&flags);
    asked.recv_timeout(SOON).expect("its start asks the remote");
    let began = Instant::now();
    let pid = rustix::process::Pid::from_child(&starting.child);
    rustix::process::kill_process(pid, rustix::process::Signal::TERM).unwrap();
    let (status, log) = starting.wait();
    assert!(began.elapsed() < SOON, "{:?}: {log}", began.elapsed());
    assert_eq!(status.code(), Some(0), "{log}");

    settings("1s");
    let mut serving = v.host(&flags);
    serving.hello();
    for time in ["at the start", "while it serves"] {
        let ends = Instant::now() + SOON;
        while !serving
            .logged
            .recv_timeout(ends.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|_| panic!("no failed fetch {time}"))
            .contains("PatchFetchFailed")
        {}
    }
    let began = Instant::now();
    let (status, log) = serving.stop();
    assert!(began.elapsed() < SOON, "{:?}: {log}", began.elapsed());
    assert_eq!(status.code(), Some(0), "{log}");
}

/// A host given `--open-mark` ends by itself, exit 1, once its disk refuses
/// a write, with a view open: the view is left stale, for the next host.
/// The volume is on an ext4 disk of its own (a loop device) that the kernel
/// turns read-only at an error, as it does when a disk stops answering; no
/// request asks the host to end.
///
/// Mutation: tell the host's loop nothing at a stopped actor; wait for the
/// views to close.
#[test]
#[ignore = "needs root, /dev/fuse and a loop device: ci/fuse-tests.sh"]
fn a_host_on_a_disk_ends_once_recording_has_stopped() {
    fn run(program: &str, args: &[&str]) -> String {
        let out = Command::new(program).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "{program} {args:?}: {}",
            text(&out.stderr)
        );
        text(&out.stdout).trim().to_owned()
    }
    /// The disk, unmounted and detached however the test ends.
    struct Disk {
        device: String,
        at: PathBuf,
    }
    impl Drop for Disk {
        fn drop(&mut self) {
            let _ = Command::new("umount").arg(&self.at).status();
            let _ = Command::new("losetup").args(["-d", &self.device]).status();
        }
    }

    let Some(v) = Volume::mounted() else { return };
    let (image, at) = (v.p("image"), mkdir(&v, "disk"));
    std::fs::File::create(&image)
        .unwrap()
        .set_len(128 << 20)
        .unwrap();
    run("mkfs.ext4", &["-q", image.to_str().unwrap()]);
    let device = run("losetup", &["-f", "--show", image.to_str().unwrap()]);
    let disk = Disk { device, at };
    let on = disk.at.to_str().unwrap();
    run("mount", &["-o", "errors=remount-ro", &disk.device, on]);

    let mark = disk.at.join("agentfs.open");
    let _kept = agentfs_os::open_mark::make(&mark).unwrap();
    let flag = ["--open-mark", mark.to_str().unwrap()];
    let state = disk.at.join("state");
    let init = v
        .command_at(&state)
        .args(["init", "--volume", "t"])
        .args(flag)
        .output()
        .unwrap();
    assert!(init.status.success(), "{}", text(&init.stderr));
    let mut host = v.host_at(&state, &flag);
    host.hello();
    let a = mkdir(&v, "a");
    assert!(matches!(
        host.ask(&open(TreeRef::Root, &a, "a", pod("ns", "p1", "u1"))),
        Reply::Opened { .. }
    ));
    std::fs::write(a.join("f"), "f\n").unwrap();

    let name = Path::new(&disk.device).file_name().unwrap();
    let error = Path::new("/sys/fs/ext4")
        .join(name)
        .join("trigger_fs_error");
    std::fs::write(error, "a test's disk error").unwrap();
    let wrote = std::fs::File::create(a.join("g")).and_then(|file| file.sync_all());
    assert!(wrote.is_err(), "a write the disk refused was answered");
    // The lease's file cannot be opened for writing on the disk any more:
    // the end checks the lease of the volume beside it, which is free.
    host.lease = v.lease_path();
    let (status, log) = host.wait();
    assert_eq!(status.code(), Some(1), "{log}");
    assert!(
        log.contains("recording has stopped with 1 view(s) open"),
        "{log}"
    );
    assert!(matches!(mount_state(&a).unwrap(), MountState::Stale { .. }));
    run("umount", &[a.to_str().unwrap()]);
}
