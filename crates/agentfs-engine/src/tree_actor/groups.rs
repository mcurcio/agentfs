//! Each group's gate, queue and worker, outside the actor's lock
//! (docs/trees.md, "Members and points").
//!
//! The gate: one member call at a time, and a point's copy, so a point is
//! its members at one instant while other files' calls go on. Lock order:
//! group gates in [`GroupKey`] order, then the actor, then a view's
//! handles; never a gate taken with the actor locked.
//!
//! The queue and its worker: a serial executor per `(tree, group)`. A view
//! hands every call that changes a member, or may make a point, to its
//! group's queue; one thread named `tree-group` runs the queue's jobs in
//! arrival order, never the view's own thread, so a call that waits at its
//! group's gate or for its copy holds only its group. A submit with no
//! worker running starts one; it ends once its queue is empty and its group
//! has no write-open. Threads are bounded by the groups with a member open.
//!
//! The volume numbers its jobs as they are queued and keeps those not yet
//! run, so a settle waits for every member call queued before it
//! ([`Groups::wait_run`]).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;

use agentfs_contracts::TreeId;
use agentfs_forms::when::GroupKey;

/// One job of a group's queue: a member call, run once on its worker.
pub(crate) type GroupJob = Box<dyn FnOnce() + Send + 'static>;

type Key = (TreeId, GroupKey);

/// Every group's gate, queue and worker of the volume.
#[derive(Default)]
pub(crate) struct Groups {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Groups {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Groups").finish_non_exhaustive()
    }
}

#[derive(Default)]
struct Inner {
    held: Mutex<BTreeSet<Key>>,
    opened: Condvar,
    work: Mutex<Work>,
    /// A job queued, a job run, a write-open ended, a close, a worker
    /// ended.
    moved: Condvar,
}

#[derive(Default)]
struct Work {
    queues: BTreeMap<Key, Queue>,
    /// Every tree's queues refuse jobs (the volume's stop).
    all_closed: bool,
    /// The trees whose queues refuse jobs (a dropped fork).
    closed: BTreeSet<TreeId>,
    /// The number of the last job queued, of any group: each job's is one
    /// more than the job queued before it.
    queued: u64,
    /// The numbers of the jobs queued and not yet run to their end (a
    /// panic is an end). Groups run in parallel, so these need not be the
    /// last ones queued.
    unrun: BTreeSet<u64>,
}

impl Work {
    fn is_closed(&self, tree: TreeId) -> bool {
        self.all_closed || self.closed.contains(&tree)
    }
}

#[derive(Default)]
struct Queue {
    /// Each job with its number.
    jobs: VecDeque<(u64, GroupJob)>,
    /// The group's member write-opens: its worker waits for them.
    opens: usize,
    /// The number of the job its worker runs now, from leaving the queue
    /// to its end.
    current: Option<u64>,
    /// Its worker runs.
    running: bool,
    /// Its worker, while no close has taken it to join.
    worker: Option<JoinHandle<()>>,
}

impl Queue {
    fn idle(&self) -> bool {
        self.jobs.is_empty() && self.opens == 0 && !self.running
    }

    /// The number of the queue's last job not yet run to its end: the last
    /// queued, or else the one running.
    fn last(&self) -> Option<u64> {
        self.jobs.back().map(|(number, _)| *number).or(self.current)
    }
}

/// One hold of a group's gate: a member call's, from before its report to
/// after its file operation and its point, or a point's copy. Dropping it
/// opens the gate.
#[derive(Debug)]
pub(crate) struct GroupHeld<'a> {
    groups: &'a Groups,
    key: Key,
}

impl GroupHeld<'_> {
    /// The tree and group held.
    pub(in crate::tree_actor) fn key(&self) -> &(TreeId, GroupKey) {
        &self.key
    }
}

impl Drop for GroupHeld<'_> {
    fn drop(&mut self) {
        let mut held = self
            .groups
            .inner
            .held
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        held.remove(&self.key);
        drop(held);
        self.groups.inner.opened.notify_all();
    }
}

