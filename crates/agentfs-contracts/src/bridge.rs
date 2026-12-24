//! The files bridge's contract (docs/library/bridge.md): the values a
//! request on a forge is judged by and the four ports the bridge works
//! through: [`Forge`], [`VolumeSide`], [`Validator`] and [`Recorded`], the
//! volume's rules as the bridge asks them. A request is a pull request on the forge's files branch; the
//! bridge turns an approved one into a live patch of one volume
//! (docs/patches.md, "Live patches"). The request's machine, the approval
//! rule and the base rule are `agentfs-bridge`'s; the volume side is
//! `agentfs-service::bridge`; the forge's and the validator's adapters are
//! the bridge binary's.

use std::collections::BTreeMap;
use std::fmt;

use crate::apply::ObjectId;
use crate::patches::{HoldReason, PatchNumber, Verdict};
use crate::paths::TreeName;
use crate::replication::CommitId;

/// The trailer naming the request a patch tip or a report came from.
pub const REQUEST_TRAILER: &str = "Agentfs-Bridge-Request";
/// The trailer naming the request's head commit a tip was built from.
pub const COMMIT_TRAILER: &str = "Agentfs-Bridge-Commit";
/// The trailer naming the bound tree R: the tip's `files/` subtree.
pub const BOUND_TRAILER: &str = "Agentfs-Bridge-Bound";
/// The trailer naming the root commit a projection projects.
pub const ROOT_TRAILER: &str = "Agentfs-Root";

/// GitHub's bound on check runs of one name in one check suite, and on the
/// suites a listing by ref returns: at it, a request is refused.
pub const MAX_RUNS: usize = 1000;
/// The widest clock skew, in seconds, at which approvals are judged when the
/// bridge sets a run's time from its own clock.
pub const MAX_SKEW_SECONDS: i64 = 10;
/// How far a review's time is widened, in seconds, when the bridge sets a
/// run's time from its own clock.
pub const BRIDGE_CLOCK_WIDENING_SECONDS: i64 = 60;
/// After this many `moved` holds of one request in a row the bridge alerts.
pub const MOVED_ALERT: u32 = 3;
/// The most commits between a request's base and its head the bridge checks
/// one by one; past it the request is refused. GitHub lists at most 250 of a
/// pull request's commits.
pub const MAX_REQUEST_COMMITS: usize = 250;

/// A request's number on the forge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RequestId(pub u64);

impl fmt::Display for RequestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// A forge account's numeric id: an approver's, an author's, the bridge's
/// bot's. Never a login, which can be renamed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ReviewerId(pub u64);

/// A file's type as a tree entry holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EntryKind {
    /// Mode `100644`.
    File,
    /// Mode `100755`.
    Executable,
    /// Mode `120000`: the blob is the link's target.
    Link,
}

/// One name's entry in a tree: its type, mode and blob id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Entry {
    pub kind: EntryKind,
    pub blob: ObjectId,
}

impl Entry {
    /// The entry of a git tree entry with `mode`; `None` for a mode that is
    /// no file or link (a tree, a submodule).
    pub fn from_mode(mode: u32, blob: ObjectId) -> Option<Self> {
        let kind = match mode {
            0o100644 => EntryKind::File,
            0o100755 => EntryKind::Executable,
            0o120000 => EntryKind::Link,
            _ => return None,
        };
        Some(Self { kind, blob })
    }

    /// Its git mode.
    pub fn mode(&self) -> u32 {
        match self.kind {
            EntryKind::File => 0o100644,
            EntryKind::Executable => 0o100755,
            EntryKind::Link => 0o120000,
        }
    }
}

/// `<mode> <blob>`, or `-` for an absent entry.
fn entry_text(entry: Option<&Entry>) -> String {
    match entry {
        Some(entry) => format!("{:o} {}", entry.mode(), entry.blob),
        None => "-".to_owned(),
    }
}

/// One touched name's entry before (in the root's head `H`) and after (in the
/// bound tree `R`); `None` where the tree lacks it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Bound {
    pub before: Option<Entry>,
    pub after: Option<Entry>,
}

/// The binding: every projected name the request's net change touches (the
/// touched set T), each with its entry before and after. Two previews with
/// equal bindings show the reviewer the same change of the same bytes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Binding {
    pub names: BTreeMap<TreeName, Bound>,
}

