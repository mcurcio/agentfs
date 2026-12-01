//! The one asker of the triggers and the one consumer of what they answer:
//! every call the views make of a tracked file asks `Triggers` here, at the
//! moment its event states, and hands the `Due` straight to `record_due`,
//! which records it (docs/library/forms.md). No other engine source names
//! `Triggers`, `TriggerState` or `Due` (a check in `agentfs-repo`), so no
//! call can skip the ask or act on a due step itself.

use std::collections::BTreeMap;

use agentfs_contracts::TreeId;
use agentfs_contracts::forms::Form;
use agentfs_contracts::pod::WriterAt;
use agentfs_forms::when::{
    Closed, Due, Renamed, Synced, TriggerState, Triggers, Truncated, Unlinked, Write, Written,
};

use super::recording::CloseStart;
use super::stages::{Hold, section};
use super::{Error, Recorded, Result, TreeActor};

/// What [`TreeActor::record_due`] did.
#[expect(
    clippy::large_enum_variant,
    reason = "every answer is matched at once by its caller; boxing a close would allocate at every release"
)]
pub(in crate::tree_actor) enum Answered {
    /// Nothing new was due. A call that waits for the disk takes the
    /// receipt of what is appended ([`TreeActor::durable_through`]); no
    /// other call mints one, so a write's ask costs no lock.
    Nothing,
    /// `Due::Save`: the close begun, as RELEASE has always begun it; its
    /// `CloseBegun` record is its receipt.
    Closing(CloseStart),
}

/// The actor's triggers and their states: one [`TriggerState`] per
/// write-open, made at its first ask from its object's form (a form never
/// changes while the open lives) and let go when the open ends.
#[derive(Debug, Default)]
pub(in crate::tree_actor) struct Asking {
    triggers: Triggers,
    opens: BTreeMap<u64, TriggerState>,
}

impl Asking {
    /// Write-open `handle` has ended: its state goes with it.
    pub(in crate::tree_actor) fn ended(&mut self, handle: u64) {
        self.opens.remove(&handle);
    }
}

/// Whose due step it is: the write-open a save closes (a release's only).
/// A point names its writer in its own plan.
struct DueOf {
    handle: Option<u64>,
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
        let Asking { triggers, opens } = &mut self.asking;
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
        self.record_due(DueOf { handle: None }, due)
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
            // `record_due` begins a close only for a release.
            Answered::Closing(_) => Err(Error::Invalid),
        }
    }

    /// Of several answers to one event, the one the call acts on: the
    /// last, or `Nothing` when no state was asked.
    fn last_answer(&mut self, answers: Vec<Answered>) -> Result<Answered> {
        match answers.into_iter().last() {
            Some(answer) => Ok(answer),
            None => self.record_due(DueOf { handle: None }, Due::Nothing),
        }
    }

    /// Records what a trigger made due: the one consumer of a [`Due`].
    /// `Nothing` appends nothing; `Save` begins the release's close.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for a save due where no release is, and for a
    /// point (not built: no state asked here makes one); as
    /// [`TreeActor::close_begin`] for a save.
    fn record_due(&mut self, of: DueOf, due: Due) -> Result<Answered> {
        match due {
            Due::Nothing => Ok(Answered::Nothing),
            Due::Save => match of.handle {
                Some(handle) => self.close_begin(handle).map(Answered::Closing),
                None => Err(Error::Invalid),
            },
            Due::Point(_) => Err(Error::Invalid),
        }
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