impl Groups {
    /// Waits for `group`'s gate in `tree`, then holds it. Never called with
    /// the actor locked.
    pub(in crate::tree_actor) fn hold(&self, tree: TreeId, group: &GroupKey) -> GroupHeld<'_> {
        let key = (tree, group.clone());
        let mut held = self
            .inner
            .held
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        while held.contains(&key) {
            held = self
                .inner
                .opened
                .wait(held)
                .unwrap_or_else(PoisonError::into_inner);
        }
        held.insert(key.clone());
        GroupHeld { groups: self, key }
    }

    /// Waits until every member call of `group` in `tree` queued before
    /// this wait has run to its end, on the event of that end (later calls
    /// are not waited for, so a stream of them never starves the wait). A
    /// take writing a member waits here, then holds the gate. A job that
    /// has left its queue but not yet reached the gate is still waited for:
    /// waiting only for an empty queue let the take reach the gate first.
    /// A write-open is not waited for here: it holds the group's lock key,
    /// so the take is refused under the actor's lock and waits in its queue
    /// (P1), and no thread waits on a program that holds its database open.
    /// Never called with the actor locked.
    pub(in crate::tree_actor) fn wait_idle(&self, tree: TreeId, group: &GroupKey) {
        let key = (tree, group.clone());
        let mut work = self.work();
        // A queue's jobs run in order, so its last job's end is the end of
        // every job before it.
        let Some(last) = work.queues.get(&key).and_then(Queue::last) else {
            return;
        };
        while work.unrun.contains(&last) {
            work = self
                .inner
                .moved
                .wait(work)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn work(&self) -> MutexGuard<'_, Work> {
        self.inner
            .work
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Queues `job` behind the group's earlier jobs, its worker started if
    /// none runs: it runs once, on the worker, never inline. `Err(job)`,
    /// unrun, once the group's tree is closed ([`Groups::close`]) or when
    /// no worker can be started.
    pub(in crate::tree_actor) fn submit(
        &self,
        tree: TreeId,
        group: &GroupKey,
        job: GroupJob,
    ) -> Result<(), GroupJob> {
        let key = (tree, group.clone());
        let mut work = self.work();
        if work.is_closed(tree) {
            return Err(job);
        }
        work.queued += 1;
        let number = work.queued;
        work.unrun.insert(number);
        let queue = work.queues.entry(key.clone()).or_default();
        queue.jobs.push_back((number, job));
        if queue.running {
            drop(work);
            self.inner.moved.notify_all();
            return Ok(());
        }
        let inner = Arc::clone(&self.inner);
        let owner = agentfs_failpoints::owner();
        let worker_key = key.clone();
        let spawned = std::thread::Builder::new()
            .name("tree-group".into())
            .spawn(move || {
                agentfs_failpoints::adopt(owner);
                serve(&inner, &worker_key);
            });
        match spawned {
            Ok(handle) => {
                queue.running = true;
                queue.worker = Some(handle);
                Ok(())
            }
            Err(e) => {
                eprintln!("tree GroupWorkerFailed: tree={tree} group={}: {e}", group.0);
                let job = queue.jobs.pop_back();
                if queue.idle() {
                    work.queues.remove(&key);
                }
                // Given back unrun: no settle waits for it.
                work.unrun.remove(&number);
                // The job pushed above is the last.
                job.map_or(Ok(()), |(_, job)| Err(job))
            }
        }
    }

    /// The number of the last job queued so far, of any group: what a
    /// settle waits to see run ([`Groups::wait_run`]).
    pub(in crate::tree_actor) fn queued(&self) -> u64 {
        self.work().queued
    }

    /// Waits until every job numbered `queued` or below has run (a closed
    /// queue runs what it holds), on each job's end, never a timer.
    /// `waiting` runs once, with the queues locked, if it must wait. Never
    /// called from a worker: it would wait for itself.
    pub(in crate::tree_actor) fn wait_run(&self, queued: u64, waiting: impl FnOnce()) {
        let behind = |work: &Work| work.unrun.first().is_some_and(|n| *n <= queued);
        let mut work = self.work();
        if behind(&work) {
            waiting();
        }
        while behind(&work) {
            work = self
                .inner
                .moved
                .wait(work)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// A member write-open of the group began: its worker, once started,
    /// stays for it.
    pub(in crate::tree_actor) fn open_began(&self, tree: TreeId, group: &GroupKey) {
        self.work()
            .queues
            .entry((tree, group.clone()))
            .or_default()
            .opens += 1;
    }

    /// A member write-open of the group ended: with none left and its queue
    /// empty, its worker ends. Whether it was the group's last write-open:
    /// the group's lock key is free from here on.
    pub(in crate::tree_actor) fn open_ended(&self, tree: TreeId, group: &GroupKey) -> bool {
        let key = (tree, group.clone());
        let mut work = self.work();
        let mut last = true;
        if let Some(queue) = work.queues.get_mut(&key) {
            queue.opens = queue.opens.saturating_sub(1);
            last = queue.opens == 0;
            if queue.idle() {
                work.queues.remove(&key);
            }
        }
        drop(work);
        self.inner.moved.notify_all();
        last
    }

    /// No more jobs for `tree`'s groups (`None`: every tree's): each worker
    /// runs what is queued and ends; each is joined but the caller's own (a
    /// drop of the volume on a worker, its last job having held the last
    /// handle).
    pub(in crate::tree_actor) fn close(&self, tree: Option<TreeId>) {
        let workers: Vec<JoinHandle<()>> = {
            let mut work = self.work();
            match tree {
                Some(tree) => {
                    work.closed.insert(tree);
                }
                None => work.all_closed = true,
            }
            work.queues
                .iter_mut()
                .filter(|((of, _), _)| tree.is_none_or(|t| t == *of))
                .filter_map(|(_, queue)| queue.worker.take())
                .collect()
        };
        self.inner.moved.notify_all();
        let me = std::thread::current().id();
        for worker in workers {
            if worker.thread().id() != me {
                let _ = worker.join();
            }
        }
    }

    /// The groups whose worker runs now (tests).
    #[cfg(any(test, feature = "test-util"))]
    pub(in crate::tree_actor) fn running(&self) -> Vec<(TreeId, GroupKey)> {
        self.work()
            .queues
            .iter()
            .filter(|(_, queue)| queue.running)
            .map(|(key, _)| key.clone())
            .collect()
    }

    /// Waits until `group`'s worker in `tree` has ended (tests): on the
    /// worker's own event, never a timer.
    #[cfg(any(test, feature = "test-util"))]
    pub(in crate::tree_actor) fn wait_ended(&self, tree: TreeId, group: &GroupKey) {
        let key = (tree, group.clone());
        let mut work = self.work();
        while work.queues.get(&key).is_some_and(|queue| queue.running) {
            work = self
                .inner
                .moved
                .wait(work)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Whether `group`'s gate in `tree` is held now (tests).
    #[cfg(test)]
    pub(in crate::tree_actor) fn is_held(&self, tree: TreeId, group: &GroupKey) -> bool {
        self.inner
            .held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&(tree, group.clone()))
    }
}

/// A group's worker: its queue's jobs in order, each run with no lock of
/// the queue held; it ends when the queue is empty and the group has no
/// write-open, or once its tree is closed and the queue is empty.
fn serve(inner: &Inner, key: &Key) {
    let mut work = inner.work.lock().unwrap_or_else(PoisonError::into_inner);
    loop {
        let closed = work.is_closed(key.0);
        let Some(queue) = work.queues.get_mut(key) else {
            break;
        };
        if let Some((number, job)) = queue.jobs.pop_front() {
            queue.current = Some(number);
            drop(work);
            // A job's panic ends neither the worker nor its queue.
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)).is_err() {
                eprintln!("tree GroupJobPanicked: tree={} group={}", key.0, key.1.0);
            }
            work = inner.work.lock().unwrap_or_else(PoisonError::into_inner);
            work.unrun.remove(&number);
            if let Some(queue) = work.queues.get_mut(key) {
                queue.current = None;
            }
            inner.moved.notify_all();
            continue;
        }
        if queue.opens == 0 || closed {
            queue.running = false;
            // Detached: nothing joins a worker that ended on its own.
            drop(queue.worker.take());
            if queue.idle() {
                work.queues.remove(key);
            }
            break;
        }
        work = inner
            .moved
            .wait(work)
            .unwrap_or_else(PoisonError::into_inner);
    }
    drop(work);
    inner.moved.notify_all();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    const HANG: Duration = Duration::from_secs(10);

    fn key(path: &str) -> GroupKey {
        GroupKey(path.to_owned())
    }

    /// A group's second call waits for the first; another group's does not.
    #[test]
    fn a_gate_holds_its_group_only() {
        let groups = Arc::new(Groups::default());
        let first = groups.hold(TreeId::Root, &key("a.db"));
        // Another group, and the same path in another tree, pass at once.
        drop(groups.hold(TreeId::Root, &key("b.db")));
        drop(groups.hold(TreeId::Fork(3), &key("a.db")));
        let entered = Arc::new(AtomicBool::new(false));
        let (waiting, waits) = mpsc::channel();
        let waiter = {
            let (groups, entered) = (Arc::clone(&groups), Arc::clone(&entered));
            std::thread::spawn(move || {
                waiting.send(()).unwrap();
                let _held = groups.hold(TreeId::Root, &key("a.db"));
                entered.store(true, Ordering::SeqCst);
            })
        };
        waits.recv_timeout(HANG).unwrap();
        assert!(!entered.load(Ordering::SeqCst), "the group's gate is held");
        drop(first);
        waiter.join().unwrap();
        assert!(entered.load(Ordering::SeqCst));
        assert!(!groups.is_held(TreeId::Root, &key("a.db")));
    }

    /// Jobs run in arrival order, each on the group's worker; a closed
    /// tree's submit gives the job back unrun.
    #[test]
    fn a_queue_runs_its_jobs_in_order_on_its_worker() {
        let groups = Groups::default();
        let (ran, order) = mpsc::channel();
        for n in 0..5 {
            let ran = ran.clone();
            groups
                .submit(
                    TreeId::Root,
                    &key("a.db"),
                    Box::new(move || {
                        let name = std::thread::current().name().map(str::to_owned);
                        ran.send((n, name)).unwrap();
                    }),
                )
                .map_err(|_| ())
                .unwrap();
        }
        for n in 0..5 {
            assert_eq!(
                order.recv_timeout(HANG).unwrap(),
                (n, Some("tree-group".to_owned()))
            );
        }
        groups.close(Some(TreeId::Root));
        assert!(
            groups
                .submit(TreeId::Root, &key("a.db"), Box::new(|| {}))
                .is_err()
        );
        groups
            .submit(TreeId::Fork(2), &key("a.db"), Box::new(|| {}))
            .map_err(|_| ())
            .unwrap();
        groups.close(None);
        assert!(groups.running().is_empty());
    }

    /// A wait for the jobs queued so far waits for each of them, though a
    /// job queued after them, on another group, has run first.
    #[test]
    fn a_wait_for_the_jobs_queued_waits_for_each() {
        let groups = Arc::new(Groups::default());
        let (release, released) = mpsc::channel::<()>();
        groups
            .submit(
                TreeId::Root,
                &key("a.db"),
                Box::new(move || {
                    let _ = released.recv_timeout(HANG);
                }),
            )
            .map_err(|_| ())
            .unwrap();
        let queued = groups.queued();
        let (ran, later) = mpsc::channel();
        groups
            .submit(
                TreeId::Root,
                &key("b.db"),
                Box::new(move || ran.send(()).unwrap()),
            )
            .map_err(|_| ())
            .unwrap();
        later.recv_timeout(HANG).unwrap();
        groups.wait_ended(TreeId::Root, &key("b.db"));
        let (waits, waiting) = mpsc::channel();
        let waiter = {
            let groups = Arc::clone(&groups);
            std::thread::spawn(move || groups.wait_run(queued, || waits.send(()).unwrap()))
        };
        waiting
            .recv_timeout(HANG)
            .expect("a.db's job has not run: the wait waits");
        release.send(()).unwrap();
        waiter.join().unwrap();
        groups.close(None);
    }

    /// A take waits for a group's queued calls to end, the one running
    /// included, never for its write-opens: an open is the queue's wait
    /// (its lock key), not a thread's.
    #[test]
    fn a_takes_wait_is_for_queued_calls_not_opens() {
        let groups = Arc::new(Groups::default());
        let db = key("a.db");
        groups.open_began(TreeId::Root, &db);
        groups.wait_idle(TreeId::Root, &db);
        let (release, held) = mpsc::channel::<()>();
        let (started, running) = mpsc::channel();
        let ended = Arc::new(AtomicBool::new(false));
        let job_ended = Arc::clone(&ended);
        let submitted = groups.submit(
            TreeId::Root,
            &db,
            Box::new(move || {
                started.send(()).unwrap();
                held.recv().unwrap();
                job_ended.store(true, Ordering::SeqCst);
            }),
        );
        assert!(submitted.is_ok());
        running.recv_timeout(HANG).unwrap();
        let waiter = {
            let groups = Arc::clone(&groups);
            let db = db.clone();
            std::thread::spawn(move || {
                groups.wait_idle(TreeId::Root, &db);
                ended.load(Ordering::SeqCst)
            })
        };
        // The job left the queue to run: the wait is for its end.
        release.send(()).unwrap();
        assert!(waiter.join().unwrap(), "the wait ended after the job");
        // The open stays; the wait does not wait for it.
        groups.wait_idle(TreeId::Root, &db);
        groups.open_ended(TreeId::Root, &db);
        groups.close(None);
    }
}
