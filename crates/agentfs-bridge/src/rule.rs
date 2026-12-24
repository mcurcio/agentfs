//! The approval rule (docs/library/bridge.md, "Approval"): a request's
//! current preview lands only on the configured approver's approval of the
//! head commit itself, after every preview the approver might have seen
//! bound the same change, with the current check input's check passed. The
//! forge's run records are immutable, so what the approver saw and what
//! the rule reads are one record.

use agentfs_contracts::bridge::{
    BRIDGE_CLOCK_WIDENING_SECONDS, CheckVerdict, MAX_RUNS, MAX_SKEW_SECONDS, Preview, PreviewKey,
    Review, ReviewState, ReviewerId, RuleRefusal, Runs,
};
use agentfs_contracts::replication::CommitId;

/// Who sets a run's `started_at`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Clock {
    /// The forge, server-side, on a run created completed, never moved by
    /// an update.
    Forge,
    /// The bridge, from its own clock: a review's time is widened by
    /// `BRIDGE_CLOCK_WIDENING_SECONDS`, and `skew_seconds` (the forge's
    /// `Date` against the bridge's clock, last measured) must stay within
    /// `MAX_SKEW_SECONDS`.
    Bridge { skew_seconds: i64 },
}

/// What the rule reads for one request.
#[derive(Debug, Clone, Copy)]
pub struct RuleInput<'a> {
    /// The request's head commit `h`.
    pub head: CommitId,
    /// The request's author.
    pub author: ReviewerId,
    /// The bridge's own bot account.
    pub bridge: ReviewerId,
    /// The configured approver.
    pub approver: ReviewerId,
    pub reviews: &'a [Review],
    /// The bridge's previews on `head`.
    pub previews: &'a Runs<Preview>,
    /// The bridge's checks on `head`.
    pub checks: &'a Runs<CheckVerdict>,
    /// The current preview `C`'s key.
    pub current: PreviewKey,
    pub clock: Clock,
}

/// The approval the rule found: the review's id and time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Approval {
    pub review: u64,
    pub submitted_at: i64,
}

/// The approver's latest review that is not a comment (or pending), by
/// numeric id.
pub fn latest(reviews: &[Review], approver: ReviewerId) -> Option<&Review> {
    reviews
        .iter()
        .filter(|review| review.user == approver)
        .filter(|review| !matches!(review.state, ReviewState::Commented | ReviewState::Pending))
        .max_by_key(|review| review.id)
}

