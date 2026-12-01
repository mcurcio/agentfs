//! A group's trigger: a point at each row of the trigger table
//! (docs/library/forms.md, "When a point is made"), one state per group
//! shared by every member's calls. In rollback-journal mode a transaction
//! makes one point, at the `-journal`'s unlink or cut to zero: an fsync while
//! the journal is hot makes none (the owner, 2026-12-01: "A makes sense").
//!
//! The state knows the `-journal`'s length only from the calls it is asked
//! about, never from its bytes: `journal_mode=persist` zeroes the journal's
//! header and keeps its length, so its journal stays hot here and its commits
//! are caught by the other rows (another writer, the last close, the byte
//! trigger, a fork, a stop).

use alloc::collections::BTreeMap;

use agentfs_contracts::forms::{Group, Role};
use agentfs_contracts::pod::WriterAt;

use super::{
    Closed, Due, GroupKey, Member, PointPlan, PointReason, Renamed, Synced, Trigger, Truncated,
    Unlinked, Write, Written,
};
use crate::Ranges;
use crate::sealed::Sealed;

/// Bytes written to a group's members since its last point that make the
/// next write's point due: a placeholder constant of the design, catching
/// commits that never sync (`synchronous=OFF`, WAL at `NORMAL`).
pub const POINT_AFTER: u64 = 64 << 20;

/// [`agentfs_contracts::forms::When::Points`]'s trigger.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AtPoints;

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
    /// The `-journal`'s length as the calls left it: hot while not zero.
    journal: u64,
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

    fn hot(&self) -> bool {
        self.journal > 0
    }
}

fn role(member: Option<&Member<'_>>) -> Option<Role> {
    member.map(|m| m.role)
}

impl Trigger for AtPoints {
    type State = GroupState;

    /// Another writer than the last point's, with changes since it: a point
    /// of them first. Else [`POINT_AFTER`] bytes written since the last
    /// point: a point of them first. Then the write is the state's.
    fn writing(&self, s: &mut GroupState, w: &Write<'_>) -> Due {
        let len = match &w.what {
            Written::Range(r) => r.end.saturating_sub(r.start),
            Written::Truncate { .. } => 0,
        };
        let due = if s.dirty && s.writer.as_ref().is_some_and(|last| last != w.by) {
            s.point(PointReason::OtherWriter)
        } else if s.dirty && s.bytes.saturating_add(len) > POINT_AFTER {
            s.point(PointReason::Bytes)
        } else {
            Due::Nothing
        };
        let range = match &w.what {
            Written::Range(r) => {
                if role(w.member.as_ref()) == Some(Role::Journal) {
                    s.journal = s.journal.max(r.end);
                }
                Some(r.clone())
            }
            Written::Truncate { .. } => None,
        };
        s.bytes = s.bytes.saturating_add(len);
        s.changed(w.object, w.by, range);
        due
    }

    /// The `-journal` cut to zero: a rollback commit, a point.
    fn truncated(&self, s: &mut GroupState, t: &Truncated<'_>) -> Due {
        s.changed(t.object, t.by, None);
        if role(t.member.as_ref()) == Some(Role::Journal) {
            s.journal = t.to;
            if t.to == 0 {
                return s.point(PointReason::JournalGone);
            }
        }
        Due::Nothing
    }

    /// A point of what changed, unless the `-journal` is hot: inside a
    /// rollback transaction its unlink or cut is the commit.
    fn synced(&self, s: &mut GroupState, _: &Synced<'_>) -> Due {
        if s.hot() {
            Due::Nothing
        } else {
            s.point_if_dirty(PointReason::Synced)
        }
    }

    /// The group's last write-open: a point of what changed.
    fn closed(&self, s: &mut GroupState, c: &Closed<'_>) -> Due {
        if c.last {
            s.point_if_dirty(PointReason::LastClose)
        } else {
            Due::Nothing
        }
    }

    /// The `-journal`'s unlink: a rollback commit, a point. Any other
    /// member's name gone is a change the next point holds.
    fn unlinked(&self, s: &mut GroupState, u: &Unlinked<'_>) -> Due {
        s.changed(u.object, u.by, None);
        if role(u.member.as_ref()) == Some(Role::Journal) {
            s.journal = 0;
            return s.point(PointReason::JournalGone);
        }
        Due::Nothing
    }

    /// A rename into or out of the group's names: the new membership, a
    /// point.
    fn renamed(&self, s: &mut GroupState, r: &Renamed<'_>) -> Due {
        s.changed(r.object, r.by, None);
        if role(r.member.as_ref()) == Some(Role::Journal) {
            // The journal's name is gone or new: its length is the calls'.
            s.journal = 0;
        }
        s.point(PointReason::Renamed)
    }

    /// The fork's base: a point of what changed.
    fn forking(&self, s: &mut GroupState) -> Due {
        s.point_if_dirty(PointReason::Fork)
    }

    /// The stop's last step: a point of what changed.
    fn stopping(&self, s: &mut GroupState) -> Due {
        s.point_if_dirty(PointReason::Stop)
    }

    /// After a stop that was not clean nothing is known of what changed:
    /// a point of every member whole.
    fn recovering(&self, s: &mut GroupState) -> Due {
        s.written = None;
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
            }
        }

        fn write(&mut self, object: u64, range: core::ops::Range<u64>) -> Due {
            self.triggers.writing(
                &mut self.state,
                &Write {
                    object,
                    by: &self.by,
                    what: Written::Range(range),
                    member: Some(member(object)),
                },
            )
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
            let after = self.triggers.truncated(
                &mut self.state,
                &Truncated {
                    object,
                    by: &self.by,
                    to,
                    member: Some(member(object)),
                },
            );
            (before, after)
        }

        fn sync(&mut self, object: u64) -> Due {
            self.triggers.synced(
                &mut self.state,
                &Synced {
                    object,
                    by: &self.by,
                    member: Some(member(object)),
                },
            )
        }

        fn close(&mut self, object: u64, last: bool) -> Due {
            self.triggers.closed(
                &mut self.state,
                &Closed {
                    object,
                    by: &self.by,
                    last,
                    member: Some(member(object)),
                },
            )
        }

        fn unlink(&mut self, object: u64) -> Due {
            self.triggers.unlinked(
                &mut self.state,
                &Unlinked {
                    object,
                    by: &self.by,
                    member: Some(member(object)),
                },
            )
        }

        fn rename(&mut self, object: u64) -> Due {
            self.triggers.renamed(
                &mut self.state,
                &Renamed {
                    object,
                    by: &self.by,
                    member: Some(member(object)),
                },
            )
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
        assert_eq!(c.sync(JOURNAL), Due::Nothing, "the journal is hot");
        assert_eq!(c.write(DB, 8192..12288), Due::Nothing);
        assert_eq!(c.sync(DB), Due::Nothing, "the journal is hot");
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
        // a point, and the journal is not hot.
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
        assert_eq!(c.sync(DB), Due::Nothing, "the journal is still hot");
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
