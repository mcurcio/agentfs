//! The files branch's contract (docs/branches.md): an ordinary branch of a
//! remote that shows a volume's live files as plain files in one folder, and
//! whose commits by anyone else are changes to those files. Its settings, its
//! row on `refs/agentfs/branch` and the events that move it. What to do next
//! is `agentfs-replication`'s (`branch`); the row's step is the store's
//! (`ports::BranchStore`).

use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::name::{PublishedName, RemoteName};
use crate::paths::TreeName;
use crate::replication::CommitId;

/// How often a files branch is read when `agentfsFilesCheck` is not set.
pub const DEFAULT_CHECK: Duration = Duration::from_secs(30);

/// Where a retry branch goes: `agentfs-retry/<commit>`.
pub const RETRY: &str = "agentfs-retry/";

/// One remote's files branch, as the operator configured it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilesBranch {
    /// `agentfsFilesBranch`.
    pub branch: PublishedName,
    /// `agentfsFilesFolder`: the folder of the branch agentfs keeps.
    pub folder: TreeName,
    /// `agentfsFilesCheck`: how often the branch is read.
    pub check: Duration,
    /// Each `agentfsFilesPattern`, in order: which of the live files the
    /// branch shows (`agentfs_rules::FilePatterns`); none, every one.
    pub patterns: Vec<String>,
    /// `agentfsGithubEnvironment`: the GitHub environment that shows what
    /// became of each change ([`HostStatus`]); none, no host is told.
    pub github_environment: Option<String>,
}

impl FilesBranch {
    /// The branch and folder of `remote`, as the row names them.
    pub fn place(&self, remote: &RemoteName) -> Place {
        Place {
            remote: remote.as_str().to_owned(),
            branch: self.branch.as_str().to_owned(),
            folder: self.folder.as_str().to_owned(),
        }
    }
}

/// Which branch and folder a row's record is of.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Place {
    pub remote: String,
    pub branch: String,
    pub folder: String,
}

/// The files branch's row: what agentfs has settled of the branch, what it
/// is sending, and the verdicts it has not told there yet.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchRow {
    /// None before the first check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub place: Option<Place>,
    /// The last commit of the branch settled: its own publish, or another's
    /// commit landed, refused or passed over. None before the first publish
    /// is known to be on the branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settled: Option<Settled>,
    /// The publish recorded before its push, until the branch shows whether
    /// it arrived.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sending: Option<Publish>,
    /// The verdicts the next publish tells, oldest first; while one is being
    /// sent, those it tells.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub untold: Vec<Told>,
}

/// A commit of the branch, and the version of the volume's history it
/// stands for: what a commit made on it is judged against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settled {
    pub commit: CommitId,
    pub beneath: CommitId,
}

/// One publish: a commit showing `version`'s files, on the branch's commit
/// `on`. With the verdicts it tells (the row's `untold`) it holds all that
/// the commit is made of, so a host without the commit makes the same one
/// again, and never takes it for someone's when it arrives late.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Publish {
    pub commit: CommitId,
    pub version: CommitId,
    pub on: CommitId,
    /// Its date, in Unix seconds.
    #[serde(default)]
    pub at: i64,
    /// The refused commits whose retry branches its message names.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retries: Vec<CommitId>,
    /// The patterns that chose the files it shows
    /// ([`FilesBranch::patterns`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub patterns: Vec<String>,
}

/// A verdict on the branch's commit `commit`, and on `also`, those judged
/// with it as one; `on` is the last commit settled before it, what its retry
/// branch starts from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Told {
    pub commit: CommitId,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub also: Vec<CommitId>,
    pub on: CommitId,
    pub verdict: BranchVerdict,
}

/// What became of another's commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum BranchVerdict {
    /// In the live files.
    Landed,
    /// Nothing of it landed: both sides changed the same lines or entries
    /// of `paths`.
    Conflict { paths: Vec<String> },
    /// Nothing of it landed: agentfs cannot record its `paths`, or the
    /// branch does not show them.
    Unsupported { paths: Vec<String> },
}

impl BranchVerdict {
    /// Whether nothing of the commit landed.
    pub fn held(&self) -> bool {
        !matches!(self, Self::Landed)
    }
}

/// What the branch says became of one change by someone else: a commit of it
/// agentfs did not write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub commit: CommitId,
    pub status: ChangeStatus,
}

/// A change's status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangeStatus {
    /// On the branch, and neither live nor refused yet.
    Waiting,
    /// In the live files, as the publish `told_by` says.
    Live { told_by: CommitId },
    /// Nothing of it landed, as the publish `told_by` says: why.
    Refused { told_by: CommitId, why: String },
}

/// Where a remote's host shows people what became of a change. It repeats
/// the branch and decides nothing: telling it again changes nothing, and a
/// host that hears nothing leaves the branch as true as before.
pub trait HostStatus: Send {
    /// Shows each of `changes`, the branch's recent ones, oldest first, and
    /// all of those each time: a host that shows several as one needs them
    /// together. Answers how long until it is to be called again with the
    /// same ones, where it cannot tell yet how to show them all; none where
    /// it is done. Returns early once `stopped`.
    ///
    /// # Errors
    ///
    /// [`HostUntold`]: some are not shown; all are told again later.
    fn show(
        &mut self,
        changes: &[Change],
        stopped: &dyn Fn() -> bool,
    ) -> Result<Option<Duration>, HostUntold>;
}

/// Why a host does not show every change.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{why}")]
pub struct HostUntold {
    pub why: String,
    /// The shortest wait the host asks for before it is called again.
    pub retry_after: Option<Duration>,
}

