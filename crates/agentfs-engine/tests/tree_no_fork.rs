//! No git the tree engine runs as a holder of a volume's lease forks
//! (docs/library/engine.md): each is one process, so the end of the lease's
//! children (`Recording::end_git_children`) leaves no process on the lease.
//! Nothing in the kernel enforces it; these tests prove it on the real
//! engine path: a volume's writes and settles (`git fast-import`, the
//! alignment's `git diff`), its repack (`pack-objects`, `multi-pack-index
//! write` and `expire`), a fork's checkout and landing, and a reopen (the
//! store's reads). [`no_git_the_engine_runs_forks`] names each command it
//! must see, so a path that stops running one fails it.
//!
//! Two views of the processes, because neither sees every fork alone:
//! - **A wrapper.** `tree_git::run_git_from` points every holder's git at a
//!   `git` script that reports its pid, its parent, whether it holds the
//!   lease and its arguments down a FIFO, then `exec`s the real git, the
//!   same process. Git runs git through `GIT_EXEC_PATH`, which points at
//!   the wrapper too, so a git that runs git is reported, with the git it
//!   runs under.
//! - **The kernel.** The test process is a child subreaper
//!   (`PR_SET_CHILD_SUBREAPER`): a process that outlives the git that
//!   started it, git or not, becomes the test's child, and once the volume
//!   is closed, when every git has exited, any child left is one.
//!
//! What neither sees: a process that is not git (a helper, a shell), which
//! a git starts and waits for before it exits. Its `PATH` holds only the
//! wrapper, so such a helper run by name fails its git, and the call with it.
//!
//! The wrapper and the subreaper are the process's: one test runs at a
//! time ([`WATCH`]).

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;

use agentfs_contracts::TreeId;
use agentfs_engine::tree_actor::{Took, TreeActor};
use trees::{ATTRS, new_actor, reopen, writer};

#[path = "support/trees.rs"]
mod trees;

/// How long a git the test waits for may take to start: a bound on a hang,
/// never a wait for an event.
const HANG: Duration = Duration::from_secs(120);

/// The variable the wrapper sets for the git it runs, its own pid: a
/// process started under a reported git carries it.
const UNDER: &str = "AGENTFS_NO_FORK_GIT";

/// Between a report's arguments.
const SEP: char = '\u{1f}';

/// One git the wrapper saw start.
#[derive(Clone, Debug)]
struct Started {
    pid: u32,
    parent: u32,
    /// It had the volume's lease open: started through
    /// `InheritedLock::spawn_with`.
    held: bool,
    /// The reported git it was started under (0: none).
    under: u32,
    args: Vec<String>,
}

