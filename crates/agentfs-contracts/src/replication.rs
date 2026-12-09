//! Replication's contract (docs/remotes.md): how a volume's record is named on a
//! remote, the one port a remote is reached through, and what one attempt
//! settled. Every remote gets the volume's carried refs under its prefix,
//! `refs/agentfs/<volume>/v<MAJOR>/` and `refs/notes/agentfs/<volume>/v<MAJOR>/`;
//! a remote with a published name also gets the root as the plain branch
//! `refs/heads/<published name>`. A ref is only created or fast-forwarded: no
//! value here can say "delete" or "force".

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::name::{Label, PublishedName, RemoteName, VolumeName};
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
    /// `rows/trees/fork/<n>`, `rows/clients/<tree>` or `rows/patches`; or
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

    /// `refs/agentfs/<volume>/v<MAJOR>/holder`: on a home, which pod's
    /// stage holds the volume's line ([`HolderRecord`]). Written only by a
    /// start's take and a planned stop's release, each leased at the value
    /// its writer read. Never carried, laid out or sent to a mirror.
    pub fn holder(&self) -> RemoteRef {
        RemoteRef(format!("{}holder", self.refs()))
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
            "holder" => HomeName::Holder,
            "line" => HomeName::Line,
            _ if rest.starts_with("rows/") || rest.starts_with("collisions/") => HomeName::Carried,
            _ if rest.starts_with("fenced/") => HomeName::Fenced,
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
    /// `holder`.
    Holder,
    /// `line`.
    Line,
    /// `fenced/<hold>/...`: a fenced writer's saves.
    Fenced,
    /// Anything else under the prefix (`inbox/*`, a mirror's `diverged/*`).
    Other,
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

/// One ref a push sends. `new` is always a commit, so no push deletes (the
/// tree engine's own `RefUpdate`, which may delete, is a local ref write and
/// never reaches a remote).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RefPush {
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
    /// held. Nothing was sent. On a local or `file://` remote the claims are
    /// judged in the negotiation but the update does not compare and swap
    /// (libgit2's local transport), so a writer racing between the two is
    /// overwritten there; a smart HTTP or SSH server compares, and a lost
    /// race is that ref's [`Applied::Refused`].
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

/// Why a call on a [`Remote`] reached no result.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RemoteError {
    /// No result was read. Before the update starts nothing changed; a
    /// connection lost after a smart server applied the update may have
    /// moved refs, which the next attempt reads from what the remote then
    /// holds. `message` is scrubbed of any userinfo in the remote's URL.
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
    fn push(&mut self, pushes: &[RefPush]) -> Result<PushReport, RemoteError>;

    /// Whose commit `tip` is, the commit the remote's `at` held in a stopped
    /// push: read from the volume's store when it holds it; from a local or
    /// `file://` remote read in place, opened read-only; else fetched alone
    /// (depth 1) from the remote into scratch space, never into the volume's
    /// store. A stop cancels the fetch.
    ///
    /// # Errors
    ///
    /// As [`Remote::push`].
    fn owner_of(&mut self, at: &RemoteRef, tip: CommitId) -> Result<TipOwner, RemoteError>;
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
    /// notes refs included; never `holder`, `line` or a save.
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

/// Whether a [`HolderRecord`]'s pod holds the line, or released it at a
/// planned stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HolderState {
    Held,
    Released,
}

impl HolderState {
    /// `held` or `released`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Held => "held",
            Self::Released => "released",
        }
    }
}

/// A home's `holder` (docs/remotes.md, "Homes"): which pod's stage holds
/// the volume's line. A parentless commit with the empty tree, its fields
/// in trailers, its committer and time who wrote it and when. An absent
/// `holder` is released, by no one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HolderRecord {
    /// Whose line.
    pub volume: VolumeId,
    /// The hold: the pod uid of the stage that took the line.
    pub pod: Label,
    pub state: HolderState,
    /// The record this one replaced; `held` there is a forced move.
    pub from: Option<(Label, HolderState)>,
    /// The node the pod's stage ran on, for an operator.
    pub node: Option<Label>,
}

