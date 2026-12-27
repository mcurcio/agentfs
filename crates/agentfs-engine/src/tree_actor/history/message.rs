//! Every message a tree-view commit carries, written and read here only
//! (docs/target-architecture/git-model.md §3 and §5, docs/trees.md). A trailer common to every
//! message is one edit in [`Message::render`]'s shared part.

use agentfs_contracts::name::{Label, WriterLabel};
use agentfs_contracts::pod::{PodContext, WriterAt};
use agentfs_contracts::volume::{VOLUME_ID_TRAILER, VolumeIdentity};

use super::verify::Flag;
use crate::tree_actor::journal::RowRecord;
use crate::tree_actor::rows::Chain;
use crate::tree_actor::{Error, Result};
use agentfs_contracts::TreeId;
use agentfs_referee::EventNumber;

const WRITER: &str = "Agentfs-Writer: ";
const CAUSE: &str = "Agentfs-Cause: ";
const TREE: &str = "Agentfs-Tree: ";
const EVENT: &str = "Agentfs-Event: ";
const VOLUME: &str = "Agentfs-Volume: ";
const NAMESPACE: &str = "Agentfs-Namespace: ";
const POD: &str = "Agentfs-Pod: ";
const POD_UID: &str = "Agentfs-Pod-Uid: ";
const NODE: &str = "Agentfs-Node: ";
const OPEN: &str = "Agentfs-Open: ";
const COLLISIONS: &str = "Agentfs-Collisions: ";
/// An integrator's change: who it is for and what it does (a restore's
/// commit and scope, a revert's commit, a patch's number and tip).
const SOURCE: &str = "Agentfs-Source: ";
const UNSUPPORTED: &str = "Agentfs-Unsupported: ";
/// A direct save history could not check (`super::verify`): its layout's
/// and the builder's replay's fingerprints, and the builder.
const UNVERIFIED: &str = "Agentfs-Unverified: ";
/// The cause a direct save's commit carries, written by `render` and read by `direct_event`.
const DIRECT: &str = "Direct";
/// A group's point's cause (git-model §3, "The point step").
const POINT: &str = "Point";
const ENVELOPE: &str = "Agentfs-Format: envelope-2";
/// The format of a commit whose tree holds a member's pieces.
const PIECES: &str = "Agentfs-Format: envelope-3";
/// The format of a commit whose tree holds a keyed entry (and may hold
/// pieces).
const KEYED: &str = "Agentfs-Format: envelope-4";
const KIND: &str = "Agentfs-Kind: ";
const BY: &str = "Agentfs-By: ";
/// An event commit's format: no file-commit reader takes one for a save.
const ROW_FORMAT: &str = "Agentfs-Format: row-1";

/// A direct save's subject word: the call that saved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tree_actor) enum Action {
    Create,
    Rename,
    Unlink,
    Mkdir,
    Rmdir,
    Symlink,
    /// A chmod or chown.
    Meta,
    /// A write-open's close.
    Direct,
    /// A group's point.
    Point,
}

impl Action {
    fn word(self) -> &'static str {
        match self {
            Self::Create => "Create",
            Self::Rename => "Rename",
            Self::Unlink => "Unlink",
            Self::Mkdir => "Mkdir",
            Self::Rmdir => "Rmdir",
            Self::Symlink => "Symlink",
            Self::Meta => "Meta",
            Self::Direct => "Direct",
            Self::Point => "Point",
        }
    }
}

