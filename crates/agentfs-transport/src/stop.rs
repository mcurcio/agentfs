//! Ending a push at shutdown without leaving a remote broken.
//!
//! As with git's receive-pack, a transfer may be dropped but a ref
//! update either completes or never starts. A push over the network
//! updates the remote's refs on the server, so a client that exits mid
//! push leaves the remote whole. A push to a path or `file://` remote runs
//! libgit2's local transport in this process: it writes the pack and then
//! takes `<remote>/refs/...lock` to move each ref. A process that exits
//! inside that step leaves the lock, and every later push of the ref is
//! refused (`Applied::Refused`, "failed to lock file") until the lock is
//! removed. A tree volume's mirror removes those under the volume's own
//! prefix when it next starts (`GitRemote::clear_stale_locks`); one on the
//! published branch or `packed-refs.lock`, which other writers share, stays
//! for an operator (docs/runbooks/stuck-pushes.md).
//!
//! So a shutdown (the recording engine's `Service::shutdown`, a tree
//! volume's `Domains::stop_mirrors`) cancels each push at the grace's end. A
//! push that has not finished its negotiation stops there with nothing sent,
//! and its outcome is a cancel (`PushOutcome::Cancelled`,
//! `RemoteError::Cancelled`), not a failure. A local push past its negotiation has no
//! point left where libgit2 can stop it, so [`PushStop::cancel`] says so
//! and the shutdown waits for it, through the bookkeeping after its update
//! until the push thread says the attempt is over.
//!
//! One [`PushPhase`] under one lock: a cancel and a push changing phase never
//! interleave, and no moment of an attempt is in no phase.

use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use git2::Error as GitError;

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
}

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

    /// Stops every attempt from sending anything from now on, and says
    /// where the push thread is: if [`PushPhase::must_wait`], the process must
    /// not exit yet.
    pub fn cancel(&self) -> PushPhase {
        let mut state = self.lock();
        state.cancelled = true;
        state.cancels += 1;
        state.phase
    }

    /// At the end of a push's negotiation: an error if the push was
    /// cancelled (nothing is sent), else, for a `local` push, the update
    /// begins.
    pub fn enter(&self, local: bool) -> Result<(), GitError> {
        let mut state = self.lock();
        if state.cancelled {
            state.stopped = true;
            return Err(GitError::from_str(
                "the push was cancelled at shutdown; nothing was sent",
            ));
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
