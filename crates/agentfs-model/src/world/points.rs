//! Rule 16's calls on a tree's members and its points (MODEL.md rule 16; ledger
//! R16 to R16.4): what each call does to the members, which point it makes and at
//! which moment, and a take's write of a group into a tree.
//!
//! | Trigger (MODEL.md rule 16) | Here |
//! |---|---|
//! | the `-journal` leaves use: its unlink, its cut to nothing, a write leaving its first byte zero | [`World::unlink_member`], [`World::member_truncate`], [`World::member_write`], after the call's effect |
//! | an `fsync` of a member, none while the `-journal` is in use | [`World::member_fsync`] |
//! | the group's last close; a recovery after a crash | [`World::close_member`] (and a member's unlink or rename that leaves none open); [`World::recover`] |
//! | a change by another writer than the group's change since its last point's | every call that changes a member, before its effect |
//! | a fork made of the tree, none while the `-journal` is in use | `World::create_fork`, before the fork's base is recorded |
//! | more than [`groups::POINT_AFTER`] bytes written since the last point, none while in use | [`World::member_write`], before the write |
//! | a rename into or out of a group's names | [`World::rename_member`], after the rename: one commit holding both groups when it crosses two, else none while in use |
//!
//! A trigger with no change since the group's last point makes no point: that
//! point already holds the instant (as a save that changes nothing commits nothing,
//! R8.2). A member path call that leaves no member of its group open is the group's
//! last close too, so no change waits unrecorded with nothing open. While the
//! `-journal` is in use ([`groups::Groups::in_use`]) no point is made but before
//! another writer's change and at a rename across two groups.

use std::collections::{BTreeMap, BTreeSet};

use super::{EEXIST, World, libc_enoent};
use crate::calls::{Client, RecordedCall, TreeId, out_of_scope};
use crate::entries::{self, Raw};
use crate::groups::{self, Call, Due, Form, Made, Open, Point};

/// A rename or a link refused with `EXDEV`: its two names are of different storage
/// forms (a tracked file and a member, or a member and a `-shm`), as across the
/// untracked area; or a link of a member at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Exdev;

/// `EXDEV` on Linux, as `libc_enoent`: this crate has no dependencies.
pub(super) const EXDEV: i32 = 18;

impl World {
    /// Rule 16's records of commit or tree `at`: every group's and member's.
    pub fn group_raw(&self, at: &str) -> Raw {
        if !self.groups.used {
            return Raw::new();
        }
        let key = format!("group:{at}");
        if let Some(r) = self.records.borrow().get(&key) {
            return r.clone();
        }
        let r = entries::read_raw_where(&self.repo, at, groups::is_record);
        self.records.borrow_mut().insert(key, r.clone());
        r
    }

    /// The lock keys of the groups whose version differs from `ours` to `tree`.
    pub(super) fn group_keys(&self, ours: &str, tree: &str) -> BTreeSet<String> {
        if !self.groups.used {
            return BTreeSet::new();
        }
        groups::changed(&self.group_raw(ours), &self.group_raw(tree))
            .into_iter()
            .map(groups::key)
            .collect()
    }

    /// Every group call made, in order, with the moves each made: the checks'
    /// own record of what the workload did.
    pub fn group_calls(&self) -> &[Made] {
        self.groups.made()
    }

    /// Every open member, in order.
    pub fn member_opens(&self) -> impl Iterator<Item = &Open> {
        self.groups.opens()
    }

    /// The lock keys of the groups with a recorded member open in tree `t` (R16.3).
    pub fn member_open_keys(&self, t: TreeId) -> BTreeSet<String> {
        self.groups.open_keys(t)
    }

    /// Member `p`'s bytes in tree `t` now, as any reader of the file sees them.
    pub fn member_bytes(&self, t: TreeId, p: &str) -> Option<Vec<u8>> {
        self.groups.bytes(t, p).map(<[u8]>::to_vec)
    }

    /// The tree a client's member calls go to: a member joins no transaction.
    fn member_tree(c: &Client) -> TreeId {
        match c {
            Client::Root(_) => TreeId::ROOT,
            Client::Fork(f) | Client::Outside(f) => *f,
        }
    }

