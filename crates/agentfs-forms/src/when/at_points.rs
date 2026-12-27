//! A group's trigger: a point at each row of the trigger table
//! (docs/library/forms.md, "When a point is made"), one state per group
//! shared by every member's calls. In rollback-journal mode a transaction
//! makes one point, when its `-journal` leaves use: no point of any kind
//! while it is in use, but before another writer's change and at a rename
//! across two groups (the owner, 2026-12-01: "A makes sense"; "in use" as
//! SQLite judges it, MODEL.md rule 16).
//!
//! In use, as the calls show it: at the group's first write-open (none
//! other left) the journal is in use when it is not empty and its first
//! byte is not zero, which the caller reads ([`Opened::journal_hot`]); then
//! it enters use at a write to it, and leaves use at its unlink, its cut to
//! nothing, or a write that leaves its first byte zero (`delete`,
//! `truncate`, `persist` and EXCLUSIVE locking). With no write-open of the
//! group left it is not in use.

use alloc::collections::BTreeMap;

use agentfs_contracts::forms::{Group, Role};
use agentfs_contracts::pod::WriterAt;

use super::{
    Closed, Due, GroupKey, Member, Opened, PointPlan, PointReason, Renamed, Synced, Trigger,
    Truncated, Unlinked, Write, Written, Wrote,
};
use crate::Ranges;
use crate::sealed::Sealed;

/// Bytes written to a group's members since its last point that make the
/// next write's point due: a placeholder constant of the design, catching
/// commits that never sync (`synchronous=OFF`, WAL at `NORMAL`).
pub const POINT_AFTER: u64 = 64 << 20;

/// [`agentfs_contracts::forms::When::Points`]'s trigger, with its byte
/// trigger: [`POINT_AFTER`] by default, another only as a test's parameter
/// ([`AtPoints::with_point_after`]), so a model's replay can reach it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AtPoints {
    point_after: u64,
}

impl Default for AtPoints {
    fn default() -> Self {
        Self::with_point_after(POINT_AFTER)
    }
}

impl AtPoints {
    /// The trigger whose byte trigger is `bytes` written since the last
    /// point.
    pub const fn with_point_after(bytes: u64) -> Self {
        Self { point_after: bytes }
    }
}

impl Sealed for AtPoints {}

/// One group's state, in memory only: what its members' calls changed since
/// its last point. After a restart [`Trigger::recovering`] gives the point
/// that copies every member.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GroupState {
    /// The group and its key. [`Default`] gives a group of one with no key,
    /// for the trait's bound only: [`super::TriggerState::group`] makes each.
    group: Option<Group>,
    key: GroupKey,
    /// A member changed since the last point.
    dirty: bool,
    /// Each member's written ranges since the last point, by object; `None`
    /// copies every member whole at the next point.
    written: Option<BTreeMap<u64, Ranges>>,
    /// Bytes written since the last point.
    bytes: u64,
    /// The writer of every call since the last point, or the last point's.
    writer: Option<WriterAt>,
    /// The `-journal` is in use: a rollback transaction is in flight.
    in_use: bool,
    /// A point handed over and not yet said made ([`GroupState::made`]).
    owed: bool,
}

impl GroupState {
    /// A fresh state: the first point copies every member whole.
    pub(super) fn new(group: Group, key: GroupKey) -> Self {
        Self {
            group: Some(group),
            key,
            ..Self::default()
        }
    }

    /// The group this state is for.
    pub(super) fn group(&self) -> Group {
        self.group.unwrap_or(Group {
            kind: agentfs_contracts::forms::GroupKind::One,
        })
    }

    /// A due point was not recorded: the next copies every member whole.
    pub(super) fn lost(&mut self) {
        self.written = None;
        self.dirty = true;
        self.owed = false;
    }

    /// The point handed over is made.
    pub(super) fn made(&mut self) {
        self.owed = false;
    }

    /// The state for the next ask: a point still owed was not made.
    pub(super) fn asked(&mut self) -> &mut Self {
        if self.owed {
            self.lost();
        }
        self
    }

