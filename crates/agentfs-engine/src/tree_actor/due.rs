//! The one asker of the triggers and the one consumer of what they answer:
//! every call the views make of a tracked file asks `Triggers` here, at the
//! moment its event states, and hands the `Due` straight to `record_due`,
//! which records it (docs/library/forms.md). No other engine source names
//! `Triggers`, `TriggerState` or `Due` (a check in `agentfs-repo`), so no
//! call can skip the ask or act on a due step itself.

use std::collections::BTreeMap;

use agentfs_contracts::TreeId;
use agentfs_contracts::forms::{Form, Group, Role};
use agentfs_contracts::pod::WriterAt;
use agentfs_forms::when::{
    Closed, Due, GroupKey, Member, Renamed, Synced, TriggerState, Triggers, Truncated, Unlinked,
    Write, Written,
};

use super::points::PointStart;
use super::recording::CloseStart;
use super::stages::{Hold, section};
use super::tree::{MEMBERS, Taken, taken_number};
use super::{Error, Recorded, Result, TreeActor};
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
    /// `Due::Point`: a point begun under the lock, its first record
    /// appended; its copy runs off the lock with the group's gate held
    /// (`Recording::copy_point`), then its step.
    Point(PointStart),
}

/// The actor's triggers and their states: one [`TriggerState`] per
/// write-open, made at its first ask from its object's form (a form never
/// changes while the open lives) and let go when the open ends.
///
/// A group's members share one state, made at its first ask and kept while
/// the volume is open; the members its calls reported are kept by path with
/// their objects, as are their write-opens (docs/trees.md, "Members and
/// points").
#[derive(Debug, Default)]
pub(in crate::tree_actor) struct Asking {
    triggers: Triggers,
    opens: BTreeMap<u64, TriggerState>,
    groups: BTreeMap<(TreeId, GroupKey), TriggerState>,
    /// Each member a call reported, by tree and path: its object.
    members: BTreeMap<(TreeId, String), u64>,
    /// Each member write-open: its tree, group, path and writer.
    member_opens: BTreeMap<u64, MemberOpen>,
    next_member_open: u64,
    /// The last member number minted, as (step, index) ([`taken_number`]).
    minted: (u64, u64),
    /// Points whose copy failed, or that a kill cut short: the next point
    /// recorded names them, and no step reads their batches.
    lost: Vec<u64>,
}

/// A member's write-open.
#[derive(Clone, Debug)]
pub(in crate::tree_actor) struct MemberOpen {
    pub(in crate::tree_actor) tree: TreeId,
    pub(in crate::tree_actor) group: GroupKey,
    pub(in crate::tree_actor) path: String,
    pub(in crate::tree_actor) by: WriterAt,
}

