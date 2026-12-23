//! No git the tree engine runs as a holder of a volume's lease forks
//! (docs/library/engine.md): each is one process, so the end of the lease's
//! children (`Recording::end_git_children`) leaves no process on the lease.
//! Nothing in a release enforces it; these tests prove it on the real
//! engine path: a volume's writes and settles (`git fast-import`, the
//! alignment's `git diff`), its repack (`pack-objects`, `multi-pack-index
//! write` and `expire`), a fork's checkout, landing and sync (`merge-base
//! --is-ancestor`), a reopen (the
//! store's reads) and `verify_flagged` (`agentfs verify`).
//! [`no_git_the_engine_runs_forks`] names each command it must see, so a
//! path that stops running one fails it.
//!
//! Two views of the processes:
//! - **Every fork, as it is tried.** `tree_git::run_git_from` points every
//!   holder's git at a copy of the test-built `agentfs-no-fork-git`
//!   (tests/support/no_fork_git.rs). It sends the test its pid, its parent,
//!   whether it holds the lease and its arguments, with the listener of a
//!   seccomp filter under which every fork notifies the test, then `exec`s
//!   the real git, the same process. The test records each fork, git or
//!   not, by name or by absolute path, short-lived or not, and lets it go
//!   on, so the engine's path runs to the end and the test names each one.
//!   Git runs git through `GIT_EXEC_PATH`, which points at the wrapper too,
//!   so a git that git runs is reported as well.
//! - **The kernel's children.** The test process is a child subreaper
//!   (`PR_SET_CHILD_SUBREAPER`): a process that outlives the git that
//!   started it becomes the test's child, and once the volume is closed,
//!   when every git has exited, any child left is one.
//!
//! Not seen: a fork the filter lets through, a thread's `clone` (allowed:
//! git's threads are no processes). The filter is the test's, never a
//! release's: no host needs seccomp.
//!
//! The wrapper and the subreaper are the process's: one test runs at a
//! time ([`WATCH`]).

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use agentfs_contracts::TreeId;
use agentfs_engine::tree_actor::{Took, TreeActor, Upkeep};
use trees::{ATTRS, new_actor, new_actor_with, reopen, writer};

#[path = "support/trees.rs"]
mod trees;

/// How long a git the test waits for may take to start: a bound on a hang,
/// never a wait for an event.
const HANG: Duration = Duration::from_secs(120);

/// Between a report's arguments.
const SEP: char = '\u{1f}';

/// The test's own datagram after every report it waits for.
const END: &[u8] = b"end";

/// One git the wrapper saw start.
#[derive(Clone, Debug)]
struct Started {
    pid: u32,
    parent: u32,
    /// It had the volume's lease open: started through
    /// `InheritedLock::spawn_with`.
    held: bool,
    args: Vec<String>,
}

impl Started {
    fn parse(line: &str) -> Option<Self> {
        let mut args = line.split(SEP);
        let mut fields = args.next()?.split(' ');
        let pid = fields.next()?.parse().ok()?;
        let parent = fields.next()?.parse().ok()?;
        let held = fields.next()? == "1";
        Some(Self {
            pid,
            parent,
            held,
            args: args.map(str::to_owned).collect(),
        })
    }

    /// The git command: its first argument past `-c <key=value>` pairs and
    /// options.
    fn command(&self) -> &str {
        let mut args = self.args.iter();
        while let Some(arg) = args.next() {
            if arg == "-c" {
                args.next();
            } else if !arg.starts_with('-') {
                return arg;
            }
        }
        ""
    }

    /// `git multi-pack-index write`, `git fast-import`, ...: the command
    /// and, for the commands with subcommands or modes the test tells
    /// apart, its next argument. Both index writes of the repack (a
    /// roll-up's and the rewrite after a failed step) run `git
    /// multi-pack-index write --preferred-pack=<the last roll-up>`, one
    /// command: the test drives the roll-up's.
    fn named(&self) -> String {
        let command = self.command();
        let next = self
            .args
            .iter()
            .skip_while(|a| a.as_str() != command)
            .nth(1);
        match (command, next) {
            ("multi-pack-index" | "cat-file", Some(sub)) if !sub.starts_with('-') => {
                format!("git {command} {sub}")
            }
            ("merge-base", Some(mode)) => format!("git {command} {mode}"),
            _ => format!("git {command}"),
        }
    }
}

