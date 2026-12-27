//! Database groups (MODEL.md rule 16; ledger R16 to R16.4): a database and its
//! journal files, recorded only by points, and landed, synced and locked as one.
//!
//! A member is an ordinary file of its tree: a write is in the file at once, for
//! every open, with no close-to-open (R16; R1.1 and rule 12 govern the tracked
//! half only). History records a group only at a point: every recorded member's
//! bytes at one instant, one commit, naming one writer, made before the call
//! that triggered it returns (R16.1). The triggers, each at its moment (before
//! the call's bytes, or after its effect), are in [`World`](crate::world::World)'s
//! group calls; what they decide is here, pure. Whether a group's `-journal` is
//! in use (a rollback transaction in flight) is judged as SQLite judges it: at a
//! first open from the journal's header, then by the calls ([`Groups::in_use`]).
//!
//! The model's layout, beside the files' blobs (a choice, like rule 13's): a
//! group's record `group.<main>` holds the point's version and the members it
//! holds, and each member's record `member.<path>` holds that version and the
//! member's bytes. The model keeps a member's bytes whole; the 4 KiB pieces of
//! git-model.md §6 are how the engine stores them, not a rule. A tree that never
//! made a point holds neither, so its commits are what they were before rule 16.
//!
//! A group is one version (R16.2): its point's version id, unique in the volume.
//! [`land`] decides a change's group as rule 13 decides a value: it lands over the
//! version its writer saw (the change's first parent's), or onto the same version;
//! else the upstream's wins and the change loses whole. [`sync`] keeps the fork's
//! undecided version, as a sync keeps undecided lines (rule 3d). A group is one
//! lock key ([`key`], R16.3).

use std::collections::{BTreeMap, BTreeSet};

use crate::calls::{Client, TreeId};
use crate::entries::{Raw, Writes};

/// The groups the model's trees may hold: each its main member's name. Two, so a
/// rename can move a member from one group to another (rule 16's rename trigger).
pub const GROUPS: [&str; 2] = ["q.db", "r.db"];

/// Bytes written to a group since its last point that make a point on their own:
/// the model's scaled stand-in for the engine's 64 MiB (docs/library/forms.md), so
/// the random runs reach it (a design choice, not the owner's).
pub const POINT_AFTER: usize = 24;

/// A member's role in its group, the `sqlite` group kind: the database, its
/// write-ahead log, its rollback journal and a super-journal (`-mj*`, one name in
/// the model: `-mj1`) are recorded; its shared-memory index (`-shm`) is rebuilt by
/// SQLite and never recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Role {
    Main,
    Wal,
    Journal,
    SuperJournal,
    Shm,
}

impl Role {
    /// The roles a point records, in order.
    pub const RECORDED: [Role; 4] = [Role::Main, Role::Wal, Role::Journal, Role::SuperJournal];
    const ALL: [Role; 5] = [
        Role::Main,
        Role::Wal,
        Role::Journal,
        Role::SuperJournal,
        Role::Shm,
    ];

    pub fn suffix(self) -> &'static str {
        match self {
            Role::Main => "",
            Role::Wal => "-wal",
            Role::Journal => "-journal",
            Role::SuperJournal => "-mj1",
            Role::Shm => "-shm",
        }
    }

    pub fn recorded(self) -> bool {
        self != Role::Shm
    }
}

/// The name of `group`'s member in `role`.
pub fn member(group: &str, role: Role) -> String {
    format!("{group}{}", role.suffix())
}

/// The group and role of name `p`, if it is one of a group's names.
pub fn of(p: &str) -> Option<(&'static str, Role)> {
    GROUPS.iter().find_map(|g| {
        Role::ALL
            .into_iter()
            .find(|r| member(g, *r) == p)
            .map(|r| (*g, r))
    })
}

/// The storage form a name belongs to (0.3 of the slice pages; rename and link
/// across forms fail with `EXDEV`, as across the untracked area).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    /// A tracked file: lines, saved at close (rules 8 to 11).
    Lines,
    /// A member: recorded at points (rule 16).
    Points,
    /// A group's `-shm`: never recorded, rebuilt (served as an untracked file).
    Untracked,
}

/// The form of name `p`.
pub fn form(p: &str) -> Form {
    match of(p) {
        None => Form::Lines,
        Some((_, Role::Shm)) => Form::Untracked,
        Some(_) => Form::Points,
    }
}

