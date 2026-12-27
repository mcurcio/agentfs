//! Ending a push at shutdown without leaving a remote broken.
//!
//! As with git's receive-pack, a transfer may be dropped but a ref
//! update either completes or never starts. A push over the network
//! updates the remote's refs on the server, so a client that exits mid
//! push leaves the remote whole. A push to a path or `file://` remote runs
//! the update on this machine: it writes the pack and then takes
//! `<remote>/refs/...lock` to move each ref. A process killed inside that
//! step leaves the lock, and every later push of the ref is refused ("File
//! exists": `AlarmLabel::RefLocked` for a tree volume) until an operator
//! removes it (docs/runbooks/stuck-pushes.md). So such a push is never
//! killed by the stop: it runs to its end.
//!
//! So a shutdown (the recording engine's `Service::shutdown`, a tree
//! volume's `Domains::stop_mirrors`) cancels each push at the grace's end. A
//! push that has not started stops there with nothing sent, and its outcome
//! is a cancel (`PushOutcome::Cancelled`, `RemoteFailure::Cancelled`), not a
//! failure. A local push past its start has no point left where it can
//! stop, so [`PushStop::cancel`] says so and the shutdown waits for it,
//! through the bookkeeping after its update until the push thread says the
//! attempt is over.
//!
//! One [`PushPhase`] under one lock: a cancel and a push changing phase never
//! interleave, and no moment of an attempt is in no phase.
//!
//! The `git` program's children ([`crate::program::GitProgram`]) all run
//! through [`PushStop::run`]: each in its own process group, its exit waited
//! for by the calling thread. A cancel refuses every child not yet started
//! (`ChildError::Cancelled`) and kills each running network child with its
//! whole group, so no `git-remote-https` or `ssh` is left; a child run as
//! `local` (a push to a path remote, a write to the kept repository) runs to
//! its end, so it leaves no ref lock.

use std::io::Read as _;
use std::process::{Command, Output, Stdio};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use agentfs_git::git_child::GitChild;
use rustix::process::{Pid, Signal, WaitIdOptions};

/// How long past the push grace a shutdown (the recording engine's
/// `Service::shutdown`, a tree volume's `Domains::stop_mirrors`) still waits
/// for a push to a local remote that is updating the remote's pack and refs.
/// That is disk work only (the transfer over a network
/// never waits), so it is short unless the disk is stalled; the cap keeps
/// a hung filesystem from holding the stop forever. It is also the
/// shutdown's ceiling: past the grace plus this, nothing at all is waited
/// for (a decision's `DECISION_SETTLE` included). 10 s: the default
/// grace (5 s) plus this stays within Kubernetes' default 30 s
/// termination grace, and the CSI node plugin's 30 s unstage grace, with
/// room for the final commit.
pub const LOCAL_UPDATE_CAP: Duration = Duration::from_secs(10);

/// Where a remote's push thread is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PushPhase {
    /// Between attempts: sleeping, or deciding its final push from local
    /// state.
    #[default]
    Idle,
    /// Inside an attempt that may still be dropped: before the end of its
    /// negotiation, or any push over the network.
    Attempting,
    /// A local push past its negotiation, writing the remote's pack and
    /// refs.
    Updating,
    /// That update ended; the attempt's bookkeeping (its push state,
    /// alarms, any further step) runs until the thread ends the attempt.
    Finishing,
}

impl PushPhase {
    /// The shutdown must not exit while the push is here.
    pub fn must_wait(self) -> bool {
        matches!(self, Self::Updating | Self::Finishing)
    }
}

/// What a remote's push thread and the shutdown that may cancel it share.
#[derive(Debug, Default)]
pub struct PushStop(Mutex<State>);

#[derive(Debug, Default)]
struct State {
    cancelled: bool,
    /// A cancel refused an attempt: what failed after it is the cancel.
    stopped: bool,
    phase: PushPhase,
    /// How many times [`PushStop::cancel`] was called.
    cancels: u64,
    /// Each running child of [`PushStop::run`]: its process group, and
    /// whether it runs to its end.
    children: Vec<(Pid, bool)>,
}

