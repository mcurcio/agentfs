//! The ports a remote-backed volume reaches its home through
//! (docs/library/transport.md):
//! [`Remote`], the network, and [`LineObjects`], the kept repository the
//! line commits are written in and read from. A tree volume's mirrors reach
//! every other remote through the same two. `agentfs-transport`'s
//! `GitProgram` implements both over the `git` program. A push's answer is an
//! alarm label, never a verdict: whether a write to a home landed is judged
//! by reading `line` again.

use std::collections::BTreeMap;
use std::fmt;

use crate::replication::line::{LineCommit, LineValue, NotALine};
use crate::replication::{CommitId, Prefix, RemoteRef, TipOwner};

/// What a remote's answer says went wrong, for an alarm and a log line.
/// Never read to decide whether a write landed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AlarmLabel {
    /// The remote could not be reached: network, timeouts, a missing path.
    Unreachable,
    /// The remote refused the login, or none was available.
    Auth,
    /// The remote's host key or certificate failed its check.
    UntrustedHost,
    /// The remote answered with a redirect, which is never followed.
    Redirected,
    /// The remote's receive-pack does not advertise `atomic`: it cannot be a
    /// home.
    NoAtomic,
    /// A lease no longer held (`stale info`, `but expected`): another write
    /// landed first.
    SwapLost,
    /// A plain ref's update was not a fast-forward.
    NonFastForward,
    /// The atomic push failed as a whole because one of its updates did.
    AtomicFailed,
    /// A hook refused the push; its message is logged.
    HookRefused,
    /// A ref lock a killed receive-pack left refuses every write
    /// (`File exists`): an operator or the server's start removes it.
    RefLocked,
    /// The push is larger than the remote accepts.
    TooLarge,
    /// A problem on this side: the kept repository or the state area.
    Local,
}

impl AlarmLabel {
    /// The label's text: `unreachable`, `auth`, `untrusted_host`,
    /// `redirected`, `no_atomic`, `swap_lost`, `non_fast_forward`,
    /// `atomic_failed`, `hook_refused`, `ref_locked`, `too_large`, `local`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unreachable => "unreachable",
            Self::Auth => "auth",
            Self::UntrustedHost => "untrusted_host",
            Self::Redirected => "redirected",
            Self::NoAtomic => "no_atomic",
            Self::SwapLost => "swap_lost",
            Self::NonFastForward => "non_fast_forward",
            Self::AtomicFailed => "atomic_failed",
            Self::HookRefused => "hook_refused",
            Self::RefLocked => "ref_locked",
            Self::TooLarge => "too_large",
            Self::Local => "local",
        }
    }
}

impl fmt::Display for AlarmLabel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What a sent ref expects the remote to hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Expect {
    /// Created: the ref must be absent.
    Absent,
    /// A plain refspec: created, or moved forward from what the remote
    /// advertised (the client refuses anything else and sends nothing).
    Forward,
    /// The line, leased at this value: the only lease, so only `line` can be
    /// forced.
    Lease(LineValue),
}

/// One ref a push sends. Fields are private: a lease is built only by
/// [`RefUpdate::line`], which names the prefix's `line` itself.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RefUpdate {
    name: RemoteRef,
    to: CommitId,
    expect: Expect,
}

impl RefUpdate {
    /// `name` created at `to`; refused by the remote if it exists.
    pub fn create(name: RemoteRef, to: CommitId) -> Self {
        Self {
            name,
            to,
            expect: Expect::Absent,
        }
    }

    /// `name` created or moved forward to `to`.
    pub fn forward(name: RemoteRef, to: CommitId) -> Self {
        Self {
            name,
            to,
            expect: Expect::Forward,
        }
    }

    /// `prefix`'s `line` moved to `to`, leased at `was` (none: created, at
    /// the volume's create).
    pub fn line(prefix: &Prefix, to: &LineValue, was: Option<&LineValue>) -> Self {
        Self {
            name: prefix.line(),
            to: to.commit(),
            expect: was.map_or(Expect::Absent, |was| Expect::Lease(*was)),
        }
    }

    pub fn name(&self) -> &RemoteRef {
        &self.name
    }

    pub fn to(&self) -> CommitId {
        self.to
    }