/// Who names a recovery point: the volume, which made it. Member writes are not
/// journaled, so after a kill no one knows who wrote them (MODEL.md rule 16).
pub const VOLUME: &str = "agentfs";

/// Whether a `-journal`'s bytes make it hot as SQLite reads it at an open with
/// none open (atomiccommit §4.2, `hasHotJournal`'s byte test): not empty, and its
/// first byte not zero.
pub fn header_hot(journal: Option<&[u8]>) -> bool {
    journal.is_some_and(|b| b.first().is_some_and(|x| *x != 0))
}

/// The lock key of `group` (R16.3): one for every member.
pub fn key(group: &str) -> String {
    format!("group:{group}")
}

/// The prefix of a group's record in a commit's tree.
pub const GROUP: &str = "group.";
/// The prefix of a member's record in a commit's tree.
pub const MEMBER: &str = "member.";

pub fn group_record(group: &str) -> String {
    format!("{GROUP}{group}")
}

pub fn member_record(p: &str) -> String {
    format!("{MEMBER}{p}")
}

/// Whether a name in a commit's tree is a group's or a member's record.
pub fn is_record(name: &str) -> bool {
    name.starts_with(GROUP) || name.starts_with(MEMBER)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

/// One point of one group: its version, its writer and every recorded member's
/// bytes at its instant, by name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Point {
    pub version: String,
    pub writer: String,
    pub members: BTreeMap<String, Vec<u8>>,
}

impl Point {
    /// The records a commit holding this point of `group` writes over its parent
    /// `before`: the group's record, each member's, and every member record of
    /// `group` that `before` holds and this point does not, removed. A point that
    /// finds no member removes the group's record too: the group is unadopted.
    pub fn records(&self, group: &str, before: &Raw) -> Writes {
        // Each text as git reads it back (`crate::git::git` trims its end), so a
        // record copied from one commit to another is the same blob.
        let mut out = Writes::new();
        let mut text = format!("version {}\nwriter {}", self.version, self.writer);
        for (p, b) in &self.members {
            text.push_str(&format!("\nmember {p} {}", b.len()));
            out.insert(
                member_record(p),
                Some(
                    format!("{}\n{}", self.version, hex(b))
                        .trim_end()
                        .to_string(),
                ),
            );
        }
        out.insert(
            group_record(group),
            (!self.members.is_empty()).then_some(text),
        );
        for name in before.keys() {
            if let Some(p) = name.strip_prefix(MEMBER)
                && of(p).is_some_and(|(g, _)| g == group)
                && !self.members.contains_key(p)
            {
                out.insert(name.clone(), None);
            }
        }
        out
    }

    /// The point of `group` that records `raw` hold, read leniently (the world's
    /// reader: [`strict`] is the checks'): its version from the group's record,
    /// each member from its own record.
    pub fn read(raw: &Raw, group: &str) -> Option<Point> {
        let text = raw.get(&group_record(group))?;
        let field = |k: &str| {
            text.lines()
                .find_map(|l| l.strip_prefix(k)?.strip_prefix(' '))
                .unwrap_or_default()
                .to_string()
        };
        let members = raw
            .iter()
            .filter_map(|(n, t)| {
                let p = n.strip_prefix(MEMBER)?;
                (of(p)?.0 == group).then_some(())?;
                let bytes = unhex(t.lines().nth(1).unwrap_or_default())?;
                Some((p.to_string(), bytes))
            })
            .collect();
        Some(Point {
            version: field("version"),
            writer: field("writer"),
            members,
        })
    }
}

