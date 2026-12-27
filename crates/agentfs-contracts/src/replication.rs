//! Replication's contract (docs/remotes.md): how a volume's record is named on a
//! remote and what one attempt settled. A remote is reached through the ports
//! in [`crate::remote`]. Every remote gets the volume's carried refs under its prefix,
//! `refs/agentfs/<volume>/v<MAJOR>/` and `refs/notes/agentfs/<volume>/v<MAJOR>/`;
//! a remote with a published name also gets the root as the plain branch
//! `refs/heads/<published name>`. A ref is only created or fast-forwarded: no
//! value here can say "delete" or "force".

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::branch::FilesBranch;
use crate::name::{Label, PublishedName, RemoteName, VolumeName};
use crate::remote::AlarmLabel;
use crate::tree::{ForkId, TreeId};
use crate::volume::VolumeId;

pub mod line;

/// The release major, a level of every prefix: history stays compatible
/// within a major (the owner, 2026-11-02), so another major's refs are never
/// read, moved or deleted.
pub const MAJOR: &str = env!("CARGO_PKG_VERSION_MAJOR");

/// A commit's id, as git names it (SHA-1). JSON: its 40 hex digits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(into = "String", try_from = "String")]
pub struct CommitId([u8; 20]);

impl CommitId {
    pub const fn from_bytes(bytes: [u8; 20]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; 20] {
        &self.0
    }
}

/// 40 lower-case hex digits.
impl std::fmt::Display for CommitId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

/// Text that is not 40 hex digits.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0:?} is not a commit id: 40 hex digits")]
pub struct NotACommitId(pub String);

/// 40 hex digits, either case.
impl std::str::FromStr for CommitId {
    type Err = NotACommitId;

    fn from_str(text: &str) -> Result<Self, NotACommitId> {
        let refused = || NotACommitId(text.to_owned());
        if text.len() != 40 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(refused());
        }
        let mut bytes = [0u8; 20];
        for (n, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&text[2 * n..2 * n + 2], 16).map_err(|_| refused())?;
        }
        Ok(Self(bytes))
    }
}

impl From<CommitId> for String {
    fn from(id: CommitId) -> Self {
        id.to_string()
    }
}

impl TryFrom<String> for CommitId {
    type Error = NotACommitId;

