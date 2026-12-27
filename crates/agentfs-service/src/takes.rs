//! A staged volume's take worker (docs/library/service.md, "Reading history
//! and landing forks"): one thread, `tree-takes`, that makes the takes which
//! land each fork's change in its upstream and sync each fork from it
//! (docs/trees.md, "Takes"), so a library consumer's forks land with nothing
//! else running. Takes run one at a time on it, each decided off the actor's
//! lock; it is woken by built and failed events
//! (`Recording::wait_for_work`), never a timer. Its caller's observer hears
//! what each take did, on the worker's thread: the files it changed (a view
//! drops its cached pages of them), then `Landed`, or `Failed`. The ending
//! and dropping of forks a landing lets go is `Domains::settle`, on the
//! domains' own thread: the domains are not `Send`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;

use agentfs_contracts::TreeId;
use agentfs_engine::tree_actor::{Progress, Recording};

use crate::domains::Domains;
use crate::error::ServiceError;

/// What the take worker tells its observer, on the worker's thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TakeEvent<'a> {
    /// A take changed these files, each as its tree and object number:
    /// whoever caches their contents (a FUSE view's kernel pages) drops
    /// them. Before the take's [`TakeEvent::Landed`]; a test's take gate
    /// (a failpoints build) says only this.
    Changed(&'a [(TreeId, u64)]),
    /// A take landed: call [`Domains::settle`] on the domains' thread, which
    /// ends and drops the forks the landing let go and re-judges the
    /// release.
    Landed,
    /// A take failed and none landed: its entry stays queued, and a drain
    /// judges its release again at [`Domains::settle`].
    Failed,
    /// The actor has stopped after a recording failure
    /// ([`Domains::stopped`]): nothing more is recorded or taken, and the
    /// observer hears nothing more.
    Stopped,
}

/// The observer of a volume's takes ([`Domains::observe_takes`]).
pub type TakeObserver = Arc<dyn Fn(TakeEvent<'_>) + Send + Sync>;

/// The worker of a staged volume; none for a volume that is not staged.
#[derive(Default)]
pub(crate) struct Takes {
    running: Option<Running>,
}

struct Running {
    recording: Arc<Recording>,
    stop: Arc<AtomicBool>,
    observer: Arc<Mutex<Option<TakeObserver>>>,
    thread: Option<JoinHandle<()>>,
}

impl Takes {
    /// Starts the worker over `recording`, with no observer yet.
    pub(crate) fn start(recording: &Arc<Recording>) -> Result<Self, ServiceError> {
        let stop = Arc::new(AtomicBool::new(false));
        let observer: Arc<Mutex<Option<TakeObserver>>> = Arc::default();
        let thread = {
            let (recording, stop, observer) = (
                Arc::clone(recording),
                Arc::clone(&stop),
                Arc::clone(&observer),
            );
            std::thread::Builder::new()
                .name("tree-takes".into())
                .spawn(move || {
                    let tell = |event: TakeEvent<'_>| {
                        let observer = observer
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .clone();
                        if let Some(observer) = observer {
                            observer(event);
                        }
                    };
                    work(&recording, &stop, &tell);
                })
                .map_err(ServiceError::TakeThread)?
        };
        Ok(Self {
            running: Some(Running {
                recording: Arc::clone(recording),
                stop,
                observer,
                thread: Some(thread),
            }),
        })
    }

    /// `observer` hears every take from now on, in place of any earlier one,
    /// until the worker is stopped and joined, which drops it.
    pub(crate) fn observe(&self, observer: TakeObserver) {
        if let Some(running) = &self.running {
            *running
                .observer
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(observer);
        }
    }

    /// Stops the worker: its take in progress finishes, and no other
    /// starts. With `join`, waits for its thread, then drops the observer:
    /// nothing tells it anything more. Idempotent.
    pub(crate) fn stop(&mut self, join: bool) {
        let Some(running) = &mut self.running else {
            return;
        };
        running.stop.store(true, Ordering::Release);
        running.recording.wake_workers();
        if !join {
            return;
        }
        if let Some(thread) = running.thread.take() {
            // A panic on the worker's thread was reported there.
            let _ = thread.join();
        }
        // The worker has ended: a call to the observer was on its thread.
        running
            .observer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
    }
}

/// The worker's loop: every take that may land, then a wait for the next
/// built or failed event. Ends at the stop, or when the actor stopped (a
/// recording failure, which `Domains::stopped` reports). A test's gate
/// (`Recording::run_take_gate`), while it lasts or until it fails, takes in
/// its place.
fn work(recording: &Recording, stop: &AtomicBool, tell: &dyn Fn(TakeEvent<'_>)) {
    // A test's gate (a failpoints build) takes in the worker's place; once
    // it ends, takes go on as the worker's: a stop drain releases only with
    // every queue empty. Its takes say only `Changed`: the test settles
    // nothing. A gate whose fifos fail ends too, with a line: the test that
    // drives it fails on its own side of the fifos, and takes go on, so no
    // drain waits for a gate that is gone.
    #[cfg(feature = "failpoints")]
    if let Err(e) =
        recording.run_take_gate(|changed: &[(TreeId, u64)]| tell(TakeEvent::Changed(changed)))
    {
        eprintln!("tree TakeGateFailed: {e}; takes go on without the gate")
    }
    let mut epoch = 0;
    while !stop.load(Ordering::Acquire) {
        loop {
            match recording.progress() {
                Ok(Progress::Landed) => {
                    let Ok(changed) = recording.drain_changed() else {
                        tell(TakeEvent::Stopped);
                        return;
                    };
                    if !changed.is_empty() {
                        tell(TakeEvent::Changed(&changed));
                    }
                    tell(TakeEvent::Landed);
                }
                Ok(Progress::Failed) => {
                    tell(TakeEvent::Failed);
                    break;
                }
                Ok(Progress::Waiting | Progress::Empty) => break,
                // Only a stopped actor: it records nothing more.
                Err(_) => {
                    tell(TakeEvent::Stopped);
                    return;
                }
            }
        }
        epoch = recording.wait_for_work(epoch);
    }
}

impl Domains {
    /// `observer` hears every take of the staged volume's worker from now
    /// on, on the worker's thread, in place of any earlier observer; then
    /// [`Domains::settle`] runs, so a landing before the observer was
    /// installed is settled too. The worker lands forks with or without an
    /// observer; one is needed to settle after each landing (call
    /// [`Domains::settle`] on this thread at each [`TakeEvent::Landed`] and
    /// [`TakeEvent::Failed`]: a drain releases only then) and to drop cached
    /// contents ([`TakeEvent::Changed`]). `Domains::stop_mirrors` stops and
    /// joins the worker, then drops the observer. Nothing for domains that
    /// are not staged.
    pub fn observe_takes(&mut self, observer: TakeObserver) {
        self.takes.observe(observer);
        self.settle();
    }
}