    /// Logs `call` before the model acts on it. A group call once a fork was
    /// made is out of phase 1's scope: the tree library does not fork, land or
    /// sync a group yet.
    fn group_call(&mut self, call: Call) -> usize {
        self.note(format!("group call {call:?}"));
        if self.next_fork > 1 {
            self.trace_call(out_of_scope("group-fork"));
        }
        let from = self.moves.len();
        self.groups.log(call, from)
    }

    /// The call logged at `i` is done: it is traced with what the trees show
    /// now, failed with `errno` when a program would read one (a fork's, a
    /// crash's and a restart's are not calls of their own: the trace's fork
    /// and crash are).
    fn group_call_done(&mut self, i: usize, errno: Option<i32>) {
        let to = self.moves.len();
        self.groups.moves_end(i, to);
        let call = self.groups.made()[i].call.clone();
        if matches!(call, Call::Fork { .. } | Call::Crash | Call::Recover { .. }) {
            return;
        }
        self.trace_call(RecordedCall::Group(call));
        if let (Some(errno), false, Some(last)) = (
            errno,
            self.trace_mute,
            self.trace.as_mut().and_then(|t| t.last_mut()),
        ) {
            last.failed = Some(crate::calls::Failed { errno: Some(errno) });
        }
    }

    /// A client from outside a fork's transaction is out of phase 1's scope,
    /// as for files ([`World::caller_of`]).
    fn member_client(&mut self, c: &Client) {
        if matches!(c, Client::Outside(_)) {
            self.trace_call(out_of_scope("outside"));
        }
    }

    /// Whether name `p` is there in `c`'s tree: a tracked file, or a group's.
    fn name_there(&self, c: &Client, p: &str) -> bool {
        match groups::form(p) {
            Form::Lines => self.client_lookup(c, p).is_some(),
            _ => self.groups.bytes(Self::member_tree(c), p).is_some(),
        }
    }

    /// The errno `unlink(2)` of group name `p` gives: `ENOENT` when it is not
    /// there.
    pub(super) fn unlink_member_errno(&self, c: &Client, p: &str) -> Option<i32> {
        (!self.name_there(c, p)).then(libc_enoent)
    }

    /// The errno `rename(2)` of `from` to `to` gives: `ENOENT` when `from` is
    /// not there (the kernel's lookup, before the view's answer), else
    /// `EXDEV` across forms.
    pub(super) fn rename_member_errno(&self, c: &Client, from: &str, to: &str) -> Option<i32> {
        if !self.name_there(c, from) {
            Some(libc_enoent())
        } else {
            (groups::form(from) != groups::form(to)).then_some(EXDEV)
        }
    }

    /// The errno `link(2)` of `from` to `to` gives: the kernel's `ENOENT`
    /// for no `from` and `EEXIST` for a taken `to`, else the view's `EXDEV`.
    pub(super) fn link_member_errno(&self, c: &Client, from: &str, to: &str) -> i32 {
        if !self.name_there(c, from) {
            libc_enoent()
        } else if self.name_there(c, to) {
            EEXIST
        } else {
            EXDEV
        }
    }

    /// Makes the point `due` (none if nothing changed since the group's last).
    fn point_if(&mut self, due: Option<Due>) {
        if let Some(due) = due {
            self.point(&[due]);
        }
    }

    /// The point due now of `g` in `t`, unless its `-journal` is in use.
    fn due_unless_in_use(&mut self, t: TreeId, g: &'static str) -> Option<Due> {
        if self.groups.in_use(t, g) {
            None
        } else {
            self.groups.due(t, g)
        }
    }

    /// One point of each of `dues`' groups, all in one tree and naming one writer:
    /// every recorded member's bytes at this instant, one commit (`Point by
    /// <writer>`) on the tree's head, moving it and queueing the move both ways,
    /// before the call that made it returns. Two groups share a commit only at a
    /// rename across them, which lands or loses whole (rule 3e).
    fn point(&mut self, dues: &[Due]) {
        let Some(first) = dues.first() else {
            return;
        };
        let (t, writer) = (first.tree, first.writer.clone());
        let head = self.head(t);
        let before = self.group_raw(&head);
        let mut writes = entries::Writes::new();
        let mut made = Vec::new();
        for due in dues {
            let point = self.groups.point(due);
            writes.extend(point.records(due.group, &before));
            made.push((due.group, point));
        }
        let tree = self.tree_writing(Some(&head), &BTreeMap::new(), &writes);
        if tree == self.tree_of(&head) {
            // A group with no member and no record: nothing to record (R8.2).
            for (g, point) in made {
                self.groups.recorded(t, g, &point);
            }
            return;
        }
        let c = self.commit(&[&head], &tree, &writer, "Point", &self.names.name(t));
        for (g, point) in made {
            self.groups.recorded(t, g, &point);
            self.note(format!(
                "point {} of {g} in {t:?}: {:?}",
                point.version,
                point.members.keys().collect::<Vec<_>>()
            ));
        }
        self.set_head(t, &c, Vec::new());
        self.moved(t, true);
    }