/// G2, read strictly from a commit's records `raw`: each group there is whole, one
/// point's: every member record of it names the group's version, the group's
/// record lists exactly the members that have a record, with their lengths, no
/// member record is there without its group's record, and no `-shm` is recorded.
pub fn strict(raw: &Raw) -> Result<(), String> {
    for (name, text) in raw {
        if let Some(p) = name.strip_prefix(MEMBER) {
            let Some((g, role)) = of(p) else {
                return Err(format!("{name}: no group's member"));
            };
            if !role.recorded() {
                return Err(format!("{name}: a -shm is never recorded"));
            }
            let Some(gt) = raw.get(&group_record(g)) else {
                return Err(format!("{name} without its group's record"));
            };
            let version = gt.lines().next().and_then(|l| l.strip_prefix("version "));
            let mine = text.lines().next();
            if version != mine {
                return Err(format!(
                    "{name} holds version {mine:?}, its group's record {version:?}: part of two points"
                ));
            }
        }
    }
    for g in GROUPS {
        let Some(gt) = raw.get(&group_record(g)) else {
            continue;
        };
        let listed: BTreeMap<String, usize> = gt
            .lines()
            .filter_map(|l| {
                let mut f = l.strip_prefix("member ")?.split(' ');
                Some((f.next()?.to_string(), f.next()?.parse().ok()?))
            })
            .collect();
        let held: BTreeMap<String, usize> = raw
            .iter()
            .filter_map(|(n, t)| {
                let p = n.strip_prefix(MEMBER)?;
                (of(p)?.0 == g).then_some(())?;
                Some((
                    p.to_string(),
                    unhex(t.lines().nth(1).unwrap_or_default())?.len(),
                ))
            })
            .collect();
        if listed != held {
            return Err(format!(
                "{g}'s point lists {listed:?} but the commit holds {held:?}: part of a group"
            ));
        }
    }
    Ok(())
}

/// The version of `group` that records `raw` hold; none before its first point.
pub fn version(raw: &Raw, group: &str) -> Option<String> {
    Point::read(raw, group).map(|p| p.version)
}

/// The groups whose version differs between two commits' records.
pub fn changed(a: &Raw, b: &Raw) -> BTreeSet<&'static str> {
    GROUPS
        .into_iter()
        .filter(|g| version(a, g) != version(b, g))
        .collect()
}

/// `group`'s records in `raw`, the group's and its members'.
fn records_of(raw: &Raw, group: &str) -> Raw {
    raw.iter()
        .filter(|(n, _)| {
            *n == &group_record(group)
                || n.strip_prefix(MEMBER)
                    .and_then(of)
                    .is_some_and(|(g, _)| g == group)
        })
        .map(|(n, t)| (n.clone(), t.clone()))
        .collect()
}

/// What writes take `group`'s records from `from` to `to`.
fn writes_to(from: &Raw, to: &Raw, group: &str) -> Writes {
    let (a, b) = (records_of(from, group), records_of(to, group));
    a.keys()
        .chain(b.keys())
        .filter(|n| a.get(*n) != b.get(*n))
        .map(|n| (n.clone(), b.get(n).cloned()))
        .collect()
}

/// One group a change lost at its upstream's queue (R16.2): the change's version
/// and the upstream's, `-` for none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Loss {
    pub group: String,
    pub lost: String,
    pub won: String,
}

/// R16.2 at the upstream's queue: a change from `base` (its first parent) to `tip`
/// into the upstream at `ours`. Each group the change made a point of lands when
/// the upstream still holds the version the change's writer saw (its first
/// parent's), or the same version; otherwise the upstream's wins and the change
/// loses whole (rule 3e). Returns the losses and, for the groups that land, the
/// records the take writes.
pub fn land(base: &Raw, tip: &Raw, ours: &Raw) -> (Vec<Loss>, Writes) {
    let mut losses = Vec::new();
    let mut writes = Writes::new();
    let text = |v: Option<String>| v.unwrap_or_else(|| "-".to_string());
    for g in GROUPS {
        let (b, t, o) = (version(base, g), version(tip, g), version(ours, g));
        if b == t {
            continue;
        }
        if o != b && o != t {
            losses.push(Loss {
                group: g.to_string(),
                lost: text(t),
                won: text(o),
            });
        } else {
            writes.extend(writes_to(ours, tip, g));
        }
    }
    (losses, writes)
}

/// R16.2, upstream into fork: the group records a sync writes over the upstream's
/// `up`. It decides nothing: where the fork (`ours`) holds another version of a
/// group, the fork's stays while it is undecided (`decided` says no: the upstream's
/// queue has not taken the commit that wrote it), else the upstream's arrives.
pub fn sync(ours: &Raw, up: &Raw, decided: impl Fn(&str) -> bool) -> Writes {
    let mut writes = Writes::new();
    for g in changed(ours, up) {
        if !decided(g) {
            writes.extend(writes_to(up, ours, g));
        }
    }
    writes
}

/// A member's open: the number the model gives it, its tree, client and writer,
/// and the object it holds (fixed at open; a rename moves it, an unlink leaves it
/// named by no path, as an inode).
#[derive(Clone, Debug)]
pub struct Open {
    pub id: u32,
    pub tree: TreeId,
    pub client: Client,
    pub writer: String,
    object: u32,
}

