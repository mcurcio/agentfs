//! The Volume domain's contract (docs/trees.md, "Volume identity and trailers",
//! "Volume lifecycle"): identity, spec, `ensure`, `stage`, `unstage`, the Stop
//! drain and the release verdict; a remote-backed volume's home and the
//! start decision of its cache (docs/remotes.md, "Homes"). The upgrade drain
//! is not built (docs/target-architecture/domains/volume.md).

use serde::{Deserialize, Serialize};

use crate::caps::LaunchCap;
use crate::clients::{ClientSet, FileOwner};
use crate::name::{Label, RemoteName, VolumeName};
use crate::pod::PodContext;
use crate::replication::{CommitId, LineSnapshot};
use crate::tree::TreeId;

/// The trailer every tree commit names its volume's id in, its one home: the
/// tree engine writes it, and Replication's transport reads it from a remote's
/// commit to say whose refs a prefix holds.
pub const VOLUME_ID_TRAILER: &str = "Agentfs-Volume-Id";

/// A volume's identity: random (RFC 9562 version 4), assigned once by `ensure`
/// at create, never changed. Text: the hyphenated lower-case form.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct VolumeId(pub uuid::Uuid);

/// A UUID's text, as a claim's volume context carries it.
impl std::str::FromStr for VolumeId {
    type Err = uuid::Error;

    fn from_str(text: &str) -> Result<Self, uuid::Error> {
        uuid::Uuid::parse_str(text).map(Self)
    }
}

/// The volume identity file's content (`volume` in the state area, beside
/// `format`): written once at create, read before any write at every start.
/// Every commit's `Agentfs-Volume` and `Agentfs-Volume-Id` trailers.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct VolumeIdentity {
    pub name: VolumeName,
    pub id: VolumeId,
}

/// Where a volume's history lives for good: fixed at create, like its name,
/// and carried by its claim (the PV's volume context), never by its state
/// area.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum VolumeHome {
    /// The state area on the disk that created it: the node's.
    Node,
    /// A remote-backed volume: its home is this remote of the volume's
    /// operator settings, and a node holds only a cache of it.
    Remote(RemoteName),
}

/// Who a remote-backed volume's start serves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartFor {
    /// A workload pod: its `VolumeStaged` carries this context, and its
    /// `pod_uid`, required, is the stage's hold of the line.
    Pod(PodContext),
    /// No pod: the cache of a planned stop that has not settled (a
    /// `leaving` record), started again as its own hold to push until the
    /// home holds every recorded change and the line is released.
    Leaving,
}

/// What a node's cache of a remote-backed volume holds, read once its state
/// area is open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheFacts {
    pub id: VolumeId,
    pub state: VolumeState,
    /// The cache's hold: the `pod_uid` of its last `VolumeStaged`, which
    /// later events do not change; none when it carried none.
    pub staged_for: Option<Label>,
}

/// What a remote-backed volume's start does (docs/remotes.md, "Homes").
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartDecision {
    /// Serve the node's cache as it is: the same pod's host back after a
    /// crash or a plugin restart. Its stage push landed before it served.
    ServeCache,
    /// Take the line for this pod: write `holder` leased at `expect` (none:
    /// expected absent), then lay out. `holder` is absent, released, or
    /// another pod's.
    Take { expect: Option<CommitId> },
    /// `holder` names this pod, held (it took the line, then stopped before
    /// its stage push landed): lay out without taking again.
    LayOut,
    /// A leaving: push as the cache's hold until the line is released, or
    /// save what the line lacks under `fenced/<hold>/`.
    Settle { hold: Label },
    /// Serve nothing yet: the launcher answers unavailable and is asked
    /// again.
    Wait(StartBlocked),
}

