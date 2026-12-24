//! The loop against fakes of its three ports: what it reads, what it
//! writes, and in which order.

use std::collections::BTreeMap;

use agentfs_contracts::apply::ObjectId;
use agentfs_contracts::bridge::{
    Binding, BindingDigest, CheckInput, CheckVerdict, Forge, Preview, PreviewAsk, PreviewKey,
    Previewed, Refusal, Request, RequestId, Review, ReviewState, ReviewerId, Runs, Slot, State,
    Validator, VolumeRefs, VolumeSide,
};
use agentfs_contracts::patches::{PatchNumber, Verdict};
use agentfs_contracts::replication::CommitId;

use super::*;

const AUTHOR: ReviewerId = ReviewerId(1);
const APPROVER: ReviewerId = ReviewerId(2);
const BOT: ReviewerId = ReviewerId(3);
const R: RequestId = RequestId(7);

fn c(byte: u8) -> CommitId {
    CommitId::from_bytes([byte; 20])
}

fn o(byte: u8) -> ObjectId {
    ObjectId::from_bytes([byte; 20])
}

fn n(number: u64) -> PatchNumber {
    PatchNumber::new(number).unwrap()
}

#[derive(Default)]
struct FakeForge {
    requests: Vec<Request>,
    reviews: Vec<Review>,
    previews: Vec<Preview>,
    checks: Vec<CheckVerdict>,
    comments: Vec<(RequestId, String)>,
    files_tip: Option<CommitId>,
    pushed: Vec<(CommitId, Option<CommitId>)>,
    refuse_push: bool,
    clock: i64,
}

impl Forge for FakeForge {
    type Error = String;

    fn requests(&mut self) -> Result<Vec<Request>, String> {
        Ok(self.requests.clone())
    }
    fn reviews(&mut self, _: RequestId) -> Result<Vec<Review>, String> {
        Ok(self.reviews.clone())
    }
    fn previews(&mut self, _: CommitId) -> Result<Runs<Preview>, String> {
        Ok(Runs {
            runs: self.previews.clone(),
            complete: true,
        })
    }
    fn checks(&mut self, _: CommitId) -> Result<Runs<CheckVerdict>, String> {
        Ok(Runs {
            runs: self.checks.clone(),
            complete: true,
        })
    }
    fn post_preview(&mut self, _: CommitId, preview: &Previewed) -> Result<(), String> {
        self.clock += 1;
        self.previews.push(Preview {
            key: preview.key,
            started_at: self.clock,
        });
        Ok(())
    }
    fn post_check(&mut self, _: CommitId, verdict: CheckVerdict, _: &str) -> Result<(), String> {
        self.checks.push(verdict);
        Ok(())
    }
    fn comment(&mut self, request: RequestId, text: &str) -> Result<(), String> {
        self.comments.push((request, text.to_owned()));
        Ok(())
    }
    fn files_tip(&mut self) -> Result<Option<CommitId>, String> {
        Ok(self.files_tip)
    }
    fn push_files(&mut self, to: CommitId, from: Option<CommitId>) -> Result<bool, String> {
        if self.refuse_push || from != self.files_tip {
            return Ok(false);
        }
        self.pushed.push((to, from));
        self.files_tip = Some(to);
        Ok(true)
    }
}

impl ForgeObjects for FakeForge {
    fn fetch(&mut self, _: Option<RequestId>) -> Result<(), String> {
        Ok(())
    }
    fn projected_root(&mut self, _: CommitId) -> Result<Option<CommitId>, String> {
        Ok(Some(c(0x10)))
    }
    fn bot(&self) -> ReviewerId {
        BOT
    }
}

#[derive(Default)]
struct FakeVolume {
    refs: VolumeRefs,
    refusal: Option<Refusal>,
    submitted: Vec<(CommitId, Slot)>,
    verdicts: BTreeMap<PatchNumber, (CommitId, Verdict)>,
    projected: Vec<(CommitId, Option<CommitId>, Option<CommitId>)>,
    skip_fails: Option<bool>,
}

impl VolumeSide for FakeVolume {
    type Error = String;

    fn refs(&mut self) -> Result<VolumeRefs, String> {
        Ok(self.refs.clone())
    }
    fn preview(&mut self, ask: &PreviewAsk) -> Result<Result<Previewed, Refusal>, String> {
        if let Some(refusal) = &self.refusal {
            return Ok(Err(refusal.clone()));
        }
        Ok(Ok(Previewed {
            tip: c(0x50),
            root: ask.root,
            bound: o(0x51),
            binding: Binding::default(),
            key: PreviewKey {
                binding: BindingDigest(o(0x52)),
                input: CheckInput(o(0x53)),
            },
            diff: String::new(),
        }))
    }
    fn submit(&mut self, tip: CommitId, slot: Slot) -> Result<PatchNumber, String> {
        if matches!(slot, Slot::Skip(_)) {
            match self.skip_fails {
                Some(true) => return Err("lease refused".into()),
                Some(false) => return Err("unreachable".into()),
                None => {}
            }
        }
        self.submitted.push((tip, slot));
        Ok(match slot {
            Slot::Replace(number) | Slot::Skip(number) => number,
            Slot::Next => n(1),
        })
    }
    fn verdict(&mut self, number: PatchNumber, tip: CommitId) -> Result<Option<Verdict>, String> {
        Ok(self
            .verdicts
            .get(&number)
            .filter(|(t, _)| *t == tip)
            .map(|(_, v)| v.clone()))
    }
    fn project(
        &mut self,
        root: CommitId,
        previous: Option<CommitId>,
        merged: Option<CommitId>,
    ) -> Result<CommitId, String> {
        self.projected.push((root, previous, merged));
        let n = u8::try_from(self.projected.len()).unwrap();
        Ok(CommitId::from_bytes([0x60 + n; 20]))
    }
}

