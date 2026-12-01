//! Rule 16's invariants (MODEL.md, "What must always hold": G1 to G4 and the
//! group's lock), judged by the checks' own member oracle: each tree's member names
//! and bytes, and each open, updated from the group calls as the workload made them
//! ([`World::group_calls`]) by this module's own byte code, never from the model's
//! members; and from git, after a take wrote a group into a tree.

use std::collections::{BTreeMap, BTreeSet};

use crate::calls::TreeId;
use crate::entries::{self, Raw};
use crate::groups::{self, Call, GROUPS, Point, Role, RollbackPoints};
use crate::world::{TreeMoved, World};

/// One tree's members as the oracle has them: each name to its object.
type Names = BTreeMap<String, u32>;

/// The oracle's state, cloned whole to judge a point made before a call's effect.
#[derive(Clone, Default)]
struct State {
    names: BTreeMap<TreeId, Names>,
    objects: BTreeMap<u32, Vec<u8>>,
    next: u32,
    /// Each open: its tree, its writer and its object.
    opens: BTreeMap<u32, (TreeId, String, u32)>,
    /// Per tree and group, the writers of every change since its last point.
    writers: BTreeMap<(TreeId, &'static str), BTreeSet<String>>,
}

impl State {
    fn object(&mut self, b: Vec<u8>) -> u32 {
        self.next += 1;
        self.objects.insert(self.next, b);
        self.next
    }

    /// The group and role open `id`'s object is named as in its tree.
    fn named(&self, id: u32) -> Option<(&'static str, Role)> {
        let (t, _, ob) = self.opens.get(&id)?;
        let (p, _) = self.names.get(t)?.iter().find(|(_, o)| *o == ob)?;
        groups::of(p)
    }

    /// `g`'s recorded members in `t`, by name.
    fn members(&self, t: TreeId, g: &str) -> BTreeMap<String, Vec<u8>> {
        let names = self.names.get(&t).cloned().unwrap_or_default();
        Role::RECORDED
            .iter()
            .filter_map(|r| {
                let p = groups::member(g, *r);
                Some((p.clone(), self.objects[names.get(&p)?].clone()))
            })
            .collect()
    }

    fn changed(&mut self, t: TreeId, g: &'static str, writer: &str) {
        self.writers
            .entry((t, g))
            .or_default()
            .insert(writer.to_string());
    }

    fn journal_hot(&self, t: TreeId, g: &str) -> bool {
        self.names
            .get(&t)
            .and_then(|n| n.get(&groups::member(g, Role::Journal)))
            .is_some_and(|ob| !self.objects[ob].is_empty())
    }

    fn group_open(&self, t: TreeId, g: &str) -> bool {
        self.opens.keys().any(|id| {
            self.opens[id].0 == t && self.named(*id).is_some_and(|(h, r)| h == g && r.recorded())
        })
    }

    /// The groups `call` changes, and the writer who changes them.
    fn changes(&self, call: &Call) -> (BTreeSet<&'static str>, String) {
        let recorded = |p: &str| groups::of(p).filter(|(_, r)| r.recorded()).map(|(g, _)| g);
        match call {
            Call::Open {
                tree, writer, path, ..
            } => {
                let new = !self.names.get(tree).is_some_and(|n| n.contains_key(path));
                (
                    recorded(path).filter(|_| new).into_iter().collect(),
                    writer.clone(),
                )
            }
            Call::Write { id, .. } | Call::Truncate { id, .. } => {
                let writer = self.opens.get(id).map(|o| o.1.clone()).unwrap_or_default();
                let g = self
                    .named(*id)
                    .filter(|(_, r)| r.recorded())
                    .map(|(g, _)| g);
                (g.into_iter().collect(), writer)
            }
            Call::Unlink {
                tree, writer, path, ..
            } => {
                let there = self.names.get(tree).is_some_and(|n| n.contains_key(path));
                (
                    recorded(path).filter(|_| there).into_iter().collect(),
                    writer.clone(),
                )
            }
            Call::Rename {
                tree,
                writer,
                from,
                to,
                ..
            } => {
                let there = self.names.get(tree).is_some_and(|n| n.contains_key(from));
                let ok = groups::form(from) == groups::form(to) && there;
                let gs = [from, to]
                    .into_iter()
                    .filter_map(|p| recorded(p))
                    .filter(|_| ok)
                    .collect();
                (gs, writer.clone())
            }
            _ => (BTreeSet::new(), String::new()),
        }
    }

