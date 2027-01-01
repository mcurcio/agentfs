//! What became of each change to a files branch, told to the remote's host
//! (docs/branches.md, "On GitHub"): one thread, `tree-status-<remote>`, that
//! reads the branch as last fetched and hands its changes to a
//! [`HostStatus`]. The branch's own thread only leaves it the newest commit,
//! so a host that is slow or away holds up no landing, publish or stop: a
//! failure is a line on stderr and a later attempt, and the stop does not
//! wait for a call being made.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use agentfs_contracts::branch::{Change, FilesBranch, HostStatus, HostUntold};
use agentfs_contracts::replication::{CommitId, RemoteSpec, RetrySchedule};
use agentfs_engine::plain::{PlainError, PlainRepo};
use agentfs_replication::status;
use agentfs_transport::github::GitHub;

/// The running thread's other end; dropped, the thread ends after the call
/// it is making.
pub(crate) struct Reporter(Arc<Desk>);

/// What the branch's thread leaves for the reporter's.
#[derive(Default)]
struct Desk {
    slot: Mutex<Slot>,
    changed: Condvar,
}

#[derive(Default)]
struct Slot {
    /// The branch's newest commit, not looked at yet.
    tip: Option<CommitId>,
    stopped: bool,
}

impl Desk {
    fn slot(&self) -> MutexGuard<'_, Slot> {
        self.slot.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The commit left, once there is one and `rest` has passed; none once
    /// stopped.
    fn take(&self, rest: Duration) -> Option<CommitId> {
        let from = Instant::now();
        let mut slot = self.slot();
        loop {
            if slot.stopped {
                return None;
            }
            let left = rest.saturating_sub(from.elapsed());
            slot = if slot.tip.is_none() {
                self.changed
                    .wait(slot)
                    .unwrap_or_else(PoisonError::into_inner)
            } else if left.is_zero() {
                return slot.tip.take();
            } else {
                self.changed
                    .wait_timeout(slot, left)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0
            };
        }
    }

    /// `tip` left again, unless a newer one is there.
    fn again(&self, tip: CommitId) {
        self.slot().tip.get_or_insert(tip);
    }
}

impl Reporter {
    /// The reporter of `spec`'s files branch, whose repository is at `kept`;
    /// none where its settings name no place to tell, or one that cannot be
    /// told, which is said and costs the status alone.
    pub(crate) fn start(spec: &RemoteSpec, kept: &Path, retry: RetrySchedule) -> Option<Self> {
        let files = spec.branch.clone()?;
        let at = format!("{} {}", spec.name, files.branch);
        let started = GitHub::bind(spec)?
            .map_err(|e| e.to_string())
            .and_then(|host| {
                let name = format!("tree-status-{}", spec.name);
                Self::tells(name, Box::new(host), at.clone(), files, kept, retry)
                    .map_err(|e| e.to_string())
            });
        started
            .inspect_err(|why| eprintln!("tree StatusRefused: {at}: no change is shown: {why}"))
            .ok()
    }

    fn tells(
        name: String,
        host: Box<dyn HostStatus>,
        at: String,
        files: FilesBranch,
        kept: &Path,
        retry: RetrySchedule,
    ) -> std::io::Result<Self> {
        let desk = Arc::new(Desk::default());
        let worker = Worker {
            host,
            at,
            files,
            kept: kept.to_owned(),
            retry,
            desk: Arc::clone(&desk),
            shown: Vec::new(),
            seen: None,
        };
        std::thread::Builder::new()
            .name(name)
            .spawn(move || worker.run())?;
        Ok(Self(desk))
    }

    /// The branch was read, or published to, and is at `tip`.
    pub(crate) fn read(&self, tip: CommitId) {
        self.0.slot().tip = Some(tip);
        self.0.changed.notify_all();
    }
}

impl Drop for Reporter {
    fn drop(&mut self) {
        self.0.slot().stopped = true;
        self.0.changed.notify_all();
    }
}

