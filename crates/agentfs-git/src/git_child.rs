//! A running `git` whose cost is counted ([`GitChild`]): its time, processor
//! time and bytes written, by the command it runs ([`GitCommand`]), summed
//! over the process ([`runs`]). A measurement: nothing decides by it.

use std::io::{self, Read as _};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// The `git` command a child runs, as figures name it: those whose cost
/// grows with a volume or its history, and one name for every other, so a
/// figure by command has a bounded number of series.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GitCommand {
    CatFile,
    CommitGraphWrite,
    Diff,
    FastImport,
    Fetch,
    Log,
    LsRemote,
    MultiPackIndexExpire,
    MultiPackIndexWrite,
    PackObjects,
    Push,
    RevList,
    Other,
}

const COMMANDS: usize = 13;

impl GitCommand {
    const ALL: [Self; COMMANDS] = [
        Self::CatFile,
        Self::CommitGraphWrite,
        Self::Diff,
        Self::FastImport,
        Self::Fetch,
        Self::Log,
        Self::LsRemote,
        Self::MultiPackIndexExpire,
        Self::MultiPackIndexWrite,
        Self::PackObjects,
        Self::Push,
        Self::RevList,
        Self::Other,
    ];

    /// Its name, as git spells it; `other` for [`GitCommand::Other`].
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CatFile => "cat-file",
            Self::CommitGraphWrite => "commit-graph write",
            Self::Diff => "diff",
            Self::FastImport => "fast-import",
            Self::Fetch => "fetch",
            Self::Log => "log",
            Self::LsRemote => "ls-remote",
            Self::MultiPackIndexExpire => "multi-pack-index expire",
            Self::MultiPackIndexWrite => "multi-pack-index write",
            Self::PackObjects => "pack-objects",
            Self::Push => "push",
            Self::RevList => "rev-list",
            Self::Other => "other",
        }
    }

    /// The command `cmd` runs: its first argument that is neither an option
    /// nor the value of a `-c`, `-C` or `--git-dir`, with the subcommand for
    /// `commit-graph` and `multi-pack-index`.
    pub fn of(cmd: &Command) -> Self {
        let mut args = cmd.get_args().filter_map(|arg| arg.to_str());
        let name = loop {
            match args.next() {
                Some("-c" | "-C" | "--git-dir") => {
                    args.next();
                }
                Some(option) if option.starts_with('-') => {}
                Some(name) => break name,
                None => return Self::Other,
            }
        };
        if name == "commit-graph" {
            return match args.find(|arg| !arg.starts_with('-')) {
                Some("write") => Self::CommitGraphWrite,
                _ => Self::Other,
            };
        }
        if name == "multi-pack-index" {
            return match args.find(|arg| !arg.starts_with('-')) {
                Some("expire") => Self::MultiPackIndexExpire,
                Some("write") => Self::MultiPackIndexWrite,
                _ => Self::Other,
            };
        }
        Self::ALL
            .into_iter()
            .find(|command| command.as_str() == name)
            .unwrap_or(Self::Other)
    }
}

/// One command's ended children, summed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Runs {
    /// The children that ended, however they did.
    pub count: u64,
    /// From each start to its exit seen.
    pub time: Duration,
    /// Processor time, with that of the children git waited for.
    pub cpu: Duration,
    /// Bytes written to a disk, with those of the children git waited for.
    pub written: u64,
}

struct Total {
    count: AtomicU64,
    nanos: AtomicU64,
    cpu_nanos: AtomicU64,
    written: AtomicU64,
}

static TOTALS: [Total; COMMANDS] = [const {
    Total {
        count: AtomicU64::new(0),
        nanos: AtomicU64::new(0),
        cpu_nanos: AtomicU64::new(0),
        written: AtomicU64::new(0),
    }
}; COMMANDS];

/// Every command with what its children cost in this process so far, the
/// ones that never ran included.
pub fn runs() -> [(GitCommand, Runs); COMMANDS] {
    GitCommand::ALL.map(|command| {
        let total = &TOTALS[command as usize];
        let read = |figure: &AtomicU64| figure.load(Ordering::Relaxed);
        (
            command,
            Runs {
                count: read(&total.count),
                time: Duration::from_nanos(read(&total.nanos)),
                cpu: Duration::from_nanos(read(&total.cpu_nanos)),
                written: read(&total.written),
            },
        )
    })
}

/// A running `git`, counted under its [`GitCommand`] when it is waited for.
/// One dropped before that is not counted.
#[derive(Debug)]
pub struct GitChild {
    child: Child,
    command: GitCommand,
    started: Instant,
    counted: bool,
}

impl GitChild {
    /// Measures `child`, which `cmd` has just started.
    pub fn new(child: Child, cmd: &Command) -> Self {
        Self {
            child,
            command: GitCommand::of(cmd),
            started: Instant::now(),
            counted: false,
        }
    }

