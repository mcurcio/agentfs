//! The `moved` holds in a row (docs/library/bridge.md, "Moved"): derived
//! from the Patches row's chain alone, never counted in the bridge's own
//! state, so a restart counts the same.

use agentfs_contracts::patches::{HoldReason, Verdict};

/// One judgement on the `rows/patches` chain, newest first: its verdict and
/// whether its tip carries the bridge's own trailers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Judged {
    pub verdict: Verdict,
    pub bridge: bool,
}

/// How many `moved` holds of the bridge's tips come in a row, walking
/// `chain` (newest first) back to the first verdict of a bridge tip that is
/// not `moved`. Other producers' patches neither count nor reset it.
pub fn moved_in_a_row<'a>(chain: impl IntoIterator<Item = &'a Judged>) -> u32 {
    let mut count = 0;
    for judged in chain.into_iter().filter(|judged| judged.bridge) {
        match judged.verdict {
            Verdict::Held {
                reason: HoldReason::Moved,
                ..
            } => count += 1,
            _ => break,
        }
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentfs_contracts::replication::CommitId;
    use alloc::vec;
    use alloc::vec::Vec;

    fn moved(bridge: bool) -> Judged {
        Judged {
            verdict: Verdict::Held {
                reason: HoldReason::Moved,
                paths: Vec::new(),
                head: Some(CommitId::from_bytes([1; 20])),
            },
            bridge,
        }
    }

    fn landed(bridge: bool) -> Judged {
        Judged {
            verdict: Verdict::Landed {
                at: CommitId::from_bytes([2; 20]),
            },
            bridge,
        }
    }

    #[test]
    fn moved_holds_count_back_to_the_bridges_first_other_verdict() {
        assert_eq!(moved_in_a_row(&[]), 0);
        assert_eq!(moved_in_a_row(&[moved(true), moved(true), landed(true)]), 2);
        assert_eq!(moved_in_a_row(&[landed(true), moved(true)]), 0);
        // Another producer's patches neither count nor reset the count.
        let chain = vec![
            moved(true),
            landed(false),
            moved(false),
            moved(true),
            moved(true),
            landed(true),
            moved(true),
        ];
        assert_eq!(moved_in_a_row(&chain), 3);
    }
}