impl Binding {
    /// Its one text form, which its digest hashes: one record per name in
    /// name order, `<name>\0<before>\0<after>\0`, each entry `<mode> <blob>`
    /// in octal and hex, or `-` when absent. No name or entry holds a NUL, so
    /// two bindings with the same text are the same binding, whatever bytes
    /// (a tab, a newline) their names hold.
    pub fn canonical(&self) -> String {
        self.names
            .iter()
            .map(|(name, bound)| {
                format!(
                    "{name}\0{}\0{}\0",
                    entry_text(bound.before.as_ref()),
                    entry_text(bound.after.as_ref())
                )
            })
            .collect()
    }
}

/// A binding's digest: the git blob id of its canonical text, what a
/// preview's record carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BindingDigest(pub ObjectId);

/// The check input P: the tree of the bound tree's projected names only, as
/// the files branch lays them out, by tree id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CheckInput(pub ObjectId);

/// What one preview shows: its binding and its check input. A new preview
/// is posted only when either changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PreviewKey {
    pub binding: BindingDigest,
    pub input: CheckInput,
}

/// A preview's record on the forge (`agentfs-bridge/preview`): what it
/// showed and when the forge started it, in seconds since the epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Preview {
    pub key: PreviewKey,
    pub started_at: i64,
}

/// A check's record on the forge (`agentfs-bridge/check`): the input it
/// checked and whether it passed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CheckVerdict {
    pub input: CheckInput,
    pub passed: bool,
}

/// The runs of one name the bridge listed on one head. `complete` is false
/// when the forge's listing may have left some out (the ref's suite list was
/// at its bound and the bridge's suite was not in it): a request is then
/// refused rather than judged on a part.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Runs<T> {
    pub runs: Vec<T>,
    pub complete: bool,
}

/// A review's state as the forge reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReviewState {
    Approved,
    ChangesRequested,
    /// A comment only: never an approval or a refusal.
    Commented,
    Dismissed,
    /// Not submitted yet.
    Pending,
}

/// One review of a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Review {
    /// The forge's numeric id: later reviews have larger ids.
    pub id: u64,
    pub user: ReviewerId,
    pub state: ReviewState,
    /// The head commit the reviewer saw.
    pub commit_id: CommitId,
    /// When it was submitted, in seconds since the epoch.
    pub submitted_at: i64,
    /// Made by an App, or by an App acting for the user
    /// (`performed_via_github_app`).
    pub by_app: bool,
}

/// One request as the forge shows it now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Request {
    pub id: RequestId,
    pub author: ReviewerId,
    pub head: CommitId,
    /// It targets the files branch.
    pub on_files_branch: bool,
    pub open: bool,
}

/// Why a request is refused before any review is judged: the base rule, the
/// change's checks, the forge's run bounds, or the volume's rules.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Refusal {
    /// It does not target the files branch.
    NotOnFilesBranch,
    /// Its head reaches no projection: it shares no history with the files
    /// branch.
    NoProjection,
    /// Its merge base with the files branch is not exactly one projection:
    /// "rebase onto the files branch".
    BaseNotProjection,
    /// The volume changed these touched files since the base: "the volume
    /// changed this file; rebase onto the files branch". No merge.
    VolumeChanged { paths: Vec<TreeName> },
    /// A commit between the base and the head touches names that are not
    /// projected.
    NotProjected {
        commit: CommitId,
        paths: Vec<String>,
    },
    /// A commit between the base and the head, or the head itself, holds a
    /// touched name whose entry is no file, executable or link (a submodule's
    /// gitlink, an unusual mode): the volume has no such entry.
    UnsupportedEntry {
        commit: CommitId,
        paths: Vec<String>,
    },
    /// More than `MAX_PATCH_PATHS` changes.
    TooLarge { paths: u64 },
    /// More than [`MAX_REQUEST_COMMITS`] commits between the base and the
    /// head: "squash the request".
    TooManyCommits { commits: u64 },
    /// The head carries [`MAX_RUNS`] previews or checks: "push a new commit".
    TooManyRuns,
    /// The forge's listing of runs may be partial.
    PartialRuns,
    /// The volume's rules cannot be read: every request waits, `unsupported`.
    RulesUnreadable,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotOnFilesBranch => f.write_str("the request does not target the files branch"),
            Self::NoProjection => f.write_str(
                "the head reaches no projection of the volume: base it on the files branch",
            ),
            Self::BaseNotProjection => f.write_str(
                "the merge base with the files branch is not one projection: rebase onto the \
                 files branch",
            ),
            Self::VolumeChanged { paths } => write!(
                f,
                "the volume changed this file; rebase onto the files branch: {}",
                join(paths.iter().map(TreeName::as_str))
            ),
            Self::NotProjected { commit, paths } => write!(
                f,
                "commit {commit} touches names the bridge does not project: {}",
                join(paths.iter().map(String::as_str))
            ),
            Self::UnsupportedEntry { commit, paths } => write!(
                f,
                "commit {commit} holds entries that are no file, executable or link: {}",
                join(paths.iter().map(String::as_str))
            ),
            Self::TooLarge { paths } => write!(f, "{paths} changes are more than a patch takes"),
            Self::TooManyCommits { commits } => write!(
                f,
                "{commits} commits are more than the bridge checks ({MAX_REQUEST_COMMITS}): squash \
                 the request"
            ),
            Self::TooManyRuns => f.write_str("too many previews of this commit; push a new commit"),
            Self::PartialRuns => {
                f.write_str("the forge's list of this commit's runs may be partial")
            }
            Self::RulesUnreadable => {
                f.write_str("the volume's rules cannot be read: held unsupported")
            }
        }
    }
}