/// A fork the filter of a reported git notified.
#[derive(Clone, Debug)]
struct Fork {
    /// The reported git whose filter it is: the git, or a process it
    /// started.
    git: String,
    git_pid: u32,
    pid: u32,
    comm: String,
    call: &'static str,
}

enum Message {
    Started(Started),
    End,
}

/// The wrapper's directory, its socket, what came down it and the forks
/// its filters notified.
struct Watch {
    dir: PathBuf,
    socket: PathBuf,
    lines: Receiver<Message>,
    forks: Arc<Mutex<Vec<Fork>>>,
}

/// The process's one watch, set up at the first test: the engine's git
/// directory can be set once, and the subreaper is the process's.
static WATCH: OnceLock<Mutex<Watch>> = OnceLock::new();

fn watch() -> std::sync::MutexGuard<'static, Watch> {
    WATCH
        .get_or_init(|| Mutex::new(Watch::install()))
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

impl Watch {
    fn install() -> Self {
        // SAFETY: prctl with integer arguments only.
        let set = unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1 as libc::c_ulong) };
        assert_eq!(set, 0, "{}", io::Error::last_os_error());
        let dir = tempfile::tempdir().unwrap().keep();
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::copy(env!("CARGO_BIN_EXE_agentfs-no-fork-git"), bin.join("git")).unwrap();
        let socket = dir.join("reports");
        let receiver = UnixDatagram::bind(&socket).unwrap();
        let forks = Arc::new(Mutex::new(Vec::new()));
        let (tx, lines) = std::sync::mpsc::channel();
        {
            let forks = Arc::clone(&forks);
            std::thread::spawn(move || read_reports(&receiver, &tx, &forks));
        }
        agentfs_engine::tree_git::run_git_from(bin).unwrap();
        Self {
            dir,
            socket,
            lines,
            forks,
        }
    }

    /// Configures the wrapper for a volume whose lease is `lock`, with
    /// `probe`, `(command, script)`, run in place of the real git for a git
    /// whose arguments hold `command`; and drops what an earlier test left.
    fn arm(&mut self, lock: &Path, probe: Option<(&str, &str)>) {
        let git = agentfs_git::git_cli::find_git().expect("git is installed");
        let mut config = format!(
            "{}\n{}\n{}\n",
            self.socket.display(),
            lock.display(),
            git.display()
        );
        if let Some((command, script)) = probe {
            let program = self.dir.join("probe");
            let staged = self.dir.join("probe.new");
            std::fs::write(&staged, script.replace("{git}", &git.display().to_string())).unwrap();
            std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::rename(&staged, &program).unwrap();
            config.push_str(&format!("probe {command} {}\n", program.display()));
        }
        let staged = self.dir.join("config.new");
        std::fs::write(&staged, config).unwrap();
        std::fs::rename(&staged, self.dir.join("config")).unwrap();
        let _ = self.drain();
        self.forks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// Every git reported until `wanted` is, which is returned last.
    fn until(&self, wanted: impl Fn(&Started) -> bool, what: &str) -> Vec<Started> {
        let mut seen = Vec::new();
        loop {
            match self.lines.recv_timeout(HANG) {
                Ok(Message::Started(started)) => {
                    let found = wanted(&started);
                    seen.push(started);
                    if found {
                        return seen;
                    }
                }
                Ok(Message::End) => panic!("an end mark nobody sent"),
                Err(RecvTimeoutError::Timeout) => panic!("no {what} started; saw {seen:?}"),
                Err(RecvTimeoutError::Disconnected) => panic!("the reports ended"),
            }
        }
    }

    /// Every git reported until `wanted` is, added to `seen`, unless one in
    /// `seen` is already.
    fn since(&self, seen: &mut Vec<Started>, wanted: impl Fn(&Started) -> bool, what: &str) {
        if !seen.iter().any(&wanted) {
            seen.extend(self.until(wanted, what));
        }
    }

    /// Every git reported since the last drain, and every fork their
    /// filters notified. A socket's datagrams keep their order, so every
    /// report sent before the test's end mark comes before it; a fork is
    /// recorded before it is let go on, so every fork of a git that has
    /// exited is.
    fn drain(&mut self) -> (Vec<Started>, Vec<Fork>) {
        UnixDatagram::unbound()
            .unwrap()
            .send_to(END, &self.socket)
            .unwrap();
        let mut seen = Vec::new();
        while let Message::Started(started) = self.lines.recv_timeout(HANG).expect("the end mark") {
            seen.push(started);
        }
        let forks = std::mem::take(&mut *self.forks.lock().unwrap_or_else(PoisonError::into_inner));
        (seen, forks)
    }
}