    /// A take (or a new fork's first head) moved `t`'s head: each group whose
    /// version there differs from its members' now is written from its point,
    /// no member of it open (R16.3: the take locked the group).
    pub(super) fn follow_groups(&mut self, t: TreeId) {
        let raw = self.group_raw(&self.head(t));
        for g in groups::GROUPS {
            let p = Point::read(&raw, g);
            if p.as_ref().map(|p| &p.version) == self.groups.live_version(t, g).as_ref() {
                continue;
            }
            self.groups.follow(t, g, p.as_ref());
        }
    }

    /// Rule 16: opens member `p` (`O_CREAT|O_RDWR`) in the client's tree; a free
    /// name makes an empty member, a change of its group.
    pub fn open_member(&mut self, c: &Client, p: &str) -> u32 {
        let t = Self::member_tree(c);
        let writer = self.who(c).0;
        self.member_client(c);
        let i = self.group_call(Call::Open {
            id: 0,
            tree: t,
            writer: writer.clone(),
            path: p.to_string(),
        });
        let (g, _) = groups::of(p).expect("a member's name");
        if groups::form(p) == Form::Points && self.groups.bytes(t, p).is_none() {
            let due = self.groups.before_change(t, g, &writer);
            self.point_if(due);
        }
        let id = self.groups.open_member(t, c, &writer, p);
        if let Call::Open { id: made, .. } = &mut self.groups.made_mut(i).call {
            *made = id;
        }
        self.note(format!("open member m{id} {c:?} {t:?}:{p}"));
        self.group_call_done(i, None);
        id
    }

    /// Rule 16: one write at offset `at` through member open `id`, in the file at
    /// once. A write by another writer than the group's change since its last
    /// point makes a point first; so does one that takes the bytes written since
    /// the last point past [`groups::POINT_AFTER`] (none while the `-journal` is in
    /// use). A write leaving the `-journal`'s first byte zero while in use is the
    /// transaction's commit: a point after it.
    pub fn member_write(&mut self, id: u32, at: usize, bytes: &[u8]) {
        let i = self.group_call(Call::Write {
            id,
            at,
            bytes: bytes.to_vec(),
        });
        let o = self.groups.open(id).clone();
        let named = self.groups.named(id).filter(|(_, _, r)| r.recorded());
        if let Some((_, g, _)) = &named {
            let due = self.groups.before_change(o.tree, g, &o.writer);
            if due.is_some() {
                self.point_if(due);
            } else {
                let due = self.groups.bytes_due(o.tree, g, bytes.len());
                if due.is_some() {
                    self.trace_call(out_of_scope("point-after"));
                }
                self.point_if(due);
            }
        }
        if self.groups.write(id, at, bytes)
            && let Some((_, g, _)) = named
        {
            let due = self.groups.due(o.tree, g);
            self.point_if(due);
        }
        self.group_call_done(i, None);
    }

    /// Rule 16: `ftruncate` through member open `id`. The `-journal` cut to
    /// nothing while in use is a rollback transaction's commit: a point after it.
    pub fn member_truncate(&mut self, id: u32, len: usize) {
        let i = self.group_call(Call::Truncate { id, len });
        let o = self.groups.open(id).clone();
        let named = self.groups.named(id).filter(|(_, _, r)| r.recorded());
        if let Some((_, g, _)) = &named {
            let due = self.groups.before_change(o.tree, g, &o.writer);
            self.point_if(due);
        }
        if self.groups.truncate(id, len)
            && let Some((_, g, _)) = named
        {
            let due = self.groups.due(o.tree, g);
            self.point_if(due);
        }
        self.group_call_done(i, None);
    }

