//! Rules 18 and 19's invariant `expect_held`, read from the patch refs in git
//! (`crate::patches`): each patch is in the inbox, in flight (its keyed fork made
//! and its landing queued) or judged, never half of one; verdicts never change,
//! each keyed by number and tip; patches are judged in number order, so a live
//! run never lands a patch past an earlier at-start patch; and, read across
//! one step, a live patch lands only as a fast-forward of the root from its
//! parent, a `moved` hold leaves the root as it was and waits for no open file,
//! a live patch's verdict is recorded in the step of its own take (R19.4), an
//! at-start patch's in a later row step of a start (patches.md), and a start
//! serves only once its run has judged every patch.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::calls::TreeId;
use crate::git::git;
use crate::patches::{Refs, Verdict};
use crate::queue::Entry;
use crate::service::Step;
use crate::world::World;

/// The patches whose landing is queued in the root, each with the tip its
/// entry lands and the entry's number: the model's queue.
fn queued(w: &World) -> BTreeMap<u32, (u64, String)> {
    w.queue_numbered(TreeId::ROOT)
        .into_iter()
        .filter_map(|(seq, e)| match e {
            Entry::Patch { n, commit } => Some((n, (seq, commit))),
            _ => None,
        })
        .collect()
}

thread_local! {
    /// Whether each patch commit asks for live landing: a commit never changes,
    /// so its trailer is read from git once.
    static LIVE: RefCell<HashMap<String, bool>> = RefCell::new(HashMap::new());
}

fn live(w: &World, tip: &str) -> bool {
    if let Some(l) = LIVE.with(|m| m.borrow().get(tip).copied()) {
        return l;
    }
    let l = git(
        w.repo(),
        &[
            "log",
            "-1",
            "--format=%(trailers:key=Agentfs-Land,valueonly)",
            tip,
        ],
    ) == "live";
    LIVE.with(|m| m.borrow_mut().insert(tip.to_string(), l));
    l
}

fn parent(w: &World, tip: &str) -> String {
    git(w.repo(), &["rev-parse", &format!("{tip}^1")])
}

fn tree(w: &World, c: &str) -> String {
    git(w.repo(), &["rev-parse", &format!("{c}^{{tree}}")])
}

/// Whether a collision ref keeps `tip` (a losing change stays in history).
fn kept_lost(w: &World, tip: &str) -> bool {
    git(
        w.repo(),
        &["for-each-ref", "--format=%(objectname)", "refs/collisions"],
    )
    .lines()
    .any(|c| c == tip)
}

/// The patch tips of number `n` the root's history reaches, read from git by
/// their `Agentfs-Source` trailer: the versions of `n` some take landed or lost.
fn taken(w: &World, n: u32, root: &str) -> Vec<String> {
    git(
        w.repo(),
        &[
            "log",
            "--format=%H",
            &format!("--grep=^Agentfs-Source: patch {n}$"),
            root,
        ],
    )
    .lines()
    .map(str::to_string)
    .collect()
}

/// After any step: every patch's state is whole, its verdicts never change,
/// and no live patch reached the root's history without its verdict.
/// `seen`: the verdicts at the last check.
pub(super) fn whole(w: &World, now: &Refs, seen: &Refs) -> Result<(), String> {
    let q = queued(w);
    let root = w.head(TreeId::ROOT);
    for (n, tip) in &now.inbox {
        let (fork, entry) = (now.forks.get(n), q.get(n));
        let whole = match (fork, entry) {
            (None, None) => true,
            (Some(f), Some((_, c))) => f == c && !now.verdicts.contains_key(&(*n, f.clone())),
            _ => false,
        };
        if !whole {
            return Err(format!(
                "patch {n} is half judged: its fork {fork:?}, its entry {entry:?}, its verdicts {:?} \
                 (a take ends the fork and the entry in one step)",
                now.verdicts
                    .iter()
                    .filter(|((m, _), _)| m == n)
                    .collect::<Vec<_>>()
            ));
        }
        // R19.4: a live patch's take records its verdict in its own step, so
        // none reaches the root's history without it.
        if fork.is_none() && live(w, tip) && !now.judged(*n) && w.is_ancestor(tip, &root) {
            return Err(format!(
                "live patch {n} ({tip:.7}) reached the root's history with no verdict: \
                 a live patch's verdict is in its take's own step"
            ));
        }
    }
    for ((n, t), v) in &now.verdicts {
        let bad = match v {
            Verdict::Moved(_) => !live(w, t),
            Verdict::Conflict => live(w, t),
            Verdict::Landed(_) => false,
        };
        if bad {
            return Err(format!(
                "patch {n} ({}, {t:.7}) has the verdict {v:?}",
                if live(w, t) { "live" } else { "at start" }
            ));
        }
    }
    let numbers = now
        .forks
        .keys()
        .chain(now.verdicts.keys().map(|(n, _)| n))
        .chain(q.keys());
    for n in numbers {
        if !now.inbox.contains_key(n) {
            return Err(format!(
                "patch {n} has a fork, an entry or a verdict, but no inbox ref"
            ));
        }
    }
    for (k, v) in &seen.verdicts {
        if now.verdicts.get(k) != Some(v) {
            return Err(format!(
                "patch {} ({:.7})'s verdict {v:?} became {:?}: a tip is judged once",
                k.0,
                k.1,
                now.verdicts.get(k)
            ));
        }
    }
    // Number order: a new verdict only once every earlier number has one (a
    // replacement may later make an earlier number wait again, judged next run).
    for (n, _) in now
        .verdicts
        .keys()
        .filter(|k| !seen.verdicts.contains_key(*k))
    {
        if let Some(m) = now
            .inbox
            .keys()
            .find(|m| *m < n && !now.verdicts.keys().any(|(k, _)| k == *m))
        {
            return Err(format!(
                "patch {n} is judged while the earlier patch {m} never was: a run judges in number order"
            ));
        }
    }
    Ok(())
}