/// The reports' reader: each datagram is a report with its git's listener,
/// whose notifications a thread of its own answers, or the end mark.
fn read_reports(receiver: &UnixDatagram, tx: &Sender<Message>, forks: &Arc<Mutex<Vec<Fork>>>) {
    loop {
        let (data, listener) = receive(receiver).expect("a report");
        if data == END {
            if tx.send(Message::End).is_err() {
                return;
            }
            continue;
        }
        let line = String::from_utf8(data).expect("a report's text");
        let started = Started::parse(&line).unwrap_or_else(|| panic!("a report: {line:?}"));
        let listener = listener.unwrap_or_else(|| panic!("a report without its filter: {line:?}"));
        let (git, git_pid, forks) = (started.named(), started.pid, Arc::clone(forks));
        std::thread::spawn(move || answer(&listener, &git, git_pid, &forks));
        if tx.send(Message::Started(started)).is_err() {
            return;
        }
    }
}

/// One datagram and the descriptor it carries, if any.
fn receive(socket: &UnixDatagram) -> io::Result<(Vec<u8>, Option<OwnedFd>)> {
    let mut data = vec![0u8; 1 << 16];
    let mut iov = libc::iovec {
        iov_base: data.as_mut_ptr().cast(),
        iov_len: data.len(),
    };
    // SAFETY: CMSG_SPACE computes a size.
    let space = unsafe { libc::CMSG_SPACE(size_of::<libc::c_int>() as u32) } as usize;
    let mut control = vec![0u8; space];
    // SAFETY: a zeroed msghdr is valid; its buffers outlive the recvmsg,
    // and a descriptor the kernel passed is this process's to own.
    unsafe {
        let mut message: libc::msghdr = std::mem::zeroed();
        message.msg_iov = &raw mut iov;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = space as _;
        let read = libc::recvmsg(socket.as_raw_fd(), &raw mut message, libc::MSG_CMSG_CLOEXEC);
        if read < 0 {
            return Err(io::Error::last_os_error());
        }
        assert_eq!(message.msg_flags & libc::MSG_TRUNC, 0, "a report too long");
        data.truncate(read as usize);
        let header = libc::CMSG_FIRSTHDR(&raw const message);
        let fd = (!header.is_null()
            && (*header).cmsg_level == libc::SOL_SOCKET
            && (*header).cmsg_type == libc::SCM_RIGHTS)
            .then(|| {
                OwnedFd::from_raw_fd(
                    libc::CMSG_DATA(header)
                        .cast::<libc::c_int>()
                        .read_unaligned(),
                )
            });
        Ok((data, fd))
    }
}

/// Answers the notifications of `git`'s filter, until no process is under
/// it: each fork is recorded, then let go on.
fn answer(listener: &OwnedFd, git: &str, git_pid: u32, forks: &Mutex<Vec<Fork>>) {
    loop {
        let mut poll = libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one pollfd, this stack value.
        if unsafe { libc::poll(&raw mut poll, 1, -1) } < 0 {
            assert_eq!(
                io::Error::last_os_error().kind(),
                io::ErrorKind::Interrupted
            );
            continue;
        }
        if poll.revents & libc::POLLIN == 0 {
            return;
        }
        // SAFETY: a zeroed seccomp_notif, as the kernel requires, which
        // the ioctl fills.
        let mut notif: libc::seccomp_notif = unsafe { std::mem::zeroed() };
        // SAFETY: the listener's ioctl with its own struct.
        if unsafe {
            libc::ioctl(
                listener.as_raw_fd(),
                libc::SECCOMP_IOCTL_NOTIF_RECV,
                &raw mut notif,
            )
        } < 0
        {
            // ENOENT: the caller died before the test read it.
            continue;
        }
        let comm = std::fs::read_to_string(format!("/proc/{}/comm", notif.pid))
            .map_or_else(|_| "?".to_owned(), |c| c.trim_end().to_owned());
        let call = match i64::from(notif.data.nr) {
            libc::SYS_clone => "clone",
            #[cfg(target_arch = "x86_64")]
            libc::SYS_fork => "fork",
            #[cfg(target_arch = "x86_64")]
            libc::SYS_vfork => "vfork",
            _ => "a fork",
        };
        forks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Fork {
                git: git.to_owned(),
                git_pid,
                pid: notif.pid,
                comm,
                call,
            });
        let mut response = libc::seccomp_notif_resp {
            id: notif.id,
            val: 0,
            error: 0,
            flags: libc::SECCOMP_USER_NOTIF_FLAG_CONTINUE as u32,
        };
        // SAFETY: the listener's ioctl with its own struct. ENOENT: the
        // caller died meanwhile.
        unsafe {
            libc::ioctl(
                listener.as_raw_fd(),
                libc::SECCOMP_IOCTL_NOTIF_SEND,
                &raw mut response,
            );
        }
    }
}

