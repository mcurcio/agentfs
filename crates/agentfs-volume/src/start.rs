//! A remote-backed volume's start, pure (docs/remotes.md, "Homes"): one
//! decision from the node's cache and, when the cache alone cannot decide,
//! the home's tips, so every launcher's start is judged alike.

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

/// The start of volume `id` for `start_for`, from the node's `cache` (none:
/// no state area) and what is known of the `home`.
///
/// - A cache of another volume: `Wait(OtherVolume)`.
/// - Leaving: `ServeCache` with a cache, else `Wait(NoCache)`; the home is
///   never asked.
/// - A pod whose uid the cache's last `VolumeStaged` names: `ServeCache`;
///   the home is never asked (ReadWriteOncePod keeps the same pod off every
///   other node).
/// - Otherwise `AskHome` until the home is read. Unreachable:
///   `Wait(Unreachable)`. No prefix: `Wait(Lost)`. A root another volume
///   wrote: `Wait(OtherVolume)`; one no volume wrote: `Wait(Lost)`. A root
///   the current holder saved its own over (`diverged/root/<root>`):
///   `Wait(Diverged)`.
/// - Then, with a cache: `PushTailThenServe` when the home's volume row is
///   the cache's own `VolumeStaged`, else `SaveTailThenLayOut`; with none:
///   `LayOut` at the home's root.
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
    let pod = match start_for {
        StartFor::Leaving => {
            return match cache {
                Some(_) => decided(StartDecision::ServeCache),
                None => wait(StartBlocked::NoCache),
            };
        }
        StartFor::Pod(pod) => pod,
    };
    if let Some(cache) = cache
        && cache.staged_for.is_some()
        && cache.staged_for == pod.pod_uid
    {
        return decided(StartDecision::ServeCache);
    }
    let tips = match home {
        HomeRead::NotAsked => return StartStep::AskHome,
        HomeRead::Unreachable => return wait(StartBlocked::Unreachable),
        HomeRead::Seen(HomeSeen::NoPrefix) => return wait(StartBlocked::Lost),
        HomeRead::Seen(HomeSeen::Tips(tips)) => tips,
    };
    match tips.owner {
        TipOwner::Volume(owner) if owner != id => return wait(StartBlocked::OtherVolume(owner)),
        TipOwner::Volume(_) => {}
        TipOwner::Unmarked => return wait(StartBlocked::Lost),
    }
    if tips.root_saved_over.contains(&tips.root) {
        return wait(StartBlocked::Diverged);
    }
    match cache {
        Some(cache) if cache.staged_at.is_some() && cache.staged_at == tips.volume_row => {
            decided(StartDecision::PushTailThenServe)
        }
        Some(_) => decided(StartDecision::SaveTailThenLayOut),
        None => decided(StartDecision::LayOut { at: tips.root }),
    }
}

#[cfg(test)]
mod tests {
    use agentfs_contracts::name::Label;
    use agentfs_contracts::pod::PodContext;
    use agentfs_contracts::replication::{CommitId, Floors, HomeTips};
    use agentfs_contracts::volume::{Disposition, VolumeState};

    use super::*;

    fn id(n: u128) -> VolumeId {
        VolumeId(uuid::Uuid::from_u128(n))
    }

    fn commit(n: u8) -> CommitId {
        CommitId::from_bytes([n; 20])
    }

    fn pod(uid: &str) -> StartFor {
        StartFor::Pod(PodContext {
            pod_uid: Some(Label::parse(uid).unwrap()),
            ..PodContext::default()
        })
    }

    fn cache(staged_for: Option<&str>, staged_at: Option<CommitId>) -> CacheFacts {
        CacheFacts {
            id: id(1),
            state: VolumeState::Staged,
            staged_for: staged_for.map(|uid| Label::parse(uid).unwrap()),
            staged_at,
        }
    }