impl Asking {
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
            .map(|((_, path), object)| (path.clone(), *object))
            .collect()
    }

    /// After a point of `group`: its members are `members` (path, object).
    pub(in crate::tree_actor) fn pointed(
        &mut self,
        tree: TreeId,
        group: &GroupKey,
        members: impl IntoIterator<Item = (String, u64)>,
    ) {
        for path in self.reported(tree, group).into_keys() {
            self.members.remove(&(tree, path));
        }
        for (path, object) in members {
            self.members.insert((tree, path), object);
        }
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
                        member: None,
                    },
                )
            },
        )?;
        self.last_answer(answers)
    }

    /// At a fork of `tree`, before its base is recorded: every state of
    /// `tree`'s files asked (lines: all `Nothing`).
    ///
    /// # Errors
    ///
    /// A due step's failure.
    pub(in crate::tree_actor) fn on_forking(&mut self, tree: TreeId) -> Result<Vec<Answered>> {
        self.ask_each(
            |of, _| of == tree,
            |triggers, state, _, _| triggers.forking(state),
        )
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

    /// A due point was not recorded: its batches are never read, and the
    /// group's next point copies every member whole.
    pub(in crate::tree_actor) fn point_lost(&mut self, tree: TreeId, group: &GroupKey, point: u64) {
        let Asking {
            triggers,
            groups,
            lost,
            ..
        } = &mut self.asking;
        if let Some(state) = groups.get_mut(&(tree, group.clone())) {
            triggers.point_lost(state);
        }
        lost.push(point);
    }

    /// The group `path` is a member of in `tree`: its key, its group, its
    /// role and its members' form. A name the tree holds keeps its form; a
    /// new one takes Rules'. [`Error::Invalid`] for a name of no group.
    pub(in crate::tree_actor) fn member_of(
        &self,
        tree: TreeId,
        path: &str,
    ) -> Result<(GroupKey, Group, Role, Form)> {
        let form = match self.form_at(tree, path) {
            Some(form) => form,
            None => match self.rules().place(
                path,
                agentfs_rules::NewKind::File,
                agentfs_rules::PathFacts::default(),
            ) {
                agentfs_rules::Placement::Tracked(form) => form,
                agentfs_rules::Placement::Untracked(_) => return Err(Error::Invalid),
            },
        };
        let group = form.group().ok_or(Error::Invalid)?;
        let (main, role) = group.kind.member(path).ok_or(Error::Invalid)?;
        Ok((GroupKey(main.to_owned()), group, role, form))
    }

    /// `path`'s object as a member of `tree`: the tree's, a call's earlier
    /// report's, else a new number ([`Taken::Member`]).
    pub(in crate::tree_actor) fn member_object(&mut self, tree: TreeId, path: &str) -> Result<u64> {
        if let Some(object) = self.tree(tree)?.names.get(path).copied()
            && object >= MEMBERS
        {
            return Ok(object);
        }
        if let Some(object) = self.asking.members.get(&(tree, path.to_owned())) {
            return Ok(*object);
        }
        let step = self.next;
        let index = match self.asking.minted {
            (at, index) if at == step => index + 1,
            _ => 0,
        };
        self.asking.minted = (step, index);
        let object = taken_number(Taken::Member, EventNumber::new(step), index)?;
        self.asking.members.insert((tree, path.to_owned()), object);
        Ok(object)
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
        let (group, ..) = self.member_of(tree, path)?;
        self.member_object(tree, path)?;
        self.asking.next_member_open += 1;
        let handle = self.asking.next_member_open;
        self.asking.member_opens.insert(
            handle,
            MemberOpen {
                tree,
                group,
                path: path.to_owned(),
                by,
            },
        );
        Ok(handle)
    }

    /// Member write-open `handle`.
    pub(in crate::tree_actor) fn member_open_of(&self, handle: u64) -> Result<&MemberOpen> {
        self.asking.member_opens.get(&handle).ok_or(Error::NotFound)
    }

    /// Asks `ask` of the state of `path`'s group in `tree`, with the
    /// member's facts and object, and records what it answers.
    fn ask_member(
        &mut self,
        tree: TreeId,
        path: &str,
        ask: impl FnOnce(&Triggers, &mut TriggerState, u64, Member<'_>) -> Due,
    ) -> Result<Answered> {
        let (key, group, role, _) = self.member_of(tree, path)?;
        let object = self.member_object(tree, path)?;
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
        let open = self.member_open_of(handle)?.clone();
        self.ask_member(open.tree, &open.path, |triggers, state, object, member| {
            triggers.writing(
                state,
                &Write {
                    object,
                    by: &open.by,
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
        let open = self.member_open_of(handle)?.clone();
        self.ask_member(open.tree, &open.path, |triggers, state, object, member| {
            triggers.truncated(
                state,
                &Truncated {
                    object,
                    by: &open.by,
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
        let open = self.member_open_of(handle)?.clone();
        self.ask_member(open.tree, &open.path, |triggers, state, object, member| {
            triggers.synced(
                state,
                &Synced {
                    object,
                    by: &open.by,
                    member: Some(member),
                },
            )
        })
    }

    /// RELEASE of member write-open `handle`: the open ends, then `closed`
    /// is asked, `last` when no write-open of any member of its group is
    /// left.
    ///
    /// # Errors
    ///
    /// As [`TreeActor::on_member_writing`].
    pub(in crate::tree_actor) fn on_member_closed(&mut self, handle: u64) -> Result<Answered> {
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
        self.ask_member(open.tree, &open.path, |triggers, state, object, member| {
            triggers.closed(
                state,
                &Closed {
                    object,
                    by: &open.by,
                    last,
                    member: Some(member),
                },
            )
        })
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
        let answered = self.ask_member(tree, path, |triggers, state, object, member| {
            triggers.unlinked(
                state,
                &Unlinked {
                    object,
                    by,
                    member: Some(member),
                },
            )
        });
        self.asking.members.remove(&(tree, path.to_owned()));
        answered
    }

    /// After member `from` of `tree` was renamed to `to`, a name of the
    /// same group, by `by`: its object moves with it.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for a name of no group, or names of two groups;
    /// a due point's begin.
    pub(in crate::tree_actor) fn on_member_renamed(
        &mut self,
        tree: TreeId,
        (from, to): (&str, &str),
        by: &WriterAt,
    ) -> Result<Answered> {
        let (group, ..) = self.member_of(tree, from)?;
        if self.member_of(tree, to)?.0 != group {
            return Err(Error::Invalid);
        }
        let object = self.member_object(tree, from)?;
        self.asking.members.remove(&(tree, from.to_owned()));
        self.asking.members.insert((tree, to.to_owned()), object);
        for open in self.asking.member_opens.values_mut() {
            if open.tree == tree && open.path == from {
                to.clone_into(&mut open.path);
            }
        }
        self.ask_member(tree, to, |triggers, state, object, member| {
            triggers.renamed(
                state,
                &Renamed {
                    object,
                    by,
                    member: Some(member),
                },
            )
        })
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

    /// At open after a stop that was not clean: each group the tree holds
    /// is asked `recovering`, which makes a point that copies it whole.
    pub(in crate::tree_actor) fn on_groups_recovering(
        &mut self,
        groups: Vec<(TreeId, GroupKey, Group)>,
    ) -> Result<Vec<Answered>> {
        for (tree, key, group) in groups {
            self.asking
                .groups
                .entry((tree, key.clone()))
                .or_insert_with(|| TriggerState::group(group, key));
        }
        self.ask_groups(None, |triggers, state| triggers.recovering(state))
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