/// One group in one tree: the version its members are now (its last point's, or
/// the one a take wrote), the writer of every change since (a point is due before
/// another writer's), the bytes written since, and whether its `-journal` is in
/// use while a member is open ([`Groups::in_use`]).
#[derive(Clone, Debug, Default)]
struct State {
    version: Option<String>,
    dirty: Option<String>,
    written: usize,
    in_use: bool,
}

/// One tree's members: each name to its object, and each group's [`State`].
#[derive(Clone, Debug, Default)]
struct Live {
    names: BTreeMap<String, u32>,
    groups: BTreeMap<&'static str, State>,
}

/// One group call as made, before the model acts on it: the checks' own oracle
/// replays these (G1 to G8), never the model's live bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Call {
    /// An open (`O_CREAT|O_RDWR`): it makes the member if its name is free.
    Open {
        id: u32,
        tree: TreeId,
        writer: String,
        path: String,
    },
    Write {
        id: u32,
        at: usize,
        bytes: Vec<u8>,
    },
    Truncate {
        id: u32,
        len: usize,
    },
    /// `fsync`, `fdatasync`, or the sync of an `O_SYNC` write.
    Fsync {
        id: u32,
    },
    Close {
        id: u32,
    },
    Unlink {
        tree: TreeId,
        writer: String,
        path: String,
    },
    /// A rename with a member's name on either side: `exdev` when it failed so.
    Rename {
        tree: TreeId,
        writer: String,
        from: String,
        to: String,
        exdev: bool,
    },
    /// `link(2)` with a member's name on either side: always `EXDEV`.
    Link {
        tree: TreeId,
        from: String,
        to: String,
    },
    /// A fork made of `upstream`.
    Fork {
        upstream: TreeId,
        fork: TreeId,
    },
    /// Every agentfs process died, every member open with it.
    Crash,
    /// The restart in `tree`: its recovery points.
    Recover {
        tree: TreeId,
    },
}

/// A group call as made and the moves of tree history it made: [`World::moves`]
/// from `moves.0` to `moves.1` (the points, and a fork's first head).
///
/// [`World::moves`]: crate::world::World::moves
#[derive(Clone, Debug)]
pub struct Made {
    pub call: Call,
    pub moves: (usize, usize),
}

/// A point due in a tree: the group, and its writer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Due {
    pub tree: TreeId,
    pub group: &'static str,
    pub writer: String,
}

/// Every tree's members, their opens and objects, and the calls made: the world's
/// group state, which it asks what is due and tells what was recorded.
#[derive(Clone, Debug, Default)]
pub struct Groups {
    /// Whether any group call was made: until one is, no tree holds a record and
    /// none is read.
    pub used: bool,
    next_open: u32,
    next_object: u32,
    next_point: u32,
    opens: BTreeMap<u32, Open>,
    objects: BTreeMap<u32, Vec<u8>>,
    trees: BTreeMap<TreeId, Live>,
    made: Vec<Made>,
}

impl Groups {
    /// Every call made, in order, with the moves it made.
    pub fn made(&self) -> &[Made] {
        &self.made
    }

    pub(crate) fn log(&mut self, call: Call, from: usize) -> usize {
        self.used = true;
        self.made.push(Made {
            call,
            moves: (from, from),
        });
        self.made.len() - 1
    }

    pub(crate) fn made_mut(&mut self, i: usize) -> &mut Made {
        &mut self.made[i]
    }

    pub(crate) fn moves_end(&mut self, i: usize, to: usize) {
        self.made[i].moves.1 = to;
    }

    pub fn open(&self, id: u32) -> &Open {
        &self.opens[&id]
    }

    /// Every open member, in order.
    pub fn opens(&self) -> impl Iterator<Item = &Open> {
        self.opens.values()
    }

    /// The group and role the open's object is named as in its tree now; none for
    /// an orphan (its name unlinked or renamed over).
    pub fn named(&self, id: u32) -> Option<(String, &'static str, Role)> {
        let o = &self.opens[&id];
        let live = self.trees.get(&o.tree)?;
        let (p, _) = live.names.iter().find(|(_, ob)| **ob == o.object)?;
        let (g, r) = of(p)?;
        Some((p.clone(), g, r))
    }