    fn try_from(text: String) -> Result<Self, NotACommitId> {
        text.parse()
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
    /// `refs/agentfs/patches`: the Patches domain's row (docs/patches.md).
    Patches,
    /// `refs/agentfs/branch`: the files branch's row (docs/branches.md).
    Branch,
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

    /// The prefix's fast-forward ref `of`: `refs/agentfs/<volume>/v<MAJOR>/`
    /// `root` (settlement is judged here), `rows/volume`,
    /// `rows/trees/fork/<n>`, `rows/clients/<tree>`, `rows/patches` or `rows/branch`; or
    /// `refs/notes/agentfs/<volume>/v<MAJOR>/` `verify` or `verify-evidence`.
    pub fn carried(&self, of: CarriedRef) -> RemoteRef {
        match of {
            CarriedRef::Verify | CarriedRef::Evidence => {
                RemoteRef(format!("{}{}", self.notes(), of.path()))
            }
            CarriedRef::Root | CarriedRef::Row(_) => {
                RemoteRef(format!("{}{}", self.refs(), of.path()))
            }
        }
    }

    /// `refs/agentfs/<volume>/v<MAJOR>/collisions/<tree>/<loser>`: one losing
    /// change, created once.
    pub fn collision(&self, tree: TreeId, loser: CommitId) -> RemoteRef {
        RemoteRef(format!("{}collisions/{tree}/{loser}", self.refs()))
    }

    /// Where this volume's value of `of` goes when another writer moved `of`
    /// to `found`: `refs/agentfs/<volume>/v<MAJOR>/diverged/<root, or the row's
    /// path under rows/>/<found>`, and for a notes ref
    /// `refs/notes/agentfs/<volume>/v<MAJOR>/diverged/<verify or
    /// verify-evidence>/<found>`. Named from the ref and from what the remote
    /// reports, so a retry or a restart finds the same name and two refs
    /// moved to one commit never share one.
    pub fn diverged(&self, of: CarriedRef, found: CommitId) -> RemoteRef {
        let under = match of {
            CarriedRef::Verify | CarriedRef::Evidence => self.notes(),
            CarriedRef::Root | CarriedRef::Row(_) => self.refs(),
        };
        RemoteRef(format!("{under}diverged/{}/{found}", of.path()))
    }

    /// `refs/agentfs/<volume>/v<MAJOR>/line`: on a home, the line's
    /// snapshot ([`LineSnapshot`]), one commit whose parents are every
    /// carried ref's tip, moved by every push of the line and leased at the
    /// value its writer last read. Never carried, laid out or sent to a
    /// mirror.
    pub fn line(&self) -> RemoteRef {
        RemoteRef(format!("{}line", self.refs()))
    }

    /// Where a fenced writer's value of `of` goes on its home, when the
    /// home's line lacks it: `refs/agentfs/<volume>/v<MAJOR>/fenced/<hold>/`
    /// `<root, or rows/<chain>>`, and for a notes ref
    /// `refs/notes/agentfs/<volume>/v<MAJOR>/fenced/<hold>/<verify or
    /// verify-evidence>`. Named after the writer's own hold, so two fenced
    /// writers never share one, and a retry or a restart finds the same
    /// name.
    pub fn fenced(&self, hold: &Label, of: CarriedRef) -> RemoteRef {
        let under = match of {
            CarriedRef::Verify | CarriedRef::Evidence => self.notes(),
            CarriedRef::Root | CarriedRef::Row(_) => self.refs(),
        };
        RemoteRef(format!("{under}fenced/{hold}/{}", of.path()))
    }

    /// `refs/agentfs/<volume>/v<MAJOR>/fenced/<hold>/line`: where a take
    /// from a held line whose value is not a take saves the value it
    /// replaced, created once, so the hold it fenced keeps a ref that
    /// reaches its last landed write.
    pub fn fenced_line(&self, hold: &Label) -> RemoteRef {
        RemoteRef(format!("{}fenced/{hold}/line", self.refs()))
    }

    /// Where a fenced writer's collision ref goes on its home:
    /// `refs/agentfs/<volume>/v<MAJOR>/fenced/<hold>/collisions/<tree>/<loser>`.
    pub fn fenced_collision(&self, hold: &Label, tree: TreeId, loser: CommitId) -> RemoteRef {
        RemoteRef(format!(
            "{}fenced/{hold}/collisions/{tree}/{loser}",
            self.refs()
        ))
    }

    /// `refs/agentfs/<volume>/v<MAJOR>/steps/<writer>/`: `writer`'s two refs
    /// for a push sent in steps (docs/remotes.md, "A remote's largest
    /// push"). Each writer moves its own only.
    pub fn steps(&self, writer: StepWriter<'_>) -> StepRefs {
        let writer = match writer {
            StepWriter::Hold(hold) => hold.as_str(),
            StepWriter::Mirror => "mirror",
        };
        let of = |kind| RemoteRef(format!("{}steps/{writer}/{kind}", self.refs()));
        StepRefs {
            history: of("history"),
            files: of("files"),
        }
    }

    /// What one listed name under this prefix is on a home; none for a
    /// name outside it. The one reader of the names the methods above
    /// build.
    pub fn classify(&self, name: &str) -> Option<HomeName> {
        if let Some(rest) = name.strip_prefix(&self.notes()) {
            return Some(match rest {
                "verify" | "verify-evidence" => HomeName::Carried,
                _ if rest.starts_with("fenced/") => HomeName::Fenced,
                _ => HomeName::Other,
            });
        }
        let rest = name.strip_prefix(&self.refs())?;
        Some(match rest {
            "root" => HomeName::Carried,
            "line" => HomeName::Line,
            _ if rest.starts_with("rows/") || rest.starts_with("collisions/") => HomeName::Carried,
            _ if rest.starts_with("fenced/") => HomeName::Fenced,
            _ if is_step(rest) => HomeName::Step,
            _ => HomeName::Other,
        })
    }

    /// `refs/agentfs/<volume>/v<MAJOR>/inbox/<n>`: where patch `n` is
    /// queued, on a remote and in the volume's `inbox.git` alike
    /// (docs/patches.md). Never deleted; `patch submit --replace` and `--skip` move it,
    /// leased, while `n` has not landed.
    pub fn inbox(&self, n: crate::patches::PatchNumber) -> RemoteRef {
        RemoteRef(format!("{}{n}", self.inbox_refs()))
    }

    /// `refs/agentfs/<volume>/v<MAJOR>/inbox/`: every queued patch.
    pub fn inbox_refs(&self) -> String {
        format!("{}inbox/", self.refs())
    }

    /// `name` as one of this prefix's refs, when a home's listing returned
    /// it under [`Prefix::refs`] or [`Prefix::notes`]; none for any other
    /// name.
    pub fn under(&self, name: &str) -> Option<RemoteRef> {
        name.strip_prefix(&self.refs())
            .or_else(|| name.strip_prefix(&self.notes()))
            .filter(|rest| !rest.is_empty())
            .map(|_| RemoteRef(name.to_owned()))
    }

    /// What every client row's name under the prefix starts with:
    /// `<refs>rows/clients/`.
    pub fn client_rows(&self) -> String {
        format!("{}rows/clients/", self.refs())
    }

    /// What every fork's row name under the prefix starts with, its fork
    /// number after it: `<refs>rows/trees/fork/`.
    pub fn fork_rows(&self) -> String {
        format!("{}rows/trees/fork/", self.refs())
    }

    /// `atomic-probe`: the ref a home's dry-run push names to read whether
    /// it advertises atomic pushes; never written.
    pub fn atomic_probe(&self) -> RemoteRef {
        RemoteRef(format!("{}atomic-probe", self.refs()))
    }

    /// `refs/agentfs/<volume>/v<MAJOR>/`: where the prefix's refs live.
    pub fn refs(&self) -> String {
        format!("refs/agentfs/{}/v{MAJOR}/", self.volume)
    }

    /// `refs/notes/agentfs/<volume>/v<MAJOR>/`: where the prefix's notes
    /// refs live.
    pub fn notes(&self) -> String {
        format!("refs/notes/agentfs/{}/v{MAJOR}/", self.volume)
    }
}

/// What a name under a volume's prefix is on its home ([`Prefix::classify`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HomeName {
    /// `root`, `rows/*`, `collisions/*`, `verify` or `verify-evidence`: the
    /// line's own refs.
    Carried,
    /// `line`.
    Line,
    /// `fenced/<hold>/...`: a fenced writer's saves.
    Fenced,
    /// `steps/<writer>/...`: parts of pushes sent ahead of them
    /// ([`Prefix::steps`]). No history: moved anywhere, and read by no one.
    Step,
    /// Anything else under the prefix (`inbox/*`, a mirror's `diverged/*`).
    Other,
}

