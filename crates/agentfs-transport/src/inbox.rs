//! A volume's inbox as a producer pushes to it (docs/patches.md,
//! "Submitting"): the inbox numbers a remote lists, the lease a `--replace N` or a
//! `--skip N` takes on what it lists (or on a gap's absence), and the push of
//! a tip to the next free number, leased on the number not existing, the
//! next tried when another submitter took it first. It knows no layout: the
//! tip is the caller's. `agentfs patch submit` and the files bridge's volume
//! side (`agentfs_service::bridge`) both push through it, with `git` in the
//! producer's own repository and that repository's credentials.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use agentfs_contracts::patches::PatchNumber;
use agentfs_contracts::replication::Prefix;

/// How many inbox numbers a push tries when other submitters take the next
/// one first.
pub const ATTEMPTS: u32 = 10;

/// Why a push to the inbox failed. The texts name the remote as given: a
/// caller that prints them drops any URL's credentials first.
#[derive(Debug, thiserror::Error)]
pub enum InboxError {
    /// `git` could not be started or fed.
    #[error("{doing} git: {source}")]
    Io {
        doing: &'static str,
        source: std::io::Error,
    },
    /// `git` refused: the command and its stderr.
    #[error("git {command}: {stderr}")]
    Git { command: String, stderr: String },
    #[error("{0} is not a patch number")]
    NotAPatchNumber(u64),
    /// `--replace N` or `--skip N` of a number the remote does not list and
    /// that is no gap.
    #[error("patch {number} is not queued on {remote} and is no gap (the next number is {next})")]
    NotQueued {
        number: PatchNumber,
        remote: String,
        next: u64,
    },
    /// The leased number moved on the remote before the push.
    #[error("patch {number} moved on {remote} meanwhile")]
    Moved { number: PatchNumber, remote: String },
    #[error("other submitters took {ATTEMPTS} inbox numbers first: submit again")]
    Taken,
    #[error("the inbox's numbers are used up")]
    UsedUp,
}

/// `git` in a producer's repository, with that repository's configuration
/// (its credential helper among it).
#[derive(Debug, Clone)]
pub struct Producer {
    repo: PathBuf,
}

impl Producer {
    pub fn new(repo: impl Into<PathBuf>) -> Self {
        Self { repo: repo.into() }
    }

    /// The repository `git -C` runs in.
    pub fn repo(&self) -> &Path {
        &self.repo
    }

    /// `git -C <repo> args`, with `index` as its index and `stdin` fed to
    /// it: its stdout, trimmed.
    ///
    /// # Errors
    ///
    /// [`InboxError::Io`]; [`InboxError::Git`] when it exits non-zero.
    pub fn git(
        &self,
        args: &[&str],
        index: Option<&Path>,
        stdin: &[u8],
    ) -> Result<String, InboxError> {
        let out = self.output(args, index, stdin)?;
        if !out.status.success() {
            return Err(InboxError::Git {
                command: args.join(" "),
                stderr: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            });
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }

    /// `git -C <repo> args` as [`Producer::git`] runs it: its output,
    /// whatever its status.
    ///
    /// # Errors
    ///
    /// [`InboxError::Io`].
    pub fn output(
        &self,
        args: &[&str],
        index: Option<&Path>,
        stdin: &[u8],
    ) -> Result<Output, InboxError> {
        self.output_with(args, index, &[], stdin)
    }

    /// [`Producer::output`] with `env` set for `git` too: an author's and a
    /// committer's identity and dates, for a commit made the same way
    /// wherever it is made.
    ///
    /// # Errors
    ///
    /// [`InboxError::Io`].
    pub fn output_with(
        &self,
        args: &[&str],
        index: Option<&Path>,
        env: &[(&str, &str)],
        stdin: &[u8],
    ) -> Result<Output, InboxError> {
        let io = |doing| move |source| InboxError::Io { doing, source };
        let mut command = Command::new("git");
        command.arg("-C").arg(&self.repo).args(args);
        if let Some(index) = index {
            command.env("GIT_INDEX_FILE", index);
        }
        command.envs(env.iter().copied());
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(io("running"))?;
        if let Some(mut input) = child.stdin.take() {
            input.write_all(stdin).map_err(io("writing to"))?;
        }
        child.wait_with_output().map_err(io("running"))
    }

    /// The commit `rev` names.
    ///
    /// # Errors
    ///
    /// [`InboxError::Git`] when it names none.
    pub fn commit(&self, rev: &str) -> Result<String, InboxError> {
        self.git(
            &[
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{rev}^{{commit}}"),
            ],
            None,
            b"",
        )
    }

    /// Each ref under `pattern` the remote lists: `(name, oid)`.
    ///
    /// # Errors
    ///
    /// [`InboxError`]: `git ls-remote` failed.
    pub fn listed(&self, remote: &str, pattern: &str) -> Result<Vec<(String, String)>, InboxError> {
        let out = self.git(&["ls-remote", "--refs", remote, pattern], None, b"")?;
        Ok(out
            .lines()
            .filter_map(|line| {
                let (oid, name) = line.split_once('\t')?;
                Some((name.to_owned(), oid.to_owned()))
            })
            .collect())
    }
}

/// The inbox numbers one remote lists for one volume.
#[derive(Debug, Clone)]
pub struct Queued {
    remote: String,
    prefix: Prefix,
    listed: Vec<(String, String)>,
    last: u64,
}

/// A number a push is leased on: replaced on the tip the remote listed, or
/// filled where the remote lists none (a gap).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lease {
    pub number: PatchNumber,
    /// The tip listed, empty for a gap.
    expect: String,
}

