//! The home protocol's invariants, read from the home's refs and each node's
//! phase record after every step (docs/remotes.md), and its liveness under a fair
//! schedule ([`HomeWorld::finish`]).
//!
//! Each violation prints as `home_<invariant>: <what was found>`, the name
//! the planted corpus (`planted/run.py`) counts a catch by.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use super::{Action, HomeWorld, Kind, LINE, Phase, ROOT, VOLUME, settled};
use crate::git::try_git;

/// One invariant of the design page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Invariant {
    /// One writer on the line.
    I1,
    /// Nothing reaches a follower the home did not take.
    I2,
    /// A planned stop never frees the node before the home holds everything.
    I3,
    /// Recording is never lost silently.
    I4,
    /// A cache writes only to its identity's home, as its volume.
    I5,
    /// Only a granted pod takes.
    I6,
    /// Every start serves and every planned stop settles, nodes and home up.
    Liveness,
}

impl Invariant {
    /// The check's name in a failure's message.
    pub fn name(self) -> &'static str {
        match self {
            Self::I1 => "home_i1",
            Self::I2 => "home_i2",
            Self::I3 => "home_i3",
            Self::I4 => "home_i4",
            Self::I5 => "home_i5",
            Self::I6 => "home_i6",
            Self::Liveness => "home_liveness",
        }
    }
}

/// An invariant a step broke, and what was found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    pub invariant: Invariant,
    pub detail: String,
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.invariant.name(), self.detail)
    }
}

fn broken(invariant: Invariant, detail: String) -> Result<(), Violation> {
    Err(Violation { invariant, detail })
}

/// Every invariant judged on `world` as it stands.
///
/// # Errors
///
/// The first [`Violation`].
pub fn check(world: &HomeWorld) -> Result<(), Violation> {
    let held = holds(world);
    one_writer(world)?;
    followers(world, &held)?;
    planned_stop(world, &held)?;
    nothing_lost(world, &held)?;
    own_volume(world)?;
    granted(world)
}

/// Every commit some ref of the home reaches, but for the parts of a push
/// sent ahead of it (`steps/*`): nobody reads those, so what only they hold
/// is not on the home.
pub(super) fn holds(world: &HomeWorld) -> BTreeSet<String> {
    let args = ["rev-list", "--exclude=refs/v/steps/*", "--all"];
    let o = try_git(&world.home, &args, None);
    assert!(o.code == 0, "rev-list on the home: {}", o.stderr);
    o.stdout.lines().map(str::to_string).collect()
}

/// I1: each `line` value names the one before it, only a take changes the
/// hold, no tip moves without the line, one writer has at most one write that
/// can still land, and no cache is fenced by its own hold.
fn one_writer(world: &HomeWorld) -> Result<(), Violation> {
    let line = HomeWorld::ref_in(&world.home, LINE);
    let root = HomeWorld::ref_in(&world.home, ROOT);
    let mut seen = world.seen.borrow_mut();
    // A home that went back is at the value before: its next write is
    // judged from there.
    if world.last == Some(Action::HomeBack) {
    } else if line != seen.line {
        let value = line.clone().ok_or_else(|| Violation {
            invariant: Invariant::I1,
            detail: "the home's line is gone".to_string(),
        })?;
        let new = world.line_in(&world.home, &value);
        match seen.line.as_deref() {
            None if new.kind != Kind::Create => {
                return broken(
                    Invariant::I1,
                    format!("the first line {value} is a {:?}", new.kind),
                );
            }
            None => {}
            Some(old) => {
                if new.previous.as_deref() != Some(old) {
                    return broken(
                        Invariant::I1,
                        format!(
                            "line {value} names {:?}, not the value it replaced, {old}",
                            new.previous
                        ),
                    );
                }
                let was = world.line_in(&world.home, old);
                if new.hold != was.hold && new.kind != Kind::Take {
                    return broken(
                        Invariant::I1,
                        format!(
                            "a {:?} changed the hold from {:?} to {:?}",
                            new.kind, was.hold, new.hold
                        ),
                    );
                }
            }
        }
    } else if root != seen.root && world.last != Some(Action::OperatorWrite) {
        return broken(
            Invariant::I1,
            format!(
                "the tip moved from {:?} to {:?} without the line",
                seen.root, root
            ),
        );
    }
    seen.line = line.clone();
    seen.root = root;
    drop(seen);
    let mut live: BTreeMap<_, BTreeSet<&str>> = BTreeMap::new();
    for f in &world.flights {
        if f.previous == line {
            live.entry(f.node).or_default().insert(f.value.as_str());
        }
    }
    // After the home went back, a copy of a write it lost can still be under
    // way beside the one minted since: either lands, and the writer goes on
    // from the one that did.
    if world.backs == 0
        && let Some((node, values)) = live.iter().find(|(_, v)| v.len() > 1)
    {
        return broken(
            Invariant::I1,
            format!(
                "node {} has {} writes that can land on {line:?}: {values:?}",
                node.0,
                values.len()
            ),
        );
    }
    let holder = line.map(|v| world.line_in(&world.home, &v));
    for (i, node) in world.nodes.iter().enumerate() {
        if let (Some(Phase::Fenced { hold, .. }), Some(h)) = (&node.phase, &holder)
            && h.held()
            && h.hold.as_deref() == Some(hold.as_str())
        {
            return broken(
                Invariant::I1,
                format!("node {i} is fenced while its own hold {hold} holds the line"),
            );
        }
    }
    Ok(())
}