/// What forked, once every git has exited: each fork a filter notified;
/// each reported git that the engine did not start itself, holding the
/// lease; and each process the subreaper inherited. The inherited ones are
/// killed and reaped.
fn found(started: &[Started], forks: &[Fork]) -> Vec<String> {
    let me = std::process::id();
    let by_pid: BTreeMap<u32, &Started> = started.iter().map(|s| (s.pid, s)).collect();
    let name = |pid: u32| {
        by_pid
            .get(&pid)
            .map_or_else(|| format!("process {pid}"), |s| s.named())
    };
    let mut found: Vec<String> = forks
        .iter()
        .map(|f| {
            let who = if f.pid == f.git_pid {
                "it".to_owned()
            } else {
                format!("process {} ({}) under it", f.pid, f.comm)
            };
            format!(
                "{} (pid {}) forked: {who} called {}",
                f.git, f.git_pid, f.call
            )
        })
        .collect();
    for s in started {
        if s.parent != me {
            found.push(format!(
                "{} (pid {}) was started by {}, not the engine",
                s.named(),
                s.pid,
                name(s.parent)
            ));
        } else if !s.held {
            found.push(format!(
                "{} (pid {}) did not hold the lease",
                s.named(),
                s.pid
            ));
        }
    }
    for pid in children() {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        let comm = stat
            .split_once(" (")
            .and_then(|(_, rest)| rest.rsplit_once(')'))
            .map_or("?", |(comm, _)| comm);
        found.push(format!(
            "process {pid} ({comm}) outlived the git that started it"
        ));
        // SAFETY: kill and waitpid of a child of this process.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGKILL);
            libc::waitpid(pid as libc::pid_t, std::ptr::null_mut(), 0);
        }
    }
    found
}

/// The test process's children, those that exited unreaped included.
fn children() -> BTreeSet<u32> {
    let mut found = BTreeSet::new();
    for task in std::fs::read_dir("/proc/self/task").unwrap() {
        let path = task.unwrap().path().join("children");
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        found.extend(
            text.split_whitespace()
                .filter_map(|p| p.parse::<u32>().ok()),
        );
    }
    found
}

fn put(v: &mut TreeActor, path: &str, bytes: &[u8]) {
    let h = v
        .write_open(TreeId::Root, path, &writer("w"), Some(ATTRS))
        .unwrap();
    v.truncate(h, 0).unwrap();
    v.write(h, 0, bytes, false).unwrap();
    v.close(h).unwrap();
}