impl VolumeExtra for FakeVolume {
    fn moved_count(&mut self) -> Result<u32, String> {
        Ok(0)
    }
    fn answered(error: &String) -> bool {
        error == "lease refused"
    }
}

#[derive(Default)]
struct FakeValidator {
    ran: Vec<CheckInput>,
    fail: bool,
}

impl Validator for FakeValidator {
    type Error = String;

    fn check(&mut self, input: CheckInput) -> Result<(CheckVerdict, String), String> {
        self.ran.push(input);
        Ok((
            CheckVerdict {
                input,
                passed: !self.fail,
            },
            "ok".into(),
        ))
    }
}

type Loop = Driver<FakeForge, FakeVolume, FakeValidator>;

fn request(head: CommitId) -> Request {
    Request {
        id: R,
        author: AUTHOR,
        head,
        on_files_branch: true,
        open: true,
    }
}

fn review(id: u64, user: ReviewerId, state: ReviewState, head: CommitId, at: i64) -> Review {
    Review {
        id,
        user,
        state,
        commit_id: head,
        submitted_at: at,
        by_app: false,
    }
}

/// A loop whose volume's root is `0x10`, projected at the files branch's
/// tip `0x20`, with one request at head `0xa0`.
fn setup() -> Loop {
    let mut forge = FakeForge {
        files_tip: Some(c(0x20)),
        requests: vec![request(c(0xa0))],
        ..FakeForge::default()
    };
    forge.clock = 100;
    let volume = FakeVolume {
        refs: VolumeRefs {
            root: Some(c(0x10)),
            ..VolumeRefs::default()
        },
        ..FakeVolume::default()
    };
    Driver::new(
        forge,
        volume,
        FakeValidator::default(),
        APPROVER,
        Arc::new(NoSignals),
    )
}

fn state(driver: &Loop) -> State {
    driver.states()[&R].clone()
}

/// A request is previewed, checked once, waits for its approval, then is
/// submitted; its landing is projected with the request's head as the
/// second parent and reported.
#[test]
fn an_approved_request_lands_and_shows_merged() {
    let mut d = setup();
    d.cycle(true).unwrap();
    assert!(
        matches!(state(&d), State::Validated { .. }),
        "{:?}",
        state(&d)
    );
    assert_eq!(d.forge.previews.len(), 1);
    assert_eq!(d.validator.ran.len(), 1);
    assert!(d.volume.submitted.is_empty(), "nothing before the approval");
    // The approver approves the head after the preview.
    d.forge.reviews = vec![review(1, APPROVER, ReviewState::Approved, c(0xa0), 200)];
    d.cycle(true).unwrap();
    assert!(matches!(state(&d), State::Queued { .. }), "{:?}", state(&d));
    assert_eq!(d.volume.submitted, [(c(0x50), Slot::Next)]);
    assert_eq!(
        d.forge.previews.len(),
        1,
        "no second preview of the same key"
    );
    assert_eq!(d.validator.ran.len(), 1, "the check ran once per input");
    // The volume lands it.
    d.volume
        .verdicts
        .insert(n(1), (c(0x50), Verdict::Landed { at: c(0x11) }));
    d.volume.refs.root = Some(c(0x11));
    d.cycle(false).unwrap();
    assert!(matches!(state(&d), State::Reported(_)), "{:?}", state(&d));
    assert_eq!(
        d.volume.projected,
        [(c(0x11), Some(c(0x20)), Some(c(0xa0)))]
    );
    assert!(d.forge.comments.last().unwrap().1.contains("Landed"));
    // The root is projected once: no second projection without a parent.
    d.cycle(false).unwrap();
    assert_eq!(d.volume.projected.len(), 1);
}

/// Reviews by the author, the bridge or an App are refused, and so is an
/// approval of another head or by another user; nothing is submitted.
#[test]
fn reviews_that_do_not_count_are_refused() {
    for (who, by_app, head) in [
        (AUTHOR, false, c(0xa0)),
        (BOT, false, c(0xa0)),
        (APPROVER, true, c(0xa0)),
        (APPROVER, false, c(0xa1)),
        (ReviewerId(9), false, c(0xa0)),
    ] {
        let mut d = setup();
        d.cycle(true).unwrap();
        let mut r = review(1, who, ReviewState::Approved, head, 200);
        r.by_app = by_app;
        d.forge.reviews = vec![r];
        d.cycle(true).unwrap();
        assert!(d.volume.submitted.is_empty(), "{who:?} {by_app} {head}");
        assert!(matches!(state(&d), State::Validated { .. }));
    }
}