/// One tree-view commit's message.
pub(in crate::tree_actor) enum Message<'a> {
    /// Writer `agentfs` with the history service's pod context, tree `root`, event 0, and no
    /// `Agentfs-Format`: its absence marks the Root commit.
    Root { service: &'a PodContext },
    /// "{action} by {writer}"; `Agentfs-Cause: Direct`; `Agentfs-Open` when the save closed an
    /// open; `Agentfs-Unverified`, the last trailer, when the builder's replay of the save did
    /// not match its record.
    Direct {
        action: Action,
        by: &'a WriterAt,
        tree: TreeId,
        event: EventNumber,
        open: Option<u64>,
        unverified: Option<&'a Flag>,
    },
    /// An integrator's change, one Apply step: "{action} by {writer}", `Agentfs-Cause: Direct`,
    /// and `Agentfs-Source` after the format.
    Apply {
        action: &'a str,
        by: &'a WriterAt,
        tree: TreeId,
        event: EventNumber,
        source: &'a str,
        /// A live patch's: `Agentfs-Land: live` after the source.
        live: bool,
        /// `Agentfs-Unsupported` after the source: the paths that keep the
        /// change from landing, if any.
        unsupported: &'a [String],
    },
    /// "Landing by {writer}": `landed` is the queued commit's writer and pod context, read by
    /// [`writer_at`] (git-model §3). `Agentfs-Collisions` when any.
    Landing {
        landed: &'a WriterAt,
        tree: TreeId,
        event: EventNumber,
        collisions: &'a [agentfs_referee::Collision],
    },
    /// Writer `agentfs` with the history service's pod context.
    Sync {
        service: &'a PodContext,
        tree: TreeId,
        event: EventNumber,
    },
    /// An event commit on a row chain: "{kind} {detail}"; `Agentfs-Kind`,
    /// `Agentfs-By`, the chain's tree (none for the volume's), the step, the
    /// volume, the principal's pod context, `Agentfs-Format: row-1`. No
    /// `Agentfs-Writer` or `Agentfs-Cause`: no file-commit reader takes it
    /// for a save.
    Row {
        row: &'a RowRecord,
        chain: Chain,
        event: EventNumber,
    },
}

/// Each pod trailer's key and its field, in trailer order.
fn pod_fields(at: &PodContext) -> [(&'static str, Option<&Label>); 4] {
    [
        (NAMESPACE, at.namespace.as_ref()),
        (POD, at.pod.as_ref()),
        (POD_UID, at.pod_uid.as_ref()),
        (NODE, at.node.as_ref()),
    ]
}

impl Message<'_> {
    /// The message's bytes: subject, blank line, Writer, Cause, Tree, Event, Volume, Volume-Id,
    /// each present pod field, Format, then Open or Collisions, then Unverified, each line ending
    /// in '\n'.
    ///
    /// # Errors
    ///
    /// The collisions' JSON only.
    pub(in crate::tree_actor) fn render(&self, volume: &VolumeIdentity) -> Result<String> {
        let agentfs = WriterLabel::agentfs();
        let (subject, writer, at, cause, tree, event) = match self {
            Self::Root { service } => (
                "Root".to_owned(),
                &agentfs,
                *service,
                "Root",
                TreeId::Root,
                None,
            ),
            Self::Direct {
                action,
                by,
                tree,
                event,
                ..
            } => (
                format!("{} by {}", action.word(), by.writer),
                &by.writer,
                &by.at,
                if *action == Action::Point {
                    POINT
                } else {
                    DIRECT
                },
                *tree,
                Some(*event),
            ),
            Self::Apply {
                action,
                by,
                tree,
                event,
                ..
            } => (
                format!("{action} by {}", by.writer),
                &by.writer,
                &by.at,
                DIRECT,
                *tree,
                Some(*event),
            ),
            Self::Landing {
                landed,
                tree,
                event,
                ..
            } => (
                format!("Landing by {}", landed.writer),
                &landed.writer,
                &landed.at,
                "Landing",
                *tree,
                Some(*event),
            ),
            Self::Sync {
                service,
                tree,
                event,
            } => (
                "Sync".to_owned(),
                &agentfs,
                *service,
                "Sync",
                *tree,
                Some(*event),
            ),
            Self::Row { row, chain, event } => {
                return Ok(render_row(row, *chain, *event, volume));
            }
        };
        let mut message = format!(
            "{subject}\n\n{WRITER}{writer}\n{CAUSE}{cause}\n{TREE}{tree}\n{EVENT}{}\n",
            event.map_or(0, EventNumber::get),
        );
        push_volume_and_pod(&mut message, volume, at);
        if event.is_some() {
            message.push_str(ENVELOPE);
            message.push('\n');
        }
        match self {
            Self::Direct {
                open: Some(open), ..
            } => message.push_str(&format!("{OPEN}{open}\n")),
            Self::Apply {
                source,
                live,
                unsupported,
                ..
            } => {
                message.push_str(&format!("{SOURCE}{source}\n"));
                if !unsupported.is_empty() {
                    let paths = serde_json::to_string(unsupported)?;
                    message.push_str(&format!("{UNSUPPORTED}{paths}\n"));
                }
                if *live {
                    message.push_str(&format!(
                        "{}: {}\n",
                        agentfs_contracts::patches::LIVE_TRAILER,
                        agentfs_contracts::patches::LIVE_VALUE
                    ));
                }
            }
            Self::Landing { collisions, .. } if !collisions.is_empty() => message.push_str(
                &format!("{COLLISIONS}{}\n", serde_json::to_string(collisions)?),
            ),
            _ => {}
        }
        if let Self::Direct {
            unverified: Some(flag),
            ..
        } = self
        {
            let replayed = flag
                .replayed
                .map_or_else(|| "none".to_owned(), |f| f.to_string());
            message.push_str(&format!(
                "{UNVERIFIED}recorded {} replayed {replayed} by {}\n",
                flag.recorded, flag.builder
            ));
        }
        Ok(message)
    }
}