/// The rule, for the current preview `C` of head `h`:
///
/// 1. the approver is neither the author nor the bridge's bot, and the
///    approver's latest review that is not a comment is `APPROVED` (not
///    dismissed), made by no App, with `commit_id = h`;
/// 2. S, every preview on `h` started at or before the review's time (widened
///    under [`Clock::Bridge`]), is not empty, and every member has `C`'s
///    binding;
/// 3. a check of `C`'s check input passed.
///
/// Before any of these: neither list is at `MAX_RUNS` or partial, and under
/// [`Clock::Bridge`] the skew is within `MAX_SKEW_SECONDS`.
///
/// # Errors
///
/// The first [`RuleRefusal`] found, in the order above.
pub fn approve(input: &RuleInput<'_>) -> Result<Approval, RuleRefusal> {
    if input.previews.runs.len() >= MAX_RUNS || input.checks.runs.len() >= MAX_RUNS {
        return Err(RuleRefusal::TooManyRuns);
    }
    if !input.previews.complete || !input.checks.complete {
        return Err(RuleRefusal::PartialRuns);
    }
    let widening = match input.clock {
        Clock::Forge => 0,
        Clock::Bridge { skew_seconds } if skew_seconds.abs() > MAX_SKEW_SECONDS => {
            return Err(RuleRefusal::ClockSkew);
        }
        Clock::Bridge { .. } => BRIDGE_CLOCK_WIDENING_SECONDS,
    };
    if input.approver == input.author {
        return Err(RuleRefusal::ByAuthor);
    }
    if input.approver == input.bridge {
        return Err(RuleRefusal::ByBridge);
    }
    let review = latest(input.reviews, input.approver).ok_or(RuleRefusal::NotApproved)?;
    if review.by_app {
        return Err(RuleRefusal::ByApp);
    }
    if review.state != ReviewState::Approved {
        return Err(RuleRefusal::NotApproved);
    }
    if review.commit_id != input.head {
        return Err(RuleRefusal::NotAtHead);
    }
    let seen_by = review.submitted_at.saturating_add(widening);
    let mut seen = input
        .previews
        .runs
        .iter()
        .filter(|preview| preview.started_at <= seen_by)
        .peekable();
    if seen.peek().is_none() {
        return Err(RuleRefusal::NoPreviewSeen);
    }
    if seen.any(|preview| preview.key.binding != input.current.binding) {
        return Err(RuleRefusal::PreviewsDiffer);
    }
    let passed = input
        .checks
        .runs
        .iter()
        .any(|check| check.input == input.current.input && check.passed);
    if !passed {
        return Err(RuleRefusal::CheckNotPassed);
    }
    Ok(Approval {
        review: review.id,
        submitted_at: review.submitted_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentfs_contracts::apply::ObjectId;
    use agentfs_contracts::bridge::{BindingDigest, CheckInput};
    use alloc::vec;
    use alloc::vec::Vec;

    const AUTHOR: ReviewerId = ReviewerId(1);
    const BRIDGE: ReviewerId = ReviewerId(2);
    const APPROVER: ReviewerId = ReviewerId(3);
    const OTHER: ReviewerId = ReviewerId(4);

    fn head() -> CommitId {
        CommitId::from_bytes([7; 20])
    }

    fn key(binding: u8, input: u8) -> PreviewKey {
        PreviewKey {
            binding: BindingDigest(ObjectId::from_bytes([binding; 20])),
            input: CheckInput(ObjectId::from_bytes([input; 20])),
        }
    }

    fn review(id: u64, user: ReviewerId, state: ReviewState, at: i64) -> Review {
        Review {
            id,
            user,
            state,
            commit_id: head(),
            submitted_at: at,
            by_app: false,
        }
    }

    fn runs<T>(runs: Vec<T>) -> Runs<T> {
        Runs {
            runs,
            complete: true,
        }
    }

    /// One preview of `key(1, 1)` at 100, its check passed, approved at
    /// 200: the rule holds.
    struct Case {
        reviews: Vec<Review>,
        previews: Runs<Preview>,
        checks: Runs<CheckVerdict>,
        current: PreviewKey,
        clock: Clock,
        author: ReviewerId,
    }

    impl Case {
        fn new() -> Self {
            Self {
                reviews: vec![review(10, APPROVER, ReviewState::Approved, 200)],
                previews: runs(vec![Preview {
                    key: key(1, 1),
                    started_at: 100,
                }]),
                checks: runs(vec![CheckVerdict {
                    input: key(1, 1).input,
                    passed: true,
                }]),
                current: key(1, 1),
                clock: Clock::Forge,
                author: AUTHOR,
            }
        }

        fn judge(&self) -> Result<Approval, RuleRefusal> {
            self.judge_by(APPROVER)
        }

        fn judge_by(&self, approver: ReviewerId) -> Result<Approval, RuleRefusal> {
            approve(&RuleInput {
                head: head(),
                author: self.author,
                bridge: BRIDGE,
                approver,
                reviews: &self.reviews,
                previews: &self.previews,
                checks: &self.checks,
                current: self.current,
                clock: self.clock,
            })
        }
    }

    #[test]
    fn the_rule_holds_for_an_approval_of_the_head_after_one_preview() {
        assert_eq!(
            Case::new().judge(),
            Ok(Approval {
                review: 10,
                submitted_at: 200
            })
        );
    }

    #[test]
    fn the_author_the_bridge_and_an_app_never_approve() {
        let mut case = Case::new();
        case.author = APPROVER;
        assert_eq!(case.judge(), Err(RuleRefusal::ByAuthor));
        let mut case = Case::new();
        case.reviews = vec![review(10, BRIDGE, ReviewState::Approved, 200)];
        assert_eq!(case.judge_by(BRIDGE), Err(RuleRefusal::ByBridge));
        let mut case = Case::new();
        case.reviews[0].by_app = true;
        assert_eq!(case.judge(), Err(RuleRefusal::ByApp));
    }

    #[test]
    fn only_the_approvers_latest_review_that_is_not_a_comment_counts() {
        // Another user's approval is not the approver's.
        let mut case = Case::new();
        case.reviews = vec![review(10, OTHER, ReviewState::Approved, 200)];
        assert_eq!(case.judge(), Err(RuleRefusal::NotApproved));
        // A later comment or pending review leaves the approval standing.
        let mut case = Case::new();
        case.reviews
            .push(review(11, APPROVER, ReviewState::Commented, 210));
        case.reviews
            .push(review(12, APPROVER, ReviewState::Pending, 220));
        assert!(case.judge().is_ok());
        // A later change request, or a dismissal, ends it; ids, not order,
        // say which is later.
        for state in [ReviewState::ChangesRequested, ReviewState::Dismissed] {
            let mut case = Case::new();
            case.reviews.insert(0, review(11, APPROVER, state, 210));
            assert_eq!(case.judge(), Err(RuleRefusal::NotApproved), "{state:?}");
        }
        // An earlier change request does not.
        let mut case = Case::new();
        case.reviews
            .push(review(9, APPROVER, ReviewState::ChangesRequested, 150));
        assert!(case.judge().is_ok());
        // No review at all.
        let mut case = Case::new();
        case.reviews.clear();
        assert_eq!(case.judge(), Err(RuleRefusal::NotApproved));
    }

    #[test]
    fn an_approval_of_another_commit_is_not_of_the_head() {
        let mut case = Case::new();
        case.reviews[0].commit_id = CommitId::from_bytes([8; 20]);
        assert_eq!(case.judge(), Err(RuleRefusal::NotAtHead));
    }

    #[test]
    fn every_preview_the_approver_might_have_seen_binds_the_current_change() {
        // No preview before the review.
        let mut case = Case::new();
        case.previews.runs[0].started_at = 201;
        assert_eq!(case.judge(), Err(RuleRefusal::NoPreviewSeen));
        // At the review's own second it counts.
        let mut case = Case::new();
        case.previews.runs[0].started_at = 200;
        assert!(case.judge().is_ok());
        // Two differing previews before the review.
        let mut case = Case::new();
        case.previews.runs.push(Preview {
            key: key(2, 2),
            started_at: 150,
        });
        assert_eq!(case.judge(), Err(RuleRefusal::PreviewsDiffer));
        // A differing preview after the review is not one the approver saw;
        // a later preview of the same binding with a new input is current.
        let mut case = Case::new();
        case.previews.runs.push(Preview {
            key: key(2, 2),
            started_at: 300,
        });
        case.previews.runs.push(Preview {
            key: key(1, 3),
            started_at: 310,
        });
        case.current = key(1, 3);
        case.checks.runs.push(CheckVerdict {
            input: key(1, 3).input,
            passed: true,
        });
        assert!(case.judge().is_ok());
        // The current preview's binding differs from the one seen.
        let mut case = Case::new();
        case.current = key(2, 1);
        assert_eq!(case.judge(), Err(RuleRefusal::PreviewsDiffer));
    }

    #[test]
    fn the_current_input_needs_a_passed_check() {
        let mut case = Case::new();
        case.checks.runs[0].passed = false;
        assert_eq!(case.judge(), Err(RuleRefusal::CheckNotPassed));
        let mut case = Case::new();
        case.checks.runs[0].input = key(1, 9).input;
        assert_eq!(case.judge(), Err(RuleRefusal::CheckNotPassed));
        let mut case = Case::new();
        case.checks.runs.clear();
        assert_eq!(case.judge(), Err(RuleRefusal::CheckNotPassed));
    }

    #[test]
    fn the_bridges_clock_widens_the_review_and_refuses_on_skew() {
        let mut case = Case::new();
        case.previews.runs[0].started_at = 250;
        assert_eq!(case.judge(), Err(RuleRefusal::NoPreviewSeen));
        case.clock = Clock::Bridge { skew_seconds: 10 };
        assert!(case.judge().is_ok(), "within 60 s of the review");
        case.previews.runs[0].started_at = 261;
        assert_eq!(case.judge(), Err(RuleRefusal::NoPreviewSeen));
        case.previews.runs[0].started_at = 100;
        case.clock = Clock::Bridge { skew_seconds: -11 };
        assert_eq!(case.judge(), Err(RuleRefusal::ClockSkew));
        case.clock = Clock::Bridge { skew_seconds: 11 };
        assert_eq!(case.judge(), Err(RuleRefusal::ClockSkew));
    }

    #[test]
    fn the_forges_run_bounds_refuse() {
        let mut case = Case::new();
        let preview = case.previews.runs[0];
        case.previews.runs = vec![preview; MAX_RUNS];
        assert_eq!(case.judge(), Err(RuleRefusal::TooManyRuns));
        case.previews.runs.pop();
        assert!(case.judge().is_ok(), "999 previews");
        let check = case.checks.runs[0];
        case.checks.runs = vec![check; MAX_RUNS];
        assert_eq!(case.judge(), Err(RuleRefusal::TooManyRuns));
        let mut case = Case::new();
        case.previews.complete = false;
        assert_eq!(case.judge(), Err(RuleRefusal::PartialRuns));
        let mut case = Case::new();
        case.checks.complete = false;
        assert_eq!(case.judge(), Err(RuleRefusal::PartialRuns));
    }
}