/// A failed check is reported once and nothing is judged.
#[test]
fn a_failed_check_is_reported() {
    let mut d = setup();
    d.validator.fail = true;
    d.cycle(true).unwrap();
    assert!(matches!(state(&d), State::CheckFailed { .. }));
    assert!(d.forge.comments[0].1.contains("check failed"));
    d.cycle(true).unwrap();
    assert_eq!(d.forge.comments.len(), 1, "reported once");
}

/// A refused preview is reported once, and is previewed again when the
/// files branch moves.
#[test]
fn a_refused_request_waits_for_its_base_to_move() {
    let mut d = setup();
    d.volume.refusal = Some(Refusal::BaseNotProjection);
    d.cycle(true).unwrap();
    assert!(matches!(state(&d), State::Refused(_)));
    d.cycle(true).unwrap();
    assert_eq!(d.forge.comments.len(), 1);
    d.volume.refusal = None;
    d.forge.files_tip = Some(c(0x21));
    d.cycle(true).unwrap();
    assert!(
        matches!(state(&d), State::Validated { .. }),
        "{:?}",
        state(&d)
    );
}

/// A queued request whose head moves is withdrawn with a skip of its
/// number; an unreachable inbox is no answer, and the skip is tried again.
#[test]
fn a_moved_head_withdraws_and_a_lost_skip_is_tried_again() {
    let mut d = setup();
    d.cycle(true).unwrap();
    d.forge.reviews = vec![review(1, APPROVER, ReviewState::Approved, c(0xa0), 200)];
    d.cycle(true).unwrap();
    assert!(matches!(state(&d), State::Queued { .. }));
    d.forge.requests = vec![request(c(0xa1))];
    d.volume.skip_fails = Some(false);
    d.cycle(true).unwrap();
    assert!(
        matches!(state(&d), State::Withdrawing { .. }),
        "{:?}",
        state(&d)
    );
    d.volume.skip_fails = None;
    d.cycle(false).unwrap();
    assert_eq!(
        d.volume.submitted.last(),
        Some(&(c(0x50), Slot::Skip(n(1))))
    );
    assert!(
        d.forge
            .comments
            .iter()
            .any(|(_, t)| t.contains("Withdrawn"))
    );
}

/// A withdrawal whose skip is refused after the patch landed reports
/// "landed before withdrawal" and projects the landing.
#[test]
fn a_withdrawal_after_the_landing_keeps_it() {
    let mut d = setup();
    d.cycle(true).unwrap();
    d.forge.reviews = vec![review(1, APPROVER, ReviewState::Approved, c(0xa0), 200)];
    d.cycle(true).unwrap();
    d.forge.reviews.push(review(
        2,
        APPROVER,
        ReviewState::ChangesRequested,
        c(0xa0),
        300,
    ));
    d.volume.skip_fails = Some(true);
    d.volume
        .verdicts
        .insert(n(1), (c(0x50), Verdict::Landed { at: c(0x11) }));
    d.volume.refs.root = Some(c(0x11));
    d.cycle(true).unwrap();
    assert!(
        d.forge
            .comments
            .iter()
            .any(|(_, t)| t.contains("Landed before withdrawal")),
        "{:?}",
        d.forge.comments
    );
    assert_eq!(
        d.volume.projected,
        [(c(0x11), Some(c(0x20)), Some(c(0xa0)))]
    );
}

/// A root move with no request is projected, leased on the files branch's
/// tip; a branch that moved under it is not overwritten.
#[test]
fn a_root_move_is_projected_and_a_moved_branch_kept() {
    let mut d = setup();
    d.forge.requests.clear();
    d.cycle(true).unwrap();
    assert!(
        d.volume.projected.is_empty(),
        "the tip already projects the root"
    );
    d.volume.refs.root = Some(c(0x12));
    d.cycle(false).unwrap();
    assert_eq!(d.volume.projected, [(c(0x12), Some(c(0x20)), None)]);
    assert_eq!(d.forge.pushed.len(), 1);
    d.volume.refs.root = Some(c(0x13));
    d.forge.refuse_push = true;
    d.cycle(false).unwrap();
    assert_eq!(d.forge.pushed.len(), 1, "a refused lease is not forced");
}

/// Only one request is submitted at a time.
#[test]
fn requests_are_submitted_one_at_a_time() {
    let mut d = setup();
    let mut second = request(c(0xb0));
    second.id = RequestId(8);
    d.forge.requests.push(second);
    d.cycle(true).unwrap();
    d.forge.reviews = vec![review(1, APPROVER, ReviewState::Approved, c(0xa0), 200)];
    d.cycle(true).unwrap();
    // Both requests read the same reviews: only 7's head is approved.
    assert_eq!(d.volume.submitted.len(), 1);
    let states = d.states();
    assert!(matches!(states[&R], State::Queued { .. }));
    assert!(matches!(states[&RequestId(8)], State::Validated { .. }));
}
