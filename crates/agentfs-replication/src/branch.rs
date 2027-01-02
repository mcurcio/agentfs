//! What a files branch needs next (docs/branches.md): one pure decision over
//! the volume's record of the branch ([`BranchRow`]), what the branch holds
//! ([`Tip`]) and what the live files are. The service's driver reads the
//! facts and carries out one [`Step`] at a time; nothing here talks to a
//! remote or a store. Every step can be taken again after a crash: a publish
//! is recorded before it is pushed, whether it arrived is read from the
//! branch, never from the push's answer, and a commit is settled in the same
//! journal step that lands or refuses it.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use agentfs_contracts::branch::{
    BranchEvent, BranchRow, BranchVerdict, Place, Publish, RETRY, Settled, Since, Tip, Told,
    Unsettled,
};
use agentfs_contracts::replication::CommitId;

/// The line of a publish's message that tells one commit's verdict.
const VERDICT: &str = "Agentfs-Verdict: ";

/// A landed commit's verdict there.
const LANDED: &str = "landed";

/// Why nothing is done to the branch until someone acts on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// The branch does not exist.
    NoBranch,
    /// The folder holds files this volume did not publish.
    FolderTaken,
    /// The branch was rewritten: the last settled commit is not in it, and
    /// the folder still is.
    Rewritten,
}

impl Stop {
    /// The reason, as a log line and the status say it.
    pub fn describe(self) -> &'static str {
        match self {
            Self::NoBranch => "the branch does not exist; create it with one commit",
            Self::FolderTaken => {
                "the folder already holds files this volume did not publish; remove them from \
                 the branch or name another folder"
            }
            Self::Rewritten => {
                "the branch was rewritten and no longer holds the last commit this volume \
                 settled; restore it, or remove the folder from the branch to start over"
            }
        }
    }
}

/// The one next thing to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// A change taken from the branch is queued for the root: its take
    /// settles it.
    Wait,
    /// Record this branch and folder, everything about another one dropped.
    Place,
    /// Read the branch, then decide again.
    Read,
    /// Record that the publish being sent arrived.
    Confirm,
    /// Record that the publish being sent can no longer arrive.
    Drop,
    /// Push the recorded publish, again if it was pushed before.
    Send(Publish),
    /// Judge this commit against what is live.
    Judge(Unsettled),
    /// Record the last settled commit as gone.
    StartOver,
    /// Make and record a publish of the live files on this commit.
    Publish {
        on: CommitId,
    },
    /// The branch shows the live files and every verdict.
    Idle,
    Stopped(Stop),
}

/// The next step for `row`'s branch at `place`. `queued`: a change taken
/// from it waits for the root's take. `tip` is none until the branch was
/// read, and `Some(None)` where it does not exist. `shown`: the last settled
/// commit's folder holds exactly the live files.
pub fn next(
    row: &BranchRow,
    place: &Place,
    queued: bool,
    tip: Option<Option<&Tip>>,
    shown: bool,
) -> Step {
    if queued {
        return Step::Wait;
    }
    if row.place.as_ref() != Some(place) {
        return Step::Place;
    }
    let tip = match tip {
        None => return Step::Read,
        Some(None) => return Step::Stopped(Stop::NoBranch),
        Some(Some(tip)) => tip,
    };
    if let Some(sending) = &row.sending {
        return if tip.sent {
            Step::Confirm
        } else if tip.commit == sending.on {
            Step::Send(sending.clone())
        } else {
            Step::Drop
        };
    }
    let publish = Step::Publish { on: tip.commit };
    if row.settled.is_none() {
        return if tip.folder {
            Step::Stopped(Stop::FolderTaken)
        } else {
            publish
        };
    }
    match &tip.since {
        Since::Commit(unsettled) => Step::Judge(unsettled.clone()),
        Since::Gone if tip.folder => Step::Stopped(Stop::Rewritten),
        Since::Gone => Step::StartOver,
        Since::Nothing if shown && row.untold.is_empty() => Step::Idle,
        Since::Nothing => publish,
    }
}

