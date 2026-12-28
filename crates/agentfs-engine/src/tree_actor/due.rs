//! The one asker of the triggers and the one consumer of what they answer:
//! every call the views make of a tracked file asks `Triggers` here, at the
//! moment its event states, and hands the `Due` straight to `record_due`,
//! which records it (docs/library/forms.md). No other engine source names
//! `Triggers`, `TriggerState` or `Due` (a check in `agentfs-repo`), so no
//! call can skip the ask or act on a due step itself.

use std::collections::{BTreeMap, BTreeSet};

use agentfs_contracts::TreeId;
use agentfs_contracts::forms::{Form, Group, GroupKind, Role};
use agentfs_contracts::pod::WriterAt;
use agentfs_forms::when::{
    Closed, Due, GroupKey, Member, Opened, Renamed, Synced, TriggerState, Triggers, Truncated,
    Unlinked, Write, Written, Wrote,
};

use super::journal::Entry;
use super::points::PointStart;
use super::recording::CloseStart;
use super::stages::{Hold, section};
use super::tree::{MEMBERS, Taken, taken_number};
use super::{Error, RecordNo, Recorded, Result, TreeActor};
use agentfs_referee::EventNumber;

/// What [`TreeActor::record_due`] did.
pub(in crate::tree_actor) enum Answered {
    /// Nothing new was due. A call that waits for the disk takes the
    /// receipt of what is appended ([`TreeActor::durable_through`]); no
    /// other call mints one, so a write's ask costs no lock.
    Nothing,
    /// `Due::Save`: the close begun, as RELEASE has always begun it; its
    /// `CloseBegun` record is its receipt.
    Closing(CloseStart),
    /// `Due::Point`: a point begun under the lock; it is compared with the
    /// last and, where it differs, opened and copied off the lock with the
    /// group's gate held (`Recording::copy_point`), then its step. One
    /// dropped before [`TreeActor::point_made`] is due again.
    Point(PointStart),
}

/// The actor's triggers and their states: one [`TriggerState`] per
/// write-open, made at its first ask from its object's form (a form never
/// changes while the open lives) and let go when the open ends.
///
/// A group's members share one state, made at its first ask and kept while
/// the volume is open; the members its calls reported are kept by path with
/// their objects, as are their write-opens, and the groups adopted and not
/// yet pointed with their form (docs/trees.md, "Members and points").
#[derive(Debug, Default)]
pub(in crate::tree_actor) struct Asking {
    triggers: Triggers,
    opens: BTreeMap<u64, TriggerState>,
    groups: BTreeMap<(TreeId, GroupKey), TriggerState>,
    /// Each member name a call reported since its group's last point, by
    /// tree and path: its object, or `None` for a name gone since.
    members: BTreeMap<(TreeId, String), Option<u64>>,
    /// Each member write-open: its tree, group, path and writer.
    member_opens: BTreeMap<u64, MemberOpen>,
    next_member_open: u64,
    /// The last member number minted, as (step, index) ([`taken_number`]).
    minted: (u64, u64),
    /// Points whose copy failed, or that a kill cut short: the next point
    /// recorded names them, and no step reads their batches.
    lost: Vec<u64>,
    /// Each group adopted whole and not yet pointed, with its form
    /// ([`super::journal::Entry::Group`]); from a point on, the tree's shape
    /// says.
    adopted: BTreeMap<(TreeId, GroupKey), Form>,
}

/// Whether a group is adopted (docs/trees.md, "Members and points"):
/// adoption is a group's, whole, never a name's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tree_actor) enum Adoption {
    /// Adopted, with its members' form: every regular file of the tree's
    /// untracked area at its names is a member.
    Adopted(Form),
    /// Not adopted and none of its names taken: a first file adopts it
    /// with this form.
    Adopts(Form),
    /// Not adopted while a name of it is taken (an area file, or a tracked
    /// entry of another form): its new names stay untracked.
    Taken,
}

/// A member's write-open: its group and name as its renames leave them,
/// and its object, fixed at the open. Every report through its handle
/// names that object, never the path: a RELEASE after its file's UNLINK
/// reports `closed` of the file it opened.
#[derive(Clone, Debug)]
pub(in crate::tree_actor) struct MemberOpen {
    pub(in crate::tree_actor) tree: TreeId,
    pub(in crate::tree_actor) group: GroupKey,
    pub(in crate::tree_actor) kind: Group,
    pub(in crate::tree_actor) path: String,
    pub(in crate::tree_actor) object: u64,
    pub(in crate::tree_actor) by: WriterAt,
}

impl Asking {
    /// No state yet, the triggers' group byte trigger `point_after`
    /// ([`Upkeep::point_after`](super::Upkeep)).
    pub(in crate::tree_actor) fn with_point_after(point_after: u64) -> Self {
        Self {
            triggers: Triggers::with_point_after(point_after),
            ..Self::default()
        }
    }

    /// Write-open `handle` has ended: its state goes with it.
    pub(in crate::tree_actor) fn ended(&mut self, handle: u64) {
        self.opens.remove(&handle);
    }