impl Lease {
    /// A lease of `number` on `tip`, whatever a listing showed: a withdrawal
    /// replaces only the tip it withdraws.
    pub fn on(number: PatchNumber, tip: &str) -> Self {
        Self {
            number,
            expect: tip.to_owned(),
        }
    }
}

impl Queued {
    /// Every `inbox/<n>` of `prefix` that `remote` lists.
    ///
    /// # Errors
    ///
    /// [`InboxError`]: the remote could not be listed.
    pub fn list(producer: &Producer, remote: &str, prefix: &Prefix) -> Result<Self, InboxError> {
        let under = prefix.inbox_refs();
        let listed = producer.listed(remote, &format!("{under}*"))?;
        let last = listed
            .iter()
            .filter_map(|(name, _)| name.strip_prefix(&under))
            .filter_map(|n| n.parse::<PatchNumber>().ok())
            .max()
            .map_or(0, PatchNumber::get);
        Ok(Self {
            remote: remote.to_owned(),
            prefix: prefix.clone(),
            listed,
            last,
        })
    }

    /// The highest number listed, 0 for none.
    pub fn last(&self) -> u64 {
        self.last
    }

    /// The tip the remote lists at `number`.
    pub fn tip(&self, number: PatchNumber) -> Option<&str> {
        let name = self.prefix.inbox(number);
        self.listed
            .iter()
            .find(|(listed, _)| listed == name.as_str())
            .map(|(_, oid)| oid.as_str())
    }

    /// The lease of `--replace n` or `--skip n`: on the tip listed, or on
    /// absence for a number below the next that is not listed.
    ///
    /// # Errors
    ///
    /// [`InboxError::NotAPatchNumber`]; [`InboxError::NotQueued`] for a
    /// number neither listed nor a gap.
    pub fn lease(&self, n: u64) -> Result<Lease, InboxError> {
        let number = PatchNumber::new(n).ok_or(InboxError::NotAPatchNumber(n))?;
        match self.tip(number) {
            Some(oid) => Ok(Lease {
                number,
                expect: oid.to_owned(),
            }),
            None if n < self.last => Ok(Lease {
                number,
                expect: String::new(),
            }),
            None => Err(InboxError::NotQueued {
                number,
                remote: self.remote.clone(),
                next: self.last + 1,
            }),
        }
    }

    /// `tip` pushed to the inbox: at the lease's number, leased; else at the
    /// next free number, trying the next while other submitters take them
    /// first, at most [`ATTEMPTS`]. The number it took.
    ///
    /// # Errors
    ///
    /// [`InboxError::Moved`] when the lease is refused;
    /// [`InboxError::Taken`] after [`ATTEMPTS`] numbers taken first;
    /// [`InboxError::Git`] for any other refusal.
    pub fn push(
        &self,
        producer: &Producer,
        tip: &str,
        lease: Option<&Lease>,
    ) -> Result<PatchNumber, InboxError> {
        if let Some(lease) = lease {
            let name = self.prefix.inbox(lease.number);
            return if push(producer, &self.remote, tip, name.as_str(), &lease.expect)? {
                Ok(lease.number)
            } else {
                Err(InboxError::Moved {
                    number: lease.number,
                    remote: self.remote.clone(),
                })
            };
        }
        for next in (self.last + 1..).take(ATTEMPTS as usize) {
            let number = PatchNumber::new(next).ok_or(InboxError::UsedUp)?;
            let name = self.prefix.inbox(number);
            if push(producer, &self.remote, tip, name.as_str(), "")? {
                return Ok(number);
            }
        }
        Err(InboxError::Taken)
    }
}