/// What moved a files branch's row, each once its row step is durable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BranchEvent {
    /// The operator named this branch and folder: a new record.
    Placed(Place),
    /// A publish is about to be pushed.
    Sending(Publish),
    /// The publish being sent is on the branch.
    Confirmed,
    /// The publish being sent can no longer arrive: the branch moved.
    Dropped,
    /// Another's commit settled: `told` is its verdict, none for one that
    /// touches nothing in the folder.
    Settled {
        settled: Settled,
        told: Option<Told>,
    },
    /// The last settled commit and the folder are gone: the next publish is
    /// a first one.
    StartedOver,
}

/// The branch's newest commit, and where the volume's record stands on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tip {
    pub commit: CommitId,
    /// Whether anything is at the folder's path there.
    pub folder: bool,
    /// Whether the publish being sent is this commit or beneath it.
    pub sent: bool,
    /// What came after the last settled commit; [`Since::Nothing`] where
    /// none is settled.
    pub since: Since,
}

/// What the branch holds after the last settled commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Since {
    /// It is the tip.
    Nothing,
    /// The oldest commit after it to judge: the next one of the branch's
    /// own line (first parents), or, where that line does not pass through
    /// it, the tip with everything it brought.
    Commit(Unsettled),
    /// It is no longer in the branch's history.
    Gone,
}

/// A commit of the branch to judge, with those judged with it as one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unsettled {
    pub commit: CommitId,
    pub also: Vec<CommitId>,
}

impl BranchRow {
    /// `event` applied; `false`, the row unchanged, where it does not apply.
    pub fn apply(&mut self, event: &BranchEvent) -> bool {
        match event {
            BranchEvent::Placed(place) => {
                if self.place.as_ref() == Some(place) {
                    return false;
                }
                *self = Self {
                    place: Some(place.clone()),
                    ..Self::default()
                };
            }
            BranchEvent::Sending(publish) => self.sending = Some(publish.clone()),
            BranchEvent::Confirmed => {
                let Some(sent) = self.sending.take() else {
                    return false;
                };
                self.settled = Some(Settled {
                    commit: sent.commit,
                    beneath: sent.version,
                });
                self.untold.clear();
            }
            BranchEvent::Dropped => return self.sending.take().is_some(),
            BranchEvent::Settled { settled, told } => {
                self.settled = Some(*settled);
                self.untold.extend(told.clone());
            }
            BranchEvent::StartedOver => {
                self.settled = None;
                self.sending = None;
            }
        }
        true
    }
}

/// The source of a change taken from a files branch: `remote`, the commit it
/// is, and those judged with it as one. Its text is the change's
/// `Agentfs-Source`: `branch <remote> <commit> [<also>...]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchSource {
    pub remote: RemoteName,
    pub commit: CommitId,
    pub also: Vec<CommitId>,
}

impl fmt::Display for BranchSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "branch {} {}", self.remote, self.commit)?;
        self.also.iter().try_for_each(|c| write!(f, " {c}"))
    }
}

/// Text that is no [`BranchSource`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("not the source of a files branch's change: {0:?}")]
pub struct NotABranchSource(pub String);

impl FromStr for BranchSource {
    type Err = NotABranchSource;

    fn from_str(text: &str) -> Result<Self, NotABranchSource> {
        let refused = || NotABranchSource(text.to_owned());
        let mut words = text.split(' ');
        if words.next() != Some("branch") {
            return Err(refused());
        }
        let remote = words.next().ok_or_else(refused)?;
        let mut commits = words
            .map(|word| word.parse::<CommitId>().map_err(|_| refused()))
            .collect::<Result<Vec<_>, _>>()?;
        if commits.is_empty() {
            return Err(refused());
        }
        Ok(Self {
            remote: RemoteName::parse(remote).map_err(|_| refused())?,
            commit: commits.remove(0),
            also: commits,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commit(n: u8) -> CommitId {
        CommitId::from_bytes([n; 20])
    }

    #[test]
    fn a_source_reads_back_and_other_sources_are_none() {
        for also in [vec![], vec![commit(2), commit(3)]] {
            let source = BranchSource {
                remote: RemoteName::parse("origin").unwrap(),
                commit: commit(1),
                also,
            };
            assert_eq!(source.to_string().parse(), Ok(source));
        }
        for other in ["patch 1 x", "branch", "branch origin", "branch origin x"] {
            assert!(other.parse::<BranchSource>().is_err(), "{other}");
        }
    }

    #[test]
    fn a_confirmed_publish_is_settled_and_its_verdicts_told() {
        let mut row = BranchRow::default();
        let told = Told {
            commit: commit(2),
            also: Vec::new(),
            on: commit(1),
            verdict: BranchVerdict::Landed,
        };
        let settled = Settled {
            commit: commit(2),
            beneath: commit(9),
        };
        assert!(row.apply(&BranchEvent::Settled {
            settled,
            told: Some(told),
        }));
        assert!(!row.apply(&BranchEvent::Confirmed), "nothing is being sent");
        assert!(row.apply(&BranchEvent::Sending(Publish {
            commit: commit(3),
            version: commit(8),
            on: commit(2),
            at: 0,
            retries: Vec::new(),
            patterns: Vec::new(),
        })));
        assert_eq!(row.untold.len(), 1);
        assert!(row.apply(&BranchEvent::Confirmed));
        assert_eq!(
            row,
            BranchRow {
                settled: Some(Settled {
                    commit: commit(3),
                    beneath: commit(8),
                }),
                ..BranchRow::default()
            }
        );
    }
}