/// I2: each mirror holds only what the home took.
fn followers(world: &HomeWorld, held: &BTreeSet<String>) -> Result<(), Violation> {
    for (m, mirror) in world.mirrors.iter().enumerate() {
        if let Some(root) = HomeWorld::ref_in(mirror, ROOT)
            && !held.contains(&root)
            && !world.took.contains(&root)
        {
            return broken(
                Invariant::I2,
                format!("mirror {m} holds {root}, which the home never took"),
            );
        }
    }
    Ok(())
}

/// What `node` holds that the home lacks, if anything.
fn lacking(world: &HomeWorld, i: usize, held: &BTreeSet<String>) -> Option<String> {
    let node = &world.nodes[i];
    if node.records != node.built {
        return Some(format!(
            "{} of its {} records are not built",
            node.records - node.built,
            node.records
        ));
    }
    match &node.journal {
        Some(j) if !held.contains(j) => Some(format!("its record {j} is not on the home")),
        _ => None,
    }
}

/// I3: an unpublish answered OK only for a settled cache the home holds
/// whole (R1).
fn planned_stop(world: &HomeWorld, held: &BTreeSet<String>) -> Result<(), Violation> {
    let Some(n) = world.ok_unpublish else {
        return Ok(());
    };
    let i = n.0 as usize;
    let phase = world.nodes[i].phase.as_ref();
    if !settled(phase) {
        return broken(
            Invariant::I3,
            format!(
                "node {i}'s unpublish answered OK while {}",
                phase.map_or("none", Phase::name)
            ),
        );
    }
    if let Some(why) = lacking(world, i, held) {
        return broken(
            Invariant::I3,
            format!("node {i}'s unpublish answered OK, but {why}"),
        );
    }
    Ok(())
}

/// I4: a cache is removed only from a settled phase or a closed, saved
/// fence, and a removed cache holds nothing the home lacks.
fn nothing_lost(world: &HomeWorld, held: &BTreeSet<String>) -> Result<(), Violation> {
    for (n, from) in &world.removed {
        if let Phase::Fenced {
            view_open, saved, ..
        } = from
            && (*view_open || !*saved)
        {
            return broken(
                Invariant::I4,
                format!(
                    "node {} removed a fence with its view open {view_open}, saved {saved}",
                    n.0
                ),
            );
        }
    }
    for i in 0..world.nodes.len() {
        if world.nodes[i].phase == Some(Phase::Removing)
            && let Some(why) = lacking(world, i, held)
        {
            return broken(Invariant::I4, format!("node {i} was removed, but {why}"));
        }
    }
    Ok(())
}

/// I5: the line names this volume.
fn own_volume(world: &HomeWorld) -> Result<(), Violation> {
    if let Some(value) = HomeWorld::ref_in(&world.home, LINE) {
        let line = world.line_in(&world.home, &value);
        if line.volume != VOLUME {
            return broken(
                Invariant::I5,
                format!("line {value} names volume {:?}", line.volume),
            );
        }
    }
    Ok(())
}

/// I6: a take is minted only by the attached node, for its pod's grant.
fn granted(world: &HomeWorld) -> Result<(), Violation> {
    for (n, hold, lawful) in &world.minted_takes {
        if !lawful {
            return broken(
                Invariant::I6,
                format!(
                    "node {} took the line for {hold} with no grant: attached {:?}, pod {:?}",
                    n.0,
                    world.kube.attached(),
                    world.kube.pod()
                ),
            );
        }
    }
    Ok(())
}