/// Whether `rest` of a prefix is a name [`Prefix::steps`] builds.
fn is_step(rest: &str) -> bool {
    rest.strip_prefix("steps/")
        .and_then(|rest| rest.split_once('/'))
        .is_some_and(|(writer, kind)| !writer.is_empty() && matches!(kind, "history" | "files"))
}

/// Whose push is sent in steps ([`Prefix::steps`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepWriter<'a> {
    /// A home's writer, by the hold it writes under.
    Hold(&'a Label),
    /// The volume as a mirror of it, which alone sends its remote this
    /// volume's history.
    Mirror,
}

/// The refs one writer's push sent in steps moves ([`Prefix::steps`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepRefs {
    /// `history`: a commit over the commits sent ahead.
    pub history: RemoteRef,
    /// `files`: a tree of the contents of one commit, sent ahead of it.
    pub files: RemoteRef,
}

impl RowRef {
    /// The chain's path, as under the volume's own `refs/agentfs/`:
    /// `volume`, `trees/fork/<n>` or `clients/<tree>`.
    fn path(self) -> String {
        match self {
            Self::Volume => "volume".to_owned(),
            Self::Trees(fork) => format!("trees/{}", TreeId::from(fork)),
            Self::Clients(tree) => format!("clients/{tree}"),
            Self::Patches => "patches".to_owned(),
            Self::Branch => "branch".to_owned(),
        }
    }
}