fn join<'a>(items: impl Iterator<Item = &'a str>) -> String {
    items.collect::<Vec<_>>().join(", ")
}

/// Why the approval rule does not hold for a request's current preview.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RuleRefusal {
    /// The approver's latest review that is not a comment is not an
    /// approval, or there is none.
    NotApproved,
    /// The approval is of another commit than the head.
    NotAtHead,
    /// The approver is the request's author.
    ByAuthor,
    /// The approver is the bridge's own bot.
    ByBridge,
    /// The review was made by an App, or by one acting for the approver.
    ByApp,
    /// No preview was on the head when the review was made.
    NoPreviewSeen,
    /// A preview the approver might have seen bound another change.
    PreviewsDiffer,
    /// The current check input has no passing check.
    CheckNotPassed,
    /// The forge's clock and the bridge's differ by more than
    /// [`MAX_SKEW_SECONDS`] while the bridge sets the runs' times.
    ClockSkew,
    /// See [`Refusal::TooManyRuns`].
    TooManyRuns,
    /// See [`Refusal::PartialRuns`].
    PartialRuns,
}

impl RuleRefusal {
    /// As the bridge's metric labels name it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotApproved => "not_approved",
            Self::NotAtHead => "not_at_head",
            Self::ByAuthor => "by_author",
            Self::ByBridge => "by_bridge",
            Self::ByApp => "by_app",
            Self::NoPreviewSeen => "no_preview_seen",
            Self::PreviewsDiffer => "previews_differ",
            Self::CheckNotPassed => "check_not_passed",
            Self::ClockSkew => "clock_skew",
            Self::TooManyRuns => "too_many_runs",
            Self::PartialRuns => "partial_runs",
        }
    }
}

/// Why a queued request is withdrawn: the rule failed after its submit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Trigger {
    HeadMoved,
    Dismissed,
    ChangesRequested,
    Closed,
    Retargeted,
    /// Its submit answered after the request had moved on (its head, its
    /// input or its rule changed while the push was in flight): the tip is
    /// taken back before anything else.
    Superseded,
}

/// How a request ended, as its report says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Landed {
        at: CommitId,
    },
    /// Withdrawn after its patch had landed: the landing stands.
    LandedBeforeWithdrawal {
        at: CommitId,
    },
    Withdrawn(Trigger),
    Held(HoldReason),
    /// Its tip changed nothing on the root's head (judged `skipped` or a
    /// duplicate): consumed, nothing landed.
    NothingToLand,
    CheckFailed,
    Refused(Refusal),
}

/// One request's state (the machine's, `agentfs-bridge`). `replace` is the
/// inbox number a `moved` hold left to re-queue with `--replace N`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    /// Its head, base, binding or check input changed: a preview is due.
    Published { replace: Option<PatchNumber> },
    /// Refused (§2 of the design): waits for its head or base to change.
    Refused(Refusal),
    /// A preview is posted for `key`; its check is due.
    Previewed {
        key: PreviewKey,
        replace: Option<PatchNumber>,
    },
    /// The check of `key`'s input passed; the approval rule is judged.
    Validated {
        key: PreviewKey,
        replace: Option<PatchNumber>,
    },
    /// The check of `key`'s input failed: reported, waiting for a change.
    CheckFailed { key: PreviewKey },
    /// The rule holds; it is submitted once the head, the reviews and the
    /// root's head are read fresh and it still holds.
    Approved {
        key: PreviewKey,
        replace: Option<PatchNumber>,
    },
    /// `inbox/<number>` holds `tip`.
    Queued {
        number: PatchNumber,
        tip: CommitId,
        key: PreviewKey,
    },
    /// The row names `tip` landed at `at`.
    Landed {
        number: PatchNumber,
        tip: CommitId,
        at: CommitId,
    },
    /// The row names `tip` held for a reason other than `moved`.
    Held {
        number: PatchNumber,
        tip: CommitId,
        reason: HoldReason,
    },
    /// `--skip number --live` was sent, leased on `tip`. It stays here
    /// until the row records a verdict at `number` for `skip` (withdrawn) or
    /// for `tip` (landed before withdrawal, or judged otherwise with no skip
    /// to wait for). `skip` is what the remote holds at `number` after the
    /// skip: the empty patch pushed, or what replaced `tip` when the lease
    /// was refused; `None` until the skip is answered, or when nothing is
    /// there.
    Withdrawing {
        number: PatchNumber,
        tip: CommitId,
        trigger: Trigger,
        skip: Option<CommitId>,
    },
    /// Its outcome is reported.
    Reported(Outcome),
    /// The request is closed.
    Closed,
}

