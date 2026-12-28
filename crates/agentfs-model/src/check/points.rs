//! Rule 16's invariants (MODEL.md, "What must always hold": G1 to G8 and the
//! group's lock), judged by the checks' own member oracle: each tree's member names
//! and bytes, each open, who changed each group since its last point, the bytes
//! written since, and whether its `-journal` is in use, updated from the group
//! calls as the workload made them ([`World::group_calls`]) by this module's own
//! code, never from the model's members; and from git, after a take wrote a group
//! into a tree, at a fork's first head, and for landings and syncs.

use std::collections::{BTreeMap, BTreeSet};

use crate::calls::TreeId;
use crate::content::PATHS;
use crate::entries::{self, Raw};
use crate::git::git;
use crate::groups::{self, Call, GROUPS, POINT_AFTER, Point, Role, VOLUME};
use crate::world::{By, Direction, TreeMoved, World};

/// One tree's members as the oracle has them: each name to its object.
type Names = BTreeMap<String, u32>;

/// A group in a tree.
type Key = (TreeId, &'static str);

/// The oracle's state, cloned whole to judge a point made before a call's effect.
#[derive(Clone, Default)]
struct State {
    names: BTreeMap<TreeId, Names>,
    objects: BTreeMap<u32, Vec<u8>>,
    next: u32,
    /// Each open: its tree, its writer and its object.
    opens: BTreeMap<u32, (TreeId, String, u32)>,
    /// Per tree and group, the writers of every change since its last point.
    writers: BTreeMap<Key, BTreeSet<String>>,
    /// Per tree and group, the bytes written since its last point.
    written: BTreeMap<Key, usize>,
    /// The groups whose `-journal` is in use while a member is open ([`State::in_use`]).
    using: BTreeSet<Key>,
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

    /// `g`'s recorded members in `t`, by name: every name of the group there but
    /// its `-shm`, read by this module from the names, never from the model's
    /// list of what a point records.
    fn members(&self, t: TreeId, g: &str) -> BTreeMap<String, Vec<u8>> {
        self.names
            .get(&t)
            .into_iter()
            .flatten()
            .filter(|(p, _)| ours(p, g))
            .map(|(p, ob)| (p.clone(), self.objects[ob].clone()))
            .collect()
    }

    fn bytes(&self, t: TreeId, p: &str) -> Option<&[u8]> {
        let ob = self.names.get(&t)?.get(p)?;
        Some(&self.objects[ob])
    }

    fn changed(&mut self, t: TreeId, g: &'static str, writer: &str) {
        self.writers
            .entry((t, g))
            .or_default()
            .insert(writer.to_string());
    }

    fn dirty(&self, t: TreeId, g: &'static str) -> bool {
        self.writers.get(&(t, g)).is_some_and(|w| !w.is_empty())
    }

    fn written(&self, t: TreeId, g: &'static str) -> usize {
        self.written.get(&(t, g)).copied().unwrap_or(0)
    }

    fn group_open(&self, t: TreeId, g: &str) -> bool {
        self.opens.keys().any(|id| {
            self.opens[id].0 == t && self.named(*id).is_some_and(|(h, r)| h == g && r.recorded())
        })
    }

    /// SQLite's reading, done here by its own code: a rollback transaction is in
    /// flight. Never with no member open; judged at an open with none open from
    /// the journal's first byte; entered at a write to the journal, left at its
    /// unlink, its cut to nothing or a write leaving its first byte zero.
    fn in_use(&self, t: TreeId, g: &'static str) -> bool {
        self.group_open(t, g) && self.using.contains(&(t, g))
    }

    /// A point of `g` in `t` recorded what changed: nothing is owed since.
    fn pointed(&mut self, t: TreeId, g: &'static str) {
        self.writers.remove(&(t, g));
        self.written.remove(&(t, g));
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

    /// The tree a call is made in.
    fn tree_of(&self, call: &Call) -> Option<TreeId> {
        match call {
            Call::Open { tree, .. } | Call::Unlink { tree, .. } | Call::Rename { tree, .. } => {
                Some(*tree)
            }
            Call::Write { id, .. }
            | Call::Truncate { id, .. }
            | Call::Fsync { id }
            | Call::Close { id } => self.opens.get(id).map(|o| o.0),
            Call::Recover { tree } => Some(*tree),
            Call::Fork { upstream, .. } => Some(*upstream),
            _ => None,
        }
    }

    /// The call's effect, by this module's own byte code. Returns the group whose
    /// `-journal` the call took out of use (the transaction's commit), if any.
    fn apply(&mut self, call: &Call) -> Option<Key> {
        let (gs, writer) = self.changes(call);
        let tree = self.tree_of(call);
        for g in &gs {
            self.changed(tree.expect("a tree"), g, &writer);
        }
        match call {
            Call::Open {
                id,
                tree,
                writer,
                path,
            } => {
                let first = groups::form(path) == groups::Form::Points
                    && !groups::of(path).is_some_and(|(g, _)| self.group_open(*tree, g));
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
                if first {
                    let g = groups::of(path).expect("a member").0;
                    let j = self.bytes(*tree, &groups::member(g, Role::Journal));
                    if j.is_some_and(|b| !b.is_empty() && b[0] != 0) {
                        self.using.insert((*tree, g));
                    } else {
                        self.using.remove(&(*tree, g));
                    }
                }
                None
            }
            Call::Write { id, at, bytes } => {
                let (t, _, ob) = self.opens[id].clone();
                let named = self.named(*id).filter(|(_, r)| r.recorded());
                let b = self.objects.get_mut(&ob).expect("an object");
                for (j, x) in bytes.iter().enumerate() {
                    while b.len() <= at + j {
                        b.push(0);
                    }
                    b[at + j] = *x;
                }
                let zero = *at == 0 && b.first() == Some(&0) && !bytes.is_empty();
                let (g, r) = named?;
                *self.written.entry((t, g)).or_default() += bytes.len();
                if r != Role::Journal {
                    return None;
                }
                if !self.in_use(t, g) {
                    self.using.insert((t, g));
                    None
                } else if zero {
                    self.using.remove(&(t, g));
                    Some((t, g))
                } else {
                    None
                }
            }
            Call::Truncate { id, len } => {
                let (t, _, ob) = self.opens[id].clone();
                let leaving = self
                    .named(*id)
                    .filter(|(g, r)| *r == Role::Journal && *len == 0 && self.in_use(t, g))
                    .map(|(g, _)| (t, g));
                let b = self.objects.get_mut(&ob).expect("an object");
                b.truncate(*len);
                while b.len() < *len {
                    b.push(0);
                }
                if let Some(k) = leaving {
                    self.using.remove(&k);
                }
                leaving
            }
            Call::Close { id } => {
                let g = self.named(*id).map(|(g, _)| g);
                let (t, _, _) = self.opens.remove(id)?;
                if let Some(g) = g
                    && !self.group_open(t, g)
                {
                    self.using.remove(&(t, g));
                }
                None
            }
            Call::Unlink { tree, path, .. } => {
                let leaving = groups::of(path)
                    .filter(|(g, r)| {
                        *r == Role::Journal
                            && self.in_use(*tree, g)
                            && self.bytes(*tree, path).is_some()
                    })
                    .map(|(g, _)| (*tree, g));
                if let Some(n) = self.names.get_mut(tree) {
                    n.remove(path);
                }
                if let Some(k) = leaving {
                    self.using.remove(&k);
                }
                leaving
            }
            Call::Rename { tree, from, to, .. } => {
                if groups::form(from) == groups::form(to)
                    && let Some(n) = self.names.get_mut(tree)
                    && let Some(ob) = n.remove(from)
                {
                    n.insert(to.clone(), ob);
                }
                None
            }
            Call::Fsync { .. } | Call::Link { .. } | Call::Recover { .. } | Call::Fork { .. } => {
                None
            }
            Call::Crash => {
                // Member writes are not journaled: who wrote what since each
                // point dies with the processes.
                self.opens.clear();
                self.using.clear();
                self.writers.clear();
                self.written.clear();
                None
            }
        }
    }

    /// A take wrote `g` in `t` as git holds it at `at`.
    fn reload(&mut self, t: TreeId, g: &'static str, raw: &Raw) {
        self.names.entry(t).or_default().retain(|p, _| !ours(p, g));
        if let Some(p) = Point::read(raw, g) {
            for (n, b) in p.members {
                let ob = self.object(b);
                self.names.entry(t).or_default().insert(n, ob);
            }
        }
        self.pointed(t, g);
    }
}

/// Whether `p` is a recorded member's name of group `g`: any of its names but
/// its `-shm`.
fn ours(p: &str, g: &str) -> bool {
    groups::of(p).is_some_and(|(h, r)| h == g && r != Role::Shm)
}

/// The checks' member oracle, and how far it has read the world.
#[derive(Default)]
pub(super) struct Oracle {
    state: State,
    calls: usize,
    moves: usize,
    landings: usize,
    syncs: usize,
    /// Commits G2 has held for.
    whole: BTreeSet<String>,
    /// Each commit's group records, read from git once (commits never change).
    raws: BTreeMap<String, Raw>,
}

/// The groups whose version differs between two commits' records.
fn changed(a: &Raw, b: &Raw) -> BTreeSet<&'static str> {
    groups::changed(a, b)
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
    G5,
    G6,
    G7,
    G8,
    Locks,
}

/// A failure of one of them, and what failed.
pub(super) type Found = Result<(), (Check, String)>;

/// The point a commit holds of `g`, or none (an empty point: no member).
fn members_of(raw: &Raw, g: &str) -> BTreeMap<String, Vec<u8>> {
    Point::read(raw, g).map(|p| p.members).unwrap_or_default()
}

impl Oracle {
    fn raw(&mut self, w: &World, at: &str) -> Raw {
        if let Some(r) = self.raws.get(at) {
            return r.clone();
        }
        let r = entries::read_raw_where(w.repo(), at, groups::is_record);
        self.raws.insert(at.to_string(), r.clone());
        r
    }

    /// The groups whose version a move changed, read from git.
    fn moved_groups(&mut self, w: &World, m: &TreeMoved) -> BTreeSet<&'static str> {
        let before = match &m.from {
            Some(c) => self.raw(w, c),
            None => Raw::new(),
        };
        let after = self.raw(w, &m.to);
        changed(&before, &after)
    }

    /// Tree `t`'s head after the first `end` moves, read from the moves.
    fn head_at(w: &World, t: TreeId, end: usize) -> Option<&TreeMoved> {
        w.moves()[..end].iter().rev().find(|m| m.tree == t)
    }

    /// Every rule 16 invariant over what happened since the last check.
    pub(super) fn check(&mut self, w: &World) -> Found {
        if w.group_calls().is_empty() {
            return Ok(());
        }
        self.whole(w)?;
        let calls = w.group_calls()[self.calls..].to_vec();
        for made in calls {
            self.takes(w, made.moves.0)?;
            self.call(w, &made.call, made.moves)?;
            self.moves = self.moves.max(made.moves.1);
            self.calls += 1;
        }
        self.takes(w, w.moves().len())?;
        self.upstream_wins(w)?;
        self.syncs_keep_undecided(w)?;
        self.recorded(w)
    }

    /// One group call and the points it made: G1, G3, G4 and G8.
    fn call(&mut self, w: &World, call: &Call, moves: (usize, usize)) -> Found {
        let before = self.state.clone();
        let (changed, caller) = before.changes(call);
        let t = before.tree_of(call);
        let len = match call {
            Call::Write { bytes, .. } => bytes.len(),
            _ => 0,
        };
        // The triggers due before the call's bytes (0.3's `writing`): another
        // writer's change, or bytes past `POINT_AFTER` (none while in use).
        let mut other = BTreeSet::new();
        let mut early = BTreeSet::new();
        if let Some(t) = t {
            let head = match Self::head_at(w, t, moves.0) {
                Some(m) => self.raw(w, &m.to.clone()),
                None => Raw::new(),
            };
            for g in &changed {
                // A group with no member and no point has nothing to record.
                if before.members(t, g).is_empty() && Point::read(&head, g).is_none() {
                    self.state.pointed(t, g);
                    continue;
                }
                let since = before.writers.get(&(t, *g)).cloned().unwrap_or_default();
                let others = since.iter().any(|x| *x != caller);
                let due = others
                    || matches!(call, Call::Write { .. })
                        && before.dirty(t, g)
                        && before.written(t, g) + len > POINT_AFTER
                        && !before.in_use(t, g);
                if !due {
                    continue;
                }
                if before.members(t, g) == members_of(&head, g) {
                    // Its last point holds the moment already (R8.2).
                    self.state.pointed(t, g);
                    continue;
                }
                if others {
                    other.insert(*g);
                }
                early.insert(*g);
            }
        }
        let leaving = self.state.apply(call);
        if let Call::Fork { fork, .. } = call {
            // The fork's first head, read from git: its members are its points.
            if let Some(m) = Self::head_at(w, *fork, moves.1) {
                let r = self.raw(w, &m.to.clone());
                for g in GROUPS {
                    self.state.reload(*fork, g, &r);
                }
            }
        }
        let across = match call {
            Call::Rename { from, to, .. } if changed.len() == 2 => {
                groups::of(from).map(|x| x.0) != groups::of(to).map(|x| x.0)
            }
            _ => false,
        };
        let recovery = matches!(call, Call::Recover { .. });
        let mut seen_early = BTreeSet::new();
        let mut seen_late = BTreeSet::new();
        let mut late_moves = 0;
        for i in moves.0..moves.1 {
            let m = w.moves()[i].clone();
            if !made_point(w, &m) {
                continue;
            }
            let writer = w.writer_of_commit(&m.to);
            let gs = self.moved_groups(w, &m);
            let r = self.raw(w, &m.to);
            let from = match &m.from {
                Some(from) => self.raw(w, from),
                None => Raw::new(),
            };
            let late = gs.is_empty()
                || gs
                    .iter()
                    .any(|g| !(Some(m.tree) == t && early.contains(g) && !seen_early.contains(g)));
            late_moves += usize::from(late);
            for g in gs {
                let is_early = Some(m.tree) == t && early.contains(g) && !seen_early.contains(g);
                // G8: no point while the journal is in use, but before another
                // writer's change and at a rename across two groups.
                let at = if is_early { &before } else { &self.state };
                if at.in_use(m.tree, g) && !(is_early && other.contains(g)) && !across {
                    return Err((
                        Check::G8,
                        format!(
                            "{:.7}, {g} in {:?} at {call:?}: a point while its -journal is in use",
                            m.to, m.tree
                        ),
                    ));
                }
                if is_early {
                    seen_early.insert(g);
                } else if !seen_late.insert(g) {
                    return Err((
                        Check::G8,
                        format!(
                            "{:.7}, {g} in {:?} at {call:?}: a second point after one call",
                            m.to, m.tree
                        ),
                    ));
                }
                let held = members_of(&r, g);
                let want = at.members(m.tree, g);
                // G8: a point that holds what the last one did records nothing.
                if held == members_of(&from, g) && !across {
                    return Err((
                        Check::G8,
                        format!(
                            "{:.7}, {g} in {:?} at {call:?}: a point of a group its last point holds",
                            m.to, m.tree
                        ),
                    ));
                }
                if held != want {
                    return Err((
                        Check::G1,
                        format!(
                            "{:.7}, {g} in {:?} at {call:?}, holds {held:?}, not the members at its moment {want:?}",
                            m.to, m.tree
                        ),
                    ));
                }
                // G4: one writer, every change since the last point his; a
                // recovery point names the volume, which made it.
                if recovery {
                    if writer != VOLUME {
                        return Err((
                            Check::G4,
                            format!(
                                "{:.7}, {g} in {:?}, a recovery point, names {writer}, not the volume",
                                m.to, m.tree
                            ),
                        ));
                    }
                } else {
                    let since = at.writers.get(&(m.tree, g)).cloned().unwrap_or_default();
                    if since.is_empty() {
                        return Err((
                            Check::G8,
                            format!(
                                "{:.7}, {g} in {:?} at {call:?}: a point with nothing changed since the last",
                                m.to, m.tree
                            ),
                        ));
                    }
                    if since.iter().any(|x| *x != writer) {
                        return Err((
                            Check::G4,
                            format!(
                                "{:.7}, {g} in {:?}, names {writer} but holds changes by {since:?}",
                                m.to, m.tree
                            ),
                        ));
                    }
                }
                self.state.pointed(m.tree, g);
                if is_early {
                    self.state.changed(m.tree, g, &caller);
                    *self.state.written.entry((m.tree, g)).or_default() += len;
                }
            }
        }
        // G3: every trigger the oracle finds due is covered at its moment.
        for g in &early {
            if !seen_early.contains(g) {
                return Err((
                    Check::G3,
                    format!(
                        "{call:?}: no point of {g} before it (another writer, or bytes past {POINT_AFTER})"
                    ),
                ));
            }
        }
        if across && late_moves > 1 {
            return Err((
                Check::G3,
                format!("{call:?}: a rename across two groups is not one point holding both"),
            ));
        }
        for (tt, g) in self.late_due(call, &before, leaving, across) {
            let Some(head) = Self::head_at(w, tt, moves.1) else {
                continue;
            };
            let to = head.to.clone();
            let held = members_of(&self.raw(w, &to), g);
            let now = self.state.members(tt, g);
            if held != now {
                return Err((
                    Check::G3,
                    format!(
                        "{call:?} returned with {g} in {tt:?} at {now:?}, which no point holds"
                    ),
                ));
            }
            // Covered, by a point after the call or by the last one.
            self.state.pointed(tt, g);
        }
        Ok(())
    }

    /// The groups owed a point after `call` returns, by the oracle's own reading
    /// of rule 16's table: an fsync not in use; the journal leaving use; the
    /// group's last close (a close, or a path call leaving none open); a rename
    /// (both groups across two, else not in use); a fork's step not in use (in
    /// the upstream); a recovery (every group).
    fn late_due(
        &self,
        call: &Call,
        before: &State,
        leaving: Option<Key>,
        across: bool,
    ) -> BTreeSet<Key> {
        let s = &self.state;
        let mut due: BTreeSet<Key> = leaving.into_iter().collect();
        let not_in_use = |t: TreeId, g: &'static str| !s.in_use(t, g);
        match call {
            Call::Fsync { id } => {
                if let (Some((t, _, _)), Some((g, r))) = (s.opens.get(id), s.named(*id))
                    && r.recorded()
                    && not_in_use(*t, g)
                {
                    due.insert((*t, g));
                }
            }
            Call::Close { id } => {
                if let (Some((t, _, _)), Some((g, r))) = (before.opens.get(id), before.named(*id))
                    && r.recorded()
                    && !s.group_open(*t, g)
                {
                    due.insert((*t, g));
                }
            }
            Call::Unlink { tree, path, .. } => {
                if let Some((g, r)) = groups::of(path)
                    && r.recorded()
                    && before.bytes(*tree, path).is_some()
                    && !s.group_open(*tree, g)
                {
                    due.insert((*tree, g));
                }
            }
            Call::Rename { tree, .. } => {
                let (gs, _) = before.changes(call);
                for g in gs {
                    if across || not_in_use(*tree, g) {
                        due.insert((*tree, g));
                    }
                }
            }
            Call::Fork { upstream, .. } => {
                for g in GROUPS {
                    if not_in_use(*upstream, g) {
                        due.insert((*upstream, g));
                    }
                }
            }
            Call::Recover { tree } => {
                for g in GROUPS {
                    due.insert((*tree, g));
                }
            }
            _ => {}
        }
        due
    }

    /// The moves before `upto` that no group call made (takes, saves, a fork made
    /// before any group call): a take that wrote a group into a tree held no open of
    /// it there (R16.3), and the oracle reads that tree's group from git.
    fn takes(&mut self, w: &World, upto: usize) -> Found {
        for i in self.moves..upto {
            let m = w.moves()[i].clone();
            let gs = self.moved_groups(w, &m);
            if gs.is_empty() {
                continue;
            }
            let r = self.raw(w, &m.to);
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

    /// G7: in every live tree, each group none of whose members is open there is
    /// recorded: its members, as the oracle has them, are its head's point.
    fn recorded(&mut self, w: &World) -> Found {
        for t in w.live_trees() {
            let head = w.head(t);
            let r = self.raw(w, &head);
            for g in GROUPS {
                if self.state.group_open(t, g) {
                    continue;
                }
                let now = self.state.members(t, g);
                let held = members_of(&r, g);
                if now != held {
                    return Err((
                        Check::G7,
                        format!(
                            "{g} in {t:?}, none of it open, is {now:?}, but its head {head:.7} holds {held:?}: a change left unrecorded"
                        ),
                    ));
                }
            }
        }
        Ok(())
    }

    /// G5, R16.2 at each take into an upstream, read from git: each group the
    /// change made a point of (its version differs from its first parent's) lands
    /// iff the upstream before the take held the version its writer saw (the first
    /// parent's) or the change's own; else a `group` collision names both and the
    /// result keeps the upstream's. No group collision without that cause.
    fn upstream_wins(&mut self, w: &World) -> Found {
        let v = |o: &mut Self, at: &str, g: &str| groups::version(&o.raw(w, at), g);
        for l in &w.landings[self.landings..] {
            if l.direction != Direction::Landing {
                continue;
            }
            let base = git(w.repo(), &["rev-parse", &format!("{}^1", l.change)]);
            let mine: Vec<_> = w
                .collisions
                .iter()
                .filter(|c| c.by == By::Group && c.result == l.result && c.loser == l.change)
                .collect();
            for g in GROUPS {
                let (b, t) = (v(self, &base, g), v(self, &l.change, g));
                let (o, r) = (v(self, &l.before, g), v(self, &l.result, g));
                let named = mine.iter().any(|c| c.path == g);
                let text = |x: &Option<String>| x.clone().unwrap_or_else(|| "-".into());
                if b == t {
                    if named {
                        return Err((
                            Check::G5,
                            format!(
                                "{:.7} lost {g} into {:?}, but made no point of it",
                                l.change, l.tree
                            ),
                        ));
                    }
                    continue;
                }
                let lose = o != b && o != t;
                let right = mine
                    .iter()
                    .any(|c| c.path == g && c.lost == [text(&t)] && c.won == [text(&o)]);
                if lose && (!right || r != o) {
                    return Err((
                        Check::G5,
                        format!(
                            "{:.7} into {:?}: {g} was {} upstream, which its writer never saw (base {}), yet no collision kept it (change {}, result {})",
                            l.change,
                            l.tree,
                            text(&o),
                            text(&b),
                            text(&t),
                            text(&r)
                        ),
                    ));
                }
                if !lose && named {
                    return Err((
                        Check::G5,
                        format!(
                            "{:.7} into {:?}: {g} lost over {}, the version its writer saw or its own",
                            l.change,
                            l.tree,
                            text(&o)
                        ),
                    ));
                }
            }
        }
        self.landings = w.landings.len();
        Ok(())
    }

    /// G6, R16.2 at each sync into a fork, read from git: a group whose version
    /// in the fork before the sync no commit of the upstream's history holds (the
    /// upstream has not decided it) keeps that version. A removal (a point with no
    /// member: no version) is a version too: undecided, the group stays absent.
    fn syncs_keep_undecided(&mut self, w: &World) -> Found {
        for (x, up, new, _) in &w.syncs[self.syncs..] {
            let Some(ours) = w
                .moves()
                .iter()
                .find(|m| m.tree == *x && m.to == *new)
                .and_then(|m| m.from.clone())
            else {
                continue;
            };
            let mine = self.raw(w, &ours);
            let after = self.raw(w, new);
            let upr = self.raw(w, up);
            for g in GROUPS {
                let v = groups::version(&mine, g);
                if v == groups::version(&upr, g) {
                    continue;
                }
                if self.decided(w, &ours, up, g, v.as_deref())? {
                    continue;
                }
                if groups::version(&after, g) != v {
                    return Err((
                        Check::G6,
                        format!(
                            "the sync of {x:?} to {new:.7} replaced its undecided {g} {v:?} with {:?}",
                            groups::version(&after, g)
                        ),
                    ));
                }
            }
        }
        self.syncs = w.syncs.len();
        Ok(())
    }

    /// Whether the upstream at `up` holds, in its history, a commit holding
    /// version `v` of `g` that the fork at `ours` holds: the commits the fork has
    /// that the upstream lacks, and at their boundary a parent holding `v`.
    fn decided(
        &mut self,
        w: &World,
        ours: &str,
        up: &str,
        g: &str,
        v: Option<&str>,
    ) -> Result<bool, (Check, String)> {
        let outside: BTreeSet<String> = git(w.repo(), &["rev-list", ours, &format!("^{up}")])
            .lines()
            .map(str::to_string)
            .collect();
        if !outside.contains(ours) {
            return Ok(true);
        }
        for c in &outside {
            if groups::version(&self.raw(w, c), g).as_deref() != v {
                continue;
            }
            let parents = git(w.repo(), &["rev-list", "--parents", "-n1", c]);
            for p in parents.split_whitespace().skip(1) {
                if !outside.contains(p) && groups::version(&self.raw(w, p), g).as_deref() == v {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// G2: no commit a tree's head reached holds part of a group, or a `-shm`,
    /// nor a tracked file at a group's name (0.3: a rename across forms fails
    /// with `EXDEV`).
    fn whole(&mut self, w: &World) -> Found {
        for m in w.moves() {
            if self.whole.contains(&m.to) {
                continue;
            }
            let r = self.raw(w, &m.to);
            groups::strict(&r)
                .map_err(|e| (Check::G2, format!("{:.7} in {:?}: {e}", m.to, m.tree)))?;
            // A point that finds no member removes the group's record: a record
            // with no member is part of no group (the group is unadopted).
            for g in GROUPS {
                if Point::read(&r, g).is_some_and(|p| p.members.is_empty()) {
                    return Err((
                        Check::G2,
                        format!("{:.7} in {:?}: {g}'s record with no member", m.to, m.tree),
                    ));
                }
            }
            for f in PATHS {
                if let Some(p) = w.file(&m.to, f).path()
                    && groups::of(p).is_some()
                {
                    return Err((
                        Check::G2,
                        format!(
                            "{:.7} in {:?}: tracked file {f} at a group's name {p}",
                            m.to, m.tree
                        ),
                    ));
                }
            }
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
    let raw = |at: &str| entries::read_raw_where(w.repo(), at, groups::is_record);
    let root = raw(&w.head(TreeId::ROOT));
    for t in w.live_trees() {
        let mine = raw(&w.head(t));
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