    /// Rule 16: `fsync` (or `fdatasync`, or an `O_SYNC` write's sync) of member
    /// open `id`: a point before it returns, none while the group's `-journal` is
    /// in use: a rollback transaction's commit is the journal leaving use, one
    /// point per transaction (the owner, 2026-12-01: "A makes sense").
    pub fn member_fsync(&mut self, id: u32) {
        let i = self.group_call(Call::Fsync { id });
        let t = self.groups.open(id).tree;
        if let Some((_, g, _)) = self.groups.named(id).filter(|(_, _, r)| r.recorded()) {
            let due = self.due_unless_in_use(t, g);
            self.point_if(due);
        }
        self.group_call_done(i, None);
    }

    /// Rule 16: closes member open `id`; the group's last close in its tree makes
    /// a point, and wakes a take waiting for the group.
    pub fn close_member(&mut self, id: u32) {
        let i = self.group_call(Call::Close { id });
        let named = self.groups.named(id).filter(|(_, _, r)| r.recorded());
        let o = self.groups.close(id);
        if let Some((_, g, _)) = named {
            self.last_close(o.tree, g);
        }
        self.wake(o.tree);
        self.group_call_done(i, None);
    }

    /// The point of `g`'s last close in `t`, if none of its members is open now.
    fn last_close(&mut self, t: TreeId, g: &'static str) {
        if !self.groups.group_open(t, g) {
            let due = self.groups.due(t, g);
            self.point_if(due);
        }
    }

    /// Rule 16: unlinks member `p` in the client's tree (or a `-shm`). The
    /// `-journal`'s unlink while in use is a rollback transaction's commit: a
    /// point after it; so is any member's, when it leaves none of its group open
    /// (the last close).
    pub fn unlink_member(&mut self, c: &Client, p: &str) {
        let t = Self::member_tree(c);
        let writer = self.who(c).0;
        self.member_client(c);
        let errno = self.unlink_member_errno(c, p);
        let i = self.group_call(Call::Unlink {
            tree: t,
            writer: writer.clone(),
            path: p.to_string(),
        });
        let (g, r) = groups::of(p).expect("a member's name");
        if r.recorded() && self.groups.bytes(t, p).is_some() {
            let due = self.groups.before_change(t, g, &writer);
            self.point_if(due);
        }
        let (gone, leaving) = self.groups.unlink(t, &writer, p);
        if gone && r.recorded() {
            if leaving {
                let due = self.groups.due(t, g);
                self.point_if(due);
            } else {
                self.last_close(t, g);
            }
        }
        self.wake(t);
        self.group_call_done(i, errno);
    }

    /// Rule 16: renames `from` to `to` in the client's tree, a member's name on
    /// at least one side. Between two forms it fails with `EXDEV` and changes
    /// nothing (0.3 of the slice pages); between two members' names it moves the
    /// member, a point after it: across two groups one commit holding both (it
    /// lands or loses whole, rule 3e), even while a `-journal` is in use; within
    /// one group none while its `-journal` is in use, unless it leaves none open.
    pub fn rename_member(&mut self, c: &Client, from: &str, to: &str) -> Result<(), Exdev> {
        let (ff, ft) = (groups::form(from), groups::form(to));
        assert!(
            ff != Form::Lines || ft != Form::Lines,
            "rename {from} to {to}: no member's name ([`World::rename`] renames files)"
        );
        let t = Self::member_tree(c);
        let writer = self.who(c).0;
        self.member_client(c);
        let errno = self.rename_member_errno(c, from, to);
        let exdev = ff != ft;
        let i = self.group_call(Call::Rename {
            tree: t,
            writer: writer.clone(),
            from: from.to_string(),
            to: to.to_string(),
            exdev,
        });
        let out = if exdev {
            self.note(format!("rename {from} to {to}: EXDEV"));
            Err(Exdev)
        } else {
            let touched: Vec<&'static str> = [from, to]
                .iter()
                .filter(|p| groups::form(p) == Form::Points)
                .map(|p| groups::of(p).expect("a member").0)
                .fold(Vec::new(), |mut v, g| {
                    if !v.contains(&g) {
                        v.push(g);
                    }
                    v
                });
            if self.groups.bytes(t, from).is_some() {
                for g in &touched {
                    let due = self.groups.before_change(t, g, &writer);
                    self.point_if(due);
                }
                self.groups.rename(t, &writer, from, to);
                let dues: Vec<Due> = if touched.len() > 1 {
                    touched
                        .iter()
                        .filter_map(|g| self.groups.due(t, g))
                        .collect()
                } else {
                    touched
                        .iter()
                        .filter_map(|g| self.due_unless_in_use(t, g))
                        .collect()
                };
                self.point(&dues);
            }
            self.wake(t);
            Ok(())
        };
        self.group_call_done(i, errno);
        out
    }