    /// The call's effect, by this module's own byte code.
    fn apply(&mut self, call: &Call) {
        let (gs, writer) = self.changes(call);
        let tree = match call {
            Call::Open { tree, .. } | Call::Unlink { tree, .. } | Call::Rename { tree, .. } => {
                Some(*tree)
            }
            Call::Write { id, .. } | Call::Truncate { id, .. } => self.opens.get(id).map(|o| o.0),
            _ => None,
        };
        for g in gs {
            self.changed(tree.expect("a tree"), g, &writer);
        }
        match call {
            Call::Open {
                id,
                tree,
                writer,
                path,
            } => {
                let ob = match self.names.get(tree).and_then(|n| n.get(path)) {
                    Some(ob) => *ob,
                    None => {
                        let ob = self.object(Vec::new());
                        self.names
                            .entry(*tree)
                            .or_default()
                            .insert(path.clone(), ob);
                        ob
                    }
                };
                self.opens.insert(*id, (*tree, writer.clone(), ob));
            }
            Call::Write { id, at, bytes } => {
                let ob = self.opens[id].2;
                let b = self.objects.get_mut(&ob).expect("an object");
                for (j, x) in bytes.iter().enumerate() {
                    while b.len() <= at + j {
                        b.push(0);
                    }
                    b[at + j] = *x;
                }
            }
            Call::Truncate { id, len } => {
                let ob = self.opens[id].2;
                let b = self.objects.get_mut(&ob).expect("an object");
                b.truncate(*len);
                while b.len() < *len {
                    b.push(0);
                }
            }
            Call::Close { id } => {
                self.opens.remove(id);
            }
            Call::Unlink { tree, path, .. } => {
                if let Some(n) = self.names.get_mut(tree) {
                    n.remove(path);
                }
            }
            Call::Rename { tree, from, to, .. } => {
                if groups::form(from) == groups::form(to)
                    && let Some(n) = self.names.get_mut(tree)
                    && let Some(ob) = n.remove(from)
                {
                    n.insert(to.clone(), ob);
                }
            }
            Call::Fsync { .. } | Call::Link { .. } | Call::Recover { .. } => {}
            Call::Fork { upstream, fork } => {
                let mut copy = Names::new();
                for g in GROUPS {
                    for (p, b) in self.members(*upstream, g) {
                        copy.insert(p, self.object(b));
                    }
                }
                self.names.insert(*fork, copy);
            }
            Call::Crash => self.opens.clear(),
        }
    }

    /// A take wrote `g` in `t` as git holds it at `at`.
    fn reload(&mut self, t: TreeId, g: &'static str, raw: &Raw) {
        let names = self.names.entry(t).or_default();
        for r in Role::RECORDED {
            names.remove(&groups::member(g, r));
        }
        if let Some(p) = Point::read(raw, g) {
            for (n, b) in p.members {
                let ob = self.object(b);
                self.names.entry(t).or_default().insert(n, ob);
            }
        }
        self.writers.remove(&(t, g));
    }
}

/// The checks' member oracle, and how far it has read the world.
#[derive(Default)]
pub(super) struct Oracle {
    state: State,
    calls: usize,
    moves: usize,
    /// Commits G2 has held for.
    whole: BTreeSet<String>,
}

fn raw(w: &World, at: &str) -> Raw {
    entries::read_raw_where(w.repo(), at, groups::is_record)
}

/// The groups whose version a move changed, read from git.
fn moved_groups(w: &World, m: &TreeMoved) -> BTreeSet<&'static str> {
    let before = m.from.as_deref().map(|c| raw(w, c)).unwrap_or_default();
    groups::changed(&before, &raw(w, &m.to))
}

/// Whether move `m` is a point made in its own tree, read from git: a commit whose
/// cause is a point and whose tree it names. A take's fast-forward onto another
/// tree's point is a take.
fn made_point(w: &World, m: &TreeMoved) -> bool {
    w.trailer(&m.to, "Agentfs-Cause") == "Point"
        && w.trailer(&m.to, "Agentfs-Tree") == w.names().name(m.tree)
}

/// Which of rule 16's invariants failed: `check.rs` names each.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Check {
    G1,
    G2,
    G3,
    G4,
    Locks,
}

/// A failure of one of them, and what failed.
pub(super) type Found = Result<(), (Check, String)>;

impl Oracle {
    /// Every rule 16 invariant over what happened since the last check.
    pub(super) fn check(&mut self, w: &World) -> Found {
        if w.group_calls().is_empty() {
            return Ok(());
        }
        self.whole(w)?;
        let calls = w.group_calls()[self.calls..].to_vec();
        for made in calls {
            self.takes(w, made.moves.0)?;
            let before = self.state.clone();
            let (changed, caller) = self.state.changes(&made.call);
            self.state.apply(&made.call);
            for i in made.moves.0..made.moves.1 {
                let m = &w.moves()[i];
                if !made_point(w, m) {
                    continue;
                }
                let writer = w.writer_of_commit(&m.to);
                for g in moved_groups(w, m) {
                    // 0.3's moments: a point naming another writer than the call's,
                    // of a group the call changes, is `writing`'s, before its bytes.
                    let early = changed.contains(g) && writer != caller;
                    let at = if early { &before } else { &self.state };
                    let held = Point::read(&raw(w, &m.to), g).unwrap_or(Point {
                        version: String::new(),
                        writer: String::new(),
                        members: BTreeMap::new(),
                    });
                    let want = at.members(m.tree, g);
                    if held.members != want {
                        return Err((
                            Check::G1,
                            format!(
                                "{:.7}, {g} in {:?} at {:?}, holds {:?}, not the members at its moment {:?}",
                                m.to, m.tree, made.call, held.members, want
                            ),
                        ));
                    }
                    let since = at.writers.get(&(m.tree, g)).cloned().unwrap_or_default();
                    if since.iter().any(|x| *x != writer) {
                        return Err((
                            Check::G4,
                            format!(
                                "{:.7}, {g} in {:?}, names {writer} but holds changes by {since:?}",
                                m.to, m.tree
                            ),
                        ));
                    }
                    let keep = if early {
                        BTreeSet::from([caller.clone()])
                    } else {
                        BTreeSet::new()
                    };
                    self.state.writers.insert((m.tree, g), keep);
                }
            }
            self.moves = self.moves.max(made.moves.1);
            self.covered(w, &made.call, made.moves.1, &before)?;
            self.calls += 1;
        }
        self.takes(w, w.moves().len())
    }