/// What a commit being judged did to the folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Did {
    /// It is no change to the folder.
    Elsewhere,
    /// It changed the folder, and nothing of that can be recorded: `lost`
    /// are the paths agentfs cannot record or the branch does not show, none
    /// where the change comes to nothing in the end.
    Unrecordable { lost: Vec<String> },
}

/// How a commit that leaves no change to queue settles; none when no commit
/// is settled yet, which [`next`] never judges on. What it stands for stays
/// what the last settled commit stood for: history gained nothing.
pub fn settled_without_change(
    row: &BranchRow,
    judged: &Unsettled,
    did: Did,
) -> Option<BranchEvent> {
    let last = row.settled?;
    let verdict = match did {
        Did::Elsewhere => None,
        Did::Unrecordable { lost } if lost.is_empty() => Some(BranchVerdict::Landed),
        Did::Unrecordable { lost } => Some(BranchVerdict::Unsupported { paths: lost }),
    };
    Some(BranchEvent::Settled {
        settled: Settled {
            commit: judged.commit,
            beneath: last.beneath,
        },
        told: verdict.map(|verdict| Told {
            commit: judged.commit,
            also: judged.also.clone(),
            on: last.commit,
            verdict,
        }),
    })
}

/// The name of the branch that holds a refused `commit` again, to try again
/// from.
pub fn retry_branch(commit: CommitId) -> String {
    format!("{RETRY}{commit}")
}

/// A publish's message: its `place`, what it shows, the verdict on each
/// commit `untold` names, and the retry branch of each one in `retries`.
pub fn message(place: &Place, version: CommitId, untold: &[Told], retries: &[CommitId]) -> String {
    let mut held = untold.iter().filter(|told| told.verdict.held());
    let mut text = match (held.next(), held.next()) {
        (None, _) => String::from("Publish the live files\n"),
        (Some(told), None) => format!("Refuse {}, nothing of it landed\n", short(told.commit)),
        (Some(_), Some(_)) => String::from("Refuse several changes, nothing of them landed\n"),
    };
    for told in untold.iter().filter(|told| told.verdict.held()) {
        let (why, paths) = match &told.verdict {
            BranchVerdict::Landed => continue,
            BranchVerdict::Conflict { paths } => (
                "changed what the live files had changed too since, in",
                paths,
            ),
            BranchVerdict::Unsupported { paths } => (
                "holds paths agentfs cannot record, or this branch does not show:",
                paths,
            ),
        };
        text.push_str(&format!("\n{} {why} {}.", told.commit, list(paths)));
        if retries.contains(&told.commit) {
            text.push_str(&format!("\nTry again: {}", retry_branch(told.commit)));
        }
        text.push('\n');
    }
    text.push_str(&format!("\n{}\n", place_line(place)));
    text.push_str(&format!("Agentfs-Shows: {version}\n"));
    for told in untold {
        let verdict = match &told.verdict {
            BranchVerdict::Landed => LANDED,
            BranchVerdict::Conflict { .. } => "held conflict",
            BranchVerdict::Unsupported { .. } => "held unsupported",
        };
        for commit in core::iter::once(&told.commit).chain(&told.also) {
            text.push_str(&format!("{VERDICT}{commit} {verdict}\n"));
        }
    }
    text
}

/// The line of a publish's message that names its branch and folder, as git
/// names a path of a branch.
fn place_line(place: &Place) -> String {
    let at = format!("{}:{}", place.branch, place.folder);
    format!("Agentfs-Place: {}", at.escape_debug())
}

/// Whether `message` is of a publish to `place`'s branch and folder. Another
/// volume's, or one merged in from another branch, tells nothing of what
/// became of a change here.
pub fn publishes(message: &str, place: &Place) -> bool {
    let line = place_line(place);
    message.lines().any(|at| at == line)
}