    /// The groups with a recorded member open in `t`: its lock keys (R16.3).
    pub fn open_keys(&self, t: TreeId) -> BTreeSet<String> {
        self.opens
            .keys()
            .filter(|id| self.opens[id].tree == t)
            .filter_map(|id| self.named(*id))
            .filter(|(_, _, r)| r.recorded())
            .map(|(_, g, _)| key(g))
            .collect()
    }

    /// Whether `t` has a recorded member of `group` open.
    pub fn group_open(&self, t: TreeId, group: &str) -> bool {
        self.open_keys(t).contains(&key(group))
    }

    /// Member `p`'s bytes in tree `t` now, if it is there.
    pub fn bytes(&self, t: TreeId, p: &str) -> Option<&[u8]> {
        let ob = self.trees.get(&t)?.names.get(p)?;
        Some(&self.objects[ob])
    }

    fn state(&mut self, t: TreeId, g: &'static str) -> &mut State {
        self.trees
            .entry(t)
            .or_default()
            .groups
            .entry(g)
            .or_default()
    }

    /// The point due before `writer` changes `group` in `t` (`writing`): the
    /// group's change since its last point is another writer's.
    pub(crate) fn before_change(
        &mut self,
        t: TreeId,
        g: &'static str,
        writer: &str,
    ) -> Option<Due> {
        let s = self.state(t, g);
        s.dirty
            .as_ref()
            .filter(|w| w.as_str() != writer)
            .map(|w| Due {
                tree: t,
                group: g,
                writer: w.clone(),
            })
    }

    /// The point due now in `t` for `group`: none if nothing changed since its last.
    pub(crate) fn due(&mut self, t: TreeId, g: &'static str) -> Option<Due> {
        self.state(t, g).dirty.clone().map(|w| Due {
            tree: t,
            group: g,
            writer: w,
        })
    }

    fn changed_by(&mut self, t: TreeId, g: &'static str, writer: &str, bytes: usize) {
        let s = self.state(t, g);
        s.dirty = Some(writer.to_string());
        s.written += bytes;
    }

    /// The point due before a write of `len` bytes to `group` ([`POINT_AFTER`],
    /// `writing`'s moment, as the engine): the group changed since its last point
    /// and those bytes and these pass the limit. None while the journal is in use.
    pub(crate) fn bytes_due(&mut self, t: TreeId, g: &'static str, len: usize) -> Option<Due> {
        let s = self.state(t, g).clone();
        (s.written + len > POINT_AFTER && !self.in_use(t, g))
            .then(|| self.due(t, g))
            .flatten()
    }

    /// Whether `group`'s `-journal` is in use in `t`: a rollback transaction is in
    /// flight, as SQLite judges it (MODEL.md rule 16, "in use"). With no member of
    /// the group open it is not; at an open with none open it is when the journal
    /// is not empty and its first byte is not zero ([`header_hot`]); then it enters
    /// use at a write to it, and leaves use at its unlink, its cut to nothing, or a
    /// write that leaves its first byte zero: that is the transaction's commit. No
    /// point of any kind is made while it is in use, but before another writer's
    /// change and at a rename across two groups (R16.1; the owner, 2026-12-01: "A
    /// makes sense"; in use as decided, A1').
    pub fn in_use(&self, t: TreeId, g: &str) -> bool {
        self.group_open(t, g)
            && self
                .trees
                .get(&t)
                .and_then(|l| l.groups.get(g))
                .is_some_and(|s| s.in_use)
    }

    /// The point `due` records: every recorded member's bytes now, a new version.
    pub(crate) fn point(&mut self, due: &Due) -> Point {
        self.next_point += 1;
        let live = self.trees.entry(due.tree).or_default();
        let members = Role::RECORDED
            .into_iter()
            .filter_map(|r| {
                let p = member(due.group, r);
                let ob = live.names.get(&p)?;
                Some((p, self.objects[ob].clone()))
            })
            .collect();
        Point {
            version: format!("{}.p{}", due.writer, self.next_point),
            writer: due.writer.clone(),
            members,
        }
    }

    /// `point` is recorded in its tree: the group's change is covered. A point
    /// with no member leaves the group with no version (unadopted).
    pub(crate) fn recorded(&mut self, t: TreeId, g: &'static str, point: &Point) {
        let s = self.state(t, g);
        s.version = (!point.members.is_empty()).then(|| point.version.clone());
        s.dirty = None;
        s.written = 0;
    }

    /// A point due of `g` found it as its last point holds it: that point covers
    /// the calls since, and keeps its version (R8.2).
    pub(crate) fn unchanged(&mut self, t: TreeId, g: &'static str) {
        let s = self.state(t, g);
        s.dirty = None;
        s.written = 0;
    }