/// What a step's own check needs from before it.
pub(super) struct Before {
    refs: Refs,
    queued: BTreeMap<u32, (u64, String)>,
    waiting: BTreeSet<u64>,
    root: String,
    booting: bool,
}

pub(super) fn before(w: &World) -> Before {
    Before {
        refs: Refs::now(w.repo()),
        queued: queued(w),
        waiting: waiting(w),
        root: w.head(TreeId::ROOT),
        booting: w.booting(),
    }
}

/// The numbers of the root's waiting entries.
fn waiting(w: &World) -> BTreeSet<u64> {
    w.waits()
        .get(&TreeId::ROOT)
        .map(|m| m.keys().copied().collect())
        .unwrap_or_default()
}

/// Across step `s`: a live patch's verdict is recorded in the step that took its
/// entry, and only then (R19.4); an at-start patch's take records none, and its
/// verdict comes in a start's row step ([`Step::Record`]) that reads it from
/// history; an apply step makes the fork of the lowest patch not judged, none
/// while a taken one waits for its verdict, and while the root serves only a
/// live one; a live patch lands only as the root's next commit after its
/// parent, and a `moved` hold finds the head is not its parent, leaves the root
/// as it was and never waits for an open file (R19.1); an at-start patch is
/// taken and judged only at a start; a start serves only with the root's queue
/// empty and every patch judged.
pub(super) fn step(w: &World, s: &Step, b: Before) -> Result<(), String> {
    let now = Refs::now(w.repo());
    let q = queued(w);
    let root = w.head(TreeId::ROOT);
    let new: Vec<(u32, String)> = now
        .verdicts
        .keys()
        .filter(|k| !b.refs.verdicts.contains_key(*k))
        .cloned()
        .collect();
    let left: Vec<(u32, String)> = b
        .queued
        .iter()
        .filter(|(n, _)| !q.contains_key(n))
        .map(|(n, (_, c))| (*n, c.clone()))
        .collect();
    for (n, c) in &left {
        let judged = new.contains(&(*n, c.clone()));
        if live(w, c) != judged {
            return Err(format!(
                "{s:?}: patch {n} ({}) left the root's queue {} a verdict: a live patch's verdict \
                 is recorded in its take's own step, an at-start patch's in a row step after it",
                if live(w, c) { "live" } else { "at start" },
                if judged { "with" } else { "without" }
            ));
        }
    }
    for (n, t) in &new {
        if live(w, t) && !left.contains(&(*n, t.clone())) {
            return Err(format!(
                "{s:?}: live patch {n} ({t:.7}) got a verdict, but its entry did not leave the \
                 root's queue in this step"
            ));
        }
        if !live(w, t) && *s != Step::Record {
            return Err(format!(
                "{s:?}: at-start patch {n} ({t:.7}) got a verdict outside a start's row step"
            ));
        }
    }
    // R19.1: a live patch whose parent is not the head never starts to wait.
    if *s == Step::Next(TreeId::ROOT) {
        for seq in waiting(w).difference(&b.waiting) {
            if let Some((n, (_, c))) = b.queued.iter().find(|(_, (m, _))| m == seq)
                && live(w, c)
                && parent(w, c) != b.root
            {
                return Err(format!(
                    "live patch {n} ({c:.7}, parent {:.7}) waits for open files with the root at \
                     {:.7}: a moved hold waits for no open file",
                    parent(w, c),
                    b.root
                ));
            }
        }
    }
    match s {
        Step::Apply => apply(w, s, &b, &now)?,
        Step::Record => record(w, &b, &now, &new, &q, &root)?,
        Step::Serve => {
            if !b.booting {
                return Err("Serve while the root already serves".into());
            }
            if !q.is_empty() || !w.queue_numbered(TreeId::ROOT).is_empty() {
                return Err(format!(
                    "a start serves with the root's queue not empty: {:?}",
                    w.queue_numbered(TreeId::ROOT)
                ));
            }
            if let Some(n) = now.inbox.keys().find(|n| !now.judged(**n)) {
                return Err(format!("a start serves before its run judged patch {n}"));
            }
        }
        _ => {}
    }
    for (n, c) in &left {
        if !live(w, c) {
            at_start_take(w, s, &b, *n, c, &root)?;
        }
    }
    let Some((n, tip)) = new.iter().find(|(_, t)| live(w, t)) else {
        return Ok(());
    };
    let at = parent(w, tip);
    match &now.verdicts[&(*n, tip.clone())] {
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

/// An apply step makes one fork: the lowest patch not judged, none while a
/// taken tip waits for its verdict, and while the root serves only a live one.
fn apply(w: &World, s: &Step, b: &Before, now: &Refs) -> Result<(), String> {
    let made: Vec<&u32> = now
        .forks
        .keys()
        .filter(|n| !b.refs.forks.contains_key(n))
        .collect();
    let next = b.refs.inbox.keys().find(|n| !b.refs.judged(**n));
    let [n] = made[..] else {
        return Err(format!("{s:?} made the forks {made:?}"));
    };
    if Some(n) != next {
        return Err(format!(
            "{s:?} made patch {n}'s fork, but patch {next:?} is the next not judged"
        ));
    }
    if let Some(t) = taken(w, *n, &b.root)
        .into_iter()
        .find(|t| !b.refs.verdicts.contains_key(&(*n, t.clone())))
    {
        return Err(format!(
            "{s:?} made patch {n}'s fork again, but its tip {t:.7} was taken and has no verdict: \
             a start records it from history first"
        ));
    }
    if !b.booting && !live(w, &now.inbox[n]) {
        return Err(format!(
            "{s:?} made patch {n}'s fork while the root serves, but it may land only at a start"
        ));
    }
    Ok(())
}

/// An at-start patch's take, at a start only: its entry and fork gone, no
/// verdict, the root's next commit bringing its tip: its own commit, or a
/// landing with it as second parent, whose tree is the root's before when its
/// change lost (a collision ref keeps it).
fn at_start_take(
    w: &World,
    s: &Step,
    b: &Before,
    n: u32,
    tip: &str,
    root: &str,
) -> Result<(), String> {
    if !b.booting {
        return Err(format!(
            "{s:?}: at-start patch {n} was taken while the root serves"
        ));
    }
    let brought = root != b.root
        && parent(w, root) == b.root
        && (root == tip || git(w.repo(), &["rev-parse", &format!("{root}^2")]) == tip);
    let whole = !kept_lost(w, tip) || tree(w, root) == tree(w, &b.root);
    if !brought || !whole {
        return Err(format!(
            "{s:?}: at-start patch {n} ({tip:.7}) taken, the root going from {:.7} to {root:.7}: \
             its take lands its tip whole or keeps it lost, writing nothing",
            b.root
        ));
    }
    Ok(())
}

/// A start's row step: one verdict, of an at-start patch whose tip the root's
/// history reaches; the root and its queue unchanged; landed naming the
/// root's commit that brought the tip, or held `conflict` when a collision ref
/// keeps it and that commit wrote nothing.
fn record(
    w: &World,
    b: &Before,
    now: &Refs,
    new: &[(u32, String)],
    q: &BTreeMap<u32, (u64, String)>,
    root: &str,
) -> Result<(), String> {
    let [(n, tip)] = new else {
        return Err(format!("Record recorded the verdicts {new:?}"));
    };
    if !b.booting || *root != b.root || *q != b.queued {
        return Err(format!(
            "Record of patch {n} changed the root or its queue, or ran while the root serves"
        ));
    }
    if live(w, tip) || !taken(w, *n, root).contains(tip) {
        return Err(format!(
            "Record judged patch {n} ({tip:.7}), which is live or no take brought"
        ));
    }
    let by = git(w.repo(), &["rev-list", "--first-parent", "--parents", root])
        .lines()
        .find_map(|l| {
            let ids: Vec<&str> = l.split(' ').collect();
            (ids[0] == tip || ids.get(2) == Some(&tip.as_str())).then(|| ids[0].to_string())
        })
        .unwrap_or_default();
    let v = &now.verdicts[&(*n, tip.clone())];
    let right = match v {
        Verdict::Landed(c) => !kept_lost(w, tip) && *c == by,
        Verdict::Conflict => kept_lost(w, tip) && tree(w, &by) == tree(w, &parent(w, &by)),
        Verdict::Moved(_) => false,
    };
    if !right {
        return Err(format!(
            "Record judged at-start patch {n} ({tip:.7}) {v:?}, but history shows it brought by \
             {by:.7}, a collision ref keeping it: {}",
            kept_lost(w, tip)
        ));
    }
    Ok(())
}