/// The trailers every message shares after its event: the volume, its id, and
/// each present pod field.
fn push_volume_and_pod(message: &mut String, volume: &VolumeIdentity, at: &PodContext) {
    message.push_str(&format!(
        "{VOLUME}{}\n{VOLUME_ID_TRAILER}: {}\n",
        volume.name,
        volume.id.0.hyphenated()
    ));
    for (key, value) in pod_fields(at) {
        if let Some(value) = value {
            message.push_str(&format!("{key}{value}\n"));
        }
    }
}

/// An event commit's message (git-model §4): subject, Kind, By, the chain's
/// tree, Event, the shared trailers, then the row format.
fn render_row(
    row: &RowRecord,
    chain: Chain,
    event: EventNumber,
    volume: &VolumeIdentity,
) -> String {
    let subject = if row.detail.is_empty() {
        row.kind.clone()
    } else {
        format!("{} {}", row.kind, row.detail)
    };
    let mut message = format!("{subject}\n\n{KIND}{}\n{BY}{}\n", row.kind, row.by);
    if let Some(tree) = chain.tree() {
        message.push_str(&format!("{TREE}{tree}\n"));
    }
    message.push_str(&format!("{EVENT}{event}\n"));
    push_volume_and_pod(&mut message, volume, &row.at);
    message.push_str(ROW_FORMAT);
    message.push('\n');
    message
}

fn lines(message: &[u8]) -> Option<std::str::Lines<'_>> {
    std::str::from_utf8(message).ok().map(str::lines)
}

/// `Agentfs-Tree`'s first line: None if absent or the message is not UTF-8.
///
/// # Errors
///
/// [`crate::tree_actor::Error::Format`] if it names no tree.
pub(in crate::tree_actor) fn tree_of(message: &[u8]) -> Result<Option<TreeId>> {
    lines(message)
        .and_then(|mut lines| lines.find_map(|l| l.strip_prefix(TREE)))
        .map(|text| Ok(text.parse()?))
        .transpose()
}

/// The live patch a commit is the Apply of: its `Agentfs-Source: patch <n>
/// <tip>` when it also carries `Agentfs-Land: live` (ledger R19); none for
/// any other commit, or a message that is not UTF-8.
pub(in crate::tree_actor) fn live_patch(
    message: &[u8],
) -> Option<(
    agentfs_contracts::patches::PatchNumber,
    agentfs_contracts::replication::CommitId,
)> {
    use agentfs_contracts::patches::{LIVE_TRAILER, LIVE_VALUE};
    let all: Vec<&str> = lines(message)?.collect();
    let live = all.iter().any(|line| {
        line.split_once(": ").is_some_and(|(key, value)| {
            key.eq_ignore_ascii_case(LIVE_TRAILER) && value.trim() == LIVE_VALUE
        })
    });
    if !live {
        return None;
    }
    let source = all.iter().find_map(|line| line.strip_prefix(SOURCE))?;
    let mut words = source.split(' ');
    match (words.next(), words.next(), words.next(), words.next()) {
        (Some("patch"), Some(number), Some(tip), None) => {
            Some((number.parse().ok()?, tip.parse().ok()?))
        }
        _ => None,
    }
}

/// The paths that keep a commit's change from landing (its
/// `Agentfs-Unsupported`); empty for any other commit.
///
/// # Errors
///
/// A value that is no JSON list of strings.
pub(in crate::tree_actor) fn unsupported(message: &[u8]) -> Result<Vec<String>> {
    lines(message)
        .and_then(|mut all| all.find_map(|line| line.strip_prefix(UNSUPPORTED)))
        .map_or(Ok(Vec::new()), |json| Ok(serde_json::from_str(json)?))
}