    /// `group`'s recorded members in `t` now, by name.
    pub(crate) fn members(&self, t: TreeId, g: &str) -> BTreeMap<String, Vec<u8>> {
        Role::RECORDED
            .into_iter()
            .filter_map(|r| {
                let p = member(g, r);
                Some((p.clone(), self.bytes(t, &p)?.to_vec()))
            })
            .collect()
    }

    /// Opens member `p` in `t` for `client` (`O_CREAT`): a free name makes an empty
    /// member, a change by `writer`.
    pub(crate) fn open_member(&mut self, t: TreeId, client: &Client, writer: &str, p: &str) -> u32 {
        let (g, _) = of(p).expect("a group's name");
        let first = form(p) == Form::Points && !self.group_open(t, g);
        let ob = match self.trees.get(&t).and_then(|l| l.names.get(p)) {
            Some(ob) => *ob,
            None => {
                let ob = self.new_object(Vec::new());
                self.trees
                    .entry(t)
                    .or_default()
                    .names
                    .insert(p.to_string(), ob);
                if form(p) == Form::Points {
                    self.changed_by(t, g, writer, 0);
                }
                ob
            }
        };
        self.next_open += 1;
        let id = self.next_open;
        self.opens.insert(
            id,
            Open {
                id,
                tree: t,
                client: client.clone(),
                writer: writer.to_string(),
                object: ob,
            },
        );
        if first {
            let hot = header_hot(self.bytes(t, &member(g, Role::Journal)));
            self.state(t, g).in_use = hot;
        }
        id
    }

    fn new_object(&mut self, bytes: Vec<u8>) -> u32 {
        self.next_object += 1;
        self.objects.insert(self.next_object, bytes);
        self.next_object
    }

    /// The bytes an open's call changes: its object's; a change of its group when
    /// its object is a recorded member there. Returns whether the write was the
    /// journal's leaving use (its first byte left zero while in use, the commit);
    /// a write to a journal not in use enters use.
    pub(crate) fn write(&mut self, id: u32, at: usize, bytes: &[u8]) -> bool {
        let o = self.opens[&id].clone();
        let b = self.objects.get_mut(&o.object).expect("an object");
        if b.len() < at + bytes.len() {
            b.resize(at + bytes.len(), 0);
        }
        b[at..at + bytes.len()].copy_from_slice(bytes);
        let zero = at == 0 && !bytes.is_empty() && b[0] == 0;
        let Some((_, g, r)) = self.named(id).filter(|(_, _, r)| r.recorded()) else {
            return false;
        };
        self.changed_by(o.tree, g, &o.writer, bytes.len());
        if r != Role::Journal {
            return false;
        }
        if !self.in_use(o.tree, g) {
            self.state(o.tree, g).in_use = true;
            false
        } else if zero {
            self.state(o.tree, g).in_use = false;
            true
        } else {
            false
        }
    }

    /// `ftruncate` through open `id`; whether it was the journal's leaving use
    /// (cut to nothing while in use, the commit).
    pub(crate) fn truncate(&mut self, id: u32, len: usize) -> bool {
        let o = self.opens[&id].clone();
        self.objects
            .get_mut(&o.object)
            .expect("an object")
            .resize(len, 0);
        let Some((_, g, r)) = self.named(id).filter(|(_, _, r)| r.recorded()) else {
            return false;
        };
        self.changed_by(o.tree, g, &o.writer, 0);
        self.leaves(o.tree, g, r == Role::Journal && len == 0)
    }

    /// The journal of `g` in `t` leaves use, if `now` and it is in use.
    fn leaves(&mut self, t: TreeId, g: &'static str, now: bool) -> bool {
        if now && self.in_use(t, g) {
            self.state(t, g).in_use = false;
            true
        } else {
            false
        }
    }

    pub(crate) fn close(&mut self, id: u32) -> Open {
        let g = self.named(id).map(|(_, g, _)| g);
        let o = self.opens.remove(&id).expect("an open member");
        if let Some(g) = g
            && !self.group_open(o.tree, g)
        {
            self.state(o.tree, g).in_use = false;
        }
        o
    }