/// Why [`PushStop::run`] returned no output.
#[derive(Debug, thiserror::Error)]
pub enum ChildError {
    /// The stop was cancelled before the child started: nothing ran.
    #[error("cancelled by the stop before it started")]
    Cancelled,
    /// The child could not be started or waited for.
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Why [`PushStop::enter`] refused a push: the stop was cancelled before
/// its update, so none of its refs moved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the push was cancelled at shutdown; no ref was moved")]
pub struct Cancelled;

impl PushStop {
    /// The push thread starts an attempt.
    pub fn begin_attempt(&self) {
        self.lock().phase = PushPhase::Attempting;
    }

    /// The push thread's attempt is over, its result handed on.
    pub fn end_attempt(&self) {
        self.lock().phase = PushPhase::Idle;
    }

    /// Where the push thread is.
    pub fn phase(&self) -> PushPhase {
        self.lock().phase
    }

    /// Stops every attempt from sending anything from now on, kills each
    /// running child of [`PushStop::run`] that is not `local` with its
    /// process group, and says where the push thread is: if
    /// [`PushPhase::must_wait`], the process must not exit yet.
    pub fn cancel(&self) -> PushPhase {
        let mut state = self.lock();
        state.cancelled = true;
        state.cancels += 1;
        for (group, local) in &state.children {
            if !local {
                // A group already gone has nothing left to kill.
                let _ = rustix::process::kill_process_group(*group, Signal::KILL);
            }
        }
        state.phase
    }

    /// `command` run in its own process group to its exit, its standard
    /// output and error read whole, reported by the calling thread, which
    /// waits. Refused once cancelled; a cancel kills a running child's group
    /// unless `local` (a path remote's push runs to its end). A `local`
    /// child inside an attempt is the attempt's update
    /// ([`PushPhase::Updating`]) until it exits.
    ///
    /// # Errors
    ///
    /// [`ChildError::Cancelled`] when the stop was cancelled before the
    /// child started; [`ChildError::Io`] when it could not be started or
    /// waited for.
    pub fn run(&self, command: Command, local: bool) -> Result<Output, ChildError> {
        self.run_within(command, local, None)
    }

    /// [`PushStop::run`], the child also killed with its group once it has
    /// run `limit` (a caller's deadline, such as the patch fetch's
    /// timeout). Its output then reports the signal.
    ///
    /// # Errors
    ///
    /// As [`PushStop::run`].
    pub fn run_within(
        &self,
        command: Command,
        local: bool,
        limit: Option<Duration>,
    ) -> Result<Output, ChildError> {
        let (stdout, out) = self.run_read(command, local, limit, |stdout, _| {
            let mut bytes = Vec::new();
            let _ = stdout.read_to_end(&mut bytes);
            bytes
        })?;
        Ok(Output { stdout, ..out })
    }

    /// [`PushStop::run`] of a child that is not `local`, its standard output
    /// counted and dropped: how many bytes it wrote. The child is killed with
    /// its group once that passes `most`, so a count past it says only that.
    ///
    /// # Errors
    ///
    /// As [`PushStop::run`].
    pub fn run_counted(&self, command: Command, most: u64) -> Result<(u64, Output), ChildError> {
        self.run_read(command, false, None, |stdout, group| {
            let mut counted = 0_u64;
            let mut buffer = vec![0; 1 << 16];
            loop {
                match stdout.read(&mut buffer) {
                    Ok(0) => return counted,
                    Ok(read) => counted += read as u64,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => return counted,
                }
                if counted > most {
                    let _ = rustix::process::kill_process_group(group, Signal::KILL);
                    return counted;
                }
            }
        })
    }