/// Pushes `tip` to `name` on `remote`, leased on `expect` (empty: the ref
/// must not exist). `false` when the lease is refused, here or at the
/// remote's lock ([`lease_refused`]).
///
/// # Errors
///
/// [`InboxError::Git`] for any other refusal.
pub fn push(
    producer: &Producer,
    remote: &str,
    tip: &str,
    name: &str,
    expect: &str,
) -> Result<bool, InboxError> {
    let lease = format!("--force-with-lease={name}:{expect}");
    let refspec = format!("{tip}:{name}");
    let args = ["push", "--porcelain", &lease, remote, &refspec];
    let out = producer.output(&args, None, b"")?;
    if out.status.success() {
        return Ok(true);
    }
    if lease_refused(
        &String::from_utf8_lossy(&out.stdout),
        &String::from_utf8_lossy(&out.stderr),
        name,
    ) {
        return Ok(false);
    }
    Err(InboxError::Git {
        command: args.join(" "),
        stderr: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
    })
}

/// Whether `git push --porcelain` says `name` was taken first. Its stdout
/// line for `name` is `!\t<src>:<name>\t<summary>`, where the summary is
/// git's local refusal, `[rejected] (<why>)` (a stale lease or a ref that
/// moved), or the remote's, `[remote rejected] (<why>)`. A remote that
/// could not lock a ref another push made or moved after git's check says
/// `(failed to update ref)`, and why only on `stderr`: `remote: error:
/// cannot lock ref '<name>': reference already exists` or `... is at <a>
/// but expected <b>`. Any other remote refusal (a hook's, no rights, a
/// full disk) is not a lost race.
pub fn lease_refused(stdout: &str, stderr: &str, name: &str) -> bool {
    let locked_first = || {
        let lock = format!("cannot lock ref '{name}': ");
        stderr.lines().any(|line| {
            line.split_once(&lock).is_some_and(|(_, why)| {
                why.starts_with("reference already exists") || why.contains(" but expected ")
            })
        })
    };
    stdout.lines().any(|line| {
        let mut fields = line.split('\t');
        fields.next() == Some("!")
            && fields
                .next()
                .and_then(|spec| spec.rsplit_once(':'))
                .is_some_and(|(_, dst)| dst == name)
            && fields.next().is_some_and(|summary| {
                summary.starts_with("[rejected]")
                    || (summary.starts_with("[remote rejected]") && locked_first())
            })
    })
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use agentfs_contracts::name::VolumeName;

    use super::*;

    fn git(args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .env("GIT_AUTHOR_NAME", "p")
            .env("GIT_AUTHOR_EMAIL", "p@example.invalid")
            .env("GIT_COMMITTER_NAME", "p")
            .env("GIT_COMMITTER_EMAIL", "p@example.invalid")
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    /// A bare remote, a producer repository and three commits in it.
    fn setup(dir: &Path) -> (PathBuf, Producer, [String; 3]) {
        let remote = dir.join("remote.git");
        let repo = dir.join("producer");
        git(&["init", "-q", "--bare", remote.to_str().unwrap()]);
        git(&["init", "-q", repo.to_str().unwrap()]);
        let tree = git(&["-C", repo.to_str().unwrap(), "mktree"]);
        let commit = |m: &str| git(&["-C", repo.to_str().unwrap(), "commit-tree", &tree, "-m", m]);
        let commits = [commit("first"), commit("second"), commit("third")];
        (remote, Producer::new(repo), commits)
    }

    /// Two submitters race for one number: the loser's leased push of a
    /// ref that now exists is a refused lease (`false`), read from git's
    /// porcelain stdout, so it tries the next number.
    #[test]
    fn a_lost_race_for_a_number_is_a_refused_lease() {
        let dir = tempfile::tempdir().unwrap();
        let (remote, producer, [first, second, third]) = setup(dir.path());
        let remote = remote.to_str().unwrap();
        let name = "refs/agentfs/v/v0/inbox/0000000001";
        assert!(push(&producer, remote, &first, name, "").unwrap());
        assert!(!push(&producer, remote, &second, name, "").unwrap());
        assert!(
            push(
                &producer,
                remote,
                &second,
                "refs/agentfs/v/v0/inbox/0000000002",
                ""
            )
            .unwrap()
        );
        assert!(push(&producer, "/nonexistent/remote.git", &first, name, "").is_err());
        // Another push makes or moves the ref after git's lease check and
        // before the remote's lock (the remote's `update` hook does it
        // here): the remote refuses to lock it, which is a lost race too.
        let hook = Path::new(remote).join("hooks/update");
        std::fs::write(
            &hook,
            format!("#!/bin/sh\nexec git update-ref \"$1\" {first}\n"),
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        let made = "refs/agentfs/v/v0/inbox/0000000003";
        assert!(!push(&producer, remote, &second, made, "").unwrap());
        let moved = "refs/agentfs/v/v0/inbox/0000000002";
        assert!(!push(&producer, remote, &third, moved, &second).unwrap());
    }

    /// Numbering: the next free number, a replace leased on its listed tip,
    /// a gap filled, and a number neither listed nor a gap refused.
    #[test]
    fn numbers_are_taken_in_order_and_leases_hold() {
        let dir = tempfile::tempdir().unwrap();
        let (remote, producer, [first, second, third]) = setup(dir.path());
        let remote = remote.to_str().unwrap();
        let prefix = Prefix::of(&VolumeName::parse("v").unwrap());
        let number = |n| PatchNumber::new(n).unwrap();
        let queued = Queued::list(&producer, remote, &prefix).unwrap();
        assert_eq!(queued.last(), 0);
        assert_eq!(queued.push(&producer, &first, None).unwrap(), number(1));
        // A stale listing tries 1, finds it taken, and takes 2.
        assert_eq!(queued.push(&producer, &second, None).unwrap(), number(2));
        let queued = Queued::list(&producer, remote, &prefix).unwrap();
        assert_eq!(queued.last(), 2);
        assert_eq!(queued.tip(number(1)), Some(first.as_str()));
        let lease = queued.lease(1).unwrap();
        assert_eq!(
            queued.push(&producer, &third, Some(&lease)).unwrap(),
            number(1)
        );
        // The same lease again: the tip moved meanwhile.
        assert!(matches!(
            queued.push(&producer, &second, Some(&lease)),
            Err(InboxError::Moved { .. })
        ));
        assert!(matches!(
            queued.lease(3),
            Err(InboxError::NotQueued { next: 3, .. })
        ));
        assert!(matches!(
            queued.lease(0),
            Err(InboxError::NotAPatchNumber(0))
        ));
        // A gap: 4 queued, 3 missing.
        git(&[
            "-C",
            producer.repo().to_str().unwrap(),
            "push",
            "-q",
            remote,
            &format!("{first}:{}", prefix.inbox(number(4)).as_str()),
        ]);
        let queued = Queued::list(&producer, remote, &prefix).unwrap();
        let gap = queued.lease(3).unwrap();
        assert_eq!(
            queued.push(&producer, &first, Some(&gap)).unwrap(),
            number(3)
        );
        assert_eq!(
            queued.lease(5).unwrap_err().to_string(),
            format!(
                "patch 0000000005 is not queued on {remote} and is no gap (the next number is 5)"
            )
        );
    }

    /// What git 2.47's `push --porcelain` prints, on stdout and stderr.
    #[test]
    fn a_remote_refusal_is_not_a_lost_race() {
        let name = "refs/x/1";
        assert!(lease_refused(
            "To r\n!\tHEAD:refs/x/1\t[rejected] (stale info)\nDone\n",
            "error: failed to push some refs to 'r'\n",
            name
        ));
        // A hook's refusal, or no rights.
        assert!(!lease_refused(
            "To r\n!\tHEAD:refs/x/1\t[remote rejected] (hook declined)\nDone\n",
            "remote: no\nerror: failed to push some refs to 'r'\n",
            name
        ));
        // Another push made or moved the ref between git's check and the
        // remote's lock: a lost race, so the next number is tried.
        let refused = "To r\n!\tHEAD:refs/x/1\t[remote rejected] (failed to update ref)\nDone\n";
        assert!(lease_refused(
            refused,
            "remote: error: cannot lock ref 'refs/x/1': reference already exists        \n\
             error: failed to push some refs to 'r'\n",
            name
        ));
        assert!(lease_refused(
            refused,
            "remote: error: cannot lock ref 'refs/x/1': is at bf5d29f7 but expected 5f67e64b        \n\
             error: failed to push some refs to 'r'\n",
            name
        ));
        // A ref update that failed for another reason (a full disk).
        assert!(!lease_refused(
            refused,
            "remote: error: unable to write file refs/x/1.lock: No space left on device\n",
            name
        ));
        // Another ref's lock.
        assert!(!lease_refused(
            refused,
            "remote: error: cannot lock ref 'refs/x/10': reference already exists\n",
            name
        ));
        assert!(!lease_refused(
            "!\tHEAD:refs/x/2\t[rejected] (stale info)\n",
            "",
            name
        ));
    }
}
