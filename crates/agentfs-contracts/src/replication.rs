//! Replication's contract (docs/remotes.md): how a volume's record is named on a
//! remote, the one port a remote is reached through, and what one attempt
//! settled. Every remote gets the volume's record under its prefix,
//! `refs/agentfs/<volume>/v<MAJOR>/` and `refs/notes/agentfs/<volume>/v<MAJOR>/`;
//! a remote with a published name also gets the root as the plain branch
//! `refs/heads/<published name>`. A ref is only created or fast-forwarded: no
//! value here can say "delete" or "force".
//!
//! Bodies marked unimplemented are filled by M4's slice S1
//! (`.claude/handoff/m4-pages.md`).

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::name::{PublishedName, RemoteName, VolumeName};
use crate::tree::{ForkId, TreeId};
use crate::volume::VolumeId;

/// The release major, a level of every prefix: history stays compatible
/// within a major (the owner, 2026-11-02), so another major's refs are never
/// read, moved or deleted.
pub const MAJOR: &str = env!("CARGO_PKG_VERSION_MAJOR");

/// A commit's id, as git names it (SHA-1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CommitId([u8; 20]);

impl CommitId {
    pub const fn from_bytes(bytes: [u8; 20]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; 20] {
        &self.0
    }
}

/// 40 lower-case hex digits. Unimplemented until S1.
impl std::fmt::Display for CommitId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let _ = f;
        unimplemented!("M4 S1: CommitId's text")
    }
}

/// Text that is not 40 hex digits.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0:?} is not a commit id: 40 hex digits")]
pub struct NotACommitId(pub String);

/// 40 hex digits, either case. Unimplemented until S1.
impl std::str::FromStr for CommitId {
    type Err = NotACommitId;

    fn from_str(text: &str) -> Result<Self, NotACommitId> {
        let _ = text;
        unimplemented!("M4 S1: CommitId::from_str")
    }
}

/// A point of the volume's history as built: the last journal record whose
/// commits are in the store. Only a later built event moves it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BuiltPoint(pub u64);

/// One of the volume's row chains (docs/trees.md, "Rows and event commits").
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RowRef {
    /// `refs/agentfs/volume`.
    Volume,
    /// `refs/agentfs/trees/fork/<n>`.
    Trees(ForkId),
    /// `refs/agentfs/clients/<tree>`.
    Clients(TreeId),
}

/// Where one volume's record sits on every remote. The volume's name is fixed
/// at create, so the prefix never moves; the UUID in the remote tip's
/// [`crate::volume::VOLUME_ID_TRAILER`] says whose refs a prefix holds.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Prefix {
    volume: VolumeName,
}

impl Prefix {
    pub fn of(volume: &VolumeName) -> Self {
        Self {
            volume: volume.clone(),
        }
    }

    pub fn volume(&self) -> &VolumeName {
        &self.volume
    }

    /// `refs/agentfs/<volume>/v<MAJOR>/root`: the root, always. Settlement is
    /// judged here. Unimplemented until S1.
    pub fn root(&self) -> RemoteRef {
        unimplemented!("M4 S1: Prefix::root")
    }

    /// `refs/agentfs/<volume>/v<MAJOR>/collisions/<tree>/<loser>`: one losing
    /// change, created once. Unimplemented until S1.
    pub fn collision(&self, tree: TreeId, loser: CommitId) -> RemoteRef {
        let _ = (tree, loser);
        unimplemented!("M4 S1: Prefix::collision")
    }

    /// `refs/agentfs/<volume>/v<MAJOR>/rows/volume`, `rows/trees/fork/<n>` or
    /// `rows/clients/<tree>`. Unimplemented until S1.
    pub fn row(&self, row: RowRef) -> RemoteRef {
        let _ = row;
        unimplemented!("M4 S1: Prefix::row")
    }

    /// `refs/notes/agentfs/<volume>/v<MAJOR>/verify`: the verdicts on saves
    /// history could not check. Unimplemented until S1.
    pub fn verify(&self) -> RemoteRef {
        unimplemented!("M4 S1: Prefix::verify")
    }

    /// `refs/notes/agentfs/<volume>/v<MAJOR>/verify-evidence`: their evidence.
    /// Unimplemented until S1.
    pub fn evidence(&self) -> RemoteRef {
        unimplemented!("M4 S1: Prefix::evidence")
    }