/// One fast-forward ref of a [`Prefix`]: what a divergence save is named
/// after. Collision refs are create-only and the published branch is outside
/// the prefix, so neither is one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CarriedRef {
    Root,
    Row(RowRef),
    /// The verdicts on saves history could not check.
    Verify,
    /// Their evidence.
    Evidence,
}

impl CarriedRef {
    /// The ref's path under its prefix: `root`, `rows/<chain>`, `verify` or
    /// `verify-evidence`.
    fn path(self) -> String {
        match self {
            Self::Root => "root".to_owned(),
            Self::Row(row) => format!("rows/{}", row.path()),
            Self::Verify => "verify".to_owned(),
            Self::Evidence => "verify-evidence".to_owned(),
        }
    }
}

/// A full ref name on a remote that this volume may write: under its
/// [`Prefix`], or its published branch. Only `Prefix`'s methods and
/// [`RemoteRef::published`] build one.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RemoteRef(String);

impl RemoteRef {
    /// `refs/heads/<name>`.
    pub fn published(name: &PublishedName) -> Self {
        Self(format!("refs/heads/{name}"))
    }

    /// Whether this is a published branch: every other ref a volume writes
    /// is under its [`Prefix`], never under `refs/heads/`.
    pub fn is_published(&self) -> bool {
        self.0.starts_with("refs/heads/")
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Who made a remote's commit, from its [`crate::volume::VOLUME_ID_TRAILER`]
/// ([`crate::remote::LineObjects::owner`]).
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
    /// A part of a push that cannot be cut (for the recording engine, a
    /// single commit) is larger than the remote's `agentfsMaxPushSize`, so
    /// it can never be pushed in steps; nothing of it was sent.
    TooLarge,
    /// The remote answered with an HTTP redirect, which is never followed
    /// so a credential never reaches another host: the remote's URL must be
    /// the one it redirects to.
    Redirected,
}

impl PushFailureKind {
    /// `unreachable`, `auth`, `untrusted_host`, `non_fast_forward`, `refused`,
    /// `local`, `too_large`, `redirected`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unreachable => "unreachable",
            Self::Auth => "auth",
            Self::UntrustedHost => "untrusted_host",
            Self::NonFastForward => "non_fast_forward",
            Self::Refused => "refused",
            Self::Local => "local",
            Self::TooLarge => "too_large",
            Self::Redirected => "redirected",
        }
    }
}

/// [`PushFailureKind::as_str`]; moved with the type (the recording engine's
/// labels and messages use it).
impl std::fmt::Display for PushFailureKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The counters a laid-out cache's journal continues past: the highest each
/// carries on its home's line (docs/remotes.md, "Homes"). Read from the
/// line's tips: `events` from each tip's `Agentfs-Event`, `opens` from the
/// root tip's `Agentfs-Open`, `forks` from the `rows/trees/fork/<n>` names,
/// `clients` from the clients rows' ordinals. A journal record, an open, a
/// fork and a client are each numbered by the step that made them, so one
/// floor of record numbers covers all four; each is kept apart so a
/// counter that stops sharing the steps keeps its own floor.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Floors {
    pub events: u64,
    pub opens: u64,
    pub forks: u64,
    pub clients: u64,
}

impl Floors {
    /// The first record number a laid-out journal may hand out: one past
    /// the highest floor.
    pub fn next_record(&self) -> u64 {
        self.events
            .max(self.opens)
            .max(self.forks)
            .max(self.clients)
            .saturating_add(1)
    }
}