impl HolderRecord {
    /// Whether this record says `hold` holds the line: its pod, held.
    pub fn held_by(&self, hold: &Label) -> bool {
        self.pod == *hold && self.state == HolderState::Held
    }
}

/// The holder a home lists: its commit and the record it holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holder {
    pub value: CommitId,
    pub record: HolderRecord,
}

/// What a home holds of a volume's prefix, as one read of it lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeState {
    /// The volume the prefix is: the holder's, else the line's root's.
    pub owner: TipOwner,
    /// Absent: released, by no one (a volume never taken).
    pub holder: Option<Holder>,
    /// The `line` commit listed.
    pub line: CommitId,
}

/// What a home shows of a volume's prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HomeSeen {
    /// No `line` under the prefix: the home is lost or misconfigured, or
    /// its volume was made by code that wrote no line. A start never
    /// creates.
    NoPrefix,
    Seen(HomeState),
}

/// What a take of the line did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Taken {
    /// `holder` holds the record, at this commit.
    Taken(CommitId),
    /// `holder` no longer held the value the take expected: nothing landed.
    LeaseLost,
}

/// What one push of the line did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinePushed {
    /// Every update landed: `line` holds this commit.
    Landed(CommitId),
    /// A lease no longer held (`line`, a carried ref or `holder`): nothing
    /// landed.
    LeaseLost,
    /// The home refused the whole push (a hook, a quota): its message.
    Refused(String),
}

/// What [`Home::create`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Created {
    /// Every carried ref and the line were created, in one atomic push: the
    /// volume is new on the home, with this id.
    New(VolumeId),
    /// The prefix was there already, its root this volume name's (a retried
    /// CreateVolume, on any node): its id is the volume's, and nothing was
    /// sent.
    Adopted(VolumeId),
}

/// Why [`Home::create`] made nothing.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CreateError {
    /// The home's `git receive-pack` does not advertise `atomic`: it cannot
    /// be a home (`receive.advertiseAtomic` false, or a server without it).
    #[error("the remote does not advertise atomic pushes, so it cannot be a volume's home")]
    NoAtomic,
    /// The prefix holds refs whose root is no tree volume's (no
    /// `Agentfs-Volume-Id`): nothing was sent.
    #[error("the volume's prefix on the home holds refs no tree volume wrote")]
    Unmarked,
    /// The prefix's root names another volume id: another volume took the
    /// name on this home. Nothing was sent and nothing adopted.
    #[error(
        "the volume's prefix on the home belongs to another volume (id {}); nothing was adopted",
        found.0.hyphenated()
    )]
    OtherVolume { found: VolumeId },
    #[error(transparent)]
    Remote(#[from] RemoteError),
}

/// A remote-backed volume's home, as Replication reaches it over the
/// transport (docs/remotes.md, "Homes"). Every write is one atomic push
/// (`git push --atomic`), each ref leased at the value its writer read: the
/// home applies all of them or none. [`Remote::push`] is the fenced
/// writer's push of its saves, each leased at the value listed in the same
/// call.
pub trait Home: Remote {
    /// The volume made on the home: when the prefix holds nothing, every
    /// ref of `carried` and a `line` naming them created in one atomic
    /// push, each expected absent; when the prefix's root names `id`, that
    /// volume adopted with nothing sent. `holder` is never written: absent
    /// is released.
    ///
    /// # Errors
    ///
    /// [`CreateError`]: no atomic push, refs no volume wrote, a root naming
    /// another volume id, or no result reached.
    fn create(&mut self, carried: &Carried, id: VolumeId) -> Result<Created, CreateError>;

    /// The prefix listed (`git ls-remote`), and the listed `holder`'s
    /// record read.
    ///
    /// # Errors
    ///
    /// [`RemoteError`]: no result reached, or cancelled.
    fn read(&mut self) -> Result<HomeSeen, RemoteError>;

    /// `record` written at `holder`, leased at `expect` (none: expected
    /// absent). The lease is the only check: a take contends only with other
    /// takes and a release.
    ///
    /// # Errors
    ///
    /// [`RemoteError`]: no result reached, or cancelled.
    fn take(
        &mut self,
        expect: Option<CommitId>,
        record: &HolderRecord,
    ) -> Result<Taken, RemoteError>;