/// Why a start waits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartBlocked {
    /// The home could not be read, or did not take this start's stage push.
    Unreachable,
    /// The home answered with an HTTP redirect, which is never followed so
    /// a credential never reaches another host: the home remote's URL must
    /// be the one it redirects to (`PushFailureKind::Redirected`).
    Redirected,
    /// Other starts' takes or releases moved the home's `holder` under
    /// every take this start tried: the home answered, and the start is
    /// asked again.
    Raced,
    /// The home holds no line for the volume: lost or misconfigured. A
    /// start never creates.
    Lost,
    /// The home's prefix, or the node's cache, is another volume's.
    OtherVolume(VolumeId),
    /// The node's cache is another pod's stage: its leaving owns it.
    OtherHoldsCache,
    /// A pod start with no uid that is a safe name: it has no hold.
    NoHold,
    /// A carried ref on the home is not on the line this start laid out
    /// from: an old holder's last attempt moved it (the next start lays out
    /// again), or an operator wrote under the holder
    /// (docs/runbooks/divergence.md).
    LineMoved,
    /// A leaving start found no cache: there is nothing to push.
    NoCache,
    /// Another start took the line after this one did: its cache, never
    /// served, was removed, and the start is asked again.
    Fenced,
}

impl StartBlocked {
    /// What a host's line for a start that waits begins with.
    pub const LINE: &'static str = "tree StartWaits: ";

    /// The host's line for this wait: [`StartBlocked::LINE`], the variant's
    /// name (with what it carries), and that nothing was served.
    pub fn line(&self) -> String {
        format!("{}{self:?}: nothing was served or written", Self::LINE)
    }

    /// The name of the last wait a host's `log` printed with
    /// [`StartBlocked::line`] (`Unreachable`, `OtherVolume`, ...); none when
    /// it printed none.
    pub fn named_in(log: &str) -> Option<&str> {
        log.lines().rev().find_map(|line| {
            let rest = &line[line.find(Self::LINE)? + Self::LINE.len()..];
            rest.split(|c: char| !c.is_ascii_alphanumeric()).next()
        })
    }
}

/// One step of the start decision: the home is asked only when the cache
/// alone cannot decide.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartStep {
    /// Read the home, then decide again with what it holds.
    AskHome,
    Decided(StartDecision),
}

/// What a launcher asks for, built from its configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeSpec {
    pub name: VolumeName,
    /// The id `ensure` gives the volume when it creates it; `None` is a
    /// fresh random id. A remote-backed volume's create names one derived
    /// from its request, so a retry on any node makes the same volume.
    /// Never compared with a found volume's id.
    pub id: Option<VolumeId>,
    pub start: StartPoint,
    /// The root directory's owner when `ensure` creates the volume; `None`
    /// is the creating process's effective uid and gid. Never compared and
    /// never applied to a found volume: its root's owner is content.
    pub root_owner: Option<FileOwner>,
}

/// Where the root's history begins.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartPoint {
    /// The only start M1 builds; a line start arrives with its slice.
    Empty,
}

/// The spec field another launcher's spec disagrees on.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpecField {
    Name,
}

/// What `ensure` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnsureOutcome {
    /// No state area was there: this call created it, with a new id.
    Created,
    /// The volume was there under the same name; nothing was written.
    Found,
}

/// `ensure`'s answer. The id exists only once `ensure` has run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ensured {
    pub id: VolumeId,
    pub outcome: EnsureOutcome,
}

/// A volume's lifecycle (docs/trees.md, "Volume lifecycle"). A volume `ensure` just created is
/// `Released`: nothing is staged and nothing could be lost.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VolumeState {
    Staged,
    Draining(Drain),
    Released(Disposition),
}

/// Why a volume drains.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Drain {
    /// Its launcher stops it (`unstage`).
    Stop,
}

/// What may happen to a released volume's directory.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Disposition {
    /// Kept: the only disposition until `on_release` is built.
    Keep,
}

/// Whether the remotes hold the root's head (Replication's judgement).
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settlement {
    /// No remote: settled by definition. The only settlement until M4.
    NoRemotes,
}

/// One reason the volume may not release yet, named by the event that clears it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Blocker {
    /// `unstage`.
    Staged,
    /// `AttachmentEnded`.
    Attached(ClientSet),
    /// A take (`TreeMoved`): these trees' queues still hold entries, and
    /// none of their takes is failing.
    QueuesNotEmpty(Vec<TreeId>),
}

/// The pure release judgement of facts asked at that moment (docs/library/domains.md, VO1 and VO4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReleaseVerdict {
    /// At least one blocker.
    Wait(Vec<Blocker>),
    Release(Disposition),
}