/// A home's `line` (docs/remotes.md, "Homes"), read whole: the one commit
/// fetched by name, with full history, whose parents are every carried
/// ref's tip, each named by an `Agentfs-Line-Ref` trailer. The token every
/// push of the line leases, and what a cache is laid out from: a listing's
/// ref values never are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineSnapshot {
    /// The `line` commit: the value its next push leases.
    pub value: CommitId,
    /// `root`'s tip on the line.
    pub root: CommitId,
    /// The volume whose commit the root tip is, by its
    /// [`crate::volume::VOLUME_ID_TRAILER`].
    pub owner: TipOwner,
    /// Every carried ref on the line and its tip, root, rows, collisions and
    /// notes refs included; never `line` or a save.
    pub carried: Vec<(RemoteRef, CommitId)>,
    pub floors: Floors,
}

impl LineSnapshot {
    /// The tip the line holds for `at`, if any.
    pub fn tip(&self, at: &RemoteRef) -> Option<CommitId> {
        self.carried
            .iter()
            .find(|(name, _)| name == at)
            .map(|(_, tip)| *tip)
    }
}

/// The refs a mirror carries to every remote, as built at one point: read
/// from the built event's values, never from the store's refs (the notes
/// refs, which are not built values, from the store).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Carried {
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

/// One remote as the operator configured it and the transport admitted
/// (`agentfs_transport::program::check`): where pushes go, the published
/// name, and where its secrets lie. Paths only, and a URL with no password
/// and no token: no secret byte is held here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteSpec {
    pub name: RemoteName,
    /// `pushurl`, else `url`. Its userinfo, if any, is an SSH user name.
    pub push_url: String,
    /// `agentfsRootBranch`: none, the prefix only.
    pub published: Option<PublishedName>,
    /// The branch that shows the volume's files as plain files, if any.
    pub branch: Option<FilesBranch>,
    /// `agentfsPushInterval`: the least time between the starts of two syncs
    /// to this remote; none where it is not set, zero for one after every
    /// change. What none means is the sync's (`agentfs_replication::Pace`).
    pub push_interval: Option<Duration>,
    /// `agentfsMaxBlobSize`: the largest blob this remote takes, in bytes;
    /// none where it is not set. A volume homed there records no larger file
    /// (`EFBIG`); no other volume reads it.
    pub max_blob: Option<u64>,
    /// `agentfsMaxPushSize`: the largest pack this remote takes in one push,
    /// in bytes; none where it is not set. A larger push is sent in steps.
    pub max_push: Option<u64>,
    pub files: CredentialFiles,
    /// `remote.<name>.proxy`, else `http.proxy`; none for an empty
    /// `remote.<name>.proxy`.
    pub proxy: Option<ProxySpec>,
}

/// Where one remote's secrets and trust anchors lie, each an absolute path.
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
    /// `agentfsCAInfo`: the certificates an `https` home's server
    /// certificate is checked against, in place of the system's. Read only
    /// by a home (the `git` program, docs/remotes.md "Homes").
    pub ca_info: Option<PathBuf>,
    /// `agentfs.loginDir`: where the `git` program's own copies of the login
    /// and the SSH key are written; `None`: beside its repository, in the
    /// state area.
    pub copies: Option<PathBuf>,
}