    /// Its process id, its own until [`GitChild::wait`] reaps it.
    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// Its standard input, once; `None` when it is not piped.
    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.stdin.take()
    }

    /// Its standard output, once; `None` when it is not piped.
    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    /// Its standard error, once; `None` when it is not piped.
    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.stderr.take()
    }

    /// [`Child::kill`].
    ///
    /// # Errors
    ///
    /// The signal's.
    pub fn kill(&mut self) -> io::Result<()> {
        self.child.kill()
    }

    /// Waits for its exit, counts what it cost and reaps it. Its standard
    /// input is closed first, as [`Child::wait`] does.
    ///
    /// # Errors
    ///
    /// The wait's. A cost that cannot be read is left out, never an error.
    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        drop(self.child.stdin.take());
        if !self.counted {
            if let Ok(usage) = crate::child_usage::of_exited(self.child.id()) {
                let nanos = |time: Duration| u64::try_from(time.as_nanos()).unwrap_or(u64::MAX);
                let total = &TOTALS[self.command as usize];
                let add = |figure: &AtomicU64, by| figure.fetch_add(by, Ordering::Relaxed);
                add(&total.count, 1);
                add(&total.nanos, nanos(self.started.elapsed()));
                add(&total.cpu_nanos, nanos(usage.cpu));
                add(&total.written, usage.written);
            }
            self.counted = true;
        }
        self.child.wait()
    }

    /// Reads what is left of its piped output, both streams side by side so
    /// that neither fills, then [`GitChild::wait`]s:
    /// [`Child::wait_with_output`].
    ///
    /// # Errors
    ///
    /// The reads' or the wait's.
    pub fn wait_with_output(mut self) -> io::Result<Output> {
        drop(self.child.stdin.take());
        let (stdout, stderr) = (self.take_stdout(), self.take_stderr());
        let (out, err) = std::thread::scope(|scope| {
            let err = stderr.map(|mut pipe| {
                scope.spawn(move || {
                    let mut bytes = Vec::new();
                    pipe.read_to_end(&mut bytes).map(|_| bytes)
                })
            });
            let mut out = Vec::new();
            let read = stdout.map_or(Ok(0), |mut pipe| pipe.read_to_end(&mut out));
            let err = err.map_or(Ok(Vec::new()), |thread| {
                thread
                    .join()
                    .unwrap_or_else(|_| Err(io::Error::other("git's stderr reader panicked")))
            });
            (read.map(|_| out), err)
        });
        let status = self.wait()?;
        Ok(Output {
            status,
            stdout: out?,
            stderr: err?,
        })
    }
}

impl agentfs_align::Started for GitChild {
    fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    fn finish(self) -> io::Result<Output> {
        self.wait_with_output()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;

    fn git(args: &[&str]) -> Command {
        let mut cmd = Command::new("git");
        cmd.args(args);
        cmd
    }

    #[test]
    fn a_command_is_named_past_gits_own_options() {
        for (args, command) in [
            (
                &["-c", "push.x=1", "cat-file", "-e"][..],
                GitCommand::CatFile,
            ),
            (
                &["--bare", "-c", "a=b", "fast-import"],
                GitCommand::FastImport,
            ),
            (&["-C", "log", "push", "origin"], GitCommand::Push),
            (
                &["multi-pack-index", "write", "--preferred-pack=x"],
                GitCommand::MultiPackIndexWrite,
            ),
            (
                &["multi-pack-index", "--no-progress", "expire"],
                GitCommand::MultiPackIndexExpire,
            ),
            (&["multi-pack-index", "verify"], GitCommand::Other),
            (&["config", "--get", "push"], GitCommand::Other),
            (&["other"], GitCommand::Other),
            (&["--version"], GitCommand::Other),
        ] {
            assert_eq!(GitCommand::of(&git(args)), command, "{args:?}");
        }
    }

    /// A child's streams and status come back whole, more than a pipe holds
    /// on each, and it counts once under its command however often it is
    /// waited for.
    #[test]
    fn a_child_is_counted_once_under_its_command() {
        let of = |command| runs().into_iter().find(|(c, _)| *c == command).unwrap().1;
        let before = of(GitCommand::RevList);
        let spawn = |script: &str| {
            Command::new("sh")
                .args(["-c", script])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        };
        let named = git(&["rev-list"]);
        let both = "head -c 300000 /dev/zero >&2; head -c 300000 /dev/zero; cat; exit 3";
        let out = GitChild::new(spawn(both), &named)
            .wait_with_output()
            .unwrap();
        assert_eq!(out.status.code(), Some(3));
        assert_eq!((out.stdout.len(), out.stderr.len()), (300_000, 300_000));

        let mut twice = GitChild::new(spawn("cat; sleep 0.05"), &named);
        assert!(twice.wait().unwrap().success());
        assert!(twice.wait().unwrap().success());
        let after = of(GitCommand::RevList);
        assert_eq!(after.count - before.count, 2);
        assert!(after.time - before.time >= Duration::from_millis(50));
        assert!(after.cpu > before.cpu);
    }

    /// The bytes a child writes to a disk are added to its command's.
    #[test]
    fn a_childs_bytes_are_added_to_its_command() {
        let of = |command| runs().into_iter().find(|(c, _)| *c == command).unwrap().1;
        // Beside the test program: a temporary directory may be in memory.
        let program = std::env::current_exe().unwrap();
        let dir = tempfile::tempdir_in(program.parent().unwrap()).unwrap();
        let child = Command::new("sh")
            .args(["-c", "head -c 1048576 /dev/zero > file; exit 0"])
            .current_dir(dir.path())
            .spawn()
            .unwrap();
        let before = of(GitCommand::Log).written;
        GitChild::new(child, &git(&["log"])).wait().unwrap();
        assert!(of(GitCommand::Log).written - before >= 1 << 20);
    }
}