/// Why the host does not show what the branch says.
#[derive(Debug, thiserror::Error)]
enum Failure {
    #[error("local: {0}")]
    Plain(#[from] PlainError),
    #[error("{0}")]
    Host(#[from] HostUntold),
}

struct Worker {
    host: Box<dyn HostStatus>,
    /// The remote and the branch, as a line names them.
    at: String,
    files: FilesBranch,
    /// The branch's repository, opened for each reading and not kept open.
    kept: PathBuf,
    retry: RetrySchedule,
    desk: Arc<Desk>,
    /// What the host was last told whole.
    shown: Vec<Change>,
    /// The commit they were read at.
    seen: Option<CommitId>,
}

impl Worker {
    fn run(mut self) {
        let mut failures = 0u32;
        let mut said = None;
        let mut rest = Duration::ZERO;
        while let Some(tip) = self.desk.take(rest) {
            match self.turn(tip) {
                Ok(()) => {
                    if said.take().is_some() {
                        eprintln!("tree StatusRecovered: {}", self.at);
                    }
                    failures = 0;
                    rest = Duration::ZERO;
                }
                Err(e) => {
                    let why = e.to_string();
                    if said.as_ref() != Some(&why) {
                        eprintln!("tree StatusFailed: {}: {why}; retried", self.at);
                        said = Some(why);
                    }
                    failures = failures.saturating_add(1);
                    let asked = match e {
                        Failure::Host(untold) => untold.retry_after,
                        Failure::Plain(_) => None,
                    };
                    rest = self.retry.delay(failures).max(asked.unwrap_or_default());
                    self.desk.again(tip);
                }
            }
        }
    }

    /// The changes the branch at `tip` tells of, shown where they differ
    /// from the last ones.
    fn turn(&mut self, tip: CommitId) -> Result<(), Failure> {
        if self.seen == Some(tip) {
            return Ok(());
        }
        let log = PlainRepo::open(&self.kept)?.told(tip, &self.files.folder)?;
        let changes = status::changes(&log.publishes, &log.waiting);
        if changes != self.shown {
            let desk = &self.desk;
            self.host.show(&changes, &|| desk.slot().stopped)?;
            self.shown = changes;
        }
        self.seen = Some(tip);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentfs_contracts::branch::{BranchVerdict, ChangeStatus, Told};
    use agentfs_contracts::name::PublishedName;
    use agentfs_contracts::paths::TreeName;
    use agentfs_replication::branch::message;
    use std::process::Command;
    use std::sync::mpsc::{Receiver, Sender, channel};

    const SOON: Duration = Duration::from_secs(20);
    const PERSON: &str = "person@example.invalid";
    const AGENTFS: &str = "agentfs@localhost";

    /// A branch in a repository of its own, its newest commit checked out.
    struct Branch(tempfile::TempDir);

    impl Branch {
        fn new() -> Self {
            let branch = Self(tempfile::tempdir().unwrap());
            branch.git(PERSON, &["init", "-q", "-b", "main"]);
            branch
        }

        fn git(&self, who: &str, args: &[&str]) -> String {
            let out = Command::new("git")
                .current_dir(self.0.path())
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .env("GIT_AUTHOR_NAME", "x")
                .env("GIT_AUTHOR_EMAIL", who)
                .env("GIT_COMMITTER_NAME", "x")
                .env("GIT_COMMITTER_EMAIL", who)
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        }

        fn commit(&self, who: &str, path: &str, message: &str) -> CommitId {
            let path = self.0.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let old = std::fs::read_to_string(&path).unwrap_or_default();
            std::fs::write(path, old + message).unwrap();
            self.git(who, &["add", "-A"]);
            self.git(who, &["commit", "-q", "-m", message]);
            self.git(who, &["rev-parse", "HEAD"]).parse().unwrap()
        }

        fn publish(&self, told: &[Told]) -> CommitId {
            let version = CommitId::from_bytes([9; 20]);
            self.commit(AGENTFS, "config/a", &message(version, told, &[]))
        }

        fn kept(&self) -> PathBuf {
            self.0.path().join(".git")
        }
    }

    fn told(commit: CommitId, verdict: BranchVerdict) -> Told {
        Told {
            commit,
            also: vec![],
            on: commit,
            verdict,
        }
    }

    /// Hands over each call, and answers it as it is told to.
    struct Host {
        calls: Sender<Vec<Change>>,
        answers: Receiver<Result<(), HostUntold>>,
    }

    impl HostStatus for Host {
        fn show(
            &mut self,
            changes: &[Change],
            _stopped: &dyn Fn() -> bool,
        ) -> Result<(), HostUntold> {
            self.calls.send(changes.to_vec()).unwrap();
            self.answers.recv().unwrap_or(Ok(()))
        }
    }

    type Answers = Sender<Result<(), HostUntold>>;

    fn reporter(branch: &Branch) -> (Reporter, Receiver<Vec<Change>>, Answers) {
        let (calls, called) = channel();
        let (answer, answers) = channel();
        let files = FilesBranch {
            branch: PublishedName::parse("main").unwrap(),
            folder: TreeName::new("config").unwrap(),
            check: Duration::from_secs(1),
            patterns: vec![],
            github_environment: None,
        };
        let retry = RetrySchedule {
            base: Duration::from_millis(1),
            cap: Duration::from_millis(1),
        };
        let host = Box::new(Host { calls, answers });
        let at = "origin main".to_owned();
        let name = "tree-status-x".to_owned();
        let reporter = Reporter::tells(name, host, at, files, &branch.kept(), retry).unwrap();
        (reporter, called, answer)
    }

    /// The branch's own commits are told: what a publish says of each, and
    /// those after it that touch the folder as waiting. A commit elsewhere, a
    /// merged branch's own commits and one a publish passed over are not.
    #[test]
    fn it_tells_what_the_branch_says_of_each_change() {
        let branch = Branch::new();
        branch.commit(PERSON, "config/old", "before agentfs");
        branch.publish(&[]);
        let landed = branch.commit(PERSON, "config/b", "one");
        let refused = branch.commit(PERSON, "config/b", "two");
        let paths = vec!["b".to_owned()];
        let publish = branch.publish(&[
            told(landed, BranchVerdict::Landed),
            told(refused, BranchVerdict::Conflict { paths }),
        ]);
        branch.commit(PERSON, "README", "elsewhere");
        branch.git(PERSON, &["checkout", "-q", "-b", "side"]);
        branch.commit(PERSON, "config/c", "a pull request's commit");
        branch.git(PERSON, &["checkout", "-q", "main"]);
        branch.git(PERSON, &["merge", "-q", "--no-ff", "-m", "Merge", "side"]);
        let tip: CommitId = branch.git(PERSON, &["rev-parse", "HEAD"]).parse().unwrap();

        let (reporter, called, answer) = reporter(&branch);
        answer.send(Ok(())).unwrap();
        reporter.read(tip);
        let told_now = called.recv_timeout(SOON).unwrap();
        let commits: Vec<CommitId> = told_now.iter().map(|change| change.commit).collect();
        assert_eq!(commits, [landed, refused, tip]);
        assert_eq!(told_now[0].status, ChangeStatus::Live { told_by: publish });
        assert!(
            matches!(&told_now[1].status, ChangeStatus::Refused { why, .. } if why.contains("\"b\""))
        );
        assert_eq!(told_now[2].status, ChangeStatus::Waiting);

        // A publish with nothing to tell about it asks the host nothing.
        let last = branch.publish(&[told(tip, BranchVerdict::Landed)]);
        answer.send(Ok(())).unwrap();
        reporter.read(last);
        let told_now = called.recv_timeout(SOON).unwrap();
        assert_eq!(told_now[2].status, ChangeStatus::Live { told_by: last });
        reporter.read(branch.publish(&[]));
        assert!(called.recv_timeout(Duration::from_millis(300)).is_err());
    }

    /// A host that fails is told again, all of it; one that hangs holds up
    /// neither the branch's thread nor the stop, and is called no more.
    #[test]
    fn a_host_that_fails_or_hangs_holds_up_nothing() {
        let branch = Branch::new();
        branch.publish(&[]);
        let first = branch.commit(PERSON, "config/b", "one");
        let (reporter, called, answer) = reporter(&branch);
        let untold = HostUntold {
            why: "away".into(),
            retry_after: None,
        };
        answer.send(Err(untold)).unwrap();
        reporter.read(first);
        let once = called.recv_timeout(SOON).unwrap();
        // Hangs: no answer is given to the second call.
        assert_eq!(called.recv_timeout(SOON).unwrap(), once);
        let begun = Instant::now();
        let second = branch.commit(PERSON, "config/b", "two");
        reporter.read(second);
        drop(reporter);
        assert!(begun.elapsed() < SOON);
        answer.send(Ok(())).unwrap();
        assert!(called.recv_timeout(SOON).is_err(), "called once stopped");
    }
}