    pub fn expect(&self) -> Expect {
        self.expect
    }
}

/// How much history a fetch brings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Depth {
    /// The named commits alone (a take reads `line` this way).
    One,
    /// Everything they reach that the state area lacks.
    Full,
}

/// What one push reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pushed {
    /// Every ref reported landed.
    Landed,
    /// Anything else: for a home, the caller reads `line` to judge.
    NotLanded { label: AlarmLabel, message: String },
}

/// Why a call reached no result. `message` is scrubbed of any userinfo.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RemoteFailure {
    /// None of the push's refs can have changed. Parts of it may have been
    /// sent ahead to the writer's own step refs
    /// ([`Prefix::steps`](crate::replication::Prefix::steps)), which hold no
    /// history.
    #[error("{label}: {message}")]
    NotSent { label: AlarmLabel, message: String },
    /// Something may have been sent and no answer was read.
    #[error("{label}: {message}")]
    Unknown { label: AlarmLabel, message: String },
    /// The stop cancelled the call before any of its refs could change;
    /// parts sent ahead stay, as for [`RemoteFailure::NotSent`].
    #[error("cancelled by the stop")]
    Cancelled,
}

/// A problem with the kept repository or the state area.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct LocalFailure {
    pub message: String,
}

/// Why a line commit could not be read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LineReadError {
    #[error(transparent)]
    NotALine(#[from] NotALine),
    #[error(transparent)]
    Local(#[from] LocalFailure),
}

/// One remote, as the network reaches it.
pub trait Remote {
    /// The refs the remote holds that match `patterns` (`git ls-remote`
    /// patterns), by full name.
    ///
    /// # Errors
    ///
    /// [`RemoteFailure`]: no listing was read, or the stop cancelled it.
    fn list(&mut self, patterns: &[&str]) -> Result<BTreeMap<String, CommitId>, RemoteFailure>;

    /// `refs` fetched into the state area at `depth`, in one atomic fetch;
    /// only what it lacks is downloaded.
    ///
    /// # Errors
    ///
    /// As [`Remote::list`]; a ref the remote lacks is `NotSent`.
    fn fetch(&mut self, refs: &[RemoteRef], depth: Depth) -> Result<(), RemoteFailure>;

    /// One push of `updates`, as one transaction when `atomic` (a home's
    /// always is). Only objects already durable are sent. One larger than
    /// the remote takes may have parts sent ahead of it, to the writer's own
    /// step refs ([`Prefix::steps`](crate::replication::Prefix::steps)):
    /// `updates`' refs still move in the one push.
    ///
    /// # Errors
    ///
    /// [`RemoteFailure`]: no answer was read, or the stop cancelled it
    /// before `updates`' push started.
    fn push(&mut self, updates: &[RefUpdate], atomic: bool) -> Result<Pushed, RemoteFailure>;
}

/// The kept repository of one home: where line commits are written before
/// they are recorded as pending, and read after a fetch.
pub trait LineObjects {
    /// `line` written as a commit (its message [`crate::replication::line::encode`]'s, its
    /// parents [`crate::replication::line::parents`]'), durable before this returns.
    ///
    /// # Errors
    ///
    /// [`LocalFailure`]: it could not be written or made durable.
    fn write_line(&mut self, line: &LineCommit) -> Result<LineValue, LocalFailure>;

    /// The line commit `at`, read from the kept repository or the state area.
    ///
    /// # Errors
    ///
    /// [`LineReadError`]: no such commit, or it is not a line commit.
    fn read_line(&mut self, at: CommitId) -> Result<(LineValue, LineCommit), LineReadError>;

    /// Whether `of` is `tip` or one of its ancestors, in what the kept
    /// repository and the state area hold (a commit neither holds is no
    /// ancestor).
    ///
    /// # Errors
    ///
    /// [`LocalFailure`]: the repositories could not be read.
    fn reaches(&mut self, tip: CommitId, of: CommitId) -> Result<bool, LocalFailure>;

    /// Whose commit `commit` is, by its last
    /// [`crate::volume::VOLUME_ID_TRAILER`]: read from what the kept
    /// repository and the state area hold, so a commit of a remote is
    /// fetched first ([`Remote::fetch`] at [`Depth::One`]).
    ///
    /// # Errors
    ///
    /// [`LocalFailure`]: neither holds the commit, or it could not be read.
    fn owner(&mut self, commit: CommitId) -> Result<TipOwner, LocalFailure>;
}

/// One ref a push asks a server to change, as git's `pre-receive` hook reads
/// it: one line `<old> <new> <ref>` of its input. `None` is git's all-zero
/// id: a created ref's old side, a deleted ref's new side. What the chart's
/// git server's hook (`agentfs server-hook pre-receive`) and `agentfs
/// serve-git`'s hook judge (`agentfs_replication::admit`,
/// `agentfs_patches::admit`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProposedUpdate {
    pub name: String,
    pub old: Option<CommitId>,
    pub new: Option<CommitId>,
}