impl Started {
    fn parse(line: &str) -> Option<Self> {
        let mut fields = line.splitn(4, ' ');
        let pid = fields.next()?.parse().ok()?;
        let parent = fields.next()?.parse().ok()?;
        let held = fields.next()? == "1";
        let rest = fields.next()?;
        let mut args = rest.split(SEP);
        let under = args.next()?.parse().ok()?;
        Some(Self {
            pid,
            parent,
            held,
            under,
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
    /// and its first argument that is not an option.
    fn named(&self) -> String {
        let command = self.command();
        let next = self
            .args
            .iter()
            .skip_while(|a| a.as_str() != command)
            .nth(1)
            .filter(|a| !a.starts_with('-'));
        match (command, next) {
            ("multi-pack-index" | "cat-file", Some(sub)) => format!("git {command} {sub}"),
            _ => format!("git {command}"),
        }
    }
}

/// The wrapper's directory, its FIFO's two ends and what came down it.
struct Watch {
    dir: PathBuf,
    fifo: PathBuf,
    /// The test's own write end: [`Watch::drain`]'s end mark.
    mark: std::fs::File,
    lines: Receiver<String>,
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
        assert_eq!(set, 0, "{}", std::io::Error::last_os_error());
        let dir = tempfile::tempdir().unwrap().keep();
        let fifo = dir.join("reports");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &fifo,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_raw_mode(0o600),
            0,
        )
        .unwrap();
        // Read and write: the FIFO never reads EOF between two gits.
        let read = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&fifo)
            .unwrap();
        let mark = read.try_clone().unwrap();
        let (tx, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(read).lines() {
                if tx.send(line.unwrap()).is_err() {
                    return;
                }
            }
        });
        agentfs_engine::tree_git::run_git_from(dir.join("bin")).unwrap();
        Self {
            dir,
            fifo,
            mark,
            lines,
        }
    }

    /// Writes the wrapper for a volume whose lease is `lock`, with `inject`
    /// run before the real git (a probe's fork; empty otherwise), and
    /// drops what an earlier test left.
    fn arm(&mut self, lock: &Path, inject: &str) {
        let git = agentfs_git::git_cli::find_git().expect("git is installed");
        for path in [lock, &self.fifo, &git] {
            assert!(!path.to_str().unwrap().contains('\''), "{path:?}");
        }
        let script = format!(
            "#!/bin/sh\n\
             held=0\n\
             for fd in /proc/$$/fd/*; do\n\
             \tif [ \"$fd\" -ef '{lock}' ]; then held=1; fi\n\
             done\n\
             args=\n\
             for arg do args=\"$args{SEP}$arg\"; done\n\
             printf '%s %s %s %s%s\\n' \"$$\" \"$PPID\" \"$held\" \"${{{UNDER}:-0}}\" \"$args\" >>'{fifo}'\n\
             {UNDER}=$$\n\
             export {UNDER}\n\
             {inject}\n\
             exec '{git}' \"$@\"\n",
            lock = lock.display(),
            fifo = self.fifo.display(),
            git = git.display(),
        );
        let bin = self.dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let staged = self.dir.join("git.new");
        std::fs::write(&staged, script).unwrap();
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::rename(&staged, bin.join("git")).unwrap();
        let _ = self.drain();
    }

    /// Every git reported until `wanted` is, which is returned last.
    fn until(&self, wanted: impl Fn(&Started) -> bool, what: &str) -> Vec<Started> {
        let mut seen = Vec::new();
        loop {
            let line = match self.lines.recv_timeout(HANG) {
                Ok(line) => line,
                Err(RecvTimeoutError::Timeout) => panic!("no {what} started; saw {seen:?}"),
                Err(RecvTimeoutError::Disconnected) => panic!("the reports ended"),
            };
            let started = Started::parse(&line).unwrap_or_else(|| panic!("a report: {line:?}"));
            let found = wanted(&started);
            seen.push(started);
            if found {
                return seen;
            }
        }
    }

    /// Every git reported since the last drain: the FIFO keeps order, so
    /// all reports written before the test's end mark come before it.
    fn drain(&mut self) -> Vec<Started> {
        writeln!(self.mark, "end").unwrap();
        let mut seen = Vec::new();
        loop {
            let line = self.lines.recv_timeout(HANG).expect("the end mark");
            if line == "end" {
                return seen;
            }
            seen.push(Started::parse(&line).unwrap_or_else(|| panic!("a report: {line:?}")));
        }
    }
}

