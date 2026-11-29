//! The branch rule's pure decider (F8 "one branch per worktree", rule 2):
//! [`claim`], may this worktree write a ref the remote advertises? It may
//! create a ref the remote lacks and fast-forward one whose value is on its
//! own history; nothing else. Every write a worktree makes to its branch and
//! to `refs/agentfs/<volume>/*` asks it, from the old value the remote
//! reports in the connection that sends the update; so does every
//! fast-forward ref a tree volume's mirror pushes.
//!
//! It is pure: the inputs are what the remote advertised and a predicate
//! over this worktree's own history. A remote's value that is not in this
//! repository is never fetched to decide: it counts as not on this history.

use git2::Oid;

/// What this worktree may do with one ref, from the remote's value in
/// this connection and this worktree's history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Claim {
    /// The remote has no such ref: push it with a zero old value, so a
    /// ref another writer created first is never overwritten.
    Create,
    /// The remote holds the head already.
    UpToDate,
    /// The remote holds a commit on this worktree's history, an ancestor
    /// of the head: push the head, leased on that value.
    FastForward,
    /// The remote holds a commit unknown here, or one that is not an
    /// ancestor of the head: someone else wrote it. Nothing is
    /// written to it; the branch's divergence is saved and alarmed.
    Diverged,
}

impl Claim {
    /// Whether the remote's ref is on this worktree's history
    /// ([`Claim::UpToDate`] or [`Claim::FastForward`]). For the branch,
    /// this is the condition every other write to `refs/agentfs/<volume>/*`
    /// needs in its own connection (status, `applied/*`, inbox deletions,
    /// `accepted/*`).
    pub fn is_ours(self) -> bool {
        matches!(self, Self::UpToDate | Self::FastForward)
    }

    /// Whether the remote holds the head: what the recording engine's
    /// release decider counts as held (`agentfs_core::release::decide`).
    pub fn holds_head(self) -> bool {
        self == Self::UpToDate
    }
}

/// The claim on a ref the remote advertises at `advertised` (`None`: the
/// remote has no such ref), for a push of `head`. `on_history(oid)` is
/// true when `oid` is in this repository and is `head` or an ancestor of
/// it; it is never called for `None`, and not for `head` itself.
///
/// Callers: the recording engine's `RemotePusher` (its branch push, in
/// libgit2's push negotiation from each update's old value, its queue push,
/// its divergence save, and the fork finisher through it), and
/// [`crate::git_remote::GitRemote`]'s pushes for tree volumes' mirrors.
pub fn claim(advertised: Option<Oid>, head: Oid, on_history: impl Fn(Oid) -> bool) -> Claim {
    match advertised {
        None => Claim::Create,
        Some(remote) if remote == head => Claim::UpToDate,
        Some(remote) if on_history(remote) => Claim::FastForward,
        Some(_) => Claim::Diverged,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn oid(n: u8) -> Oid {
        Oid::from_bytes(&[n; 20]).unwrap()
    }

    fn never(_: Oid) -> bool {
        panic!("on_history must not be asked")
    }

    #[test]
    fn each_claim_from_what_the_remote_advertises() {
        let head = oid(1);
        // Never asked for a missing ref or for the head itself.
        assert_eq!(claim(None, head, never), Claim::Create);
        assert_eq!(claim(Some(head), head, never), Claim::UpToDate);
        assert_eq!(
            claim(Some(oid(2)), head, |o| o == oid(2)),
            Claim::FastForward
        );
        assert_eq!(claim(Some(oid(3)), head, |_| false), Claim::Diverged);
    }

    #[test]
    fn a_remote_behind_the_head_waits() {
        let all = [
            Claim::Create,
            Claim::UpToDate,
            Claim::FastForward,
            Claim::Diverged,
        ];
        let ours: Vec<Claim> = all.into_iter().filter(|c| c.is_ours()).collect();
        assert_eq!(ours, [Claim::UpToDate, Claim::FastForward]);
        // Only a remote at the head holds it: one behind (FastForward), or
        // without the branch (Create), lacks commits.
        let held: Vec<Claim> = all.into_iter().filter(|c| c.holds_head()).collect();
        assert_eq!(held, [Claim::UpToDate]);
    }
}