/// The facts the release verdict judges, each asked of its owner at judgement time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseFacts {
    pub state: VolumeState,
    pub attached: ClientSet,
    pub queued: Vec<TreeId>,
    /// The queued trees whose take is failing: the drain does not wait
    /// for them (docs/trees.md, "Volume lifecycle").
    pub failing: Vec<TreeId>,
    pub settlement: Settlement,
}

/// A failed I/O, by kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IoKind {
    NoSpace,
    /// Any other errno.
    Other(i32),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum VolumeError {
    /// A fork launcher (docs/library/domains.md, VO6).
    #[error("only the volume's own launcher may do this")]
    NotPermitted,
    /// `stage` at a location `ensure` never created: mount never creates.
    #[error("no volume here: create it first with `init`")]
    NotCreated,
    #[error("another volume is here: its {0:?} differs")]
    SpecMismatch(SpecField),
    /// Another format (the trial's format 3 included), or a directory that is no
    /// state area: refused, never converted, nothing written.
    #[error("not a state area of this format; it is refused, never converted")]
    OtherFormat,
    /// Another process serves the volume.
    #[error("the volume is busy: another process holds its state area")]
    Busy,
    #[error("the volume's state could not be made durable: {0:?}")]
    NotDurable(IoKind),
    /// The state area could not be read: its path and the I/O failure.
    /// Nothing was written.
    #[error("the volume's state area could not be read: {0}")]
    Unreadable(String),
    /// The operator's rules hold one the volume does not build: refused
    /// before anything was written. Carries the refusal, naming the file and
    /// line.
    #[error("the operator's rules refuse the volume: {0}")]
    RulesRefused(String),
    /// The tree actor stopped after a recording failure, or its state is
    /// damaged, or the volume is not served: nothing more is recorded until it
    /// is reopened.
    #[error("the volume has stopped; reopen it")]
    Stopped,
    /// A cache could not be laid out from its home's line (no root on it,
    /// a tip's objects missing): nothing was served, and the
    /// partial state area is removed. A fork row that is not dropped is
    /// not one: the lay-out leaves it out (`tree ForkLeftOnHome`).
    #[error("the home's record cannot be laid out: {0}")]
    HomeUnfit(String),
}

impl From<crate::ports::StoreError> for VolumeError {
    /// A write that changed nothing for want of room or I/O is `NotDurable`;
    /// every other store failure leaves the volume unable to record (the
    /// lifecycle row is never refused).
    fn from(error: crate::ports::StoreError) -> Self {
        use crate::ports::StoreError;
        match error {
            StoreError::NotDurable(kind) => Self::NotDurable(kind),
            StoreError::Stopped | StoreError::Damaged(_) | StoreError::Refused(_) => Self::Stopped,
        }
    }
}

/// A remote-backed volume's cache, as the Volume domain reaches it: the
/// state area's facts once open, and a new state area laid out from a
/// home's line (docs/remotes.md, "Homes").
pub trait Cache {
    /// What the open cache holds.
    ///
    /// # Errors
    ///
    /// `Stopped` before the state area is open; `Unreadable`.
    fn facts(&self) -> Result<CacheFacts, VolumeError>;

    /// A new state area at this cache's path, laid out at the home's
    /// `line`: the identity file holding `identity`; the history repository
    /// holding the objects of `objects` (the bare repository the line was
    /// fetched into, full history); each carried ref's tip as its built
    /// pointer; the root's tree read whole, every file and directory on a
    /// new node number and with times now; a journal whose first record is
    /// `line.floors.next_record()`. Then `format`, as `create` writes it
    /// last. Opened, as `StateArea::open` does, with `at`. A cut-short lay-out
    /// is cleared as a cut-short create is. A fork whose row on the line is
    /// not dropped is left out, with its clients row, and named in
    /// [`LaidOut::forks_left`].
    ///
    /// # Errors
    ///
    /// `OtherFormat` for a directory that is no empty one; `Busy`;
    /// `HomeUnfit`; `NotDurable`.
    fn lay_out(
        &mut self,
        identity: &VolumeIdentity,
        line: &LineSnapshot,
        objects: &std::path::Path,
        at: &PodContext,
    ) -> Result<LaidOut, VolumeError>;
}