    /// `refs/agentfs/<volume>/v<MAJOR>/diverged/<found>`: where a ref of this
    /// prefix that another writer moved to `found` is saved, named from what
    /// the remote reports so a retry finds the same name. Unimplemented until
    /// S1.
    pub fn diverged(&self, found: CommitId) -> RemoteRef {
        let _ = found;
        unimplemented!("M4 S1: Prefix::diverged")
    }
}

/// A full ref name on a remote that this volume may write: under its
/// [`Prefix`], or its published branch. Only `Prefix`'s methods and
/// [`RemoteRef::published`] build one.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RemoteRef(String);

impl RemoteRef {
    /// `refs/heads/<name>`. Unimplemented until S1.
    pub fn published(name: &PublishedName) -> Self {
        let _ = name;
        unimplemented!("M4 S1: RemoteRef::published")
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// How a remote ref may move: the only two. There is no deletion and no force.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Rule {
    /// Created if absent; left if it holds the commit already; else the
    /// claim fails. Collision refs.
    CreateOnly,
    /// Created if absent, or moved from a commit on this volume's history
    /// (the value or an ancestor of it) to the value; else the claim fails.
    FastForward,
}

/// One ref an attempt sends. `new` is always a commit, so no update deletes.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RefUpdate {
    pub name: RemoteRef,
    pub new: CommitId,
    pub rule: Rule,
}

/// What a remote did with one sent update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Applied {
    Created,
    FastForwarded {
        from: CommitId,
    },
    /// It held the commit already.
    UpToDate,
    /// The remote refused this ref (a hook, a protected branch): its message.
    Refused(String),
}

/// What one push did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PushReport {
    /// Every claim held, judged on the values the remote reported in the
    /// push's own connection: each update with what the remote did.
    Sent(Vec<(RemoteRef, Applied)>),
    /// At least one claim failed: each such ref with the commit the remote
    /// held. Nothing was sent.
    Stopped(Vec<(RemoteRef, CommitId)>),
}

/// Who made a remote's commit, from its [`crate::volume::VOLUME_ID_TRAILER`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TipOwner {
    Volume(VolumeId),
    /// No trailer: not a tree volume's commit.
    Unmarked,
}

/// Why a push failed, as a log and telemetry label. Moved from the recording
/// engine's events in S1; the serde form is unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PushFailureKind {
    /// The remote could not be reached: network, timeouts, or a missing
    /// path.
    Unreachable,
    /// The remote rejected the credentials, or none were available.
    Auth,
    /// The remote host is not trusted: its SSH host key is unknown, changed
    /// or revoked in `agentfsKnownHosts`, or its TLS certificate failed
    /// verification. Possibly an attack, so it is told apart from
    /// `unreachable`.
    UntrustedHost,
    /// Someone else wrote one of the volume's refs on the remote.
    NonFastForward,
    /// The remote refused a ref update for another reason (a hook, a lock,
    /// a size limit).
    Refused,
    /// A problem on this side: the history repository or the push state.
    Local,
    /// A single commit's git pack is larger than the remote's
    /// `agentfsMaxPushSize`, so it can never be pushed in
    /// steps; nothing was sent.
    TooLarge,
}

impl PushFailureKind {
    /// `unreachable`, `auth`, `untrusted_host`, `non_fast_forward`, `refused`,
    /// `local`, `too_large`. Unimplemented until S1 moves the body.
    pub fn as_str(self) -> &'static str {
        unimplemented!("M4 S1: PushFailureKind::as_str")
    }
}

/// Why a call on a [`Remote`] reached no result.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RemoteError {
    /// Nothing the remote holds changed because of this call. `message` is
    /// scrubbed of any userinfo in the remote's URL.
    #[error("{message}")]
    Failed {
        kind: PushFailureKind,
        message: String,
    },
    /// The stop cancelled the call before it sent anything. Not a failure.
    #[error("cancelled by the stop")]
    Cancelled,
}

/// Replication's port to one remote; `agentfs-transport` implements it over
/// git's smart protocols and local paths.
pub trait Remote {
    /// One push of `updates`: connect, read what the remote holds of each in
    /// this connection, judge each by its [`Rule`] against this volume's
    /// history (a commit the volume's store lacks is not on it), and send
    /// only if every claim holds. Never forces, never deletes.
    ///
    /// # Errors
    ///
    /// [`RemoteError`]: no result reached (unreachable, refused credentials,
    /// an untrusted host, a refused push), or cancelled.
    fn push(&mut self, updates: &[RefUpdate]) -> Result<PushReport, RemoteError>;

