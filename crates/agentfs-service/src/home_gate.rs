//! What a remote-backed volume's home lets its other remotes be sent
//! (docs/remotes.md, "Homes"): the values built through the last landed
//! write's built point, as its host leads it (`Domains::lead`), and nothing
//! once the cache is fenced. A remote so trails the home: a stage the home
//! never took, or a tail another host's take fenced, reaches none. The
//! mirrors wait on one gate and the files branch on another, since each
//! stops on its own.

use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use agentfs_contracts::replication::BuiltPoint;

#[derive(Default)]
pub(crate) struct HomeGate {
    state: Mutex<GateState>,
    changed: Condvar,
}

#[derive(Default)]
struct GateState {
    /// The last landed write's built point.
    through: Option<BuiltPoint>,
    /// The cache is fenced.
    closed: bool,
    /// The stop has begun.
    stopping: bool,
}

/// What may be done with values built at one point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pass {
    /// The home's line held them: send.
    Send,
    /// This hold is fenced: send nothing more.
    Closed,
    /// Not yet: the wait ended first.
    NotYet,
}

/// What ends a wait before the home holds the values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Until {
    /// The stop's beginning.
    Stop,
    /// This time, the stop begun or not: a last attempt's.
    Deadline(Instant),
    /// The first of the two.
    StopOr(Instant),
}

impl HomeGate {
    fn lock(&self) -> MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The home's line holds this cache's values through `through`, the last
    /// landed write's built point, lower than before where the home lost
    /// writes; and once `fenced` nothing more is sent.
    pub(crate) fn lead(&self, through: Option<BuiltPoint>, fenced: bool) {
        let mut state = self.lock();
        state.closed |= fenced;
        state.through = through;
        drop(state);
        self.changed.notify_all();
    }

    /// The stop has begun.
    pub(crate) fn stop(&self) {
        self.lock().stopping = true;
        self.changed.notify_all();
    }

    /// Whether this hold is fenced.
    pub(crate) fn closed(&self) -> bool {
        self.lock().closed
    }

    /// Waits until the home's line held the values built at `at`, this hold
    /// is fenced, or `until`.
    pub(crate) fn wait(&self, at: BuiltPoint, until: Until) -> Pass {
        let mut state = self.lock();
        loop {
            if state.closed {
                return Pass::Closed;
            }
            if state.through >= Some(at) {
                return Pass::Send;
            }
            let deadline = match until {
                Until::Stop | Until::StopOr(_) if state.stopping => return Pass::NotYet,
                Until::Stop => None,
                Until::Deadline(at) | Until::StopOr(at) => Some(at),
            };
            state = match deadline {
                None => self
                    .changed
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner),
                Some(deadline) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Pass::NotYet;
                    }
                    self.changed
                        .wait_timeout(state, left)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;

    #[test]
    fn each_wait_ends_as_it_asks() {
        let gate = HomeGate::default();
        let soon = || Instant::now() + Duration::from_millis(20);
        gate.lead(Some(BuiltPoint(3)), false);
        assert_eq!(gate.wait(BuiltPoint(3), Until::Stop), Pass::Send);
        assert_eq!(
            gate.wait(BuiltPoint(4), Until::StopOr(soon())),
            Pass::NotYet
        );
        gate.stop();
        let far = Instant::now() + Duration::from_secs(3600);
        assert_eq!(gate.wait(BuiltPoint(4), Until::Stop), Pass::NotYet);
        assert_eq!(gate.wait(BuiltPoint(4), Until::StopOr(far)), Pass::NotYet);
        // A last attempt waits on through the stop.
        let asked = Instant::now();
        let last = Until::Deadline(asked + Duration::from_millis(20));
        assert_eq!(gate.wait(BuiltPoint(4), last), Pass::NotYet);
        assert!(asked.elapsed() >= Duration::from_millis(20));
        // The home lost writes.
        gate.lead(Some(BuiltPoint(2)), false);
        assert_eq!(gate.wait(BuiltPoint(3), Until::Stop), Pass::NotYet);
        gate.lead(None, true);
        assert!(gate.closed());
        assert_eq!(gate.wait(BuiltPoint(2), Until::Stop), Pass::Closed);
    }

    #[test]
    fn a_landing_wakes_the_wait() {
        let gate = Arc::new(HomeGate::default());
        let waiting = Arc::clone(&gate);
        let waits = std::thread::spawn(move || {
            let far = Instant::now() + Duration::from_secs(30);
            waiting.wait(BuiltPoint(1), Until::StopOr(far))
        });
        gate.lead(Some(BuiltPoint(1)), false);
        assert_eq!(waits.join().unwrap(), Pass::Send);
    }
}