    fn tips(owner: TipOwner, volume_row: CommitId, saved_over: &[CommitId]) -> HomeSeen {
        HomeSeen::Tips(HomeTips {
            root: commit(10),
            owner,
            volume_row: Some(volume_row),
            carried: Vec::new(),
            root_saved_over: saved_over.to_vec(),
            floors: Floors::default(),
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
        let held = tips(mine, commit(20), &[]);
        let ours = tips(mine, commit(30), &[]);
        let staged = cache(Some("p1"), Some(commit(30)));
        // The cache staged for this pod: served, the home not asked.
        assert_eq!(
            decide_start(id(1), &pod("p1"), Some(&staged), HomeRead::NotAsked),
            decided(StartDecision::ServeCache)
        );
        // Leaving: the cache is served; none, nothing to push.
        assert_eq!(
            decide_start(id(1), &StartFor::Leaving, Some(&staged), HomeRead::NotAsked),
            decided(StartDecision::ServeCache)
        );
        assert_eq!(
            decide_start(id(1), &StartFor::Leaving, None, HomeRead::NotAsked),
            wait(StartBlocked::NoCache)
        );
        // Another pod, or no cache: the home is asked first.
        assert_eq!(
            decide_start(id(1), &pod("p2"), Some(&staged), HomeRead::NotAsked),
            StartStep::AskHome
        );
        assert_eq!(
            decide_start(id(1), &pod("p2"), None, HomeRead::NotAsked),
            StartStep::AskHome
        );
        // The line still the cache's, or another's.
        assert_eq!(
            decide_start(id(1), &pod("p2"), Some(&staged), HomeRead::Seen(&ours)),
            decided(StartDecision::PushTailThenServe)
        );
        assert_eq!(
            decide_start(id(1), &pod("p2"), Some(&staged), HomeRead::Seen(&held)),
            decided(StartDecision::SaveTailThenLayOut)
        );
        // A cache staged for no pod is never this pod's.
        assert_eq!(
            decide_start(
                id(1),
                &pod("p2"),
                Some(&cache(None, None)),
                HomeRead::Seen(&held)
            ),
            decided(StartDecision::SaveTailThenLayOut)
        );
        // No cache: lay out at the home's root.
        assert_eq!(
            decide_start(id(1), &pod("p2"), None, HomeRead::Seen(&held)),
            decided(StartDecision::LayOut { at: commit(10) })
        );
        // The waits.
        assert_eq!(
            decide_start(id(1), &pod("p2"), None, HomeRead::Unreachable),
            wait(StartBlocked::Unreachable)
        );
        assert_eq!(
            decide_start(id(1), &pod("p2"), None, HomeRead::Seen(&HomeSeen::NoPrefix)),
            wait(StartBlocked::Lost)
        );
        assert_eq!(
            decide_start(
                id(1),
                &pod("p2"),
                None,
                HomeRead::Seen(&tips(TipOwner::Volume(id(2)), commit(20), &[]))
            ),
            wait(StartBlocked::OtherVolume(id(2)))
        );
        assert_eq!(
            decide_start(
                id(1),
                &pod("p2"),
                None,
                HomeRead::Seen(&tips(TipOwner::Unmarked, commit(20), &[]))
            ),
            wait(StartBlocked::Lost)
        );
        assert_eq!(
            decide_start(
                id(1),
                &pod("p2"),
                None,
                HomeRead::Seen(&tips(mine, commit(20), &[commit(10)]))
            ),
            wait(StartBlocked::Diverged)
        );
        // A save over another root value does not block.
        assert_eq!(
            decide_start(
                id(1),
                &pod("p2"),
                None,
                HomeRead::Seen(&tips(mine, commit(20), &[commit(11)]))
            ),
            decided(StartDecision::LayOut { at: commit(10) })
        );
        // A cache of another volume, whatever the pod.
        let other = CacheFacts {
            id: id(3),
            state: VolumeState::Released(Disposition::Keep),
            ..staged
        };
        assert_eq!(
            decide_start(id(1), &pod("p1"), Some(&other), HomeRead::NotAsked),
            wait(StartBlocked::OtherVolume(id(3)))
        );
        // A pod with no uid never matches a cache staged for none: the home
        // is asked.
        let no_uid = StartFor::Pod(PodContext::default());
        assert_eq!(
            decide_start(id(1), &no_uid, Some(&cache(None, None)), HomeRead::NotAsked),
            StartStep::AskHome
        );
        // A home with no volume row never matches a cache staged at none:
        // the cache's tail is saved, never pushed as the home's line.
        let no_row = match tips(mine, commit(20), &[]) {
            HomeSeen::Tips(tips) => HomeSeen::Tips(HomeTips {
                volume_row: None,
                ..tips
            }),
            HomeSeen::NoPrefix => unreachable!(),
        };
        assert_eq!(
            decide_start(
                id(1),
                &pod("p2"),
                Some(&cache(Some("p1"), None)),
                HomeRead::Seen(&no_row)
            ),
            decided(StartDecision::SaveTailThenLayOut)
        );
    }
}