    /// The point due now, for `reason`: what changed since the last is
    /// handed over and the state starts again from it.
    fn point(&mut self, reason: PointReason) -> Due {
        let written = self
            .written
            .replace(BTreeMap::new())
            .map(|w| w.into_iter().collect());
        self.dirty = false;
        self.bytes = 0;
        self.owed = true;
        Due::Point(PointPlan {
            group: self.key.clone(),
            written,
            reason,
            by: self.writer.clone(),
        })
    }

    /// The point due now if a member changed since the last.
    fn point_if_dirty(&mut self, reason: PointReason) -> Due {
        if self.dirty {
            self.point(reason)
        } else {
            Due::Nothing
        }
    }

    /// The point due now if a member changed since the last and the
    /// `-journal` is not in use.
    fn point_unless_in_use(&mut self, reason: PointReason) -> Due {
        if self.in_use {
            Due::Nothing
        } else {
            self.point_if_dirty(reason)
        }
    }

    /// The `-journal` leaves use, if it is in use: the commit, a point.
    fn leaves_use(&mut self) -> Due {
        if self.in_use {
            self.in_use = false;
            self.point(PointReason::JournalGone)
        } else {
            Due::Nothing
        }
    }

    /// A call of `by` changed `object`: written ranges, if any.
    fn changed(&mut self, object: u64, by: &WriterAt, range: Option<core::ops::Range<u64>>) {
        self.dirty = true;
        if self.writer.as_ref() != Some(by) {
            self.writer = Some(by.clone());
        }
        if let Some(written) = &mut self.written {
            let ranges = written.entry(object).or_default();
            if let Some(range) = range {
                ranges.insert(range);
            }
        }
    }
}

fn role(member: Option<&Member<'_>>) -> Option<Role> {
    member.map(|m| m.role)
}

impl Trigger for AtPoints {
    type State = GroupState;

    /// Another writer than the writer of the group's change since its last
    /// point: a point of that change first, even while the `-journal` is in
    /// use (a point names one writer). Else, with the `-journal` not in use,
    /// more than the byte trigger's bytes ([`POINT_AFTER`]) written since
    /// the last point: a point of them first. Then the write is the state's.
    fn writing(&self, s: &mut GroupState, w: &Write<'_>) -> Due {
        let len = match &w.what {
            Written::Range(r) => r.end.saturating_sub(r.start),
            Written::Truncate { .. } => 0,
        };
        let due = if s.dirty && s.writer.as_ref().is_some_and(|last| last != w.by) {
            s.point(PointReason::OtherWriter)
        } else if !s.in_use && s.dirty && s.bytes.saturating_add(len) > self.point_after {
            s.point(PointReason::Bytes)
        } else {
            Due::Nothing
        };
        // A cut then a growth back leaves zeros where no call wrote, so
        // everything past the cut may read otherwise.
        let range = match &w.what {
            Written::Range(r) => r.clone(),
            Written::Truncate { to } => *to..u64::MAX,
        };
        s.bytes = s.bytes.saturating_add(len);
        s.changed(w.object, w.by, Some(range));
        due
    }

    /// A write to the `-journal`: it enters use when not in use; in use, a
    /// write that leaves its first byte zero is the commit, a point after
    /// it.
    fn wrote(&self, s: &mut GroupState, w: &Wrote<'_>) -> Due {
        if role(w.member.as_ref()) != Some(Role::Journal) {
            return Due::Nothing;
        }
        if !s.in_use {
            s.in_use = true;
            Due::Nothing
        } else if w.zeroes_first {
            s.leaves_use()
        } else {
            Due::Nothing
        }
    }

    /// The group's first write-open: the `-journal` is in use when the
    /// caller found it hot.
    fn opened(&self, s: &mut GroupState, o: &Opened<'_>) -> Due {
        if o.first {
            s.in_use = o.journal_hot;
        }
        Due::Nothing
    }

    /// The `-journal` cut to nothing while in use: the commit, a point.
    fn truncated(&self, s: &mut GroupState, t: &Truncated<'_>) -> Due {
        s.changed(t.object, t.by, None);
        if role(t.member.as_ref()) == Some(Role::Journal) && t.to == 0 {
            s.leaves_use()
        } else {
            Due::Nothing
        }
    }

