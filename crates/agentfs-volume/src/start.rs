//! A remote-backed volume's start, pure (docs/remotes.md, "Homes"): one
//! decision from the node's cache and, when the cache alone cannot decide,
//! what the home's `holder` and `line` say, so every launcher's start is
//! judged alike.

use agentfs_contracts::name::{Label, is_safe_name};
use agentfs_contracts::replication::{HomeSeen, TipOwner};
use agentfs_contracts::volume::{
    CacheFacts, StartBlocked, StartDecision, StartFor, StartStep, VolumeId,
};

/// What the start knows of the home.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HomeRead<'a> {
    NotAsked,
    /// The read reached no result.
    Unreachable,
    Seen(&'a HomeSeen),
}

/// A pod's hold of the line: its uid, when it is a safe name (it names the
/// hold's saves under `fenced/<hold>/` on the home).
pub fn hold_of(start_for: &StartFor) -> Option<&Label> {
    match start_for {
        StartFor::Pod(pod) => pod
            .pod_uid
            .as_ref()
            .filter(|uid| is_safe_name(uid.as_str())),
        StartFor::Leaving => None,
    }
}

/// The start of volume `id` for `start_for`, from the node's `cache` (none:
/// no state area, or a marked one the caller removed) and what is known of
/// the `home`.
///
/// - A cache of another volume: `Wait(OtherVolume)`.
/// - Leaving: `Settle` as the cache's hold, else `Wait(NoCache)`; the home
///   is never asked here.
/// - A pod with no uid that is a safe name: `Wait(NoHold)`.
/// - A pod whose uid the cache's hold is: `ServeCache`; the home is never
///   asked (its stage push landed before the cache was first served).
/// - A cache of another hold: `Wait(OtherHoldsCache)`: its leaving owns it.
/// - Otherwise `AskHome` until the home is read. Unreachable:
///   `Wait(Unreachable)`. No line: `Wait(Lost)`. A prefix another volume
///   holds: `Wait(OtherVolume)`; one no volume wrote: `Wait(Lost)`.
/// - `holder` naming this pod, held: `LayOut` (it took the line, then
///   stopped before its stage push landed). Else `Take`, leased at the
///   holder read (none: absent).
pub fn decide_start(
    id: VolumeId,
    start_for: &StartFor,
    cache: Option<&CacheFacts>,
    home: HomeRead<'_>,
) -> StartStep {
    let decided = StartStep::Decided;
    let wait = |why| StartStep::Decided(StartDecision::Wait(why));
    if let Some(cache) = cache
        && cache.id != id
    {
        return wait(StartBlocked::OtherVolume(cache.id));
    }
    if *start_for == StartFor::Leaving {
        return match cache {
            Some(cache) => decided(StartDecision::Settle {
                hold: cache_hold(cache),
            }),
            None => wait(StartBlocked::NoCache),
        };
    }
    let Some(hold) = hold_of(start_for) else {
        return wait(StartBlocked::NoHold);
    };
    match cache {
        Some(cache) if cache.staged_for.as_ref() == Some(hold) => {
            return decided(StartDecision::ServeCache);
        }
        Some(_) => return wait(StartBlocked::OtherHoldsCache),
        None => {}
    }
    let state = match home {
        HomeRead::NotAsked => return StartStep::AskHome,
        HomeRead::Unreachable => return wait(StartBlocked::Unreachable),
        HomeRead::Seen(HomeSeen::NoPrefix) => return wait(StartBlocked::Lost),
        HomeRead::Seen(HomeSeen::Seen(state)) => state,
    };
    match state.owner {
        TipOwner::Volume(owner) if owner != id => return wait(StartBlocked::OtherVolume(owner)),
        TipOwner::Volume(_) => {}
        TipOwner::Unmarked => return wait(StartBlocked::Lost),
    }
    match &state.holder {
        Some(holder) if holder.record.held_by(hold) => decided(StartDecision::LayOut),
        holder => decided(StartDecision::Take {
            expect: holder.as_ref().map(|holder| holder.value),
        }),
    }
}

/// A cache's hold: its last `VolumeStaged`'s pod uid; a cache staged for no
/// pod (or for one whose uid is no safe name) is `unknown`.
fn cache_hold(cache: &CacheFacts) -> Label {
    cache
        .staged_for
        .clone()
        .filter(|uid| is_safe_name(uid.as_str()))
        .unwrap_or_else(|| Label::parse("unknown").expect("a constant label"))
}

#[cfg(test)]
mod tests {
    use agentfs_contracts::pod::PodContext;
    use agentfs_contracts::replication::{CommitId, Holder, HolderRecord, HolderState, HomeState};
    use agentfs_contracts::volume::{Disposition, VolumeState};

    use super::*;

    fn id(n: u128) -> VolumeId {
        VolumeId(uuid::Uuid::from_u128(n))
    }

    fn commit(n: u8) -> CommitId {
        CommitId::from_bytes([n; 20])
    }

    fn label(text: &str) -> Label {
        Label::parse(text).unwrap()
    }

    fn pod(uid: &str) -> StartFor {
        StartFor::Pod(PodContext {
            pod_uid: Some(label(uid)),
            ..PodContext::default()
        })
    }