impl State {
    /// As the bridge's metric labels name it.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Published { .. } => "published",
            Self::Refused(_) => "refused",
            Self::Previewed { .. } => "previewed",
            Self::Validated { .. } => "validated",
            Self::CheckFailed { .. } => "check_failed",
            Self::Approved { .. } => "approved",
            Self::Queued { .. } => "queued",
            Self::Landed { .. } => "landed",
            Self::Held { .. } => "held",
            Self::Withdrawing { .. } => "withdrawing",
            Self::Reported(_) => "reported",
            Self::Closed => "closed",
        }
    }
}

/// The inbox slot a submit takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Slot {
    /// The next free number.
    Next,
    /// `--replace N`: leased on what the remote lists.
    Replace(PatchNumber),
    /// `--skip N --live`: an empty live patch, leased on the tip it replaces.
    Skip(PatchNumber),
}

/// What the volume side reads of a volume's remote: the root's head, each
/// inbox patch's tip and the Patches row's tip.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VolumeRefs {
    pub root: Option<CommitId>,
    pub inbox: BTreeMap<PatchNumber, CommitId>,
    pub patches_row: Option<CommitId>,
}

/// What a preview is asked to judge: the request, its head, the base its
/// merge base names, and the root's head now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreviewAsk {
    pub request: RequestId,
    pub head: CommitId,
    /// The files branch's tip, whose merge base with the head is the base.
    pub files_tip: CommitId,
    /// The root's head now, `H`.
    pub root: CommitId,
}

/// A preview's result: the tip it built on `H`, what it binds, and the
/// textual diff the forge shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Previewed {
    /// The patch tip: parent `H`, only `files/` entries changed.
    pub tip: CommitId,
    /// `H`, the tip's parent.
    pub root: CommitId,
    /// The bound tree R, the tip's `files/` subtree.
    pub bound: ObjectId,
    pub binding: Binding,
    pub key: PreviewKey,
    /// The diff from `H` to the tip as the files branch names its files.
    pub diff: String,
}

/// A name's kind, as the volume's rules judge it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NameKind {
    File,
    Link,
    Dir,
}

/// The fourth port: the volume's rules as the bridge asks them, whether the
/// volume records a new name. The volume side judges every name it projects
/// by it. `agentfs_rules::RuleSet` implements it over the volume's
/// `info/exclude` and `info/attributes`.
pub trait Recorded {
    /// Whether a new `name` of `kind` is recorded in the tree with a form
    /// kept by lines or whole: not untracked, and no database group's
    /// member.
    fn records(&self, name: &str, kind: NameKind) -> bool;
}

/// The forge, as the bridge reads and writes it. Its adapter is the bridge
/// binary's (GitHub's REST API); every write is a compare-and-swap or
/// deduplicated by its key.
pub trait Forge {
    type Error: fmt::Display;

    /// Every open request on the files branch.
    fn requests(&mut self) -> Result<Vec<Request>, Self::Error>;
    /// Every review of `request`, in the forge's order.
    fn reviews(&mut self, request: RequestId) -> Result<Vec<Review>, Self::Error>;
    /// The bridge's previews on `head`.
    fn previews(&mut self, head: CommitId) -> Result<Runs<Preview>, Self::Error>;
    /// The bridge's checks on `head`.
    fn checks(&mut self, head: CommitId) -> Result<Runs<CheckVerdict>, Self::Error>;
    /// A preview of `head` posted, completed, with its binding and diff.
    fn post_preview(&mut self, head: CommitId, preview: &Previewed) -> Result<(), Self::Error>;
    /// A check of `head` posted, completed, with its output.
    fn post_check(
        &mut self,
        head: CommitId,
        verdict: CheckVerdict,
        output: &str,
    ) -> Result<(), Self::Error>;
    /// A comment on `request`.
    fn comment(&mut self, request: RequestId, text: &str) -> Result<(), Self::Error>;
    /// The files branch's tip, if it exists.
    fn files_tip(&mut self) -> Result<Option<CommitId>, Self::Error>;
    /// The files branch moved to `to`, leased on `from` (`None`: it must not
    /// exist), never forced. `false` when the lease is refused.
    fn push_files(&mut self, to: CommitId, from: Option<CommitId>) -> Result<bool, Self::Error>;
}