    /// The points a step recorded now names as lost, taken.
    pub(in crate::tree_actor) fn take_lost(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.lost)
    }

    /// Points a kill cut short: the next point names them.
    pub(in crate::tree_actor) fn lost_at_open(&mut self, points: impl IntoIterator<Item = u64>) {
        self.lost.extend(points);
        self.lost.sort_unstable();
        self.lost.dedup();
    }

    /// The group's members a call reported, by path.
    pub(in crate::tree_actor) fn reported(
        &self,
        tree: TreeId,
        group: &GroupKey,
    ) -> BTreeMap<String, u64> {
        self.members
            .range((tree, group.0.clone())..)
            .take_while(|((of, path), _)| *of == tree && path.starts_with(&group.0))
            .filter(|((_, path), _)| of_group(&group.0, path))
            .filter_map(|((_, path), object)| Some((path.clone(), (*object)?)))
            .collect()
    }

    /// The groups adopted at open: the fold's ([`super::journal::Folded`]).
    pub(in crate::tree_actor) fn adopted_at_open(
        &mut self,
        groups: BTreeMap<(TreeId, GroupKey), Form>,
    ) {
        self.adopted = groups;
    }

    /// Fork `tree` was dropped: its groups, members and states go.
    pub(in crate::tree_actor) fn dropped(&mut self, tree: TreeId) {
        self.adopted.retain(|(of, _), _| *of != tree);
        self.groups.retain(|(of, _), _| *of != tree);
        self.members.retain(|(of, _), _| *of != tree);
    }

    /// The groups adopted and not yet pointed, with their form.
    pub(in crate::tree_actor) fn adopted(&self) -> &BTreeMap<(TreeId, GroupKey), Form> {
        &self.adopted
    }

    /// Whether a member write-open of `tree` lives.
    pub(in crate::tree_actor) fn has_member_open(&self, tree: TreeId) -> bool {
        self.member_opens.values().any(|open| open.tree == tree)
    }

    /// After a point of `group`: its members are `members` (path, object).
    pub(in crate::tree_actor) fn pointed(
        &mut self,
        tree: TreeId,
        group: &GroupKey,
        members: impl IntoIterator<Item = (String, u64)>,
    ) {
        let reported: Vec<String> = self
            .members
            .range((tree, group.0.clone())..)
            .take_while(|((of, path), _)| *of == tree && path.starts_with(&group.0))
            .filter(|((_, path), _)| of_group(&group.0, path))
            .map(|((_, path), _)| path.clone())
            .collect();
        for path in reported {
            self.members.remove(&(tree, path));
        }
        for (path, object) in members {
            self.members.insert((tree, path), Some(object));
        }
        // From here the tree's shape says whether the group is adopted.
        self.adopted.remove(&(tree, group.clone()));
    }
}

/// Whether `path` may be a name of the group whose main path is `main`
/// (its own, or a SQLite member suffix): a prefix of the key alone is not.
fn of_group(main: &str, path: &str) -> bool {
    agentfs_contracts::forms::GroupKind::Sqlite
        .role(main, path)
        .is_some()
}

/// A member's rename reported: `renamed`'s answer in the group it left,
/// if another, then in the group it joined; and each write-open that moved
/// to another group (its handle, the group left and the group joined).
pub(in crate::tree_actor) struct Renames {
    pub(in crate::tree_actor) answers: Vec<Answered>,
    pub(in crate::tree_actor) moved: Vec<(u64, GroupKey, GroupKey)>,
}