    /// A point of what changed, unless the `-journal` is in use: inside a
    /// rollback transaction its leaving use is the commit.
    fn synced(&self, s: &mut GroupState, _: &Synced<'_>) -> Due {
        s.point_unless_in_use(PointReason::Synced)
    }

    /// The group's last write-open: a point of what changed; the
    /// `-journal` is no longer in use.
    fn closed(&self, s: &mut GroupState, c: &Closed<'_>) -> Due {
        if c.last {
            s.in_use = false;
            s.point_if_dirty(PointReason::LastClose)
        } else {
            Due::Nothing
        }
    }

    /// The `-journal`'s unlink while in use: the commit, a point. Any
    /// other member's name gone is a change the next point holds, or the
    /// last close's when no write-open of the group is left.
    fn unlinked(&self, s: &mut GroupState, u: &Unlinked<'_>) -> Due {
        s.changed(u.object, u.by, None);
        if role(u.member.as_ref()) == Some(Role::Journal) && s.in_use {
            return s.leaves_use();
        }
        if u.last {
            s.in_use = false;
            return s.point_if_dirty(PointReason::LastClose);
        }
        Due::Nothing
    }

    /// A rename into or out of the group's names: a point of the new
    /// membership, after it; across two groups always (the change lands
    /// or loses whole, rule 3e), within one none while the `-journal` is
    /// in use.
    fn renamed(&self, s: &mut GroupState, r: &Renamed<'_>) -> Due {
        s.changed(r.object, r.by, None);
        if r.across {
            s.point(PointReason::Renamed)
        } else {
            s.point_unless_in_use(PointReason::Renamed)
        }
    }

    /// The fork's base: a point of what changed, none while the
    /// `-journal` is in use (the fork starts from the last point, what
    /// SQLite recovers to there).
    fn forking(&self, s: &mut GroupState) -> Due {
        s.point_unless_in_use(PointReason::Fork)
    }

    /// The stop's last step: a point of what changed.
    fn stopping(&self, s: &mut GroupState) -> Due {
        s.point_if_dirty(PointReason::Stop)
    }

    /// After a stop that was not clean nothing is known of what changed:
    /// a point of every member whole.
    fn recovering(&self, s: &mut GroupState) -> Due {
        s.written = None;
        s.in_use = false;
        s.point(PointReason::Recovery)
    }
}

#[cfg(test)]
#[expect(
    clippy::single_range_in_vec_init,
    reason = "a list of written ranges that holds one range"
)]
mod tests {
    use agentfs_contracts::forms::GroupKind;
    use agentfs_contracts::name::WriterLabel;
    use agentfs_contracts::pod::PodContext;

    use super::*;
    use crate::when::{TriggerState, Triggers};

    const DB: u64 = 1;
    const JOURNAL: u64 = 2;
    const WAL: u64 = 3;
    const SUPER: u64 = 4;

    fn writer(name: &str) -> WriterAt {
        WriterAt {
            writer: WriterLabel::parse(name).unwrap(),
            at: PodContext::default(),
        }
    }