/// The verdicts a publish's `message` tells, as [`message`] wrote them: each
/// commit, and why it was refused, none where it landed.
pub fn verdicts(message: &str) -> Vec<(CommitId, Option<String>)> {
    let why = |commit: &str| {
        message
            .lines()
            .find_map(|line| line.strip_prefix(commit)?.strip_prefix(' '))
    };
    let verdict = |line: &str| {
        let (commit, verdict) = line.strip_prefix(VERDICT)?.split_once(' ')?;
        let held = match verdict {
            LANDED => None,
            held => Some(String::from(why(commit).unwrap_or(held))),
        };
        Some((commit.parse().ok()?, held))
    };
    message.lines().filter_map(verdict).collect()
}

/// A commit's first digits.
fn short(commit: CommitId) -> String {
    format!("{commit}").chars().take(10).collect()
}

/// `paths` quoted, so a name with a newline cannot write a line of its own.
fn list(paths: &[String]) -> String {
    let quoted: Vec<String> = paths.iter().map(|path| format!("{path:?}")).collect();
    quoted.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(n: u8) -> CommitId {
        CommitId::from_bytes([n; 20])
    }

    fn place() -> Place {
        Place {
            remote: "origin".into(),
            branch: "main".into(),
            folder: "config".into(),
        }
    }

    /// A row that settled commit 1, standing for version 101.
    fn settled() -> BranchRow {
        BranchRow {
            place: Some(place()),
            settled: Some(Settled {
                commit: c(1),
                beneath: c(101),
            }),
            ..BranchRow::default()
        }
    }

    fn sending() -> Publish {
        Publish {
            commit: c(2),
            version: c(102),
            on: c(1),
            at: 0,
            retries: vec![],
            patterns: vec![],
        }
    }

    fn tip(commit: u8, since: Since) -> Tip {
        Tip {
            commit: c(commit),
            folder: true,
            sent: false,
            since,
        }
    }

    fn step(row: &BranchRow, tip: &Tip, shown: bool) -> Step {
        next(row, &place(), false, Some(Some(tip)), shown)
    }

    #[test]
    fn a_queued_change_waits_and_a_new_place_is_recorded_before_any_read() {
        let row = settled();
        assert_eq!(next(&row, &place(), true, None, false), Step::Wait);
        assert_eq!(next(&row, &place(), false, None, false), Step::Read);
        let elsewhere = Place {
            folder: "other".into(),
            ..place()
        };
        assert_eq!(next(&row, &elsewhere, false, None, false), Step::Place);
        let none = next(&row, &place(), false, Some(None), false);
        assert_eq!(none, Step::Stopped(Stop::NoBranch));
    }

    #[test]
    fn a_recorded_publish_is_sent_until_the_branch_answers() {
        let row = BranchRow {
            sending: Some(sending()),
            ..settled()
        };
        assert_eq!(
            step(&row, &tip(1, Since::Nothing), false),
            Step::Send(sending())
        );
        // It arrived, whoever wrote over it since.
        let over = Tip {
            sent: true,
            ..tip(3, Since::Nothing)
        };
        assert_eq!(step(&row, &over, false), Step::Confirm);
        // The branch moved: it can never fast-forward again.
        let moved = tip(
            3,
            Since::Commit(Unsettled {
                commit: c(3),
                also: vec![],
            }),
        );
        assert_eq!(step(&row, &moved, false), Step::Drop);
    }

    #[test]
    fn a_first_publish_never_takes_a_folder_someone_else_filled() {
        let row = BranchRow {
            settled: None,
            ..settled()
        };
        assert_eq!(
            step(&row, &tip(9, Since::Nothing), false),
            Step::Stopped(Stop::FolderTaken)
        );
        let free = Tip {
            folder: false,
            ..tip(9, Since::Nothing)
        };
        assert_eq!(step(&row, &free, false), Step::Publish { on: c(9) });
    }

    #[test]
    fn others_commits_are_judged_before_anything_is_published() {
        let unsettled = Unsettled {
            commit: c(3),
            also: vec![],
        };
        let at = tip(4, Since::Commit(unsettled.clone()));
        assert_eq!(step(&settled(), &at, false), Step::Judge(unsettled));
    }

    #[test]
    fn a_publish_follows_a_change_or_a_verdict_and_nothing_else() {
        let at = tip(1, Since::Nothing);
        assert_eq!(step(&settled(), &at, true), Step::Idle);
        assert_eq!(step(&settled(), &at, false), Step::Publish { on: c(1) });
        let mut row = settled();
        row.untold.push(Told {
            commit: c(1),
            also: vec![],
            on: c(8),
            verdict: BranchVerdict::Landed,
        });
        assert_eq!(step(&row, &at, true), Step::Publish { on: c(1) });
    }

    #[test]
    fn a_rewritten_branch_stops_and_an_emptied_one_starts_over() {
        let gone = tip(9, Since::Gone);
        assert_eq!(
            step(&settled(), &gone, true),
            Step::Stopped(Stop::Rewritten)
        );
        let emptied = Tip {
            folder: false,
            ..gone
        };
        assert_eq!(step(&settled(), &emptied, true), Step::StartOver);
    }

    #[test]
    fn a_commit_with_nothing_to_queue_settles_on_what_was_beneath() {
        let judged = Unsettled {
            commit: c(3),
            also: vec![c(4)],
        };
        let verdict = |did| match settled_without_change(&settled(), &judged, did) {
            Some(BranchEvent::Settled { settled, told }) => {
                assert_eq!(
                    settled,
                    Settled {
                        commit: c(3),
                        beneath: c(101)
                    }
                );
                told.map(|told| {
                    assert_eq!((told.on, told.also.as_slice()), (c(1), &[c(4)][..]));
                    told.verdict
                })
            }
            other => panic!("{other:?}"),
        };
        assert_eq!(verdict(Did::Elsewhere), None);
        assert_eq!(
            verdict(Did::Unrecordable { lost: vec![] }),
            Some(BranchVerdict::Landed)
        );
        assert_eq!(
            verdict(Did::Unrecordable {
                lost: vec!["a".into()]
            }),
            Some(BranchVerdict::Unsupported {
                paths: vec!["a".into()]
            })
        );
    }

    #[test]
    fn a_message_tells_every_verdict_and_names_only_branches_that_exist() {
        let told = [
            Told {
                commit: c(3),
                also: vec![c(4)],
                on: c(1),
                verdict: BranchVerdict::Conflict {
                    paths: vec!["a\nAgentfs-Verdict: x landed".into()],
                },
            },
            Told {
                commit: c(5),
                also: vec![],
                on: c(3),
                verdict: BranchVerdict::Landed,
            },
        ];
        let text = message(&place(), c(9), &told, &[c(3)]);
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines[0].starts_with("Refuse 0303030303"), "{text}");
        assert!(text.contains(&format!("Try again: agentfs-retry/{}", c(3))));
        let verdicts: Vec<&&str> = lines
            .iter()
            .filter(|line| line.starts_with("Agentfs-Verdict: "))
            .collect();
        assert_eq!(
            verdicts,
            [
                &&*format!("Agentfs-Verdict: {} held conflict", c(3)),
                &&*format!("Agentfs-Verdict: {} held conflict", c(4)),
                &&*format!("Agentfs-Verdict: {} landed", c(5)),
            ]
        );
        let why = "changed what the live files had changed too since, in";
        assert_eq!(
            super::verdicts(&text),
            [
                (
                    c(3),
                    Some(format!("{why} \"a\\nAgentfs-Verdict: x landed\"."))
                ),
                (c(4), Some("held conflict".into())),
                (c(5), None),
            ]
        );
        assert!(publishes(&text, &place()));
        for other in [("main", "other"), ("staging", "config")] {
            let other = Place {
                branch: other.0.into(),
                folder: other.1.into(),
                ..place()
            };
            assert!(!publishes(&text, &other), "{other:?}");
        }
        assert!(!message(&place(), c(9), &told, &[]).contains("Try again"));
        assert!(message(&place(), c(9), &[], &[]).starts_with("Publish the live files\n"));
    }
}
