//! Rules 18 and 19's invariant `expect_held`, read from the patch refs in git
//! (`crate::patches`): each patch is in the inbox, in flight (its keyed fork made
//! and its landing queued) or judged (one verdict, no fork, no entry), never
//! half of one; patches are judged in number order, so a live run never lands a
//! patch past an earlier at-start patch; and, read across one step, a live
//! patch lands only as a fast-forward of the root from its parent, a `moved`
//! hold leaves the root as it was, and each verdict is recorded in the step of
//! its own take.

use std::collections::BTreeSet;

use crate::calls::TreeId;
use crate::git::git;
use crate::patches::{Refs, Verdict};
use crate::queue::Entry;
use crate::service::Step;
use crate::world::World;

/// The patches whose landing is queued in the root: the model's queue.
fn queued(w: &World) -> BTreeSet<u32> {
    w.queue_numbered(TreeId::ROOT)
        .into_iter()
        .filter_map(|(_, e)| match e {
            Entry::Patch { n, .. } => Some(n),
            _ => None,
        })
        .collect()
}

fn live(w: &World, tip: &str) -> bool {
    git(
        w.repo(),
        &[
            "log",
            "-1",
            "--format=%(trailers:key=Agentfs-Land,valueonly)",
            tip,
        ],
    ) == "live"
}

fn parent(w: &World, tip: &str) -> String {
    git(w.repo(), &["rev-parse", &format!("{tip}^1")])
}

/// After any step: every patch's state is whole, its verdict never changes,
/// and the judged ones are a prefix of the inbox by number. `seen`: the verdicts
/// at the last check.
pub(super) fn whole(w: &World, now: &Refs, seen: &Refs) -> Result<(), String> {
    let q = queued(w);
    for (n, tip) in &now.inbox {
        let (fork, v) = (now.forks.get(n), now.verdicts.get(n));
        let whole = match (fork, q.contains(n), v) {
            (None, false, None) | (None, false, Some(_)) => true,
            (Some(f), true, None) => f == tip,
            _ => false,
        };
        if !whole {
            return Err(format!(
                "patch {n} is half judged: its fork {fork:?}, queued {}, its verdict {v:?} \
                 (a take's landing or hold is one step: entry, fork and verdict together)",
                q.contains(n)
            ));
        }
        if let Some(v) = v {
            if let Some(m) = now
                .inbox
                .keys()
                .find(|m| *m < n && !now.verdicts.contains_key(m))
            {
                return Err(format!(
                    "patch {n} is judged ({v:?}) while the earlier patch {m} is not: a run judges in number order"
                ));
            }
            let bad = match v {
                Verdict::Moved(_) => !live(w, tip),
                Verdict::Conflict => live(w, tip),
                Verdict::Landed(_) => false,
            };
            if bad {
                return Err(format!(
                    "patch {n} ({}) has the verdict {v:?}",
                    if live(w, tip) { "live" } else { "at start" }
                ));
            }
        }
    }
    for n in now.forks.keys().chain(now.verdicts.keys()).chain(q.iter()) {
        if !now.inbox.contains_key(n) {
            return Err(format!(
                "patch {n} has a fork, an entry or a verdict, but no inbox ref"
            ));
        }
    }
    for (n, v) in &seen.verdicts {
        if now.verdicts.get(n) != Some(v) {
            return Err(format!(
                "patch {n}'s verdict {v:?} became {:?}: a patch is judged once",
                now.verdicts.get(n)
            ));
        }
    }
    Ok(())
}

/// What a step's own check needs from before it.
pub(super) struct Before {
    refs: Refs,
    queued: BTreeSet<u32>,
    root: String,
    booting: bool,
}

pub(super) fn before(w: &World) -> Before {
    Before {
        refs: Refs::now(w.repo()),
        queued: queued(w),
        root: w.head(TreeId::ROOT),
        booting: w.booting(),
    }
}

/// Across step `s`: each verdict is recorded in the step that took its patch's
/// entry, and only then; an apply step makes the fork of the lowest patch with
/// no verdict, and while the root serves only a live one; a live patch lands
/// only as the root's next commit after its parent, and a `moved` hold finds
/// the head is not its parent and leaves the root as it was; an at-start patch
/// is judged only at a start.
pub(super) fn step(w: &World, s: &Step, b: Before) -> Result<(), String> {
    let now = Refs::now(w.repo());
    let q = queued(w);
    let root = w.head(TreeId::ROOT);
    let new: Vec<u32> = now
        .verdicts
        .keys()
        .filter(|n| !b.refs.verdicts.contains_key(n))
        .copied()
        .collect();
    let left: Vec<u32> = b.queued.difference(&q).copied().collect();
    if new != left {
        return Err(format!(
            "{s:?}: patches {left:?} left the root's queue, and patches {new:?} got a verdict: \
             a verdict is recorded in the step of its own take"
        ));
    }
    if *s == Step::Apply {
        let made: Vec<&u32> = now
            .forks
            .keys()
            .filter(|n| !b.refs.forks.contains_key(n))
            .collect();
        let next = b
            .refs
            .inbox
            .keys()
            .find(|n| !b.refs.verdicts.contains_key(n));
        let [n] = made[..] else {
            return Err(format!("{s:?} made the forks {made:?}"));
        };
        if Some(n) != next {
            return Err(format!(
                "{s:?} made patch {n}'s fork, but patch {next:?} is the next with no verdict"
            ));
        }
        if !b.booting && !live(w, &now.inbox[n]) {
            return Err(format!(
                "{s:?} made patch {n}'s fork while the root serves, but it may land only at a start"
            ));
        }
    }
    let Some(&n) = new.first() else {
        return Ok(());
    };
    let tip = &now.inbox[&n];
    let at = parent(w, tip);
    let v = &now.verdicts[&n];
    if !live(w, tip) {
        if !b.booting {
            return Err(format!(
                "patch {n} (at start) was judged {v:?} while the root serves"
            ));
        }
        return match v {
            Verdict::Landed(c) if *c == root && w.is_ancestor(tip, &root) && root != b.root => {
                Ok(())
            }
            Verdict::Conflict
                if git(w.repo(), &["rev-parse", &format!("{root}^{{tree}}")])
                    == git(w.repo(), &["rev-parse", &format!("{}^{{tree}}", b.root)])
                    && git(
                        w.repo(),
                        &["for-each-ref", "--format=%(objectname)", "refs/collisions"],
                    )
                    .lines()
                    .any(|c| c == tip) =>
            {
                Ok(())
            }
            _ => Err(format!(
                "patch {n} (at start) judged {v:?}: the root went from {:.7} to {root:.7}",
                b.root
            )),
        };
    }
    match v {
        Verdict::Landed(c) => {
            if b.root != at || root != *tip || c != tip {
                return Err(format!(
                    "live patch {n} ({tip:.7}, parent {at:.7}) landed {c:.7}, the root going from {:.7} \
                     to {root:.7}: a live patch lands only as a fast-forward of the root from its parent",
                    b.root
                ));
            }
        }
        Verdict::Moved(h) => {
            if root != b.root || *h != b.root || *h == at {
                return Err(format!(
                    "live patch {n} ({tip:.7}, parent {at:.7}) held moved at {h:.7}, the root going from {:.7} \
                     to {root:.7}: a moved hold finds a head other than its parent and writes nothing",
                    b.root
                ));
            }
        }
        Verdict::Conflict => {
            return Err(format!(
                "live patch {n} held conflict: a live patch is never judged by lines"
            ));
        }
    }
    Ok(())
}