/// A volume's life through the gits the engine starts as a holder: its
/// `init`; creates and a rewrite, each settled (`fast-import`; the
/// rewrite's alignment, `diff`); a repack's roll-up (`pack-objects`,
/// `multi-pack-index write`), whose expiry is the reopen's; a file git
/// streams checked out into a fork (`cat-file blob`), whose change lands
/// beside one of the root's, and the fork's sync to that landing (`merge-base
/// --is-ancestor`);
/// a reopen's expiry (`multi-pack-index expire`) and recovery (`cat-file
/// --batch-check`, `rev-list`, `log`) and a
/// read; then `verify_flagged` on the closed volume (`for-each-ref`).
/// Returns every git reported and every fork.
fn a_volumes_life(watch: &mut Watch, state: &Path) -> (Vec<Started>, Vec<Fork>) {
    // Any two packs roll up, so three saves run the repack.
    let mut upkeep = Upkeep::default();
    upkeep.repack_from = 2;
    let mut v = new_actor_with(state, upkeep);
    put(&mut v, "a", b"one\ntwo\nthree\n");
    v.settle().unwrap();
    put(&mut v, "a", b"one\n2\nthree\n");
    v.settle().unwrap();
    let mut seen = watch.until(|s| s.command() == "diff", "alignment's git diff");
    // Each settle builds a batch, its own pack: two of a size roll up at
    // the first run that finds them, before the diff or after it. Its
    // expiry waits for a built event after the roll-up's run ended, which
    // the test cannot see, so the reopen's start expires it.
    put(&mut v, "b", b"b\n");
    v.settle().unwrap();
    watch.since(&mut seen, |s| s.command() == "pack-objects", "roll-up");
    watch.since(
        &mut seen,
        |s| s.named() == "git multi-pack-index write",
        "roll-up's index",
    );
    // A file git streams (over agentfs_engine::tree_git::STREAMED_BLOB),
    // checked out into a fork, whose change then lands.
    let big = vec![b'x'; 9 << 20];
    put(&mut v, "big", &big);
    v.settle().unwrap();
    let fork = trees::rowless_fork(&mut v);
    let h = v
        .write_open(fork, "a", &writer("fork"), Some(ATTRS))
        .unwrap();
    v.write(h, 0, b"four\n", true).unwrap();
    v.close(h).unwrap();
    put(&mut v, "a", b"zero\none\n2\nthree\n");
    v.settle().unwrap();
    assert_eq!(v.take_next(TreeId::Root).unwrap(), Took::Taken);
    v.settle().unwrap();
    // The fork's sync to the root's landing: whether the root's head is in
    // the fork's history.
    while v.take_next(fork).unwrap() == Took::Taken {}
    v.settle().unwrap();
    assert_eq!(v.read(fork, "a").unwrap(), b"zero\none\n2\nthree\nfour\n");
    drop(v);
    let v = reopen(state);
    assert_eq!(
        v.read(TreeId::Root, "a").unwrap(),
        b"zero\none\n2\nthree\nfour\n"
    );
    drop(v);
    agentfs_engine::tree_actor::verify_flagged(
        state,
        &agentfs_contracts::pod::PodContext::default(),
        None,
    )
    .unwrap();
    let (more, forks) = watch.drain();
    seen.extend(more);
    (seen, forks)
}

/// Every git the engine runs as a holder of the lease is one process: none
/// forks, none leaves a process behind, and each holds the lease.
#[test]
fn no_git_the_engine_runs_forks() {
    let mut watch = watch();
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    watch.arm(&state.join("actor.lock"), None);
    let (started, forks) = a_volumes_life(&mut watch, &state);
    let covered: BTreeSet<String> = started.iter().map(Started::named).collect();
    let found = found(&started, &forks);
    assert!(
        found.is_empty(),
        "{}\n(covered: {covered:?})",
        found.join("\n")
    );
    for wanted in [
        "git init",
        "git fast-import",
        "git diff",
        "git cat-file blob",
        "git pack-objects",
        "git multi-pack-index write",
        "git multi-pack-index expire",
        "git merge-base --is-ancestor",
        "git cat-file",
        "git rev-list",
        "git log",
        "git for-each-ref",
    ] {
        assert!(covered.contains(wanted), "{wanted} never ran: {covered:?}");
    }
}

/// The check fails when a git forks, and names it: a `git fast-import`
/// that runs a short-lived program by absolute path, a git by absolute
/// path, and one that outlives it.
#[test]
fn a_git_that_forks_is_found() {
    let mut watch = watch();
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    watch.arm(
        &state.join("actor.lock"),
        Some((
            "fast-import",
            "#!/bin/sh\n\
             /bin/true\n\
             '{git}' version >/dev/null\n\
             /bin/sleep 600 </dev/null >/dev/null 2>&1 &\n\
             exec '{git}' \"$@\"\n",
        )),
    );
    let mut v = new_actor(&state);
    put(&mut v, "a", b"a\n");
    v.settle().unwrap();
    drop(v);
    let (started, forks) = watch.drain();
    let found = found(&started, &forks);
    let by_fast_import = found
        .iter()
        .filter(|f| f.starts_with("git fast-import (pid ") && f.contains(" forked: it called "))
        .count();
    let left = found
        .iter()
        .any(|f| f.ends_with("(sleep) outlived the git that started it"));
    assert!(by_fast_import >= 3 && left, "{found:?}");
}