impl CredentialFiles {
    /// Each path set, with its key's name (`agentfsCredentials`, ...): what a
    /// launcher checks lies outside every view.
    pub fn paths(&self) -> Vec<(&'static str, &Path)> {
        [
            ("agentfsCredentials", &self.credentials),
            ("agentfsSshKey", &self.ssh_key),
            ("agentfsSshKeyPassphrase", &self.ssh_key_passphrase),
            ("agentfsSshAgent", &self.ssh_agent),
            ("agentfsKnownHosts", &self.known_hosts),
            ("agentfsCAInfo", &self.ca_info),
        ]
        .into_iter()
        .filter_map(|(key, path)| path.as_deref().map(|path| (key, path)))
        .collect()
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
    /// 60 s doubling to 15 min. The one home of both values: the recording
    /// engine's `pushInterval` default is `DEFAULT.base` and its backoff cap
    /// `DEFAULT.cap`.
    pub const DEFAULT: Self = Self {
        base: Duration::from_secs(60),
        cap: Duration::from_secs(900),
    };

    /// The wait after `failures` consecutive failures; `base` for none.
    pub fn delay(&self, failures: u32) -> Duration {
        let cap = self.cap.max(self.base);
        let doublings = failures.saturating_sub(1).min(31);
        self.base
            .checked_mul(1 << doublings)
            .map_or(cap, |d| d.min(cap))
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
        /// The prefix's root ref holds the carried root: the remote is
        /// settled through `at`.
        root_held: bool,
        diverged: Vec<Divergence>,
        refused: Vec<(RemoteRef, String)>,
    },
    /// A ref of the prefix holds another volume's commit, by its trailer (a
    /// reused name, or a volume re-created after its state was lost):
    /// nothing was sent.
    HeldBy { holder: VolumeId },
    /// No push reached a result; the next attempt waits `retry_in`.
    /// `label` is the alarm's, from what the remote or this side said.
    Failed {
        label: AlarmLabel,
        message: String,
        retry_in: Duration,
    },
    /// The stop cancelled the attempt before it sent anything.
    Cancelled,
}

/// Replication's event: one attempt at `remote` of the refs carried at `at`
/// ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushSettled {
    pub remote: RemoteName,
    pub at: BuiltPoint,
    pub outcome: Outcome,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commit(n: u8) -> CommitId {
        CommitId::from_bytes([n; 20])
    }

    fn prefix() -> Prefix {
        Prefix::of(&VolumeName::parse("vol-a").unwrap())
    }

    /// The first record past a lay-out is one past the highest floor,
    /// whichever counter holds it.
    #[test]
    fn the_next_record_is_past_every_floor() {
        let zero = Floors::default();
        assert_eq!(zero.next_record(), 1);
        for (n, floors) in [
            Floors { events: 9, ..zero },
            Floors { opens: 9, ..zero },
            Floors { forks: 9, ..zero },
            Floors { clients: 9, ..zero },
        ]
        .into_iter()
        .enumerate()
        {
            let floors = Floors {
                events: floors.events.max(3),
                ..floors
            };
            assert_eq!(floors.next_record(), 10, "field {n}: {floors:?}");
        }
    }

    #[test]
    fn the_major_is_the_packages() {
        assert_eq!(MAJOR, env!("CARGO_PKG_VERSION_MAJOR"));
        assert_eq!(
            prefix().carried(CarriedRef::Root).as_str(),
            format!(
                "refs/agentfs/vol-a/v{}/root",
                env!("CARGO_PKG_VERSION_MAJOR")
            )
        );
    }

    #[test]
    fn a_commit_id_is_forty_hex_digits() {
        let id = CommitId::from_bytes([0xab; 20]);
        assert_eq!(id.to_string(), "ab".repeat(20));
        assert_eq!("AB".repeat(20).parse::<CommitId>(), Ok(id));
        assert_eq!(id.to_string().parse::<CommitId>(), Ok(id));
        for bad in [
            "",
            "ab",
            &"ab".repeat(21),
            &"zz".repeat(20),
            &"é".repeat(20),
        ] {
            assert!(bad.parse::<CommitId>().is_err(), "{bad:?}");
        }
    }