/// The commit's `Agentfs-Source`; none where it has none.
pub(in crate::tree_actor) fn source_of(message: &[u8]) -> Option<&str> {
    lines(message)?.find_map(|line| line.strip_prefix(SOURCE))
}

/// A row commit's event: its `Agentfs-Kind` and pod trailers; `None` for a
/// commit with no kind, or a message that is not UTF-8.
///
/// # Errors
///
/// [`Error::Format`] for a pod value that does not parse.
pub(in crate::tree_actor) fn row_event(message: &[u8]) -> Result<Option<(String, PodContext)>> {
    let Some(all) = lines(message) else {
        return Ok(None);
    };
    let first = |key: &str| all.clone().find_map(|line| line.strip_prefix(key));
    let Some(kind) = first(KIND) else {
        return Ok(None);
    };
    let label = |key: &str| {
        first(key)
            .map(|text| Label::parse(text).map_err(|_| Error::Format))
            .transpose()
    };
    Ok(Some((
        kind.to_owned(),
        PodContext {
            namespace: label(NAMESPACE)?,
            pod: label(POD)?,
            pod_uid: label(POD_UID)?,
            node: label(NODE)?,
        },
    )))
}

/// The first `Agentfs-Writer` and the first of each pod trailer: `None` if no writer trailer or
/// the message is not UTF-8.
///
/// # Errors
///
/// [`Error::Format`] for a writer or pod value that does not parse.
pub(in crate::tree_actor) fn writer_at(message: &[u8]) -> Result<Option<WriterAt>> {
    let Some(all) = lines(message) else {
        return Ok(None);
    };
    let first = |key: &str| all.clone().find_map(|line| line.strip_prefix(key));
    let Some(writer) = first(WRITER) else {
        return Ok(None);
    };
    let label = |key: &str| {
        first(key)
            .map(|text| Label::parse(text).map_err(|_| Error::Format))
            .transpose()
    };
    Ok(Some(WriterAt {
        writer: WriterLabel::parse(writer).map_err(|_| Error::Format)?,
        at: PodContext {
            namespace: label(NAMESPACE)?,
            pod: label(POD)?,
            pod_uid: label(POD_UID)?,
            node: label(NODE)?,
        },
    }))
}

/// The event of an `Agentfs-Cause: Direct` or `Point` commit, a step's own (its first
/// `Agentfs-Event`); None for any other, or when that event is no number.
pub(in crate::tree_actor) fn direct_event(message: &[u8]) -> Option<EventNumber> {
    let mut all = lines(message)?;
    if !all.clone().any(|line| {
        line.strip_prefix(CAUSE)
            .is_some_and(|cause| cause == DIRECT || cause == POINT)
    }) {
        return None;
    }
    all.find_map(|line| line.strip_prefix(EVENT))
        .and_then(|s| s.parse::<u64>().ok())
        .map(EventNumber::new)
}

/// The flag of a direct save history could not check: its `Agentfs-Unverified` trailer read back;
/// `None` when it has none, or one that does not parse.
pub(in crate::tree_actor) fn unverified(message: &[u8]) -> Option<Flag> {
    let text = lines(message)?.find_map(|line| line.strip_prefix(UNVERIFIED))?;
    let rest = text.strip_prefix("recorded ")?;
    let (recorded, rest) = rest.split_once(" replayed ")?;
    let (replayed, builder) = rest.split_once(" by ")?;
    Some(Flag {
        recorded: recorded.parse().ok()?,
        replayed: match replayed {
            "none" => None,
            fingerprint => Some(fingerprint.parse().ok()?),
        },
        builder: builder.to_owned(),
    })
}

/// The open a direct save closed (its `Agentfs-Open`); `None` for a save that closed none.
pub(in crate::tree_actor) fn open_of(message: &[u8]) -> Option<u64> {
    lines(message)?
        .find_map(|line| line.strip_prefix(OPEN))
        .and_then(|text| text.parse().ok())
}