    /// `line` fetched by name, with full history, into the home's own
    /// repository (whose objects the volume's store lends it), and read.
    ///
    /// # Errors
    ///
    /// [`RemoteError`]: no result reached, a line that names a tip it does
    /// not hold, or cancelled.
    fn fetch_line(&mut self) -> Result<LineSnapshot, RemoteError>;

    /// Whether `of` is `tip` or one of its ancestors, in the volume's store
    /// and the lines fetched (a commit neither holds is no ancestor).
    ///
    /// # Errors
    ///
    /// [`RemoteError`]: the repositories could not be read.
    fn holds(&mut self, tip: CommitId, of: CommitId) -> Result<bool, RemoteError>;

    /// One atomic push of the line: each of `pushes` whose value differs
    /// from `expect`'s leased at `expect`'s value (absent: expected absent),
    /// a new `line` naming `expect`'s refs with `pushes` over them, leased
    /// at `expect.value`, and `holder` leased at `holder`, the value the
    /// writer read naming it: a push lands only while its writer holds the
    /// line. With `release`, `holder` is written with the record; without,
    /// it is left at `holder`.
    ///
    /// # Errors
    ///
    /// [`RemoteError`]: no result reached, or cancelled.
    fn push_line(
        &mut self,
        pushes: &[RefPush],
        expect: &LineSnapshot,
        holder: CommitId,
        release: Option<&HolderRecord>,
    ) -> Result<LinePushed, RemoteError>;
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
/// (`agentfs_transport::git_remote::check`): where pushes go, the published
/// name, and where its secrets lie. Paths only, and a URL with no password
/// and no token: no secret byte is held here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteSpec {
    pub name: RemoteName,
    /// `pushurl`, else `url`. Its userinfo, if any, is an SSH user name.
    pub push_url: String,
    /// `agentfsRootBranch`: none, the prefix only.
    pub published: Option<PublishedName>,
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

/// A home's published branch left where it was after a held attempt: only
/// reported, it never holds the home back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublishedMiss {
    /// Someone else moved the branch off this volume's history.
    Diverged(Divergence),
    /// The push of the branch reached no result, or the home refused it (a
    /// protected branch, a hook): `kind` says which.
    NotPushed {
        at: RemoteRef,
        kind: PushFailureKind,
        message: String,
    },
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
    Failed {
        kind: PushFailureKind,
        message: String,
        retry_in: Duration,
    },
    /// The stop cancelled the attempt before it sent anything.
    Cancelled,
    /// A home's line holds this hold's values through the attempt's point
    /// (docs/remotes.md, "Homes"): its push landed, leased at the line's
    /// snapshot, or the line held them already. `released`: the planned
    /// stop's last push released the line with them. `published`: the
    /// published branch, pushed after the line, found moved by someone else,
    /// refused or not reached (left as it is, only reported).
    Held {
        line: CommitId,
        released: bool,
        published: Option<PublishedMiss>,
    },
    /// A home's `holder` names another hold: nothing of this writer's lands
    /// on the line. Each carried value the line lacks went to its save
    /// under `fenced/<hold>/` (`saved`); none went anywhere else, and the
    /// volume's other mirrors are sent nothing more. A stage not yet on the
    /// line saves nothing (`saved` empty).
    Fenced {
        /// The pod whose hold `holder` names; none when released by it.
        by: Option<Label>,
        saved: Vec<RemoteRef>,
    },
    /// A carried ref on a home is not on this hold's line (an operator
    /// wrote under the holder): nothing was sent or saved, and the attempt
    /// is retried on the schedule.
    LineMoved { refs: Vec<RemoteRef> },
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
        assert_eq!(
            p.holder().as_str(),
            format!("refs/agentfs/vol-a/{v}/holder")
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
            (p.holder(), Some(HomeName::Holder)),
            (p.line(), Some(HomeName::Line)),
            (p.fenced(&hold, CarriedRef::Root), Some(HomeName::Fenced)),
            (p.fenced(&hold, CarriedRef::Verify), Some(HomeName::Fenced)),
            (
                p.fenced_collision(&hold, TreeId::Root, commit(1)),
                Some(HomeName::Fenced),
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
