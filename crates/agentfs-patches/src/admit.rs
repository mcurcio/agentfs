//! The inbox's one judge (docs/patches.md, "Serving the queue over git";
//! docs/target-architecture/future/remote-backed-rework.md, "The chart's git
//! server as a full remote"): whether a producer's push may add or replace
//! patches in a volume's inbox, judged whole before git keeps anything. Both
//! `agentfs serve-git`'s `pre-receive` and the chart's git server's
//! (`agentfs server-hook pre-receive`, for a producer login) run it; each
//! reads the verdicts and the pushed patches its own way and hands them here.
//!
//! A push is admitted only when every update creates or replaces an
//! `inbox/<n>` under the volume's prefix, no number has landed, each new tip
//! reads as a patch with no unfit reason, the producer may offer, and a
//! barrier is added or replaced only by one that may place barriers.

use alloc::format;
use alloc::string::String;

use agentfs_contracts::patches::{
    HoldReason, InboxPatch, MAX_PATCH_PATHS, PatchNumber, PatchesRow, ProducerRights, Unfit,
    Verdict,
};
use agentfs_contracts::remote::ProposedUpdate;
use agentfs_contracts::replication::{CommitId, Prefix};

/// The pushed patches, read where git holds them in quarantine.
pub trait PatchReader {
    /// The patch `number` whose tip is `tip`, read from its commit alone.
    ///
    /// # Errors
    ///
    /// Why `tip` cannot be read as a commit.
    fn read_patch(&mut self, number: PatchNumber, tip: CommitId) -> Result<InboxPatch, String>;
}

/// Why a producer's push is refused whole.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InboxRefusal {
    /// `deleting <name> is not allowed`
    Deletion { name: String },
    /// `<name> is not a ref producers write: only <prefix>inbox/<n>`
    NotInbox { name: String },
    /// `patch <n> has landed: its number is not used again`
    Landed { number: PatchNumber },
    /// `patch <n>: its tip cannot be read as a commit: <why>`
    Unreadable { number: PatchNumber, why: String },
    /// `patch <n>: <the hold it would get>`
    Unfit { number: PatchNumber, unfit: Unfit },
    /// `may not offer patch <n> (the offer right is needed)`
    NoOffer { number: PatchNumber },
    /// `may not offer or replace barrier patch <n> (the barrier right is needed)`
    NoBarrier { number: PatchNumber },
}

/// The refusal's line, which git relays to the producer: each variant's
/// text above.
impl core::fmt::Display for InboxRefusal {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Deletion { name } => write!(f, "deleting {name} is not allowed"),
            Self::NotInbox { name } => write!(
                f,
                "{name} is not a ref producers write: only <prefix>inbox/<n>, ten digits from \
                 0000000001"
            ),
            Self::Landed { number } => {
                write!(f, "patch {number} has landed: its number is not used again")
            }
            Self::Unreadable { number, why } => {
                write!(
                    f,
                    "patch {number}: its tip cannot be read as a commit: {why}"
                )
            }
            Self::Unfit { number, unfit } => write!(f, "patch {number}: {}", unfit_reason(unfit)),
            Self::NoOffer { number } => {
                write!(
                    f,
                    "may not offer patch {number} (the offer right is needed)"
                )
            }
            Self::NoBarrier { number } => write!(
                f,
                "may not offer or replace barrier patch {number} (the barrier right is needed)"
            ),
        }
    }
}

/// Why an unfit tip is refused, in the queue's words: the hold it would get.
fn unfit_reason(unfit: &Unfit) -> String {
    match unfit {
        Unfit::MergeCommit => format!(
            "{}: a patch has one parent",
            HoldReason::MergeCommit.as_str()
        ),
        Unfit::TooLarge { paths } => format!(
            "{}: {paths} paths differ from its parent, more than {MAX_PATCH_PATHS}",
            HoldReason::TooLarge.as_str()
        ),
        Unfit::Unsupported { paths } if paths.is_empty() => format!(
            "{}: a patch has a parent on the root's line",
            HoldReason::Unsupported.as_str()
        ),
        Unfit::Unsupported { paths } => format!(
            "{}: outside the volume's layout: {}",
            HoldReason::Unsupported.as_str(),
            paths.join(", ")
        ),
    }
}