/// A cache laid out from its home's line ([`Cache::lay_out`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaidOut {
    /// The volume's identity, as opened.
    pub identity: VolumeIdentity,
    /// The forks whose rows on the line were not dropped, left out of the
    /// cache (forks do not move with their volume): their changes not
    /// landed in the root are only on the home.
    pub forks_left: Vec<TreeId>,
}

/// Published by Volume, each once its row is durable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VolumeEvent {
    VolumeStaged,
    VolumeDraining(Drain),
    VolumeReleased(Disposition),
}

/// The Volume domain (docs/trees.md, "Volume lifecycle").
pub trait Volume {
    /// Idempotent, at every start. Reads `format` and the volume identity file
    /// before any write: another format answers `OtherFormat`, another name
    /// `SpecMismatch(Name)`, each with the state area unchanged. No state area
    /// (or an empty directory, or a create a crash cut short): create, with a
    /// new id. Same name: `Found`, nothing written.
    ///
    /// # Errors
    ///
    /// `NotPermitted` for a fork launcher; the refusals above; `Unreadable`,
    /// `NotDurable`.
    fn ensure(
        &mut self,
        spec: VolumeSpec,
        at: &PodContext,
        by: &LaunchCap,
    ) -> Result<Ensured, VolumeError>;

    /// Recovers the volume and serves it: `Released` or `Draining(Stop)` →
    /// `Staged` (`VolumeStaged`). `at` is the history service's pod context,
    /// carried by its own commits (Root, Sync).
    ///
    /// # Errors
    ///
    /// `NotCreated`, `OtherFormat`, `Busy`, `NotPermitted`, `NotDurable`.
    fn stage(&mut self, at: &PodContext, by: &LaunchCap) -> Result<VolumeState, VolumeError>;

    /// `stage` for a workload pod: the launcher's own row steps
    /// (`VolumeStaged`, the drain's `VolumeDraining`) carry `pod`, the
    /// history service's commits `at`. A remote-backed volume's start stages
    /// this way, so its `VolumeStaged` names the pod it is staged for.
    ///
    /// # Errors
    ///
    /// As `stage`.
    fn stage_for(
        &mut self,
        at: &PodContext,
        pod: &PodContext,
        by: &LaunchCap,
    ) -> Result<VolumeState, VolumeError>;

    /// `Staged` → `Draining(Stop)` (`VolumeDraining`); then each consumed event
    /// re-judges, and `Released` once nothing blocks. Idempotent.
    ///
    /// # Errors
    ///
    /// `NotPermitted`, `NotDurable`.
    fn unstage(&mut self, by: &LaunchCap) -> Result<VolumeState, VolumeError>;

    /// Asks every judge now; never stored.
    fn release_verdict(&self) -> ReleaseVerdict;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clients::OwnerError;
    use crate::ports::StoreError;

    #[test]
    fn an_owner_is_two_decimal_numbers() {
        let owner: FileOwner = "10000:10000".parse().unwrap();
        assert_eq!(
            owner,
            FileOwner {
                uid: 10000,
                gid: 10000
            }
        );
        assert_eq!(owner.to_string().parse::<FileOwner>(), Ok(owner));
        assert_eq!(FileOwner { uid: 0, gid: 7 }.to_string(), "0:7");
        for refused in [
            "10000",
            "a:b",
            "1:2:3",
            "-1:0",
            "+1:0",
            ":1",
            "1:",
            "4294967296:0",
        ] {
            assert_eq!(
                refused.parse::<FileOwner>(),
                Err(OwnerError(refused.to_owned())),
                "{refused}"
            );
        }
    }

    /// A store that cannot record is `Stopped`, as for Clients and Trees;
    /// a write that changed nothing keeps its kind.
    #[test]
    fn each_store_failure_has_its_volume_word() {
        assert_eq!(
            VolumeError::from(StoreError::NotDurable(IoKind::NoSpace)),
            VolumeError::NotDurable(IoKind::NoSpace)
        );
        for stopped in [
            StoreError::Stopped,
            StoreError::Damaged("x".into()),
            StoreError::Refused("x".into()),
        ] {
            assert_eq!(VolumeError::from(stopped), VolumeError::Stopped);
        }
    }
}