impl ProposedUpdate {
    /// One line of the hook's input; `None` for anything but three words,
    /// two of them commit ids (the all-zero id read as `None`).
    pub fn parse(line: &str) -> Option<Self> {
        let side = |word: &str| -> Option<Option<CommitId>> {
            let id: CommitId = word.parse().ok()?;
            Some((id != CommitId::from_bytes([0; 20])).then_some(id))
        };
        let mut words = line.split_whitespace();
        let old = side(words.next()?)?;
        let new = side(words.next()?)?;
        let name = words.next()?.to_owned();
        words.next().is_none().then_some(Self { name, old, new })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::name::VolumeName;
    use crate::replication::line::{LineCommit, encode};
    use crate::replication::{BuiltPoint, Carried};
    use crate::volume::VolumeId;

    /// A hook's input line: two ids, the all-zero one read as none, and a
    /// name; anything else is no update.
    /// Mutation: read the all-zero id as a commit → red.
    #[test]
    fn a_hook_line_parses() {
        let a = "1".repeat(40);
        let zero = "0".repeat(40);
        let id = CommitId::from_bytes([0x11; 20]);
        let created = ProposedUpdate::parse(&format!("{zero} {a} refs/heads/main")).unwrap();
        assert_eq!(
            created,
            ProposedUpdate {
                name: "refs/heads/main".to_owned(),
                old: None,
                new: Some(id),
            }
        );
        let deleted = ProposedUpdate::parse(&format!("{a} {zero} refs/x")).unwrap();
        assert_eq!((deleted.old, deleted.new), (Some(id), None));
        for bad in [
            String::new(),
            format!("{a} {a}"),
            format!("{a} {a} refs/x extra"),
            format!("{a} nothex refs/x"),
        ] {
            assert_eq!(ProposedUpdate::parse(&bad), None, "{bad:?}");
        }
    }

    /// The one lease names the prefix's line; the other updates carry none.
    /// Mutation: build `line`'s update with `Expect::Forward` → red.
    #[test]
    fn only_the_line_is_leased() {
        let prefix = Prefix::of(&VolumeName::parse("vol-a").unwrap());
        let tips = Carried {
            at: BuiltPoint(1),
            root: CommitId::from_bytes([1; 20]),
            collisions: Vec::new(),
            rows: Vec::new(),
            verify: None,
            evidence: None,
        };
        let line = LineCommit::create(VolumeId(uuid::Uuid::nil()), tips);
        let (was, _) = LineValue::decoded(CommitId::from_bytes([2; 20]), &encode(&line)).unwrap();
        let (to, _) = LineValue::decoded(CommitId::from_bytes([3; 20]), &encode(&line)).unwrap();
        let leased = RefUpdate::line(&prefix, &to, Some(&was));
        assert_eq!(leased.name(), &prefix.line());
        assert_eq!(leased.to(), to.commit());
        assert_eq!(leased.expect(), Expect::Lease(was));
        assert_eq!(RefUpdate::line(&prefix, &to, None).expect(), Expect::Absent);
        let root = prefix.carried(crate::replication::CarriedRef::Root);
        assert_eq!(
            RefUpdate::forward(root.clone(), to.commit()).expect(),
            Expect::Forward
        );
        assert_eq!(
            RefUpdate::create(root, to.commit()).expect(),
            Expect::Absent
        );
    }
}