    fn member(object: u64) -> Member<'static> {
        let (path, role) = match object {
            DB => ("s.db", Role::Main),
            JOURNAL => ("s.db-journal", Role::Journal),
            SUPER => ("s.db-mj01AB23CD", Role::SuperJournal),
            _ => ("s.db-wal", Role::Wal),
        };
        Member {
            main: "s.db",
            path,
            role,
        }
    }

    /// One group's calls, asked through the dispatch the actor uses.
    struct Calls {
        triggers: Triggers,
        state: TriggerState,
        by: WriterAt,
        /// Whether each point due is made.
        makes: bool,
    }

    impl Calls {
        fn new() -> Self {
            Self {
                triggers: Triggers::new(),
                state: TriggerState::group(
                    Group {
                        kind: GroupKind::Sqlite,
                    },
                    GroupKey("s.db".into()),
                ),
                by: writer("a"),
                makes: true,
            }
        }

        /// `due`, its point said made, as the engine does before the
        /// group's next call.
        fn made(&mut self, due: Due) -> Due {
            if self.makes && matches!(due, Due::Point(_)) {
                self.triggers.point_made(&mut self.state);
            }
            due
        }

        /// A write whose first byte is not zero: `writing`'s answer, before
        /// it; `wrote`, after it, answers nothing.
        fn write(&mut self, object: u64, range: core::ops::Range<u64>) -> Due {
            let (before, after) = self.write_first(object, range, false);
            assert_eq!(after, Due::Nothing, "a write that zeroes no first byte");
            before
        }

        /// A write, `zeroes_first` when it begins at 0 with a zero byte:
        /// `writing`'s answer and `wrote`'s.
        fn write_first(
            &mut self,
            object: u64,
            range: core::ops::Range<u64>,
            zeroes_first: bool,
        ) -> (Due, Due) {
            let before = self.triggers.writing(
                &mut self.state,
                &Write {
                    object,
                    by: &self.by,
                    what: Written::Range(range),
                    member: Some(member(object)),
                },
            );
            let before = self.made(before);
            let after = self.triggers.wrote(
                &mut self.state,
                &Wrote {
                    object,
                    by: &self.by,
                    zeroes_first,
                    member: Some(member(object)),
                },
            );
            let after = self.made(after);
            (before, after)
        }

        /// The group's first write-open, its journal found hot or not.
        fn open_first(&mut self, object: u64, journal_hot: bool) -> Due {
            let due = self.triggers.opened(
                &mut self.state,
                &Opened {
                    object,
                    by: &self.by,
                    first: true,
                    journal_hot,
                    member: Some(member(object)),
                },
            );
            self.made(due)
        }

        fn truncate(&mut self, object: u64, to: u64) -> (Due, Due) {
            let before = self.triggers.writing(
                &mut self.state,
                &Write {
                    object,
                    by: &self.by,
                    what: Written::Truncate { to },
                    member: Some(member(object)),
                },
            );
            let before = self.made(before);
            let after = self.triggers.truncated(
                &mut self.state,
                &Truncated {
                    object,
                    by: &self.by,
                    to,
                    member: Some(member(object)),
                },
            );
            let after = self.made(after);
            (before, after)
        }

        fn sync(&mut self, object: u64) -> Due {
            let due = self.triggers.synced(
                &mut self.state,
                &Synced {
                    object,
                    by: &self.by,
                    member: Some(member(object)),
                },
            );
            self.made(due)
        }

        fn close(&mut self, object: u64, last: bool) -> Due {
            let due = self.triggers.closed(
                &mut self.state,
                &Closed {
                    object,
                    by: &self.by,
                    last,
                    member: Some(member(object)),
                },
            );
            self.made(due)
        }

        /// An unlink with a write-open of the group left.
        fn unlink(&mut self, object: u64) -> Due {
            self.unlink_last(object, false)
        }

        fn unlink_last(&mut self, object: u64, last: bool) -> Due {
            let due = self.triggers.unlinked(
                &mut self.state,
                &Unlinked {
                    object,
                    by: &self.by,
                    last,
                    member: Some(member(object)),
                },
            );
            self.made(due)
        }

        /// A rename within the group.
        fn rename(&mut self, object: u64) -> Due {
            self.rename_across(object, false)
        }

        fn rename_across(&mut self, object: u64, across: bool) -> Due {
            let due = self.triggers.renamed(
                &mut self.state,
                &Renamed {
                    object,
                    by: &self.by,
                    across,
                    member: Some(member(object)),
                },
            );
            self.made(due)
        }
    }

    fn reason(due: &Due) -> Option<PointReason> {
        match due {
            Due::Point(plan) => Some(plan.reason),
            _ => None,
        }
    }

    fn plan(due: Due) -> PointPlan {
        match due {
            Due::Point(plan) => plan,
            other => panic!("no point: {other:?}"),
        }
    }

    fn ranges(of: &[core::ops::Range<u64>]) -> Ranges {
        let mut r = Ranges::new();
        for range in of {
            r.insert(range.clone());
        }
        r
    }

    /// A point due and never made (it could not begin) is owed: the next
    /// ask makes it, every member whole, though no call came between; and
    /// once made, nothing is due.
    #[test]
    fn a_point_never_made_is_due_again_whole() {
        let mut c = Calls::new();
        assert_eq!(c.write(DB, 0..10), Due::Nothing);
        assert_eq!(plan(c.sync(DB)).written, None);
        assert_eq!(c.write(DB, 0..10), Due::Nothing);
        c.makes = false;
        assert_eq!(plan(c.sync(DB)).written, Some(vec![(DB, ranges(&[0..10]))]));
        c.makes = true;
        assert_eq!(plan(c.sync(DB)).written, None, "the dropped point again");
        assert_eq!(c.sync(DB), Due::Nothing);
    }

    /// A delete-mode transaction at `FULL`: the journal written and synced,
    /// the database written and synced, the journal unlinked. One point,
    /// at the unlink, after it, holding the database's written ranges and
    /// the journal's; the first point copies all.
    #[test]
    fn a_rollback_transaction_makes_one_point_at_the_journals_unlink() {
        let mut c = Calls::new();
        // The group's first point copies every member whole.
        assert_eq!(c.write(DB, 0..4096), Due::Nothing);
        assert_eq!(
            c.sync(DB),
            Due::Point(PointPlan {
                group: GroupKey("s.db".into()),
                written: None,
                reason: PointReason::Synced,
                by: Some(writer("a")),
            })
        );
        assert_eq!(c.write(JOURNAL, 0..512), Due::Nothing);
        assert_eq!(c.write(JOURNAL, 512..4608), Due::Nothing);
        assert_eq!(c.sync(JOURNAL), Due::Nothing, "the journal is in use");
        assert_eq!(c.write(DB, 8192..12288), Due::Nothing);
        assert_eq!(c.sync(DB), Due::Nothing, "the journal is in use");
        let point = plan(c.unlink(JOURNAL));
        assert_eq!(point.reason, PointReason::JournalGone);
        assert_eq!(
            point.written,
            Some(vec![
                (DB, ranges(&[8192..12288])),
                (JOURNAL, ranges(&[0..4608]))
            ])
        );
        // The commit is recorded: the next sync with nothing written is not
        // a point, and the journal is not in use.
        assert_eq!(c.sync(DB), Due::Nothing);
        assert_eq!(c.write(DB, 0..10), Due::Nothing);
        assert_eq!(reason(&c.sync(DB)), Some(PointReason::Synced));
    }

    /// Truncate mode: the journal cut to zero, after the cut, is the commit.
    #[test]
    fn a_journal_cut_to_zero_is_a_point_after_the_cut() {
        let mut c = Calls::new();
        assert_eq!(c.write(JOURNAL, 0..512), Due::Nothing);
        assert_eq!(c.write(DB, 0..4096), Due::Nothing);
        assert_eq!(c.sync(DB), Due::Nothing);
        let (before, after) = c.truncate(JOURNAL, 0);
        assert_eq!(before, Due::Nothing, "asked before the cut: no point yet");
        let point = plan(after);
        assert_eq!(point.reason, PointReason::JournalGone);
        assert_eq!(point.written, None, "the group's first point copies all");
        // A cut to a length that is not zero is no commit.
        assert_eq!(c.write(JOURNAL, 0..512), Due::Nothing);
        assert_eq!(c.truncate(JOURNAL, 100).1, Due::Nothing);
        assert_eq!(c.sync(DB), Due::Nothing, "the journal is still in use");
    }

    /// A journal cut to zero while not in use is no commit: a change the
    /// next point holds.
    #[test]
    fn a_cut_of_a_journal_not_in_use_is_no_point() {
        let mut c = Calls::new();
        assert_eq!(c.truncate(JOURNAL, 0), (Due::Nothing, Due::Nothing));
        assert_eq!(reason(&c.sync(DB)), Some(PointReason::Synced));
    }

    /// `journal_mode=persist` and EXCLUSIVE locking keep the journal and
    /// zero its header: each transaction is one point, after the write
    /// that leaves its first byte zero; the next write to it begins the
    /// next transaction.
    #[test]
    fn a_header_zeroed_while_in_use_is_one_point_after_the_write() {
        let mut c = Calls::new();
        assert_eq!(c.open_first(DB, false), Due::Nothing);
        assert_eq!(c.write(DB, 0..4096), Due::Nothing);
        assert_eq!(reason(&c.sync(DB)), Some(PointReason::Synced));
        for _ in 0..2 {
            assert_eq!(c.write(JOURNAL, 0..4608), Due::Nothing);
            assert_eq!(c.sync(JOURNAL), Due::Nothing, "in use");
            assert_eq!(c.write(DB, 0..4096), Due::Nothing);
            assert_eq!(c.sync(DB), Due::Nothing, "in use");
            let (before, after) = c.write_first(JOURNAL, 0..28, true);
            assert_eq!(before, Due::Nothing, "asked before the write: no point yet");
            let point = plan(after);
            assert_eq!(point.reason, PointReason::JournalGone);
            assert_eq!(c.sync(JOURNAL), Due::Nothing, "nothing changed since");
        }
    }

    /// At `synchronous=FULL` SQLite writes a new journal's header with its
    /// magic zeroed and the magic only after the first journal fsync: the
    /// zeroed first write enters use, it is no commit; the transaction is
    /// one point, at the journal's unlink.
    #[test]
    fn a_full_transactions_zeroed_header_enters_use() {
        let mut c = Calls::new();
        assert_eq!(
            c.write_first(JOURNAL, 0..512, true),
            (Due::Nothing, Due::Nothing)
        );
        assert_eq!(
            c.sync(JOURNAL),
            Due::Nothing,
            "in use from the zeroed header"
        );
        assert_eq!(c.write(JOURNAL, 0..8), Due::Nothing, "the magic");
        assert_eq!(c.sync(JOURNAL), Due::Nothing);
        assert_eq!(c.write(DB, 0..4096), Due::Nothing);
        assert_eq!(c.sync(DB), Due::Nothing);
        assert_eq!(reason(&c.unlink(JOURNAL)), Some(PointReason::JournalGone));
    }

    /// A hot journal found at the group's first open: in use, so the
    /// rollback's writes and fsyncs make no point; its unlink makes one.
    #[test]
    fn a_hot_journal_at_the_first_open_is_in_use() {
        let mut c = Calls::new();
        assert_eq!(c.open_first(DB, true), Due::Nothing);
        assert_eq!(c.write(DB, 0..4096), Due::Nothing);
        assert_eq!(c.sync(DB), Due::Nothing, "the rollback is in use");
        assert_eq!(reason(&c.unlink(JOURNAL)), Some(PointReason::JournalGone));
        // A first open that finds the journal not hot: not in use.
        assert_eq!(c.open_first(DB, false), Due::Nothing);
        assert_eq!(c.write(DB, 0..1), Due::Nothing);
        assert_eq!(reason(&c.sync(DB)), Some(PointReason::Synced));
    }

    /// No point of any kind while in use: not a fork's, not the byte
    /// trigger's, not a rename's within the group; another writer's change
    /// points first, and a rename across two groups points.
    #[test]
    fn in_use_only_another_writer_and_a_rename_across_point() {
        let mut c = Calls::new();
        let t = Triggers::new();
        assert_eq!(c.write(JOURNAL, 0..512), Due::Nothing);
        assert_eq!(c.write(DB, 0..POINT_AFTER), Due::Nothing);
        assert_eq!(c.write(DB, 0..1), Due::Nothing, "no byte trigger in use");
        assert_eq!(
            t.forking(&mut c.state),
            Due::Nothing,
            "no fork's point in use"
        );
        assert_eq!(c.rename(WAL), Due::Nothing, "no rename's within in use");
        assert_eq!(
            reason(&c.rename_across(WAL, true)),
            Some(PointReason::Renamed)
        );
        assert_eq!(c.write(DB, 0..1), Due::Nothing);
        c.by = writer("b");
        let point = plan(c.write(DB, 0..1));
        assert_eq!(
            (point.reason, point.by),
            (PointReason::OtherWriter, Some(writer("a")))
        );
    }

    /// The last close ends use; so does an unlink that leaves no
    /// write-open, which is the last close too.
    #[test]
    fn the_last_close_and_an_unlink_with_none_open_end_use() {
        let mut c = Calls::new();
        assert_eq!(c.write(JOURNAL, 0..512), Due::Nothing);
        assert_eq!(
            reason(&c.close(JOURNAL, true)),
            Some(PointReason::LastClose)
        );
        assert_eq!(c.write(DB, 0..1), Due::Nothing);
        assert_eq!(reason(&c.sync(DB)), Some(PointReason::Synced), "not in use");
        assert_eq!(
            reason(&c.unlink_last(DB, true)),
            Some(PointReason::LastClose)
        );
        assert_eq!(c.unlink_last(WAL, true).clone(), {
            // Another name gone: a change, pointed as the last close.
            Due::Point(PointPlan {
                group: GroupKey("s.db".into()),
                written: Some(vec![(WAL, Ranges::new())]),
                reason: PointReason::LastClose,
                by: Some(writer("a")),
            })
        });
    }

    /// WAL at `FULL`: each commit is the `-wal`'s fsync, a point after it.
    #[test]
    fn a_wal_commit_is_a_point_at_its_fsync() {
        let mut c = Calls::new();
        assert_eq!(c.write(WAL, 0..4096), Due::Nothing);
        assert_eq!(reason(&c.sync(WAL)), Some(PointReason::Synced));
        assert_eq!(c.write(WAL, 4096..8192), Due::Nothing);
        let point = plan(c.sync(WAL));
        assert_eq!(point.written, Some(vec![(WAL, ranges(&[4096..8192]))]));
        // A checkpoint: the database written and synced.
        assert_eq!(c.write(DB, 0..4096), Due::Nothing);
        assert_eq!(reason(&c.sync(DB)), Some(PointReason::Synced));
    }

    /// The group's last close: a point of what changed; an earlier close,
    /// or a last close with nothing changed, none.
    #[test]
    fn the_groups_last_close_is_a_point_of_what_changed() {
        let mut c = Calls::new();
        assert_eq!(c.write(DB, 0..1), Due::Nothing);
        assert_eq!(c.close(DB, false), Due::Nothing);
        assert_eq!(reason(&c.close(DB, true)), Some(PointReason::LastClose));
        assert_eq!(c.close(DB, true), Due::Nothing);
    }

    /// Another writer's first write: a point of the last writer's calls
    /// first, named by it, before the write; that write is the next
    /// point's.
    #[test]
    fn another_writers_first_write_makes_a_point_before_it() {
        let mut c = Calls::new();
        assert_eq!(c.write(DB, 0..1), Due::Nothing);
        c.by = writer("b");
        let point = plan(c.write(DB, 4096..4097));
        assert_eq!(point.reason, PointReason::OtherWriter);
        assert_eq!(point.by, Some(writer("a")));
        let next = plan(c.close(DB, true));
        assert_eq!(next.by, Some(writer("b")));
        assert_eq!(next.written, Some(vec![(DB, ranges(&[4096..4097]))]));
        // A writer after a point with nothing changed since makes none.
        c.by = writer("c");
        assert_eq!(c.write(DB, 0..1), Due::Nothing);
    }

    /// Past the byte trigger: a point before the write that crosses it.
    #[test]
    fn a_write_past_the_byte_trigger_makes_a_point_before_it() {
        let mut c = Calls::new();
        assert_eq!(c.write(DB, 0..POINT_AFTER), Due::Nothing);
        let point = plan(c.write(DB, POINT_AFTER..POINT_AFTER + 1));
        assert_eq!(point.reason, PointReason::Bytes);
        assert_eq!(c.write(DB, 0..POINT_AFTER - 1), Due::Nothing);
    }

    /// A test's byte trigger (the model's replay): a point before the write
    /// that crosses it, none at it.
    #[test]
    fn a_tests_byte_trigger_is_its_own() {
        let mut c = Calls::new();
        c.triggers = Triggers::with_point_after(24);
        assert_eq!(c.write(DB, 0..24), Due::Nothing);
        let point = plan(c.write(DB, 24..25));
        assert_eq!(point.reason, PointReason::Bytes);
        assert_eq!(point.written, None, "the group's first point copies all");
        assert_eq!(c.write(DB, 0..23), Due::Nothing);
    }

    /// A rename into or out of the group: always a point, after it.
    #[test]
    fn a_rename_is_a_point() {
        let mut c = Calls::new();
        assert_eq!(reason(&c.rename(WAL)), Some(PointReason::Renamed));
    }

    /// The unlink of a member other than the journal is a change for the
    /// next point, not a point.
    #[test]
    fn a_wals_unlink_waits_for_the_next_point() {
        let mut c = Calls::new();
        assert_eq!(c.write(WAL, 0..1), Due::Nothing);
        assert_eq!(reason(&c.sync(WAL)), Some(PointReason::Synced));
        assert_eq!(c.unlink(WAL), Due::Nothing);
        let point = plan(c.close(DB, true));
        assert_eq!(point.written, Some(vec![(WAL, Ranges::new())]));
    }

    /// A super-journal (`-mj*`) is a recorded member, not the journal:
    /// its writes, fsyncs and unlink inside a transaction are changes the
    /// transaction's one point holds, never a commit of their own.
    #[test]
    fn a_super_journal_is_a_member_whose_unlink_is_no_commit() {
        let mut c = Calls::new();
        assert_eq!(c.write(JOURNAL, 0..512), Due::Nothing);
        assert_eq!(c.write(SUPER, 0..64), Due::Nothing);
        assert_eq!(c.sync(SUPER), Due::Nothing, "in use");
        assert_eq!(c.write(DB, 0..4096), Due::Nothing);
        assert_eq!(c.unlink(SUPER), Due::Nothing, "no commit");
        let point = plan(c.unlink(JOURNAL));
        assert_eq!(point.reason, PointReason::JournalGone);
        // Outside a transaction its unlink waits for the next point.
        assert_eq!(c.write(SUPER, 0..1), Due::Nothing);
        assert_eq!(reason(&c.sync(SUPER)), Some(PointReason::Synced));
        assert_eq!(c.unlink(SUPER), Due::Nothing);
        let next = plan(c.close(DB, true));
        assert_eq!(next.written, Some(vec![(SUPER, Ranges::new())]));
    }

    /// A fork and a stop: a point of what changed, none when nothing did.
    #[test]
    fn a_fork_and_a_stop_are_points_of_what_changed() {
        let mut c = Calls::new();
        let t = Triggers::new();
        assert_eq!(t.forking(&mut c.state), Due::Nothing);
        assert_eq!(t.stopping(&mut c.state), Due::Nothing);
        assert_eq!(c.write(DB, 0..1), Due::Nothing);
        assert_eq!(reason(&t.forking(&mut c.state)), Some(PointReason::Fork));
        assert_eq!(c.write(DB, 0..1), Due::Nothing);
        assert_eq!(reason(&t.stopping(&mut c.state)), Some(PointReason::Stop));
    }

    /// A recovery copies every member whole, whatever the state holds, and
    /// so does the point after a lost one.
    #[test]
    fn a_recovery_and_a_lost_point_copy_all() {
        let mut c = Calls::new();
        let t = Triggers::new();
        let point = plan(t.recovering(&mut c.state));
        assert_eq!(
            (point.reason, point.written, point.by),
            (PointReason::Recovery, None, None)
        );
        t.point_made(&mut c.state);
        assert_eq!(c.write(DB, 0..1), Due::Nothing);
        assert!(plan(c.sync(DB)).written.is_some());
        assert_eq!(c.write(DB, 0..1), Due::Nothing);
        let lost = plan(c.sync(DB));
        assert!(lost.written.is_some());
        t.point_lost(&mut c.state);
        assert_eq!(plan(c.sync(DB)).written, None);
    }

    /// A member is served as reported calls on an ordinary file; a lines
    /// file through the journal.
    #[test]
    fn a_member_is_served_reported() {
        use agentfs_contracts::forms::{Form, Keep, Serving, When};
        let member = Form {
            when: When::Points(Group {
                kind: GroupKind::Sqlite,
            }),
            keep: Keep::Pieces,
        };
        assert_eq!(crate::serving(&member), Serving::Reported);
        assert_eq!(crate::serving(&Form::LINES), Serving::Journal);
    }

    /// The state is its `When`: a group's state answers `Points`, and a
    /// write-open of a member gets no state of its own.
    #[test]
    fn a_members_state_is_its_groups() {
        let group = Group {
            kind: GroupKind::Sqlite,
        };
        let when = agentfs_contracts::forms::When::Points(group);
        assert_eq!(TriggerState::new(when), None);
        assert_eq!(
            TriggerState::group(group, GroupKey("x".into())).when(),
            when
        );
    }
}