    /// The layout of every carried ref, with the major.
    #[test]
    fn the_prefix_layout() {
        let p = prefix();
        let v = format!("v{MAJOR}");
        let fork = ForkId(7);
        let cases = [
            (CarriedRef::Root, format!("refs/agentfs/vol-a/{v}/root")),
            (
                CarriedRef::Row(RowRef::Volume),
                format!("refs/agentfs/vol-a/{v}/rows/volume"),
            ),
            (
                CarriedRef::Row(RowRef::Trees(fork)),
                format!("refs/agentfs/vol-a/{v}/rows/trees/fork/7"),
            ),
            (
                CarriedRef::Row(RowRef::Clients(TreeId::Root)),
                format!("refs/agentfs/vol-a/{v}/rows/clients/root"),
            ),
            (
                CarriedRef::Verify,
                format!("refs/notes/agentfs/vol-a/{v}/verify"),
            ),
            (
                CarriedRef::Evidence,
                format!("refs/notes/agentfs/vol-a/{v}/verify-evidence"),
            ),
        ];
        for (of, want) in cases {
            assert_eq!(p.carried(of).as_str(), want);
        }
        assert_eq!(
            p.collision(TreeId::Fork(7), commit(1)).as_str(),
            format!("refs/agentfs/vol-a/{v}/collisions/fork/7/{}", commit(1))
        );
        assert_eq!(p.line().as_str(), format!("refs/agentfs/vol-a/{v}/line"));
        assert_eq!(
            p.carried(CarriedRef::Row(RowRef::Trees(fork)))
                .as_str()
                .strip_prefix(&p.fork_rows()),
            Some("7")
        );
        assert!(
            p.carried(CarriedRef::Row(RowRef::Clients(TreeId::Root)))
                .as_str()
                .starts_with(&p.client_rows())
        );
        assert_eq!(
            p.atomic_probe().as_str(),
            format!("refs/agentfs/vol-a/{v}/atomic-probe")
        );
        let hold = Label::parse("pod-1").unwrap();
        assert_eq!(
            p.fenced(&hold, CarriedRef::Row(RowRef::Volume)).as_str(),
            format!("refs/agentfs/vol-a/{v}/fenced/pod-1/rows/volume")
        );
        assert_eq!(
            p.fenced(&hold, CarriedRef::Verify).as_str(),
            format!("refs/notes/agentfs/vol-a/{v}/fenced/pod-1/verify")
        );
        assert_eq!(
            p.fenced_collision(&hold, TreeId::Fork(7), commit(1))
                .as_str(),
            format!(
                "refs/agentfs/vol-a/{v}/fenced/pod-1/collisions/fork/7/{}",
                commit(1)
            )
        );
        assert_eq!(
            RemoteRef::published(&PublishedName::parse("main").unwrap()).as_str(),
            "refs/heads/main"
        );
    }

    /// Every name a home holds is classified as the method that built it.
    #[test]
    fn every_name_on_a_home_is_classified() {
        let p = prefix();
        let hold = Label::parse("pod-1").unwrap();
        let cases = [
            (p.carried(CarriedRef::Root), Some(HomeName::Carried)),
            (
                p.carried(CarriedRef::Row(RowRef::Patches)),
                Some(HomeName::Carried),
            ),
            (p.carried(CarriedRef::Evidence), Some(HomeName::Carried)),
            (
                p.collision(TreeId::Root, commit(1)),
                Some(HomeName::Carried),
            ),
            (p.line(), Some(HomeName::Line)),
            (p.fenced(&hold, CarriedRef::Root), Some(HomeName::Fenced)),
            (p.fenced(&hold, CarriedRef::Verify), Some(HomeName::Fenced)),
            (
                p.fenced_collision(&hold, TreeId::Root, commit(1)),
                Some(HomeName::Fenced),
            ),
            (
                p.steps(StepWriter::Hold(&hold)).history,
                Some(HomeName::Step),
            ),
            (p.steps(StepWriter::Mirror).files, Some(HomeName::Step)),
            (
                RemoteRef(format!("{}steps/pod-a/other", p.refs())),
                Some(HomeName::Other),
            ),
            (
                RemoteRef(format!("{}steps/history", p.refs())),
                Some(HomeName::Other),
            ),
            (
                p.diverged(CarriedRef::Root, commit(2)),
                Some(HomeName::Other),
            ),
            (
                p.inbox(crate::patches::PatchNumber::new(1).unwrap()),
                Some(HomeName::Other),
            ),
        ];
        for (name, want) in cases {
            assert_eq!(p.classify(name.as_str()), want, "{}", name.as_str());
        }
        assert_eq!(p.classify("refs/heads/main"), None);
        assert_eq!(p.classify("refs/agentfs/vol-ab/v0/root"), None);
    }