/// Every `Agentfs-Collisions` line's entries, in order; empty if none or not UTF-8.
///
/// # Errors
///
/// A line whose JSON is no list of collisions.
pub(in crate::tree_actor) fn collisions(message: &[u8]) -> Result<Vec<agentfs_referee::Collision>> {
    let mut all = Vec::new();
    for json in lines(message)
        .into_iter()
        .flatten()
        .filter_map(|line| line.strip_prefix(COLLISIONS))
    {
        all.extend(serde_json::from_str::<Vec<agentfs_referee::Collision>>(
            json,
        )?);
    }
    Ok(all)
}

/// The format trailer a tree commit needs (docs/trees.md, "What a commit
/// holds"), ordered: a later one may hold what an earlier one does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::tree_actor) enum Envelope {
    /// `Agentfs-Format: envelope-2`: lines files only.
    Lines,
    /// `envelope-3`: the tree holds a member's pieces.
    Pieces,
    /// `envelope-4`: the tree holds a keyed entry (and may hold pieces).
    Keyed,
}

impl Envelope {
    /// The trailer's whole line, without its newline.
    pub(in crate::tree_actor) fn trailer(self) -> &'static str {
        match self {
            Self::Lines => ENVELOPE,
            Self::Pieces => PIECES,
            Self::Keyed => KEYED,
        }
    }
}

/// Whether the commit is an envelope (`Agentfs-Format: envelope-2`, `-3`
/// or `-4`, [`Envelope`]): every commit but the Root.
pub(in crate::tree_actor) fn is_envelope(message: &[u8]) -> bool {
    lines(message).is_some_and(|mut lines| {
        lines.any(|line| {
            [Envelope::Lines, Envelope::Pieces, Envelope::Keyed]
                .iter()
                .any(|e| e.trailer() == line)
        })
    })
}