/// The volume, as the bridge reads it and submits patches to it with its
/// producer login. Its implementation is `agentfs-service::bridge`.
pub trait VolumeSide {
    type Error: fmt::Display;

    /// The volume's refs as its remote lists them now.
    fn refs(&mut self) -> Result<VolumeRefs, Self::Error>;
    /// A request previewed on the root's head, from history objects only: its
    /// tip, or why it is refused.
    fn preview(&mut self, ask: &PreviewAsk) -> Result<Result<Previewed, Refusal>, Self::Error>;
    /// `tip` pushed to the inbox at `slot`, leased: its number and the tip
    /// the inbox holds there. For [`Slot::Skip`], `tip` is the patch withdrawn
    /// and the answer's tip is the empty live patch pushed in its place.
    fn submit(&mut self, tip: CommitId, slot: Slot)
    -> Result<(PatchNumber, CommitId), Self::Error>;
    /// The verdict the Patches row holds for `number` at `tip`; `None` while
    /// it holds none for that tip. A `Duplicate { of }` reads as the verdict
    /// of `of`, when the row holds one for the same tip.
    fn verdict(
        &mut self,
        number: PatchNumber,
        tip: CommitId,
    ) -> Result<Option<Verdict>, Self::Error>;
    /// One projection of `root` onto the files branch's `previous` tip, with
    /// `merged` as its second parent when it lands a request.
    fn project(
        &mut self,
        root: CommitId,
        previous: Option<CommitId>,
        merged: Option<CommitId>,
    ) -> Result<CommitId, Self::Error>;
}

/// The consumer's own check of a check input, isolated from the bridge and
/// the volume. Its adapter is the bridge binary's (a Kubernetes Job).
pub trait Validator {
    type Error: fmt::Display;

    /// Runs the check on `input`: its verdict and its output.
    fn check(&mut self, input: CheckInput) -> Result<(CheckVerdict, String), Self::Error>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blob(byte: u8) -> ObjectId {
        ObjectId::from_bytes([byte; 20])
    }

    #[test]
    fn a_binding_reads_as_one_text_in_name_order() {
        let mut binding = Binding::default();
        binding.names.insert(
            TreeName::new("b").unwrap(),
            Bound {
                before: None,
                after: Some(Entry {
                    kind: EntryKind::Link,
                    blob: blob(2),
                }),
            },
        );
        binding.names.insert(
            TreeName::new("a").unwrap(),
            Bound {
                before: Some(Entry {
                    kind: EntryKind::File,
                    blob: blob(1),
                }),
                after: None,
            },
        );
        assert_eq!(
            binding.canonical(),
            format!("a\0100644 {}\0-\0b\0-\0120000 {}\0", blob(1), blob(2))
        );
    }

    #[test]
    fn names_holding_separators_bind_differently() {
        let file = Some(Entry {
            kind: EntryKind::File,
            blob: blob(1),
        });
        let one = |name: &str| {
            let mut binding = Binding::default();
            binding.names.insert(
                TreeName::new(name).unwrap(),
                Bound {
                    before: None,
                    after: file,
                },
            );
            binding
        };
        // Under a line-and-tab form, the name `a\t-\t100644 <blob>\nb` with
        // no entries read the same as two names `a` and `b`.
        let mut two = one("a");
        two.names.insert(
            TreeName::new("b").unwrap(),
            Bound {
                before: None,
                after: file,
            },
        );
        let forged = format!("a\t-\t100644 {}\nb", blob(1));
        assert_ne!(one(&forged).canonical(), two.canonical());
        assert_ne!(one("a\nb").canonical(), one("a\tb").canonical());
    }

    #[test]
    fn an_entry_reads_its_mode_back() {
        for mode in [0o100644, 0o100755, 0o120000] {
            assert_eq!(Entry::from_mode(mode, blob(0)).unwrap().mode(), mode);
        }
        assert_eq!(Entry::from_mode(0o040000, blob(0)), None);
        assert_eq!(Entry::from_mode(0o160000, blob(0)), None);
    }
}