    fn cache(staged_for: Option<&str>) -> CacheFacts {
        CacheFacts {
            id: id(1),
            state: VolumeState::Staged,
            staged_for: staged_for.map(label),
        }
    }

    fn seen(owner: TipOwner, holder: Option<(&str, HolderState)>) -> HomeSeen {
        HomeSeen::Seen(HomeState {
            owner,
            holder: holder.map(|(pod, state)| Holder {
                value: commit(40),
                record: HolderRecord {
                    volume: id(1),
                    pod: label(pod),
                    state,
                    from: None,
                    node: None,
                },
            }),
            line: commit(50),
        })
    }

    fn decided(decision: StartDecision) -> StartStep {
        StartStep::Decided(decision)
    }

    fn wait(why: StartBlocked) -> StartStep {
        decided(StartDecision::Wait(why))
    }

    /// Each row of the start table, and each refusal.
    #[test]
    fn every_start_has_its_decision() {
        let mine = TipOwner::Volume(id(1));
        let staged = cache(Some("p1"));
        fn ask(start: &StartFor, home: &HomeSeen) -> StartStep {
            decide_start(id(1), start, None, HomeRead::Seen(home))
        }
        // The cache staged for this pod: served, the home not asked.
        assert_eq!(
            decide_start(id(1), &pod("p1"), Some(&staged), HomeRead::NotAsked),
            decided(StartDecision::ServeCache)
        );
        // Leaving: settled as the cache's hold; none, nothing to push.
        assert_eq!(
            decide_start(id(1), &StartFor::Leaving, Some(&staged), HomeRead::NotAsked),
            decided(StartDecision::Settle { hold: label("p1") })
        );
        assert_eq!(
            decide_start(
                id(1),
                &StartFor::Leaving,
                Some(&cache(None)),
                HomeRead::NotAsked
            ),
            decided(StartDecision::Settle {
                hold: label("unknown")
            })
        );
        assert_eq!(
            decide_start(id(1), &StartFor::Leaving, None, HomeRead::NotAsked),
            wait(StartBlocked::NoCache)
        );
        // Another hold's cache: its leaving owns it, whatever the home says.
        assert_eq!(
            decide_start(id(1), &pod("p2"), Some(&staged), HomeRead::NotAsked),
            wait(StartBlocked::OtherHoldsCache)
        );
        // No cache: the home is asked first.
        assert_eq!(
            decide_start(id(1), &pod("p2"), None, HomeRead::NotAsked),
            StartStep::AskHome
        );
        // A volume never taken, released, or held by another pod: taken,
        // leased at what was read.
        assert_eq!(
            ask(&pod("p2"), &seen(mine, None)),
            decided(StartDecision::Take { expect: None })
        );
        assert_eq!(
            ask(&pod("p2"), &seen(mine, Some(("p1", HolderState::Released)))),
            decided(StartDecision::Take {
                expect: Some(commit(40))
            })
        );
        assert_eq!(
            ask(&pod("p2"), &seen(mine, Some(("p1", HolderState::Held)))),
            decided(StartDecision::Take {
                expect: Some(commit(40))
            })
        );
        // This pod's own record, released, is no hold: taken again.
        assert_eq!(
            ask(&pod("p2"), &seen(mine, Some(("p2", HolderState::Released)))),
            decided(StartDecision::Take {
                expect: Some(commit(40))
            })
        );
        // This pod holds the line (it took it, then stopped): laid out with
        // no second take.
        assert_eq!(
            ask(&pod("p2"), &seen(mine, Some(("p2", HolderState::Held)))),
            decided(StartDecision::LayOut)
        );
        // The waits.
        assert_eq!(
            decide_start(id(1), &pod("p2"), None, HomeRead::Unreachable),
            wait(StartBlocked::Unreachable)
        );
        assert_eq!(
            ask(&pod("p2"), &HomeSeen::NoPrefix),
            wait(StartBlocked::Lost)
        );
        assert_eq!(
            ask(&pod("p2"), &seen(TipOwner::Volume(id(2)), None)),
            wait(StartBlocked::OtherVolume(id(2)))
        );
        assert_eq!(
            ask(&pod("p2"), &seen(TipOwner::Unmarked, None)),
            wait(StartBlocked::Lost)
        );
        // A cache of another volume, whatever the pod.
        let other = CacheFacts {
            id: id(3),
            state: VolumeState::Released(Disposition::Keep),
            ..staged.clone()
        };
        assert_eq!(
            decide_start(id(1), &pod("p1"), Some(&other), HomeRead::NotAsked),
            wait(StartBlocked::OtherVolume(id(3)))
        );
        // A pod with no uid, or one that cannot name a save, has no hold.
        let no_uid = StartFor::Pod(PodContext::default());
        assert_eq!(
            decide_start(id(1), &no_uid, None, HomeRead::NotAsked),
            wait(StartBlocked::NoHold)
        );
        assert_eq!(
            decide_start(id(1), &pod("a/../b"), None, HomeRead::NotAsked),
            wait(StartBlocked::NoHold)
        );
        // A cache staged for no pod is never a pod's.
        assert_eq!(
            decide_start(id(1), &pod("p2"), Some(&cache(None)), HomeRead::NotAsked),
            wait(StartBlocked::OtherHoldsCache)
        );
    }
}