/// A producer's push to the inbox under `prefix`, judged whole against the
/// verdicts in `row` (the volume's Patches row: a landed number is never used
/// again).
///
/// # Errors
///
/// The first [`InboxRefusal`] in the push's order.
pub fn inbox(
    prefix: &Prefix,
    updates: &[ProposedUpdate],
    rights: ProducerRights,
    row: &PatchesRow,
    reader: &mut dyn PatchReader,
) -> Result<(), InboxRefusal> {
    let under = prefix.inbox_refs();
    for update in updates {
        let Some(new) = update.new else {
            return Err(InboxRefusal::Deletion {
                name: update.name.clone(),
            });
        };
        let Some(number) = update
            .name
            .strip_prefix(under.as_str())
            .and_then(|n| n.parse::<PatchNumber>().ok())
        else {
            return Err(InboxRefusal::NotInbox {
                name: update.name.clone(),
            });
        };
        if !rights.offer {
            return Err(InboxRefusal::NoOffer { number });
        }
        if row
            .patches
            .get(&number)
            .is_some_and(|record| matches!(record.verdict, Verdict::Landed { .. }))
        {
            return Err(InboxRefusal::Landed { number });
        }
        let patch = reader
            .read_patch(number, new)
            .map_err(|why| InboxRefusal::Unreadable { number, why })?;
        if let Some(unfit) = patch.unfit {
            return Err(InboxRefusal::Unfit { number, unfit });
        }
        // Replacing a barrier, whatever with, removes it; an old tip that
        // cannot be read counts as one.
        let replaces_barrier = update.old.is_some_and(|old| {
            reader
                .read_patch(number, old)
                .map_or(true, |old| old.barrier)
        });
        if (patch.barrier || replaces_barrier) && !rights.barrier {
            return Err(InboxRefusal::NoBarrier { number });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use agentfs_contracts::name::VolumeName;
    use agentfs_contracts::patches::{PatchAuthor, PatchRecord};

    use super::*;

    /// Patches by tip: the reader's answers.
    struct Tips(BTreeMap<CommitId, Result<InboxPatch, String>>);

    impl PatchReader for Tips {
        fn read_patch(&mut self, number: PatchNumber, tip: CommitId) -> Result<InboxPatch, String> {
            match self.0.get(&tip) {
                Some(Ok(patch)) => Ok(InboxPatch {
                    number,
                    ..patch.clone()
                }),
                Some(Err(why)) => Err(why.clone()),
                None => Err(format!("no commit {tip}")),
            }
        }
    }

    fn id(n: u8) -> CommitId {
        CommitId::from_bytes([n; 20])
    }

    fn patch(tip: u8, barrier: bool, unfit: Option<Unfit>) -> InboxPatch {
        InboxPatch {
            number: PatchNumber::FIRST,
            tip: id(tip),
            base: Some(id(100)),
            author: PatchAuthor {
                name: "p".into(),
                email: "p@example.invalid".into(),
                seconds: 0,
                offset_minutes: 0,
            },
            barrier,
            empty: false,
            unfit,
        }
    }

    fn prefix() -> Prefix {
        Prefix::of(&VolumeName::parse("vol-a").unwrap())
    }

    fn at(n: u64, old: Option<u8>, new: Option<u8>) -> ProposedUpdate {
        ProposedUpdate {
            name: prefix().inbox(PatchNumber::new(n).unwrap()).as_str().into(),
            old: old.map(id),
            new: new.map(id),
        }
    }

    const PRODUCER: ProducerRights = ProducerRights {
        offer: true,
        barrier: false,
    };
    const BOTH: ProducerRights = ProducerRights {
        offer: true,
        barrier: true,
    };

    /// Every refusal `serve-git`'s judge made, each named, and what it
    /// admits: a fit patch offered, a plain patch replaced by an offerer, a
    /// barrier offered or replaced by one with the barrier right.
    /// Mutation: drop the barrier right's check → red.
    #[test]
    fn inbox_refusals_are_serve_gits() {
        let mut tips = Tips(BTreeMap::from([
            (id(1), Ok(patch(1, false, None))),
            (id(2), Ok(patch(2, true, None))),
            (id(3), Ok(patch(3, false, Some(Unfit::MergeCommit)))),
            (id(4), Err("not a commit".into())),
        ]));
        let n1 = PatchNumber::FIRST;
        let n2 = PatchNumber::new(2).unwrap();
        let mut row = PatchesRow::default();
        row.patches.insert(
            n2,
            PatchRecord {
                tip: id(1),
                verdict: Verdict::Landed { at: id(9) },
            },
        );
        let judge = |updates: &[ProposedUpdate], rights, tips: &mut Tips| {
            inbox(&prefix(), updates, rights, &row, tips)
        };
        assert_eq!(judge(&[at(1, None, Some(1))], PRODUCER, &mut tips), Ok(()));
        assert_eq!(
            judge(&[at(1, Some(1), Some(1))], PRODUCER, &mut tips),
            Ok(())
        );
        assert_eq!(judge(&[at(1, None, Some(2))], BOTH, &mut tips), Ok(()));
        assert_eq!(judge(&[at(1, Some(2), Some(1))], BOTH, &mut tips), Ok(()));
        let refused = [
            (
                at(1, Some(1), None),
                PRODUCER,
                InboxRefusal::Deletion {
                    name: at(1, None, None).name,
                },
            ),
            (
                ProposedUpdate {
                    name: format!("{}root", prefix().refs()),
                    old: None,
                    new: Some(id(1)),
                },
                PRODUCER,
                InboxRefusal::NotInbox {
                    name: format!("{}root", prefix().refs()),
                },
            ),
            (
                ProposedUpdate {
                    name: format!("{}12", prefix().inbox_refs()),
                    old: None,
                    new: Some(id(1)),
                },
                PRODUCER,
                InboxRefusal::NotInbox {
                    name: format!("{}12", prefix().inbox_refs()),
                },
            ),
            (
                at(1, None, Some(1)),
                ProducerRights {
                    offer: false,
                    barrier: true,
                },
                InboxRefusal::NoOffer { number: n1 },
            ),
            (
                at(2, None, Some(1)),
                PRODUCER,
                InboxRefusal::Landed { number: n2 },
            ),
            (
                at(1, None, Some(4)),
                PRODUCER,
                InboxRefusal::Unreadable {
                    number: n1,
                    why: "not a commit".into(),
                },
            ),
            (
                at(1, None, Some(3)),
                PRODUCER,
                InboxRefusal::Unfit {
                    number: n1,
                    unfit: Unfit::MergeCommit,
                },
            ),
            (
                at(1, None, Some(2)),
                PRODUCER,
                InboxRefusal::NoBarrier { number: n1 },
            ),
            (
                at(1, Some(2), Some(1)),
                PRODUCER,
                InboxRefusal::NoBarrier { number: n1 },
            ),
            (
                at(1, Some(4), Some(1)),
                PRODUCER,
                InboxRefusal::NoBarrier { number: n1 },
            ),
        ];
        for (update, rights, refusal) in refused {
            assert_eq!(
                judge(&[at(1, None, Some(1)), update.clone()], rights, &mut tips),
                Err(refusal.clone()),
                "{update:?}"
            );
            assert!(!refusal.to_string().is_empty());
        }
        assert_eq!(
            InboxRefusal::NoBarrier { number: n1 }.to_string(),
            "may not offer or replace barrier patch 0000000001 (the barrier right is needed)"
        );
        assert_eq!(
            InboxRefusal::Unfit {
                number: n1,
                unfit: Unfit::MergeCommit
            }
            .to_string(),
            format!(
                "patch 0000000001: {}: a patch has one parent",
                HoldReason::MergeCommit.as_str()
            )
        );
    }
}