    /// Every save is named by its ref and the found commit: no two refs,
    /// and no two found commits, share one; none is a carried ref.
    #[test]
    fn every_diverged_name_is_distinct_per_carried_ref() {
        let p = prefix();
        let v = format!("v{MAJOR}");
        let all = [
            CarriedRef::Root,
            CarriedRef::Row(RowRef::Volume),
            CarriedRef::Row(RowRef::Trees(ForkId(1))),
            CarriedRef::Row(RowRef::Clients(TreeId::Root)),
            CarriedRef::Row(RowRef::Clients(TreeId::Fork(1))),
            CarriedRef::Verify,
            CarriedRef::Evidence,
        ];
        let mut names = std::collections::BTreeSet::new();
        for of in all {
            for found in [commit(1), commit(2)] {
                let saved = p.diverged(of, found);
                assert!(saved.as_str().ends_with(&found.to_string()));
                assert!(names.insert(saved.clone()), "{saved:?} twice");
            }
            names.insert(p.carried(of));
        }
        assert_eq!(names.len(), all.len() * 3);
        assert_eq!(
            p.diverged(CarriedRef::Root, commit(1)).as_str(),
            format!("refs/agentfs/vol-a/{v}/diverged/root/{}", commit(1))
        );
        assert_eq!(
            p.diverged(CarriedRef::Row(RowRef::Volume), commit(1))
                .as_str(),
            format!("refs/agentfs/vol-a/{v}/diverged/rows/volume/{}", commit(1))
        );
        assert_eq!(
            p.diverged(CarriedRef::Evidence, commit(1)).as_str(),
            format!(
                "refs/notes/agentfs/vol-a/{v}/diverged/verify-evidence/{}",
                commit(1)
            )
        );
    }

    #[test]
    fn the_retry_schedule_doubles_to_its_cap() {
        let s = RetrySchedule {
            base: Duration::from_secs(60),
            cap: Duration::from_secs(900),
        };
        assert_eq!(s.delay(0), Duration::from_secs(60));
        assert_eq!(s.delay(1), Duration::from_secs(60));
        assert_eq!(s.delay(2), Duration::from_secs(120));
        assert_eq!(s.delay(4), Duration::from_secs(480));
        assert_eq!(s.delay(5), Duration::from_secs(900));
        assert_eq!(s.delay(u32::MAX), Duration::from_secs(900));
        // A base past the cap is never shortened.
        let long = RetrySchedule {
            base: Duration::from_secs(3600),
            cap: Duration::from_secs(900),
        };
        assert_eq!(long.delay(3), Duration::from_secs(3600));
        assert_eq!(RetrySchedule::DEFAULT, s);
    }

    #[test]
    fn credential_paths_name_their_keys() {
        let files = CredentialFiles {
            credentials: Some("/c".into()),
            known_hosts: Some("/k".into()),
            ..CredentialFiles::default()
        };
        assert_eq!(
            files.paths(),
            [
                ("agentfsCredentials", Path::new("/c")),
                ("agentfsKnownHosts", Path::new("/k"))
            ]
        );
        assert!(CredentialFiles::default().paths().is_empty());
    }

    #[test]
    fn failure_kinds_keep_their_labels() {
        use PushFailureKind::*;
        for (kind, label) in [
            (Unreachable, "unreachable"),
            (Auth, "auth"),
            (UntrustedHost, "untrusted_host"),
            (NonFastForward, "non_fast_forward"),
            (Refused, "refused"),
            (Local, "local"),
            (TooLarge, "too_large"),
        ] {
            assert_eq!(kind.to_string(), label);
            assert_eq!(
                serde_json::to_string(&kind).unwrap(),
                format!("\"{label}\"")
            );
        }
    }
}