    /// The moves before `upto` that no group call made (takes, saves, a fork made
    /// before any group call): a take that wrote a group into a tree held no open of
    /// it there (R16.3), and the oracle reads that tree's group from git.
    fn takes(&mut self, w: &World, upto: usize) -> Found {
        for i in self.moves..upto {
            let m = &w.moves()[i];
            let gs = moved_groups(w, m);
            if gs.is_empty() {
                continue;
            }
            let r = raw(w, &m.to);
            for g in gs {
                if self.state.group_open(m.tree, g) {
                    return Err((
                        Check::Locks,
                        format!(
                            "{:.7} wrote {g} in {:?} while a member of it was open there",
                            m.to, m.tree
                        ),
                    ));
                }
                self.state.reload(m.tree, g, &r);
            }
        }
        self.moves = self.moves.max(upto);
        Ok(())
    }

    /// G3: a member's `fsync`, the `-journal`'s unlink or its cut to nothing is
    /// covered when the call returns: the tree's head then holds the group's
    /// members as they are. Under [`RollbackPoints::AtCommit`], an fsync while the
    /// `-journal` is hot is not a commit and owes no point. An unlink of a name
    /// that was not there is no call on a member.
    fn covered(&self, w: &World, call: &Call, end: usize, before: &State) -> Found {
        let s = &self.state;
        let due = match call {
            Call::Fsync { id } => s.opens.get(id).and_then(|(t, _, _)| {
                let (g, r) = s.named(*id)?;
                let held = w.policies.rollback == RollbackPoints::AtCommit && s.journal_hot(*t, g);
                (r.recorded() && !held).then_some((*t, g))
            }),
            Call::Truncate { id, len: 0 } => s.opens.get(id).and_then(|(t, _, _)| {
                let (g, r) = s.named(*id)?;
                (r == Role::Journal).then_some((*t, g))
            }),
            Call::Unlink { tree, path, .. } => groups::of(path)
                .filter(|(_, r)| *r == Role::Journal)
                .filter(|_| before.names.get(tree).is_some_and(|n| n.contains_key(path)))
                .map(|(g, _)| (*tree, g)),
            _ => None,
        };
        let Some((t, g)) = due else {
            return Ok(());
        };
        let Some(head) = w.moves()[..end].iter().rev().find(|m| m.tree == t) else {
            return Ok(());
        };
        let held = Point::read(&raw(w, &head.to), g).map(|p| p.members);
        let now = s.members(t, g);
        if held.unwrap_or_default() != now {
            return Err((
                Check::G3,
                format!("{call:?} returned with {g} in {t:?} at {now:?}, which no point holds"),
            ));
        }
        Ok(())
    }

    /// G2: no commit a tree's head reached holds part of a group, or a `-shm`.
    fn whole(&mut self, w: &World) -> Found {
        for m in w.moves() {
            if self.whole.contains(&m.to) {
                continue;
            }
            groups::strict(&raw(w, &m.to))
                .map_err(|e| (Check::G2, format!("{:.7} in {:?}: {e}", m.to, m.tree)))?;
            self.whole.insert(m.to.clone());
        }
        Ok(())
    }
}

/// Convergence, rule 16: every live tree holds the root's groups, and no member is
/// open once writes stop.
pub(super) fn converged(w: &World) -> Result<(), String> {
    if let Some(o) = w.member_opens().next() {
        return Err(format!("member open m{} still open at the end", o.id));
    }
    let root = raw(w, &w.head(TreeId::ROOT));
    for t in w.live_trees() {
        let mine = raw(w, &w.head(t));
        for g in GROUPS {
            if groups::version(&mine, g) != groups::version(&root, g) {
                return Err(format!(
                    "{t:?}'s group {g} never converged: {:?} vs the root's {:?}",
                    groups::version(&mine, g),
                    groups::version(&root, g)
                ));
            }
        }
    }
    Ok(())
}
