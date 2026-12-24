//! What withdraws a queued request (docs/library/bridge.md, "Withdrawal"):
//! once its patch is in the inbox, the rule failing for any reason the
//! forge shows takes it back with `--skip N --live`, leased on its tip.

use agentfs_contracts::bridge::{Request, Review, ReviewState, ReviewerId, Trigger};
use agentfs_contracts::replication::CommitId;

use crate::rule::latest;

/// Why the queued request, approved at head `approved`, is withdrawn now:
/// closed, retargeted off the files branch, its head moved, or the
/// approver's latest review that is not a comment a change request, or
/// anything but an approval made by no App of `approved` itself (the rule's
/// own first clause). `None` while none of these holds.
pub fn withdrawal(
    request: &Request,
    approved: CommitId,
    approver: ReviewerId,
    reviews: &[Review],
) -> Option<Trigger> {
    if !request.open {
        return Some(Trigger::Closed);
    }
    if !request.on_files_branch {
        return Some(Trigger::Retargeted);
    }
    if request.head != approved {
        return Some(Trigger::HeadMoved);
    }
    match latest(reviews, approver) {
        Some(review)
            if review.state == ReviewState::Approved
                && !review.by_app
                && review.commit_id == approved =>
        {
            None
        }
        Some(review) if review.state == ReviewState::ChangesRequested => {
            Some(Trigger::ChangesRequested)
        }
        _ => Some(Trigger::Dismissed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentfs_contracts::bridge::RequestId;

    const APPROVER: ReviewerId = ReviewerId(3);

    fn head(byte: u8) -> CommitId {
        CommitId::from_bytes([byte; 20])
    }

    fn request() -> Request {
        Request {
            id: RequestId(5),
            author: ReviewerId(1),
            head: head(1),
            on_files_branch: true,
            open: true,
        }
    }

    fn review(id: u64, state: ReviewState) -> Review {
        Review {
            id,
            user: APPROVER,
            state,
            commit_id: head(1),
            submitted_at: 0,
            by_app: false,
        }
    }

    #[test]
    fn each_trigger_withdraws_and_a_standing_approval_does_not() {
        let approved = [review(1, ReviewState::Approved)];
        assert_eq!(withdrawal(&request(), head(1), APPROVER, &approved), None);
        let mut closed = request();
        closed.open = false;
        assert_eq!(
            withdrawal(&closed, head(1), APPROVER, &approved),
            Some(Trigger::Closed)
        );
        let mut retargeted = request();
        retargeted.on_files_branch = false;
        assert_eq!(
            withdrawal(&retargeted, head(1), APPROVER, &approved),
            Some(Trigger::Retargeted)
        );
        assert_eq!(
            withdrawal(&request(), head(2), APPROVER, &approved),
            Some(Trigger::HeadMoved)
        );
        let changes = [
            review(1, ReviewState::Approved),
            review(2, ReviewState::ChangesRequested),
        ];
        assert_eq!(
            withdrawal(&request(), head(1), APPROVER, &changes),
            Some(Trigger::ChangesRequested)
        );
        let dismissed = [review(1, ReviewState::Dismissed)];
        assert_eq!(
            withdrawal(&request(), head(1), APPROVER, &dismissed),
            Some(Trigger::Dismissed)
        );
        assert_eq!(
            withdrawal(&request(), head(1), APPROVER, &[]),
            Some(Trigger::Dismissed)
        );
        // A later comment leaves the approval standing.
        let commented = [
            review(1, ReviewState::Approved),
            review(2, ReviewState::Commented),
        ];
        assert_eq!(withdrawal(&request(), head(1), APPROVER, &commented), None);
    }

    #[test]
    fn a_later_approval_the_rule_would_not_take_withdraws() {
        // Made by an App, or for another commit than the one approved.
        let mut by_app = review(2, ReviewState::Approved);
        by_app.by_app = true;
        let mut elsewhere = review(2, ReviewState::Approved);
        elsewhere.commit_id = head(2);
        for later in [by_app, elsewhere] {
            let reviews = [review(1, ReviewState::Approved), later];
            assert_eq!(
                withdrawal(&request(), head(1), APPROVER, &reviews),
                Some(Trigger::Dismissed),
                "{later:?}"
            );
        }
    }
}
