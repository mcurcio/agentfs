//! What a files branch says became of each change others made to it
//! (docs/branches.md): one pure reading of agentfs's own publishes there and
//! of the commits no publish is made on yet. Nothing else is asked, so a host
//! that is told of a change (`agentfs_contracts::branch::HostStatus`) repeats
//! the branch and is never a second record.

use alloc::collections::BTreeSet;
use alloc::string::String;
use alloc::vec::Vec;

use agentfs_contracts::branch::{Change, ChangeStatus};
use agentfs_contracts::replication::CommitId;

use crate::branch::verdicts;

/// The most changes read: one older keeps what it was last told.
pub const RECENT: usize = 100;

/// The newest [`RECENT`] changes, oldest first. `publishes` are the volume's
/// own commits with their messages and `waiting` the changes no publish is made
/// on yet, each newest first. A publish is made only once every change
/// beneath it is settled, so a change beneath one that none tells of is left
/// out: what became of it is not known.
pub fn changes(publishes: &[(CommitId, String)], waiting: &[CommitId]) -> Vec<Change> {
    let waiting = waiting.iter().map(|commit| Change {
        commit: *commit,
        status: ChangeStatus::Waiting,
    });
    let settled = publishes.iter().flat_map(|(told_by, message)| {
        let told_by = *told_by;
        let change = move |(commit, refused)| Change {
            commit,
            status: match refused {
                None => ChangeStatus::Live { told_by },
                Some(why) => ChangeStatus::Refused { told_by, why },
            },
        };
        // Told oldest first in one message.
        verdicts(message).into_iter().rev().map(change)
    });
    let mut seen = BTreeSet::new();
    let mut changes: Vec<Change> = waiting
        .chain(settled)
        .filter(|change| seen.insert(change.commit))
        .take(RECENT)
        .collect();
    changes.reverse();
    changes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::branch::message;
    use agentfs_contracts::branch::{BranchVerdict, Place, Told};

    fn place() -> Place {
        Place {
            remote: "origin".into(),
            branch: "main".into(),
            folder: "config".into(),
        }
    }

    fn c(n: u8) -> CommitId {
        CommitId::from_bytes([n; 20])
    }

    fn told(commit: u8, verdict: BranchVerdict) -> Told {
        Told {
            commit: c(commit),
            also: vec![],
            on: c(0),
            verdict,
        }
    }

    #[test]
    fn a_change_is_waiting_until_a_publish_tells_of_it() {
        let held = BranchVerdict::Conflict {
            paths: vec!["a".into()],
        };
        let first = message(
            &place(),
            c(90),
            &[told(1, BranchVerdict::Landed), told(2, held)],
            &[],
        );
        let second = message(&place(), c(91), &[told(4, BranchVerdict::Landed)], &[]);
        let publishes = [(c(20), second), (c(10), first)];
        let read = changes(&publishes, &[c(6), c(5)]);
        let commits: Vec<CommitId> = read.iter().map(|change| change.commit).collect();
        assert_eq!(commits, [c(1), c(2), c(4), c(5), c(6)]);
        assert_eq!(read[0].status, ChangeStatus::Live { told_by: c(10) });
        let ChangeStatus::Refused { told_by, why } = &read[1].status else {
            panic!("{read:?}");
        };
        assert_eq!(*told_by, c(10));
        assert!(why.ends_with("in \"a\"."), "{why}");
        assert_eq!(read[2].status, ChangeStatus::Live { told_by: c(20) });
        assert_eq!(read[3].status, ChangeStatus::Waiting);
    }

    #[test]
    fn only_the_newest_changes_are_read() {
        let waiting: Vec<CommitId> = (0..=RECENT as u8).rev().map(c).collect();
        let read = changes(&[], &waiting);
        assert_eq!(read.len(), RECENT);
        assert_eq!(read[0].commit, c(1), "the oldest is left as it is");
    }
}