/// A tree commit's message in the format its tree needs: its `envelope-2`
/// line replaced by `envelope`'s (an older reader refuses a format it does
/// not know rather than misread it).
pub(in crate::tree_actor) fn with_envelope(message: &str, envelope: Envelope) -> String {
    if envelope == Envelope::Lines {
        return message.to_owned();
    }
    let mut out = String::with_capacity(message.len());
    for line in message.split_inclusive('\n') {
        if line.strip_suffix('\n') == Some(ENVELOPE) {
            out.push_str(envelope.trailer());
            out.push('\n');
        } else {
            out.push_str(line);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use agentfs_contracts::name::VolumeName;
    use agentfs_contracts::volume::VolumeId;

    use super::*;
    use agentfs_referee::MergeFileIdentity;
    use agentfs_referee::{Collision, CollisionKind, Version};

    const VOLUME_TEXT: &str =
        "Agentfs-Volume: t\nAgentfs-Volume-Id: 00000000-0000-0000-0000-00000000002a\n";
    const POD_TEXT: &str =
        "Agentfs-Namespace: ns\nAgentfs-Pod: p-1\nAgentfs-Pod-Uid: u-1\nAgentfs-Node: n1\n";

    fn volume() -> VolumeIdentity {
        VolumeIdentity {
            name: VolumeName::parse("t").unwrap(),
            id: VolumeId(uuid::Uuid::from_u128(42)),
        }
    }

    fn pod() -> PodContext {
        let label = |text| Some(Label::parse(text).unwrap());
        PodContext {
            namespace: label("ns"),
            pod: label("p-1"),
            pod_uid: label("u-1"),
            node: label("n1"),
        }
    }

    fn by(writer: &str, at: PodContext) -> WriterAt {
        WriterAt {
            writer: WriterLabel::parse(writer).unwrap(),
            at,
        }
    }

    fn root_text() -> String {
        format!(
            "Root\n\nAgentfs-Writer: agentfs\nAgentfs-Cause: Root\nAgentfs-Tree: root\nAgentfs-Event: 0\n{VOLUME_TEXT}"
        )
    }

    fn render(message: &Message<'_>) -> String {
        message.render(&volume()).unwrap()
    }

    fn collision() -> Collision {
        Collision {
            lost: Version::Name {
                file: MergeFileIdentity(3),
                version: EventNumber::new(9),
            },
            winner: Version::Line {
                file: MergeFileIdentity(3),
                version: "10:2".parse().unwrap(),
            },
            kind: CollisionKind::Line,
        }
    }

    fn direct(open: Option<u64>) -> String {
        render(&Message::Direct {
            action: Action::Rename,
            by: &by("w x", PodContext::default()),
            tree: TreeId::Fork(7),
            event: EventNumber::new(42),
            open,
            unverified: None,
        })
    }

    #[test]
    fn each_message_renders_its_literal_bytes() {
        assert_eq!(
            render(&Message::Root {
                service: &PodContext::default()
            }),
            root_text()
        );
        assert_eq!(
            render(&Message::Root { service: &pod() }),
            format!("{}{POD_TEXT}", root_text())
        );
        assert_eq!(
            direct(None),
            format!(
                "Rename by w x\n\nAgentfs-Writer: w x\nAgentfs-Cause: Direct\nAgentfs-Tree: fork/7\nAgentfs-Event: 42\n{VOLUME_TEXT}Agentfs-Format: envelope-2\n"
            )
        );
        assert_eq!(
            direct(Some(5)),
            format!(
                "Rename by w x\n\nAgentfs-Writer: w x\nAgentfs-Cause: Direct\nAgentfs-Tree: fork/7\nAgentfs-Event: 42\n{VOLUME_TEXT}Agentfs-Format: envelope-2\nAgentfs-Open: 5\n"
            )
        );
        let partial = PodContext {
            pod: Some(Label::parse("p-1").unwrap()),
            ..PodContext::default()
        };
        assert_eq!(
            render(&Message::Direct {
                action: Action::Direct,
                by: &by("w", partial),
                tree: TreeId::Root,
                event: EventNumber::new(3),
                open: Some(2),
                unverified: None,
            }),
            format!(
                "Direct by w\n\nAgentfs-Writer: w\nAgentfs-Cause: Direct\nAgentfs-Tree: root\nAgentfs-Event: 3\n{VOLUME_TEXT}Agentfs-Pod: p-1\nAgentfs-Format: envelope-2\nAgentfs-Open: 2\n"
            )
        );
        for (action, word) in [
            (Action::Create, "Create"),
            (Action::Rename, "Rename"),
            (Action::Unlink, "Unlink"),
            (Action::Direct, "Direct"),
        ] {
            let text = render(&Message::Direct {
                action,
                by: &by("w", PodContext::default()),
                tree: TreeId::Root,
                event: EventNumber::new(1),
                open: None,
                unverified: None,
            });
            assert!(text.starts_with(&format!("{word} by w\n\n")), "{text}");
        }
        let landing = |at: PodContext, collisions: &[Collision]| {
            render(&Message::Landing {
                landed: &by("c3", at),
                tree: TreeId::Root,
                event: EventNumber::new(8),
                collisions,
            })
        };
        assert_eq!(
            landing(PodContext::default(), &[]),
            format!(
                "Landing by c3\n\nAgentfs-Writer: c3\nAgentfs-Cause: Landing\nAgentfs-Tree: root\nAgentfs-Event: 8\n{VOLUME_TEXT}Agentfs-Format: envelope-2\n"
            )
        );
        assert_eq!(
            landing(pod(), &[collision()]),
            format!(
                "Landing by c3\n\nAgentfs-Writer: c3\nAgentfs-Cause: Landing\nAgentfs-Tree: root\nAgentfs-Event: 8\n{VOLUME_TEXT}{POD_TEXT}Agentfs-Format: envelope-2\nAgentfs-Collisions: [{{\"lost\":{{\"Name\":{{\"file\":3,\"version\":9}}}},\"winner\":{{\"Line\":{{\"file\":3,\"version\":\"10:2\"}}}},\"kind\":\"Line\"}}]\n"
            )
        );
        for (service, pods) in [(PodContext::default(), ""), (pod(), POD_TEXT)] {
            assert_eq!(
                render(&Message::Sync {
                    service: &service,
                    tree: TreeId::Fork(70),
                    event: EventNumber::new(11),
                }),
                format!(
                    "Sync\n\nAgentfs-Writer: agentfs\nAgentfs-Cause: Sync\nAgentfs-Tree: fork/70\nAgentfs-Event: 11\n{VOLUME_TEXT}{pods}Agentfs-Format: envelope-2\n"
                )
            );
        }
    }

    #[test]
    fn a_row_message_is_its_literal_text() {
        let row = |detail: &str, at: PodContext| RowRecord {
            chain: String::new(),
            row: "{}".to_owned(),
            kind: "ForkCreated".to_owned(),
            detail: detail.to_owned(),
            by: "launcher cli".to_owned(),
            at,
        };
        let fork = row("", PodContext::default());
        assert_eq!(
            render(&Message::Row {
                row: &fork,
                chain: Chain::Trees(agentfs_contracts::tree::ForkId(7)),
                event: EventNumber::new(7),
            }),
            format!(
                "ForkCreated\n\nAgentfs-Kind: ForkCreated\nAgentfs-By: launcher cli\nAgentfs-Tree: fork/7\nAgentfs-Event: 7\n{VOLUME_TEXT}Agentfs-Format: row-1\n"
            )
        );
        let detailed = row("of root", pod());
        assert_eq!(
            render(&Message::Row {
                row: &detailed,
                chain: Chain::Volume,
                event: EventNumber::new(12),
            }),
            format!(
                "ForkCreated of root\n\nAgentfs-Kind: ForkCreated\nAgentfs-By: launcher cli\nAgentfs-Event: 12\n{VOLUME_TEXT}{POD_TEXT}Agentfs-Format: row-1\n"
            )
        );
        let text = render(&Message::Row {
            row: &fork,
            chain: Chain::Clients(TreeId::Root),
            event: EventNumber::new(3),
        });
        assert!(text.contains("\nAgentfs-Tree: root\n"), "{text}");
        // No file-commit reader takes an event commit for a save.
        assert_eq!(writer_at(text.as_bytes()).unwrap(), None);
        assert_eq!(direct_event(text.as_bytes()), None);
        assert!(!is_envelope(text.as_bytes()));
    }

    #[test]
    fn an_unverified_trailer_is_the_last_and_reads_back() {
        use crate::tree_actor::recording::layout::Fingerprint;
        let recorded = Fingerprint {
            len: 12,
            digest: 0xab,
        };
        for replayed in [
            None,
            Some(Fingerprint {
                len: 11,
                digest: 0xcd,
            }),
        ] {
            let flag = Flag {
                recorded,
                replayed,
                builder: "agentfs 0.1.0 build 0123456789abcdef".to_owned(),
            };
            let text = render(&Message::Direct {
                action: Action::Direct,
                by: &by("w", PodContext::default()),
                tree: TreeId::Root,
                event: EventNumber::new(3),
                open: Some(2),
                unverified: Some(&flag),
            });
            let last = text.lines().last().unwrap();
            assert!(last.starts_with("Agentfs-Unverified: recorded 12:00000000000000ab replayed "));
            assert!(is_envelope(text.as_bytes()));
            assert_eq!(unverified(text.as_bytes()), Some(flag));
            assert_eq!(open_of(text.as_bytes()), Some(2));
        }
        assert_eq!(unverified(direct(Some(5)).as_bytes()), None);
    }

    #[test]
    fn writer_at_reads_back_what_render_writes() {
        let partial = PodContext {
            node: Some(Label::parse("n1").unwrap()),
            ..PodContext::default()
        };
        for at in [PodContext::default(), pod(), partial] {
            let writer = by("w x", at);
            let text = render(&Message::Direct {
                action: Action::Direct,
                by: &writer,
                tree: TreeId::Fork(1),
                event: EventNumber::new(2),
                open: None,
                unverified: None,
            });
            assert_eq!(writer_at(text.as_bytes()).unwrap(), Some(writer.clone()));
            let landed = render(&Message::Landing {
                landed: &writer,
                tree: TreeId::Root,
                event: EventNumber::new(3),
                collisions: &[],
            });
            assert_eq!(writer_at(landed.as_bytes()).unwrap(), Some(writer));
        }
        assert_eq!(
            writer_at(render(&Message::Root { service: &pod() }).as_bytes()).unwrap(),
            Some(by("agentfs", pod()))
        );
        assert_eq!(writer_at(b"no trailer\n").unwrap(), None);
        assert_eq!(writer_at(b"\xff\nAgentfs-Writer: w\n").unwrap(), None);
        assert!(matches!(
            writer_at(b"x\n\nAgentfs-Writer: w\nAgentfs-Pod: a b\n"),
            Err(Error::Format)
        ));
        assert!(matches!(
            writer_at(format!("x\n\nAgentfs-Writer: {}\n", "w".repeat(257)).as_bytes()),
            Err(Error::Format)
        ));
    }

    #[test]
    fn tree_of_reads_the_first_tree_trailer() {
        assert_eq!(tree_of(root_text().as_bytes()).unwrap(), Some(TreeId::Root));
        assert_eq!(
            tree_of(direct(None).as_bytes()).unwrap(),
            Some(TreeId::Fork(7))
        );
        assert_eq!(
            tree_of(b"x\n\nAgentfs-Tree: fork/1\nAgentfs-Tree: fork/2\n").unwrap(),
            Some(TreeId::Fork(1))
        );
        assert_eq!(tree_of(b"no trailer\n").unwrap(), None);
        assert_eq!(tree_of(b"\xff\nAgentfs-Tree: root\n").unwrap(), None);
        assert!(matches!(
            tree_of(b"Agentfs-Tree: main\n"),
            Err(Error::Format)
        ));
    }

    #[test]
    fn direct_event_reads_a_direct_saves_event_only() {
        assert_eq!(
            direct_event(direct(Some(5)).as_bytes()),
            Some(EventNumber::new(42))
        );
        assert_eq!(direct_event(root_text().as_bytes()), None);
        let landing = render(&Message::Landing {
            landed: &by("w", PodContext::default()),
            tree: TreeId::Root,
            event: EventNumber::new(8),
            collisions: &[],
        });
        assert_eq!(direct_event(landing.as_bytes()), None);
        let sync = render(&Message::Sync {
            service: &PodContext::default(),
            tree: TreeId::Fork(7),
            event: EventNumber::new(8),
        });
        assert_eq!(direct_event(sync.as_bytes()), None);
        assert_eq!(
            direct_event(b"Agentfs-Cause: Direct\nAgentfs-Event: 3\nAgentfs-Event: 4\n"),
            Some(EventNumber::new(3))
        );
        assert_eq!(
            direct_event(b"Agentfs-Cause: Direct\nAgentfs-Event: x\n"),
            None
        );
        assert_eq!(
            direct_event(b"\xff\nAgentfs-Cause: Direct\nAgentfs-Event: 3\n"),
            None
        );
    }

    #[test]
    fn collisions_reads_every_collisions_line_in_order() {
        let one = render(&Message::Landing {
            landed: &by("w", PodContext::default()),
            tree: TreeId::Root,
            event: EventNumber::new(8),
            collisions: &[collision()],
        });
        assert_eq!(collisions(one.as_bytes()).unwrap(), [collision()]);
        let mut second = collision();
        second.kind = CollisionKind::Whole;
        let two = format!(
            "{one}{COLLISIONS}{}\n",
            serde_json::to_string(&[second.clone()]).unwrap()
        );
        assert_eq!(collisions(two.as_bytes()).unwrap(), [collision(), second]);
        assert!(collisions(direct(None).as_bytes()).unwrap().is_empty());
        assert!(
            collisions(b"\xff\nAgentfs-Collisions: nonsense\n")
                .unwrap()
                .is_empty()
        );
        assert!(collisions(b"Agentfs-Collisions: nonsense\n").is_err());
    }

    #[test]
    fn every_message_but_the_roots_is_an_envelope() {
        assert!(!is_envelope(root_text().as_bytes()));
        assert!(is_envelope(direct(None).as_bytes()));
        assert!(!is_envelope(b"\xff\nAgentfs-Format: envelope-2\n"));
        assert!(!is_envelope(b"x\n\nAgentfs-Format: envelope-2 \n"));
    }

    /// Each envelope replaces the rendered `envelope-2` line and is read
    /// back as an envelope; a format no builder writes is not one.
    #[test]
    fn each_envelope_replaces_the_format_line_and_reads_back() {
        let text = direct(None);
        assert_eq!(with_envelope(&text, Envelope::Lines), text);
        for (envelope, line) in [
            (Envelope::Pieces, "Agentfs-Format: envelope-3"),
            (Envelope::Keyed, "Agentfs-Format: envelope-4"),
        ] {
            let out = with_envelope(&text, envelope);
            assert!(out.lines().any(|l| l == line), "{out}");
            assert!(!out.lines().any(|l| l == ENVELOPE), "{out}");
            assert!(is_envelope(out.as_bytes()));
        }
        assert!(Envelope::Lines < Envelope::Pieces && Envelope::Pieces < Envelope::Keyed);
        assert!(!is_envelope(b"x\n\nAgentfs-Format: envelope-5\n"));
    }
}