    /// Unlinks member `p` in `t`: whether it was there, and whether the unlink
    /// was the journal's leaving use (the commit).
    pub(crate) fn unlink(&mut self, t: TreeId, writer: &str, p: &str) -> (bool, bool) {
        let leaving = of(p).is_some_and(|(g, r)| r == Role::Journal && self.in_use(t, g));
        let gone = self
            .trees
            .get_mut(&t)
            .and_then(|l| l.names.remove(p))
            .is_some();
        if gone && form(p) == Form::Points {
            let g = of(p).expect("a member").0;
            self.changed_by(t, g, writer, 0);
            if leaving {
                self.state(t, g).in_use = false;
            }
        }
        (gone, gone && leaving)
    }

    /// Renames member `from` to `to` in `t` (both a group's, one form); whether
    /// `from` was there.
    pub(crate) fn rename(&mut self, t: TreeId, writer: &str, from: &str, to: &str) -> bool {
        let live = self.trees.entry(t).or_default();
        let Some(ob) = live.names.remove(from) else {
            return false;
        };
        live.names.insert(to.to_string(), ob);
        for p in [from, to] {
            if form(p) == Form::Points {
                self.changed_by(t, of(p).expect("a member").0, writer, 0);
            }
        }
        true
    }

    /// Tree `t`'s group `g` is now `point` (a take wrote it, or `t` is a new fork):
    /// its members' names are new objects with the point's bytes; none, if none.
    /// Its `-shm` stays.
    pub(crate) fn follow(&mut self, t: TreeId, g: &'static str, point: Option<&Point>) {
        let names: Vec<String> = Role::RECORDED.iter().map(|r| member(g, *r)).collect();
        let live = self.trees.entry(t).or_default();
        for n in &names {
            live.names.remove(n);
        }
        if let Some(p) = point {
            for (n, b) in &p.members {
                self.next_object += 1;
                self.objects.insert(self.next_object, b.clone());
                self.trees
                    .entry(t)
                    .or_default()
                    .names
                    .insert(n.clone(), self.next_object);
            }
        }
        self.state(t, g).version = point.map(|p| p.version.clone());
    }

    /// The version `t`'s group `g` is now, by the world's record.
    pub(crate) fn live_version(&self, t: TreeId, g: &str) -> Option<String> {
        self.trees.get(&t)?.groups.get(g)?.version.clone()
    }

    /// Every group with a change since its last point in `t`.
    pub(crate) fn dirty(&self, t: TreeId) -> Vec<&'static str> {
        self.trees.get(&t).map_or_else(Vec::new, |l| {
            l.groups
                .iter()
                .filter(|(_, s)| s.dirty.is_some())
                .map(|(g, _)| *g)
                .collect()
        })
    }

    /// A crash: every member open ends with its process, and what was known of
    /// the changes since each point (who wrote them, how many bytes) with it:
    /// member writes are not journaled.
    pub(crate) fn end_opens(&mut self) {
        self.opens.clear();
        for live in self.trees.values_mut() {
            for s in live.groups.values_mut() {
                s.dirty = None;
                s.written = 0;
                s.in_use = false;
            }
        }
    }

    /// A dropped fork's members go with it.
    pub(crate) fn forget(&mut self, t: TreeId) {
        self.trees.remove(&t);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_forms_and_records_read_back() {
        assert_eq!(of("q.db-wal"), Some(("q.db", Role::Wal)));
        assert_eq!(of("q.db-shm"), Some(("q.db", Role::Shm)));
        assert_eq!(of("a"), None);
        assert_eq!(form("r.db"), Form::Points);
        assert_eq!(form("r.db-shm"), Form::Untracked);
        assert_eq!(form("b"), Form::Lines);
        let p = Point {
            version: "m1.p1".into(),
            writer: "m1".into(),
            members: [
                ("q.db".to_string(), b"\0ab\n".to_vec()),
                ("q.db-journal".to_string(), Vec::new()),
            ]
            .into(),
        };
        let raw: Raw = p
            .records("q.db", &Raw::new())
            .into_iter()
            .filter_map(|(n, t)| Some((n, t?)))
            .collect();
        assert_eq!(Point::read(&raw, "q.db"), Some(p));
        assert_eq!(strict(&raw), Ok(()));
        let mut part = raw.clone();
        part.insert(member_record("q.db-wal"), "m2.p2\n00\n".into());
        assert!(strict(&part).is_err());
        let mut shm = raw;
        shm.insert(member_record("q.db-shm"), "m1.p1\n\n".into());
        assert!(strict(&shm).is_err());
    }
}