    /// The one way a child runs ([`PushStop::run_within`]): `read` is handed
    /// its standard output and its group, and what it returns comes back
    /// beside the child's end, whose `stdout` is empty.
    ///
    /// # Errors
    ///
    /// As [`PushStop::run`].
    pub(crate) fn run_read<T>(
        &self,
        mut command: Command,
        local: bool,
        limit: Option<Duration>,
        read: impl FnOnce(&mut dyn std::io::Read, Pid) -> T,
    ) -> Result<(T, Output), ChildError> {
        use std::os::unix::process::CommandExt as _;
        command
            .process_group(0)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let (mut child, group) = {
            let mut state = self.lock();
            if state.cancelled {
                state.stopped = true;
                return Err(ChildError::Cancelled);
            }
            // Started under the lock, so a cancel either refuses it or
            // finds it registered.
            let child = command.spawn()?;
            let group = Pid::from_child(&child);
            state.children.push((group, local));
            if local && state.phase == PushPhase::Attempting {
                state.phase = PushPhase::Updating;
            }
            (GitChild::new(child, &command), group)
        };
        let stdout = child.take_stdout();
        let stderr = child.take_stderr();
        let errors = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut stderr) = stderr {
                let _ = stderr.read_to_end(&mut bytes);
            }
            bytes
        });
        // The limit's watch: it kills the group unless the child's exit
        // came first (the sender dropped below).
        let (exited, watch) = std::sync::mpsc::channel::<()>();
        let watcher = limit.map(|limit| {
            std::thread::spawn(move || {
                if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = watch.recv_timeout(limit) {
                    let _ = rustix::process::kill_process_group(group, Signal::KILL);
                }
            })
        });
        let answer = match stdout {
            Some(mut stdout) => read(&mut stdout, group),
            None => read(&mut std::io::empty(), group),
        };
        // Exited but not reaped: its group id cannot be reused until the
        // cancel's list no longer names it.
        while let Err(rustix::io::Errno::INTR) = rustix::process::waitid(
            rustix::process::WaitId::Pid(group),
            WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
        ) {}
        drop(exited);
        if let Some(watcher) = watcher {
            let _ = watcher.join();
        }
        {
            let mut state = self.lock();
            state.children.retain(|(pid, _)| *pid != group);
            if local && state.phase == PushPhase::Updating {
                state.phase = PushPhase::Finishing;
            }
        }
        let status = child.wait()?;
        let err = errors.join().unwrap_or_default();
        let out = Output {
            status,
            stdout: Vec::new(),
            stderr: err,
        };
        Ok((answer, out))
    }

    /// At the end of a push's negotiation: an error if the push was
    /// cancelled (nothing is sent), else, for a `local` push, the update
    /// begins.
    ///
    /// # Errors
    ///
    /// [`Cancelled`] when the stop was cancelled: nothing is sent.
    pub fn enter(&self, local: bool) -> Result<(), Cancelled> {
        let mut state = self.lock();
        if state.cancelled {
            state.stopped = true;
            return Err(Cancelled);
        }
        if local {
            state.phase = PushPhase::Updating;
        }
        Ok(())
    }

    /// Whether a cancel refused an attempt of this push.
    pub fn stopped_an_attempt(&self) -> bool {
        self.lock().stopped
    }

    /// The push returned: an update in progress has ended, and its
    /// bookkeeping follows.
    pub fn leave(&self) {
        let mut state = self.lock();
        if state.phase == PushPhase::Updating {
            state.phase = PushPhase::Finishing;
        }
    }

    /// Whether [`PushStop::cancel`] was called.
    pub fn cancelled(&self) -> bool {
        self.lock().cancelled
    }

    /// How many times [`PushStop::cancel`] was called: each is one look
    /// by a shutdown past its deadline.
    pub fn cancels(&self) -> u64 {
        self.lock().cancels
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_local_attempt_is_waited_for_from_its_update_to_its_end() {
        let stop = PushStop::default();
        stop.begin_attempt();
        assert_eq!(stop.phase(), PushPhase::Attempting);
        stop.enter(true).unwrap();
        assert!(stop.cancel().must_wait(), "inside the update");
        stop.leave();
        assert!(stop.cancel().must_wait(), "its bookkeeping");
        stop.end_attempt();
        assert_eq!(stop.cancel(), PushPhase::Idle);
        assert!(stop.enter(true).is_err(), "cancelled: nothing is sent");
    }

    /// A remote's git is counted under its command, one that fails too.
    #[test]
    fn a_child_is_counted_under_its_git_command() {
        use agentfs_git::git_child::{GitCommand, runs};
        let count = || {
            let found = runs().into_iter().find(|(c, _)| *c == GitCommand::LsRemote);
            found.unwrap().1.count
        };
        let before = count();
        let mut command = Command::new("git");
        command.args(["ls-remote", "/nonexistent"]);
        let out = PushStop::default().run(command, false).unwrap();
        assert!(!out.status.success());
        assert!(count() > before);
    }

    #[test]
    fn a_network_push_is_never_waited_for() {
        let stop = PushStop::default();
        stop.begin_attempt();
        stop.enter(false).unwrap();
        assert_eq!(stop.cancel(), PushPhase::Attempting);
        stop.leave();
        assert_eq!(stop.cancel(), PushPhase::Attempting);
    }
}