/// `renamed` asked for a rename by `by`, `across` two groups or not.
fn renamed_by(
    by: &WriterAt,
    across: bool,
) -> impl Fn(&Triggers, &mut TriggerState, u64, Member<'_>) -> Due + '_ {
    move |triggers, state, object, member| {
        triggers.renamed(
            state,
            &Renamed {
                object,
                by,
                across,
                member: Some(member),
            },
        )
    }
}

/// Whose due step it is: the write-open a save closes (a release's only),
/// and the tree a point is of. A point names its writer in its own plan.
struct DueOf {
    handle: Option<u64>,
    tree: Option<TreeId>,
}

impl TreeActor {
    /// Makes write-open `handle`'s trigger state from its object's form at
    /// its first ask. Allocates nothing once made: a write asks on every
    /// call.
    fn open_state(&mut self, handle: u64) -> Result<()> {
        if self.asking.opens.contains_key(&handle) {
            return Ok(());
        }
        let h = self.handles.get(&handle).ok_or(Error::NotFound)?;
        let (tree, object) = (h.tree, h.object);
        let form = self.tree(tree)?.form_of(object).unwrap_or(Form::LINES);
        // A member's state is its group's: not built, and Rules place no
        // member yet.
        let state = TriggerState::new(form.when).ok_or(Error::Invalid)?;
        self.asking.opens.insert(handle, state);
        Ok(())
    }

    /// Asks `ask` of write-open `handle`'s state, with its object and the
    /// open's writer borrowed, never copied.
    fn due_of(
        &mut self,
        handle: u64,
        ask: impl FnOnce(&Triggers, &mut TriggerState, u64, &WriterAt) -> Due,
    ) -> Result<Due> {
        self.open_state(handle)?;
        let h = self.handles.get(&handle).ok_or(Error::NotFound)?;
        let Asking {
            triggers, opens, ..
        } = &mut self.asking;
        let state = opens.get_mut(&handle).ok_or(Error::NotFound)?;
        Ok(ask(triggers, state, h.object, &h.by))
    }

    /// Asks `ask` of write-open `handle`'s state and records what it
    /// answers. A save is due only at a release.
    fn ask_open(
        &mut self,
        handle: u64,
        ask: impl FnOnce(&Triggers, &mut TriggerState, u64, &WriterAt) -> Due,
    ) -> Result<Answered> {
        let due = self.due_of(handle, ask)?;
        self.record_due(
            DueOf {
                handle: None,
                tree: None,
            },
            due,
        )
    }

    /// Asks `ask` of every write-open's state that `which` selects, in
    /// handle order, and records each answer.
    fn ask_each(
        &mut self,
        which: impl Fn(TreeId, u64) -> bool,
        ask: impl Fn(&Triggers, &mut TriggerState, u64, &WriterAt) -> Due,
    ) -> Result<Vec<Answered>> {
        let handles: Vec<u64> = self
            .handles
            .iter()
            .filter(|(_, h)| which(h.tree, h.object))
            .map(|(handle, _)| *handle)
            .collect();
        handles
            .into_iter()
            .map(|handle| self.ask_open(handle, &ask))
            .collect()
    }

    /// Before a write or a truncate of write-open `handle` changes the
    /// file's bytes or length.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] for no such open; a due step's failure.
    pub(in crate::tree_actor) fn on_writing(
        &mut self,
        handle: u64,
        what: Written,
    ) -> Result<Answered> {
        self.ask_open(handle, |triggers, state, object, by| {
            triggers.writing(
                state,
                &Write {
                    object,
                    by,
                    what,
                    member: None,
                },
            )
        })
    }

    /// After a truncate of write-open `handle` took effect: the file is now
    /// `to` bytes long.
    ///
    /// # Errors
    ///
    /// As [`TreeActor::on_writing`].
    pub(in crate::tree_actor) fn on_truncated(&mut self, handle: u64, to: u64) -> Result<Answered> {
        self.ask_open(handle, |triggers, state, object, by| {
            triggers.truncated(
                state,
                &Truncated {
                    object,
                    by,
                    to,
                    member: None,
                },
            )
        })
    }

    /// After write-open `handle`'s file was synced (FSYNC, `msync(MS_SYNC)`,
    /// an `O_SYNC` write), before the call returns.
    ///
    /// # Errors
    ///
    /// As [`TreeActor::on_writing`].
    pub(in crate::tree_actor) fn on_synced(&mut self, handle: u64) -> Result<Answered> {
        self.ask_open(handle, |triggers, state, object, by| {
            triggers.synced(
                state,
                &Synced {
                    object,
                    by,
                    member: None,
                },
            )
        })
    }

    /// RELEASE of write-open `handle`: asks `closed`, then records what it
    /// answers. The one close path: [`TreeActor::close`],
    /// `Recording::start_close_with` and recovery's closes call it.
    ///
    /// # Errors
    ///
    /// [`Error::Stopped`], [`Error::NotFound`] (no such open, or one being
    /// closed); a failed close-record append or save, which stays pending.
    pub(in crate::tree_actor) fn release(&mut self, handle: u64) -> Result<Answered> {
        if self.is_stopped() {
            return Err(Error::Stopped);
        }
        let h = self
            .handles
            .get(&handle)
            .filter(|h| !h.closing)
            .ok_or(Error::NotFound)?;
        let (tree, object) = (h.tree, h.object);
        let last = !self
            .handles
            .iter()
            .any(|(other, o)| *other != handle && o.tree == tree && o.object == object);
        let due = self.due_of(handle, |triggers, state, object, by| {
            triggers.closed(
                state,
                &Closed {
                    object,
                    by,
                    last,
                    member: None,
                },
            )
        })?;
        self.record_due(
            DueOf {
                handle: Some(handle),
                tree: None,
            },
            due,
        )
    }

    /// After a name of `object` is gone (an unlink, or a rename over it),
    /// before the call returns: every write-open of the object asked.
    ///
    /// # Errors
    ///
    /// A due step's failure.
    pub(in crate::tree_actor) fn on_unlinked(
        &mut self,
        object: u64,
        by: &WriterAt,
    ) -> Result<Answered> {
        let answers = self.ask_each(
            |_, of| of == object,
            |triggers, state, object, _| {
                triggers.unlinked(
                    state,
                    &Unlinked {
                        object,
                        by,
                        last: false,
                        member: None,
                    },
                )
            },
        )?;
        self.last_answer(answers)
    }

    /// After a rename of `object`'s name took effect, before the call
    /// returns: every write-open of the object asked.
    ///
    /// # Errors
    ///
    /// A due step's failure.
    pub(in crate::tree_actor) fn on_renamed(
        &mut self,
        object: u64,
        by: &WriterAt,
    ) -> Result<Answered> {
        let answers = self.ask_each(
            |_, of| of == object,
            |triggers, state, object, _| {
                triggers.renamed(
                    state,
                    &Renamed {
                        object,
                        by,
                        across: false,
                        member: None,
                    },
                )
            },
        )?;
        self.last_answer(answers)
    }

    /// At a fork of `tree`, before its base is recorded: every state of
    /// `tree`'s files asked (lines: all `Nothing`), then each of its groups
    /// (a point of what changed, none while in use: R16.4).
    ///
    /// # Errors
    ///
    /// A due step's failure.
    pub(in crate::tree_actor) fn on_forking(&mut self, tree: TreeId) -> Result<Vec<Answered>> {
        let mut answers = self.ask_each(
            |of, _| of == tree,
            |triggers, state, _, _| triggers.forking(state),
        )?;
        answers.extend(self.ask_groups(Some(tree), |triggers, state| triggers.forking(state))?);
        Ok(answers)
    }

    /// At the volume's stop, before its last step: every state asked.
    ///
    /// # Errors
    ///
    /// A due step's failure.
    pub(in crate::tree_actor) fn on_stopping(&mut self) -> Result<Vec<Answered>> {
        self.ask_each(
            |_, _| true,
            |triggers, state, _, _| triggers.stopping(state),
        )
    }

    /// At open after a stop that left write-opens in the journal, before
    /// any call is served: every state asked.
    ///
    /// # Errors
    ///
    /// A due step's failure.
    pub(in crate::tree_actor) fn on_recovering(&mut self) -> Result<Vec<Answered>> {
        self.ask_each(
            |_, _| true,
            |triggers, state, _, _| triggers.recovering(state),
        )
    }

    /// The receipt an FSYNC, an `msync(MS_SYNC)` or an `O_SYNC` write of
    /// `open` waits on: asks `synced`, so it covers every record appended so
    /// far. The open's own records are not enough: a chmod, chown or
    /// `futimens` of its file is a step of its own, and `fsync(2)` covers a
    /// file's metadata. Group commit makes the rest the same one fsync.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] for no such open.
    pub fn durable_through(&mut self, open: u64) -> Result<Recorded> {
        match self.on_synced(open)? {
            Answered::Nothing => Ok(self.durability().last()),
            // `record_due` begins a close only for a release, and a point
            // only for a member.
            Answered::Closing(_) | Answered::Point(_) => Err(Error::Invalid),
        }
    }

    /// Of several answers to one event, the one the call acts on: the
    /// last, or `Nothing` when no state was asked.
    fn last_answer(&mut self, answers: Vec<Answered>) -> Result<Answered> {
        match answers.into_iter().last() {
            Some(answer) => Ok(answer),
            None => self.record_due(
                DueOf {
                    handle: None,
                    tree: None,
                },
                Due::Nothing,
            ),
        }
    }

    /// Records what a trigger made due: the one consumer of a [`Due`].
    /// `Nothing` appends nothing; `Save` begins the release's close; `Point`
    /// begins the point ([`TreeActor::point_begin`]).
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for a save due where no release is, and for a
    /// point of no tree; as [`TreeActor::close_begin`] for a save, as
    /// [`TreeActor::point_begin`] for a point.
    fn record_due(&mut self, of: DueOf, due: Due) -> Result<Answered> {
        match due {
            Due::Nothing => Ok(Answered::Nothing),
            Due::Save => match of.handle {
                Some(handle) => self.close_begin(handle).map(Answered::Closing),
                None => Err(Error::Invalid),
            },
            Due::Point(plan) => {
                let tree = of.tree.ok_or(Error::Invalid)?;
                self.point_begin(tree, plan.group, plan.written, plan.reason, plan.by)
                    .map(Answered::Point)
            }
        }
    }

    /// The due point of `group` is recorded, or is what its last one holds.
    pub(in crate::tree_actor) fn point_made(&mut self, tree: TreeId, group: &GroupKey) {
        let Asking {
            triggers, groups, ..
        } = &mut self.asking;
        if let Some(state) = groups.get_mut(&(tree, group.clone())) {
            triggers.point_made(state);
        }
    }

    /// A due point was not recorded: its batches, if it was opened as
    /// `point`, are never read, and the group's next point copies every
    /// member whole.
    pub(in crate::tree_actor) fn point_lost(
        &mut self,
        tree: TreeId,
        group: &GroupKey,
        point: Option<u64>,
    ) {
        let Asking {
            triggers,
            groups,
            lost,
            ..
        } = &mut self.asking;
        if let Some(state) = groups.get_mut(&(tree, group.clone())) {
            triggers.point_lost(state);
        }
        lost.extend(point);
    }

    /// The group `path` is a member of in `tree`: its key, its group, its
    /// role and its members' form ([`TreeActor::file_form`]).
    /// [`Error::Invalid`] for a name of no group.
    pub(in crate::tree_actor) fn member_of(
        &self,
        tree: TreeId,
        path: &str,
    ) -> Result<(GroupKey, Group, Role, Form)> {
        let form = self.file_form(tree, path)?;
        let group = form.group().ok_or(Error::Invalid)?;
        let (main, role) = group.kind.member(path).ok_or(Error::Invalid)?;
        Ok((GroupKey(main.to_owned()), group, role, form))
    }

    /// The form of a file a take brings to `path` in `tree`: a name the
    /// tree holds keeps its form; a new name of a group adopted keeps the
    /// group's (a later change of Rules does not move it); else Rules'.
    /// [`Error::Invalid`] for a name Rules leave untracked.
    pub(in crate::tree_actor) fn file_form(&self, tree: TreeId, path: &str) -> Result<Form> {
        if let Some(form) = self.form_at(tree, path) {
            return Ok(form);
        }
        if let Some(form) = self.adopted_form_of(tree, path)? {
            return Ok(form);
        }
        match self.rules().place(
            path,
            agentfs_rules::NewKind::File,
            agentfs_rules::PathFacts::default(),
        ) {
            agentfs_rules::Placement::Tracked(form) => Ok(form),
            agentfs_rules::Placement::Untracked(_) => Err(Error::Invalid),
        }
    }

    /// The form of the adopted group a new name `path` would join, of each
    /// kind a group may be: none when no such group is adopted.
    fn adopted_form_of(&self, tree: TreeId, path: &str) -> Result<Option<Form>> {
        for kind in [GroupKind::Sqlite, GroupKind::One] {
            let Some((main, _)) = kind.member(path) else {
                continue;
            };
            if let Some(form) = self.adopted_form(tree, &GroupKey(main.to_owned()))?
                && form.group().is_some_and(|g| g.kind == kind)
            {
                return Ok(Some(form));
            }
        }
        Ok(None)
    }

    /// Group `key`'s form while it is adopted: its record's, until a point
    /// of it, then the form of the members the tree's shape holds.
    fn adopted_form(&self, tree: TreeId, key: &GroupKey) -> Result<Option<Form>> {
        if let Some(form) = self.asking.adopted.get(&(tree, key.clone())) {
            return Ok(Some(*form));
        }
        let t = self.tree(tree)?;
        Ok(t.group_members(&key.0)
            .first()
            .and_then(|(_, object)| t.form_of(*object)))
    }

    /// Whether the group of `path` in `tree` is adopted, would be adopted
    /// by a first file at `path`, or cannot be (docs/trees.md, "Members and
    /// points"). A group is taken while a name of it is an area file or a
    /// tracked entry and it is not adopted.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for a name of no group; a failed read of the
    /// tree's untracked area.
    pub(in crate::tree_actor) fn adoption(&self, tree: TreeId, path: &str) -> Result<Adoption> {
        let (key, group, _, form) = self.member_of(tree, path)?;
        if let Some(form) = self.adopted_form(tree, &key)? {
            return Ok(Adoption::Adopted(form));
        }
        if self.tree(tree)?.holds_other_at_group(group.kind, &key.0) {
            return Ok(Adoption::Taken);
        }
        if self.area_name_of(tree, &key, group.kind)?.is_some() {
            return Ok(Adoption::Taken);
        }
        Ok(Adoption::Adopts(form))
    }

    /// A name of group `key` that `tree`'s untracked area holds, if any.
    fn area_name_of(
        &self,
        tree: TreeId,
        key: &GroupKey,
        kind: GroupKind,
    ) -> Result<Option<String>> {
        let Some(area) = self.areas.existing(tree)? else {
            return Ok(None);
        };
        let (dir, _) = key.0.rsplit_once('/').unwrap_or(("", &key.0));
        Ok(area.entries(dir)?.into_iter().find_map(|(name, _)| {
            let path = if dir.is_empty() {
                name
            } else {
                format!("{dir}/{name}")
            };
            kind.role(&key.0, &path).is_some().then_some(path)
        }))
    }

    /// Refuses a take that would place a member of one of `groups` over an
    /// untracked database of `tree`: a group the tree has not adopted, one of
    /// whose names is a file of its untracked area. History holds no byte of
    /// that file, so nothing may be placed over it.
    ///
    /// # Errors
    ///
    /// [`Error::GroupTaken`], naming the file; a failed read of the area.
    pub(in crate::tree_actor) fn refuse_over_untracked(
        &self,
        tree: TreeId,
        groups: &BTreeSet<GroupKey>,
    ) -> Result<()> {
        for key in groups {
            if self.adopted_form(tree, key)?.is_some() {
                continue;
            }
            for kind in [GroupKind::Sqlite, GroupKind::One] {
                if let Some(path) = self.area_name_of(tree, key, kind)? {
                    return Err(Error::GroupTaken { path });
                }
            }
        }
        Ok(())
    }

    /// Group `group` of `tree` adopted whole by `by`, with `form`: appends
    /// its record. The caller makes it durable before the group's first
    /// file is made.
    ///
    /// # Errors
    ///
    /// [`Error::Stopped`]; the append's failure.
    pub(in crate::tree_actor) fn on_group_adopted(
        &mut self,
        tree: TreeId,
        group: &GroupKey,
        form: Form,
        by: &WriterAt,
    ) -> Result<RecordNo> {
        let (recorded, _) = self.append_record(
            Entry::Group {
                tree: tree.to_string(),
                group: group.0.clone(),
                form,
                by: by.clone(),
            },
            &[],
        )?;
        self.asking.adopted.insert((tree, group.clone()), form);
        Ok(recorded.record())
    }

    /// Whether a call at `path` in `tree` is a member's: a name of an
    /// adopted group, present or free, or a free name of a group a file
    /// there would adopt, whose parent is a directory of the tree.
    pub(crate) fn is_member_name(&self, tree: TreeId, path: &str) -> bool {
        let parent = path.rsplit_once('/').map_or("", |(dir, _)| dir);
        let in_tree_dir = parent.is_empty()
            || self
                .tree(tree)
                .is_ok_and(|t| t.kind_at(parent) == Some(agentfs_contracts::meta::Kind::Dir));
        in_tree_dir
            && matches!(
                self.adoption(tree, path),
                Ok(Adoption::Adopted(_) | Adoption::Adopts(_))
            )
    }

    /// Whether `object` of `tree` is a member, recorded at its group's
    /// points.
    pub(crate) fn is_member_object(&self, tree: TreeId, object: u64) -> bool {
        self.tree(tree).is_ok_and(|t| t.is_member(object))
    }

    /// Whether group `key` of `tree` is adopted.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] for no such tree.
    pub(in crate::tree_actor) fn is_adopted(&self, tree: TreeId, key: &GroupKey) -> Result<bool> {
        Ok(self.adopted_form(tree, key)?.is_some())
    }

    /// `path`'s object as a member of `tree`: a call's report since its
    /// group's last point, else the tree's, else a new number
    /// ([`Taken::Member`]). A name gone since the point is new again.
    pub(in crate::tree_actor) fn member_object(&mut self, tree: TreeId, path: &str) -> Result<u64> {
        match self.asking.members.get(&(tree, path.to_owned())) {
            Some(Some(object)) => return Ok(*object),
            Some(None) => {}
            None => {
                if let Some(object) = self.tree(tree)?.names.get(path).copied()
                    && object >= MEMBERS
                {
                    return Ok(object);
                }
            }
        }
        let object = self.mint_member()?;
        self.asking
            .members
            .insert((tree, path.to_owned()), Some(object));
        Ok(object)
    }

    /// A new member number ([`Taken::Member`]): the next record's number
    /// and an index past every one minted at it.
    ///
    /// # Errors
    ///
    /// [`Error::TooLarge`] past the numbers' fields.
    pub(in crate::tree_actor) fn mint_member(&mut self) -> Result<u64> {
        let step = self.next;
        let index = match self.asking.minted {
            (at, index) if at == step => index + 1,
            _ => 0,
        };
        self.asking.minted = (step, index);
        taken_number(Taken::Member, EventNumber::new(step), index)
    }

    /// The groups of `tree` with a member write-open: each holds its
    /// group's lock key (R16.3).
    pub(in crate::tree_actor) fn member_open_groups(
        &self,
        tree: TreeId,
    ) -> std::collections::BTreeSet<GroupKey> {
        self.asking
            .member_opens
            .values()
            .filter(|open| open.tree == tree)
            .map(|open| open.group.clone())
            .collect()
    }

    /// A take wrote group `key` of `tree`, whose members are now `members`
    /// (path, object): the group's trigger starts over, so its next point
    /// copies every member whole.
    pub(in crate::tree_actor) fn group_taken(
        &mut self,
        tree: TreeId,
        key: &GroupKey,
        members: impl IntoIterator<Item = (String, u64)>,
    ) {
        self.asking.groups.remove(&(tree, key.clone()));
        self.asking.pointed(tree, key, members);
    }

    /// A member's write-open by `by`: its handle, for its calls' reports.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for a name of no group.
    pub(in crate::tree_actor) fn member_open(
        &mut self,
        tree: TreeId,
        path: &str,
        by: WriterAt,
    ) -> Result<u64> {
        let (group, kind, ..) = self.member_of(tree, path)?;
        let object = self.member_object(tree, path)?;
        self.asking.next_member_open += 1;
        let handle = self.asking.next_member_open;
        self.asking.member_opens.insert(
            handle,
            MemberOpen {
                tree,
                group,
                kind,
                path: path.to_owned(),
                object,
                by,
            },
        );
        Ok(handle)
    }

    /// Member write-open `handle`.
    pub(in crate::tree_actor) fn member_open_of(&self, handle: u64) -> Result<&MemberOpen> {
        self.asking.member_opens.get(&handle).ok_or(Error::NotFound)
    }

    /// Member write-open `handle`, whose file was never made, let go with
    /// no report: its tree and group.
    pub(in crate::tree_actor) fn member_open_dropped(
        &mut self,
        handle: u64,
    ) -> Option<(TreeId, GroupKey)> {
        let open = self.asking.member_opens.remove(&handle)?;
        Some((open.tree, open.group))
    }

    /// The member write-opens of `tree` by `by`: each handle and group.
    pub(in crate::tree_actor) fn member_opens_by(
        &self,
        tree: TreeId,
        by: &WriterAt,
    ) -> Vec<(u64, GroupKey)> {
        self.asking
            .member_opens
            .iter()
            .filter(|(_, open)| open.tree == tree && open.by == *by)
            .map(|(handle, open)| (*handle, open.group.clone()))
            .collect()
    }

    /// Asks `ask` of the state of group `key` (of `group`) in `tree`, with
    /// member `path`'s facts and `object`, and records what it answers.
    fn ask_group(
        &mut self,
        tree: TreeId,
        (key, group): (&GroupKey, Group),
        (path, object): (&str, u64),
        ask: impl FnOnce(&Triggers, &mut TriggerState, u64, Member<'_>) -> Due,
    ) -> Result<Answered> {
        let role = group.kind.role(&key.0, path).ok_or(Error::Invalid)?;
        let Asking {
            triggers, groups, ..
        } = &mut self.asking;
        let state = groups
            .entry((tree, key.clone()))
            .or_insert_with(|| TriggerState::group(group, key.clone()));
        let member = Member {
            main: &key.0,
            path,
            role,
        };
        let due = ask(triggers, state, object, member);
        self.record_due(
            DueOf {
                handle: None,
                tree: Some(tree),
            },
            due,
        )
    }

    /// Asks `ask` of member write-open `handle`'s group with its object.
    fn ask_open_member(
        &mut self,
        handle: u64,
        ask: impl FnOnce(&Triggers, &mut TriggerState, u64, Member<'_>, &WriterAt) -> Due,
    ) -> Result<Answered> {
        let open = self.member_open_of(handle)?.clone();
        self.ask_group(
            open.tree,
            (&open.group, open.kind),
            (&open.path, open.object),
            |triggers, state, object, member| ask(triggers, state, object, member, &open.by),
        )
    }

    /// Before a write or a truncate of member write-open `handle` changes
    /// the file: may begin a point of what its group held before it.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] for no such open; a due point's begin.
    pub(in crate::tree_actor) fn on_member_writing(
        &mut self,
        handle: u64,
        what: Written,
    ) -> Result<Answered> {
        self.ask_open_member(handle, |triggers, state, object, member, by| {
            triggers.writing(
                state,
                &Write {
                    object,
                    by,
                    what,
                    member: Some(member),
                },
            )
        })
    }

    /// After a truncate of member write-open `handle` took effect.
    ///
    /// # Errors
    ///
    /// As [`TreeActor::on_member_writing`].
    pub(in crate::tree_actor) fn on_member_truncated(
        &mut self,
        handle: u64,
        to: u64,
    ) -> Result<Answered> {
        self.ask_open_member(handle, |triggers, state, object, member, by| {
            triggers.truncated(
                state,
                &Truncated {
                    object,
                    by,
                    to,
                    member: Some(member),
                },
            )
        })
    }

    /// After member write-open `handle`'s file was synced.
    ///
    /// # Errors
    ///
    /// As [`TreeActor::on_member_writing`].
    pub(in crate::tree_actor) fn on_member_synced(&mut self, handle: u64) -> Result<Answered> {
        self.ask_open_member(handle, |triggers, state, object, member, by| {
            triggers.synced(
                state,
                &Synced {
                    object,
                    by,
                    member: Some(member),
                },
            )
        })
    }

    /// RELEASE of member write-open `handle`: the open ends, then `closed`
    /// is asked of the object it opened, `last` when no write-open of any
    /// member of its group is left. Its group, for the caller's count.
    ///
    /// # Errors
    ///
    /// As [`TreeActor::on_member_writing`].
    pub(in crate::tree_actor) fn on_member_closed(
        &mut self,
        handle: u64,
    ) -> Result<(GroupKey, Answered)> {
        let open = self
            .asking
            .member_opens
            .remove(&handle)
            .ok_or(Error::NotFound)?;
        let last = !self
            .asking
            .member_opens
            .values()
            .any(|o| o.tree == open.tree && o.group == open.group);
        let answered = self.ask_group(
            open.tree,
            (&open.group, open.kind),
            (&open.path, open.object),
            |triggers, state, object, member| {
                triggers.closed(
                    state,
                    &Closed {
                        object,
                        by: &open.by,
                        last,
                        member: Some(member),
                    },
                )
            },
        )?;
        Ok((open.group, answered))
    }

    /// After member `path` of `tree` was unlinked by `by`.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for a name of no group; a due point's begin.
    pub(in crate::tree_actor) fn on_member_unlinked(
        &mut self,
        tree: TreeId,
        path: &str,
        by: &WriterAt,
    ) -> Result<Answered> {
        let (key, group, ..) = self.member_of(tree, path)?;
        let object = self.member_object(tree, path)?;
        self.asking.members.insert((tree, path.to_owned()), None);
        let last = !self.member_group_open(tree, &key);
        self.ask_group(
            tree,
            (&key, group),
            (path, object),
            |triggers, state, object, member| {
                triggers.unlinked(
                    state,
                    &Unlinked {
                        object,
                        by,
                        last,
                        member: Some(member),
                    },
                )
            },
        )
    }

    /// Whether a write-open of a member of group `key` of `tree` is left.
    pub(in crate::tree_actor) fn member_group_open(&self, tree: TreeId, key: &GroupKey) -> bool {
        self.asking
            .member_opens
            .values()
            .any(|o| o.tree == tree && o.group == *key)
    }

    /// Before an unlink or a rename by `by` changes the group of member
    /// name `path` of `tree`, the call's file being member `of`: asked as a
    /// write of `0..0`, so another writer's change makes its point first,
    /// holding the group as it was.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for a name of no group; a due point's begin.
    pub(in crate::tree_actor) fn on_member_changing(
        &mut self,
        tree: TreeId,
        (path, of): (&str, &str),
        by: &WriterAt,
    ) -> Result<Answered> {
        let (key, group, ..) = self.member_of(tree, path)?;
        let object = self.member_object(tree, of)?;
        self.ask_group(
            tree,
            (&key, group),
            (path, object),
            |triggers, state, object, member| {
                triggers.writing(
                    state,
                    &Write {
                        object,
                        by,
                        what: Written::Range(0..0),
                        member: Some(member),
                    },
                )
            },
        )
    }

    /// After a write's bytes through member write-open `handle` took
    /// effect, `zeroes_first` when it began at 0 with a zero byte.
    ///
    /// # Errors
    ///
    /// As [`TreeActor::on_member_writing`].
    pub(in crate::tree_actor) fn on_member_wrote(
        &mut self,
        handle: u64,
        zeroes_first: bool,
    ) -> Result<Answered> {
        self.ask_open_member(handle, |triggers, state, object, member, by| {
            triggers.wrote(
                state,
                &Wrote {
                    object,
                    by,
                    zeroes_first,
                    member: Some(member),
                },
            )
        })
    }

    /// After member write-open `handle` was made: `first` when no other
    /// write-open of its group was left, `journal_hot` what the caller read
    /// of the group's `-journal` then.
    ///
    /// # Errors
    ///
    /// As [`TreeActor::on_member_writing`].
    pub(in crate::tree_actor) fn on_member_opened(
        &mut self,
        handle: u64,
        (first, journal_hot): (bool, bool),
    ) -> Result<Answered> {
        self.ask_open_member(handle, |triggers, state, object, member, by| {
            triggers.opened(
                state,
                &Opened {
                    object,
                    by,
                    first,
                    journal_hot,
                    member: Some(member),
                },
            )
        })
    }

    /// After member `from` of `tree` was renamed to `to`, a member name of
    /// the same group or of another adopted one, by `by`: its object moves
    /// with it, its write-opens with it. `renamed` is asked of the group it
    /// left, then of the group it joined, if another: each answer with its
    /// group, for the caller to copy. The write-opens that moved to another
    /// group, by handle, for the caller's count.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for a name of no group; a due point's begin.
    pub(in crate::tree_actor) fn on_member_renamed(
        &mut self,
        tree: TreeId,
        (from, to): (&str, &str),
        by: &WriterAt,
    ) -> Result<Renames> {
        let (from_key, from_group, ..) = self.member_of(tree, from)?;
        let (to_key, to_group, ..) = self.member_of(tree, to)?;
        let object = self.member_object(tree, from)?;
        self.asking.members.insert((tree, from.to_owned()), None);
        self.asking
            .members
            .insert((tree, to.to_owned()), Some(object));
        let mut moved = Vec::new();
        for (handle, open) in &mut self.asking.member_opens {
            if open.tree == tree && open.object == object {
                to.clone_into(&mut open.path);
                if open.group != to_key {
                    moved.push((*handle, open.group.clone(), to_key.clone()));
                    open.group = to_key.clone();
                    open.kind = to_group;
                }
            }
        }
        let across = from_key != to_key;
        let renamed = renamed_by(by, across);
        let mut answers = Vec::new();
        if across {
            let answer = self.ask_group(tree, (&from_key, from_group), (from, object), &renamed)?;
            answers.push(answer);
        }
        answers.push(self.ask_group(tree, (&to_key, to_group), (to, object), &renamed)?);
        Ok(Renames { answers, moved })
    }

    /// Every group's state of `tree` (`None`: every tree) asked `ask`, in
    /// key order: a fork's, a stop's, a recovery's. Each answer with its
    /// group, for the caller to copy.
    pub(in crate::tree_actor) fn ask_groups(
        &mut self,
        tree: Option<TreeId>,
        ask: impl Fn(&Triggers, &mut TriggerState) -> Due,
    ) -> Result<Vec<Answered>> {
        let keys: Vec<(TreeId, GroupKey)> = self
            .asking
            .groups
            .keys()
            .filter(|(of, _)| tree.is_none_or(|t| t == *of))
            .cloned()
            .collect();
        let mut answers = Vec::new();
        for key in keys {
            let Asking {
                triggers, groups, ..
            } = &mut self.asking;
            let Some(state) = groups.get_mut(&key) else {
                continue;
            };
            let due = ask(triggers, state);
            answers.push(self.record_due(
                DueOf {
                    handle: None,
                    tree: Some(key.0),
                },
                due,
            )?);
        }
        Ok(answers)
    }

    /// At open after a stop that was not clean: group `key` of `tree` is
    /// asked `recovering`, which makes a point that copies it whole.
    ///
    /// # Errors
    ///
    /// The point's begin.
    pub(in crate::tree_actor) fn on_group_recovering(
        &mut self,
        tree: TreeId,
        key: GroupKey,
        group: Group,
    ) -> Result<Answered> {
        let Asking {
            triggers, groups, ..
        } = &mut self.asking;
        let state = groups
            .entry((tree, key.clone()))
            .or_insert_with(|| TriggerState::group(group, key));
        let due = triggers.recovering(state);
        self.record_due(
            DueOf {
                handle: None,
                tree: Some(tree),
            },
            due,
        )
    }

    /// At the volume's stop, before its last step: each group asked.
    pub(in crate::tree_actor) fn on_groups_stopping(&mut self) -> Result<Vec<Answered>> {
        self.ask_groups(None, |triggers, state| triggers.stopping(state))
    }

    /// A close's first half, under the lock, O(1) plus the file's page
    /// writes: `record_due`'s save arm, so only a trigger's `Save` begins
    /// one. First its close record ([`TreeActor::record_close_begun`]):
    /// a failed append is a failed close, pending and counted, its record
    /// appended first by the next close record appended, so it keeps its
    /// client's order. Saved here: an anonymous or orphaned file's, any close in a
    /// tree with failed closes pending (after them, in order), an open with
    /// no call and no page write (unchanged), and an open whose saved map
    /// has not moved, whose file has no page writes and whose length changed,
    /// with few pieces: its view is the save. Else the snapshots for
    /// `CloseWork::decide`, the handle marked closing. First of all, a
    /// close of a file with an earlier-begun save in flight is marked
    /// closing with no snapshot ([`CloseStart::Queued`]): it is never saved
    /// ahead of that save.
    ///
    /// # Errors
    ///
    /// [`Error::Stopped`], [`Error::NotFound`] (no such open, or one being
    /// closed); a failed close-record append or save, which stays pending.
    fn close_begin(&mut self, handle: u64) -> Result<CloseStart> {
        let _kind = section(Hold::Close);
        if self.is_stopped() {
            return Err(Error::Stopped);
        }
        let h = self.handles.get(&handle).ok_or(Error::NotFound)?;
        if h.closing {
            return Err(Error::NotFound);
        }
        let (tree, object) = (h.tree, h.object);
        if let Err(e) = self.record_close_begun(handle) {
            return Err(self.close_failed(handle, e));
        }
        let queued = self.save_in_flight(tree, object, None);
        if let Some(h) = self.handles.get_mut(&handle) {
            h.pending_since.get_or_insert_with(std::time::Instant::now);
            if queued {
                h.closing = true;
                return Ok(CloseStart::Queued);
            }
        }
        self.close_start(handle)
    }
}
