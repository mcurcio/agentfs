//! Reads of a volume's store, several at once: a start's, and a new fork's
//! first checkout (docs/performance.md, "Opening a volume on a network disk").
//! A start reads small pieces scattered over the disk:
//! one after another each waits for the last, and on a network disk the wait
//! is most of the start.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// How many reads are in flight at once. It is about waiting for a
/// disk and not about processors, so it is no count of them. Each may hold one
/// small blob twice, as libgit2 read it and as a copy: at most 16 times
/// `tree_git::STREAMED_BLOB`, 128 MiB, for all of them.
pub(crate) const AT_ONCE: usize = 8;

/// `work` done on every item of `items`, each item by one of `workers` with
/// its number: at once when there are items enough, else on this thread. What
/// each answered, in the items' order.
///
/// # Errors
///
/// The error of the first item, by order, whose work failed. No item is begun
/// after a failure; those begun are finished first.
///
/// # Panics
///
/// With no worker: no item would be done, and an empty answer would say all
/// were. A thread the system refuses is done without.
pub(crate) fn each<W: Sync, T: Sync, R: Send, E: Send>(
    workers: &[W],
    items: &[T],
    work: impl Fn(usize, &W, &T) -> Result<R, E> + Sync,
) -> Result<Vec<R>, E> {
    assert!(!workers.is_empty(), "work with no worker");
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let run = |number: usize, worker: &W| {
        let mut done = Vec::new();
        while !failed.load(Ordering::Relaxed) {
            let index = next.fetch_add(1, Ordering::Relaxed);
            let Some(item) = items.get(index) else { break };
            let answered = work(number, worker, item);
            if answered.is_err() {
                failed.store(true, Ordering::Relaxed);
            }
            done.push((index, answered));
        }
        done
    };
    let working = &workers[..workers.len().min(items.len())];
    let mut done = match working {
        [] => return Ok(Vec::new()),
        [one] => run(0, one),
        [mine, others @ ..] => std::thread::scope(|scope| {
            let run = &run;
            let started: Vec<_> = others
                .iter()
                .enumerate()
                .filter_map(|(n, worker)| {
                    std::thread::Builder::new()
                        .spawn_scoped(scope, move || run(n + 1, worker))
                        .ok()
                })
                .collect();
            #[cfg(test)]
            STARTED.with(|n| n.set(n.get() + started.len()));
            let mut done = run(0, mine);
            for thread in started {
                match thread.join() {
                    Ok(theirs) => done.extend(theirs),
                    Err(panic) => std::panic::resume_unwind(panic),
                }
            }
            done
        }),
    };
    done.sort_unstable_by_key(|(index, _)| *index);
    done.into_iter().map(|(_, answered)| answered).collect()
}

#[cfg(test)]
thread_local! {
    /// The threads [`each`] started for calls of this thread.
    pub(crate) static STARTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;

    #[test]
    fn as_many_items_as_workers_are_in_flight_at_once() {
        // Each item waits for the others: one at a time would never end.
        let all = Barrier::new(3);
        let answered = each(&[(); 3], &[1, 2, 3], |_, (), n| {
            all.wait();
            Ok::<_, ()>(n * 10)
        });
        assert_eq!(answered, Ok(vec![10, 20, 30]));
    }

    #[test]
    fn the_answers_keep_the_items_order_and_each_item_is_done_once() {
        let items: Vec<usize> = (0..1000).collect();
        let answered = each(&[(); 8], &items, |_, (), n| Ok::<_, ()>(*n));
        assert_eq!(answered, Ok(items));
    }

    #[test]
    fn a_worker_is_used_by_one_thread_under_its_own_number() {
        let workers: Vec<_> = (0..4).map(|n| (n, std::sync::Mutex::new(()))).collect();
        let items = [(); 200];
        each(&workers, &items, |number, (n, held), ()| {
            assert_eq!(number, *n);
            let _held = held.try_lock().expect("one thread");
            Ok::<_, ()>(())
        })
        .unwrap();
    }

    #[test]
    fn a_failure_is_answered_and_begins_no_other_item() {
        let begun = AtomicUsize::new(0);
        let answered = each(&[()], &[1, 2, 3], |_, (), n| {
            begun.fetch_add(1, Ordering::Relaxed);
            if *n == 2 { Err("lost") } else { Ok(()) }
        });
        assert_eq!(answered, Err("lost"));
        assert_eq!(begun.into_inner(), 2);
    }

    #[test]
    #[should_panic(expected = "work with no worker")]
    fn no_worker_never_answers_that_all_is_done() {
        let _ = each(&[] as &[()], &[1], |_, (), n| Ok::<_, ()>(*n));
    }

    #[test]
    fn no_item_starts_no_thread() {
        let before = STARTED.get();
        assert_eq!(
            each(&[(); 8], &[] as &[u8], |_, (), _| Ok::<_, ()>(())),
            Ok(vec![])
        );
        assert_eq!(
            each(&[(); 8], &[1], |_, (), n| Ok::<_, ()>(*n)),
            Ok(vec![1])
        );
        assert_eq!(STARTED.get(), before);
    }
}