    /// Whose commit `tip` is, the commit the remote's `at` held in a stopped
    /// push: read from the volume's store when it holds it, else fetched alone
    /// from the remote into scratch space, never into the volume's store.
    ///
    /// # Errors
    ///
    /// As [`Remote::push`].
    fn owner_of(&mut self, at: &RemoteRef, tip: CommitId) -> Result<TipOwner, RemoteError>;
}

/// What a mirror publishes, read at one built point.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub at: BuiltPoint,
    /// The root's head.
    pub root: CommitId,
    /// Every collision ref: the tree it collided in, and its losing commit.
    pub collisions: Vec<(TreeId, CommitId)>,
    /// Every row chain's tip.
    pub rows: Vec<(RowRef, CommitId)>,
    /// The verdicts' notes ref's tip, if any.
    pub verify: Option<CommitId>,
    /// The evidence notes ref's tip, if any.
    pub evidence: Option<CommitId>,
}

/// One remote as the operator configured it: where pushes go, the published
/// name, and where its secrets lie (paths only: no secret byte is read
/// here).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteSpec {
    pub name: RemoteName,
    /// `pushurl`, else `url`.
    pub push_url: String,
    /// `agentfsRootBranch`: none, the prefix only.
    pub published: Option<PublishedName>,
    pub files: CredentialFiles,
    /// `remote.<name>.proxy`, else `http.proxy`; none for an empty
    /// `remote.<name>.proxy`.
    pub proxy: Option<ProxySpec>,
}

/// Where one remote's secrets lie, each an absolute path.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CredentialFiles {
    /// `agentfsCredentials`.
    pub credentials: Option<PathBuf>,
    /// `agentfsSshKey`.
    pub ssh_key: Option<PathBuf>,
    /// `agentfsSshKeyPassphrase`.
    pub ssh_key_passphrase: Option<PathBuf>,
    /// `agentfsSshAgent`.
    pub ssh_agent: Option<PathBuf>,
    /// `agentfsKnownHosts`.
    pub known_hosts: Option<PathBuf>,
}

impl CredentialFiles {
    /// Each path set, with its key's name (`agentfsCredentials`, ...): what a
    /// launcher checks lies outside every view. Unimplemented until S1.
    pub fn paths(&self) -> Vec<(&'static str, &Path)> {
        unimplemented!("M4 S1: CredentialFiles::paths")
    }
}

/// A remote's HTTP proxy: its URL, and the key that set it (`http.proxy` or
/// `remote.<name>.proxy`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxySpec {
    pub url: String,
    pub key: String,
}

/// The operator's retry schedule of a failing remote: `base`, doubled for each
/// consecutive failure after the first, at most `max(base, cap)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetrySchedule {
    pub base: Duration,
    pub cap: Duration,
}

impl RetrySchedule {
    /// 60 s doubling to 15 min: the recording engine's `pushInterval` default
    /// and its backoff cap.
    pub const DEFAULT: Self = Self {
        base: Duration::from_secs(60),
        cap: Duration::from_secs(900),
    };

    /// The wait after `failures` consecutive failures; `base` for none.
    /// Unimplemented until S1 moves the recording engine's `backoff` here.
    pub fn delay(&self, failures: u32) -> Duration {
        let _ = failures;
        unimplemented!("M4 S1: RetrySchedule::delay")
    }
}

/// One ref another writer moved off this volume's history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Divergence {
    pub at: RemoteRef,
    /// What the remote holds there; it is left as it is.
    pub found: CommitId,
    /// Where this volume's value went instead ([`Prefix::diverged`]); none
    /// for the published branch and create-only refs, which are only
    /// reported.
    pub saved_as: Option<RemoteRef>,
}

/// What one attempt at one remote settled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The attempt's pushes reached the remote.
    Pushed {
        /// The prefix's root ref holds the record's root: the remote is
        /// settled through the record.
        root_held: bool,
        diverged: Vec<Divergence>,
        refused: Vec<(RemoteRef, String)>,
    },
    /// The prefix's root holds another volume's commit (a reused name, or a
    /// volume re-created after its state was lost): nothing was sent.
    HeldBy { holder: VolumeId },
    /// No push reached a result; the next attempt waits `retry_in`.
    Failed {
        kind: PushFailureKind,
        message: String,
        retry_in: Duration,
    },
    /// The stop cancelled the attempt before it sent anything.
    Cancelled,
}

/// Replication's event: one attempt at `remote` of the record at `at` ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushSettled {
    pub remote: RemoteName,
    pub at: BuiltPoint,
    pub outcome: Outcome,
}