/// What forked, once every git has exited: each reported git that the
/// engine did not start itself, holding the lease, and each process the
/// subreaper inherited, named by the git it was started under. The
/// inherited ones are killed and reaped.
fn forks(started: &[Started]) -> Vec<String> {
    let me = std::process::id();
    let by_pid: BTreeMap<u32, &Started> = started.iter().map(|s| (s.pid, s)).collect();
    let name = |pid: u32| {
        by_pid
            .get(&pid)
            .map_or_else(|| format!("process {pid}"), |s| s.named())
    };
    let mut found = Vec::new();
    for s in started {
        if s.under != 0 {
            found.push(format!(
                "{} forked: it ran {} (pid {})",
                name(s.under),
                s.named(),
                s.pid
            ));
        } else if s.parent != me {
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
        let environ = std::fs::read(format!("/proc/{pid}/environ")).unwrap_or_default();
        let under = environ
            .split(|b| *b == 0)
            .filter_map(|v| v.strip_prefix(format!("{UNDER}=").as_bytes()))
            .find_map(|v| std::str::from_utf8(v).ok()?.parse::<u32>().ok());
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        let comm = stat
            .split_once(" (")
            .and_then(|(_, rest)| rest.rsplit_once(')'))
            .map_or("?", |(comm, _)| comm);
        found.push(match under {
            Some(git) => format!("{} forked: process {pid} ({comm}) outlived it", name(git)),
            None => format!("process {pid} ({comm}) outlived the git that started it"),
        });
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
/// `multi-pack-index write`) and the expiry at the run after it; a file git
/// streams checked out into a fork (`cat-file blob`), whose change lands
/// beside one of the root's; then a reopen's recovery (`cat-file
/// --batch-check`, `rev-list`, `log`) and a read. Returns every git
/// reported.
fn a_volumes_life(watch: &mut Watch, state: &Path) -> Vec<Started> {
    let mut v = new_actor(state);
    put(&mut v, "a", b"one\ntwo\nthree\n");
    v.settle().unwrap();
    put(&mut v, "a", b"one\n2\nthree\n");
    v.settle().unwrap();
    let mut seen = watch.until(|s| s.command() == "diff", "alignment's git diff");
    // Each settle builds a batch, its own pack: two of a size roll up.
    put(&mut v, "b", b"b\n");
    v.settle().unwrap();
    seen.extend(watch.until(|s| s.command() == "pack-objects", "roll-up"));
    seen.extend(watch.until(
        |s| s.named() == "git multi-pack-index write",
        "roll-up's index",
    ));
    put(&mut v, "c", b"c\n");
    v.settle().unwrap();
    seen.extend(watch.until(
        |s| s.named() == "git multi-pack-index expire",
        "expiry after the roll-up",
    ));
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
    drop(v);
    let v = reopen(state);
    assert_eq!(
        v.read(TreeId::Root, "a").unwrap(),
        b"zero\none\n2\nthree\nfour\n"
    );
    drop(v);
    seen.extend(watch.drain());
    seen
}

/// Every git the engine runs as a holder of the lease is one process: none
/// runs git, none leaves a process behind, and each holds the lease.
#[test]
fn no_git_the_engine_runs_forks() {
    let mut watch = watch();
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    watch.arm(&state.join("actor.lock"), "");
    let started = a_volumes_life(&mut watch, &state);
    let covered: BTreeSet<String> = started.iter().map(Started::named).collect();
    for wanted in [
        "git init",
        "git fast-import",
        "git diff",
        "git cat-file blob",
        "git pack-objects",
        "git multi-pack-index write",
        "git multi-pack-index expire",
        "git cat-file",
        "git rev-list",
        "git log",
    ] {
        assert!(covered.contains(wanted), "{wanted} never ran: {covered:?}");
    }
    let forks = forks(&started);
    assert!(
        forks.is_empty(),
        "{}\n(covered: {covered:?})",
        forks.join("\n")
    );
}

/// The check fails when a git forks, and names it: a `git fast-import`
/// that runs git, and one that leaves a process behind (the wrapper's own
/// fork, as the git's).
#[test]
fn a_git_that_forks_is_found() {
    let mut watch = watch();
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    watch.arm(
        &state.join("actor.lock"),
        "case \" $* \" in *' fast-import '*) git version >/dev/null; /bin/sleep 600 </dev/null >/dev/null 2>&1 & ;; esac",
    );
    let mut v = new_actor(&state);
    put(&mut v, "a", b"a\n");
    v.settle().unwrap();
    drop(v);
    let forks = forks(&watch.drain());
    let ran = forks
        .iter()
        .any(|f| f.starts_with("git fast-import forked: it ran git version"));
    let left = forks.iter().any(|f| {
        f.starts_with("git fast-import forked: process ") && f.ends_with("(sleep) outlived it")
    });
    assert!(ran && left, "{forks:?}");
}