    /// `link(2)` of a member, or onto a member's name: `EXDEV` (0.3 of the slice
    /// pages), since a second name would take writes no point reports. A link
    /// between tracked files is not modelled (MODEL.md, "Left out").
    pub fn link(&mut self, c: &Client, from: &str, to: &str) -> Result<(), Exdev> {
        assert!(
            groups::form(from) != Form::Lines || groups::form(to) != Form::Lines,
            "a hard link of a tracked file is not modelled (MODEL.md, \"Left out\")"
        );
        self.member_client(c);
        let errno = self.link_member_errno(c, from, to);
        let i = self.group_call(Call::Link {
            tree: Self::member_tree(c),
            from: from.to_string(),
            to: to.to_string(),
        });
        self.note(format!("link {from} to {to}: EXDEV"));
        self.group_call_done(i, Some(errno));
        Err(Exdev)
    }

    /// R16.4, at a fork's step before its base is recorded: a point of every
    /// group of `upstream` with a change since its last, none while its
    /// `-journal` is in use (the fork then starts from the group's last point,
    /// what SQLite recovers to). Returns the call's log entry, for
    /// [`World::forked`].
    pub(super) fn forking(&mut self, upstream: TreeId, fork: TreeId) -> Option<usize> {
        if !self.groups.used {
            return None;
        }
        self.trace_call(out_of_scope("group-fork"));
        let i = self.group_call(Call::Fork { upstream, fork });
        for g in self.groups.dirty(upstream) {
            let due = self.due_unless_in_use(upstream, g);
            self.point_if(due);
        }
        Some(i)
    }

    /// The fork's first head is published: its members are its base's points.
    pub(super) fn forked(&mut self, i: Option<usize>) {
        if let Some(i) = i {
            self.group_call_done(i, None);
        }
    }

    /// A crash: every member open dies with its process. The restart's recovery
    /// points follow, before any call ([`World::recover`]).
    pub(super) fn crash_groups(&mut self) {
        if !self.groups.used {
            return;
        }
        let i = self.group_call(Call::Crash);
        self.groups.end_opens();
        self.group_call_done(i, None);
    }

    /// The restart after a crash, in tree `t`, before any call: a point of
    /// every group whole (the recovery point; a clean stop's point is its last
    /// step, so only a crash makes one), named by the volume: member writes are
    /// not journaled, so no one knows what changed or who changed it. A group
    /// whose members equal its last point's commits nothing (R8.2's save of
    /// nothing). [`World::crash`] makes them in every live tree; a harness that
    /// restarts by parts calls it per tree.
    pub fn recover(&mut self, t: TreeId) {
        if !self.groups.used {
            return;
        }
        let i = self.group_call(Call::Recover { tree: t });
        let raw = self.group_raw(&self.head(t));
        for g in groups::GROUPS {
            let held = Point::read(&raw, g).map(|p| p.members).unwrap_or_default();
            if self.groups.members(t, g) != held {
                self.point_if(Some(Due {
                    tree: t,
                    group: g,
                    writer: groups::VOLUME.to_string(),
                }));
            }
        }
        self.group_call_done(i, None);
        // The trace's crash shows its restart's recovery points.
        self.reshow();
    }

    /// A client's end event closes its member opens, as the kernel's close on
    /// exit (rule 9's choice for files).
    pub(super) fn end_member_opens(&mut self, clients: &[Client]) {
        let mine: Vec<u32> = self
            .groups
            .opens()
            .filter(|o| clients.contains(&o.client))
            .map(|o| o.id)
            .collect();
        for id in mine {
            self.close_member(id);
        }
    }

    /// A dropped fork's members go with it.
    pub(super) fn forget_groups(&mut self, t: TreeId) {
        self.groups.forget(t);
    }
}
