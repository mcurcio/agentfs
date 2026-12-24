//! The bridge's loop (docs/library/service.md, "The files bridge's loop"): one cycle
//! reads the volume's refs and, every 60 seconds, the forge's open requests
//! on the files branch; turns what changed into observations of each
//! request's machine (`agentfs_bridge::machine::step`); carries out the
//! actions the machine gives, each through a port; and projects every root
//! move onto the files branch. Nothing is kept but what the forge and the
//! volume show: a restart steps each request again from `Published`, and
//! every write an action makes is deduplicated by its key (a preview by its
//! key, a check by its input, a tip by its id) or leased.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt;
use std::sync::Arc;
use std::time::Instant;

use agentfs_bridge::machine::{Action, Observation, next_to_submit, step};
use agentfs_bridge::rule::{Approval, Clock, RuleInput, approve};
use agentfs_bridge::withdraw::withdrawal;
use agentfs_contracts::bridge::{
    Forge, MAX_RUNS, Outcome, PreviewAsk, Previewed, Refusal, Request, RequestId, ReviewerId,
    RuleRefusal, Slot, State, Trigger, Validator, VolumeRefs, VolumeSide,
};
use agentfs_contracts::patches::Verdict;
use agentfs_contracts::replication::CommitId;

/// What the loop reports as it goes: an adapter's metrics. Every method
/// does nothing by default, so [`NoSignals`] is the empty set.
pub trait Signals: Send + Sync {
    /// The requests followed, by state label (every state, 0 if none).
    fn requests(&self, _by_state: &BTreeMap<&'static str, u64>) {}
    /// Seconds since the earliest approval not yet landed, 0 if none.
    fn oldest_approved(&self, _seconds: f64) {}
    /// Seconds since the root moved without a projection, 0 if none.
    fn projection_lag(&self, _seconds: f64) {}
    /// One check ran.
    fn check(&self, _passed: bool) {}
    /// One verdict of a submitted tip was read, by label.
    fn live_verdict(&self, _verdict: &'static str) {}
    /// The bridge's tips held `moved` in a row.
    fn moved_in_a_row(&self, _count: u32) {}
    /// One approval was refused, by reason.
    fn review_refused(&self, _reason: &'static str) {}
    /// Whether the volume's refs could not be read this cycle.
    fn volume_unreadable(&self, _unreadable: bool) {}
    /// Whether the forge could not be read this poll.
    fn forge_unreachable(&self, _unreachable: bool) {}
    /// Whether the files branch moved under a projection's lease.
    fn files_branch_diverged(&self, _diverged: bool) {}
}

/// No signals: every report dropped.
pub struct NoSignals;

impl Signals for NoSignals {}

/// What the loop needs of the forge beyond the port: its objects in the
/// bridge's repository and what it learnt of itself.
pub trait ForgeObjects: Forge {
    /// The files branch, and `request`'s head when given, fetched into the
    /// bridge's repository.
    fn fetch(&mut self, request: Option<RequestId>) -> Result<(), Self::Error>;
    /// The root a projection names, read from the bridge's repository.
    fn projected_root(&mut self, tip: CommitId) -> Result<Option<CommitId>, Self::Error>;
    /// The bridge's bot account.
    fn bot(&self) -> ReviewerId;
}

/// What the loop needs of the volume beyond the port.
pub trait VolumeExtra: VolumeSide {
    /// The `moved` holds of the bridge's tips in a row, from the row's chain
    /// as last fetched.
    fn moved_count(&mut self) -> Result<u32, Self::Error>;
    /// Whether `error` is the inbox's answer to a leased push (the lease
    /// refused), not a failure to reach it: a withdrawal it answers is
    /// answered.
    fn answered(error: &Self::Error) -> bool;
}

/// The volume side the loop drives: its moved count from the row, and a
/// lease refusal as the inbox's answer.
impl VolumeExtra for super::VolumeBridge {
    fn moved_count(&mut self) -> Result<u32, super::BridgeError> {
        self.moved_in_a_row()
    }

    fn answered(error: &super::BridgeError) -> bool {
        matches!(
            error,
            super::BridgeError::Git(
                agentfs_transport::inbox::InboxError::Moved { .. }
                    | agentfs_transport::inbox::InboxError::NotQueued { .. }
            )
        )
    }
}

/// The label of a verdict in `agentfs.bridge.live_verdicts`.
fn verdict_label(verdict: &Verdict) -> &'static str {
    match verdict {
        Verdict::Landed { .. } => "landed",
        Verdict::Held { reason, .. } => reason.as_str(),
        Verdict::Skipped => "skipped",
        Verdict::Duplicate { .. } => "duplicate",
        Verdict::Waiting { .. } => "waiting",
    }
}

/// One request the loop follows.
#[derive(Debug, Clone)]
struct Tracked {
    request: Request,
    state: State,
    /// The last preview built: its tip is what a submit pushes.
    previewed: Option<Previewed>,
    /// The root's head and the files branch's tip the last preview read.
    preview_root: Option<CommitId>,
    preview_files: Option<CommitId>,
    /// The approval the rule found, and when.
    approval: Option<(Approval, Instant)>,
    /// The head the approval was of.
    approved_head: Option<CommitId>,
    /// The last refusal logged, so each is logged once.
    refusal: Option<RuleRefusal>,
}

/// The loop's state between cycles.
pub struct Driver<F, V, C> {
    forge: F,
    volume: V,
    validator: C,
    approver: ReviewerId,
    metrics: Arc<dyn Signals>,
    tracked: BTreeMap<RequestId, Tracked>,
    refs: VolumeRefs,
    files_tip: Option<CommitId>,
    /// The root the files branch's tip projects.
    projected: Option<CommitId>,
    /// Since when the root has moved without a projection.
    unprojected_since: Option<Instant>,
    /// Each request's last report, so a report is made once.
    reported: HashMap<RequestId, String>,
    started: bool,
}

/// One cycle's failure: the side that failed.
#[derive(Debug)]
pub enum CycleError {
    Volume(String),
    Forge(String),
}

impl fmt::Display for CycleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Volume(e) => write!(f, "the volume: {e}"),
            Self::Forge(e) => write!(f, "the forge: {e}"),
        }
    }
}

impl<F, V, C> Driver<F, V, C>
where
    F: ForgeObjects,
    V: VolumeExtra,
    C: Validator,
{
    pub fn new(
        forge: F,
        volume: V,
        validator: C,
        approver: ReviewerId,
        metrics: Arc<dyn Signals>,
    ) -> Self {
        Self {
            forge,
            volume,
            validator,
            approver,
            metrics,
            tracked: BTreeMap::new(),
            refs: VolumeRefs::default(),
            files_tip: None,
            projected: None,
            unprojected_since: None,
            reported: HashMap::new(),
            started: false,
        }
    }

    /// The validator, for its own work between cycles (the canary).
    pub fn validator(&mut self) -> &mut C {
        &mut self.validator
    }

    /// One cycle: the volume's refs, the forge's requests when `poll_forge`
    /// (every 60 seconds), each request stepped, then the projection.
    ///
    /// # Errors
    ///
    /// [`CycleError`]: the volume or the forge could not be read; nothing
    /// was decided.
    pub fn cycle(&mut self, poll_forge: bool) -> Result<(), CycleError> {
        let refs = self
            .volume
            .refs()
            .map_err(|e| CycleError::Volume(e.to_string()));
        self.metrics.volume_unreadable(refs.is_err());
        self.refs = refs?;
        if poll_forge || !self.started {
            let read = self.read_forge();
            self.metrics.forge_unreachable(read.is_err());
            read.map_err(|e| CycleError::Forge(e.to_string()))?;
        }
        let ids: Vec<RequestId> = self.tracked.keys().copied().collect();
        for id in ids {
            self.resume(id, poll_forge);
        }
        self.project();
        self.gauges();
        self.started = true;
        Ok(())
    }

    /// The forge's requests and files branch: each request new, moved,
    /// closed or retargeted becomes an observation.
    fn read_forge(&mut self) -> Result<(), F::Error> {
        self.files_tip = self.forge.files_tip()?;
        if (!self.started || self.projected.is_none())
            && let Some(tip) = self.files_tip
        {
            self.forge.fetch(None)?;
            self.projected = self.forge.projected_root(tip)?;
        }
        let requests = self.forge.requests()?;
        for request in requests {
            let id = request.id;
            let known = self.tracked.get(&id).map(|t| t.request);
            let observation = match known {
                None if !request.open || !request.on_files_branch => continue,
                None => {
                    self.tracked.insert(
                        id,
                        Tracked {
                            request,
                            state: State::Published { replace: None },
                            previewed: None,
                            preview_root: None,
                            preview_files: None,
                            approval: None,
                            approved_head: None,
                            refusal: None,
                        },
                    );
                    Some(Observation::RequestMoved)
                }
                Some(_) if !request.open => Some(Observation::Closed),
                Some(_) if !request.on_files_branch => {
                    let queued = self
                        .tracked
                        .get(&id)
                        .is_some_and(|t| matches!(t.state, State::Queued { .. }));
                    Some(if queued {
                        Observation::Withdraw(Trigger::Retargeted)
                    } else {
                        Observation::Closed
                    })
                }
                Some(before) if before.head != request.head => Some(Observation::RequestMoved),
                Some(_) => None,
            };
            if let Some(t) = self.tracked.get_mut(&id) {
                t.request = request;
            }
            if let Some(observation) = observation {
                self.run(id, observation);
            }
        }
        // A closed request that is reported is forgotten.
        self.tracked
            .retain(|_, t| !(matches!(t.state, State::Closed) && !t.request.open));
        Ok(())
    }

    /// What each state waits for, observed again: a verdict, a withdrawal,
    /// a moved root or files branch, or an action that failed last time.
    fn resume(&mut self, id: RequestId, poll_forge: bool) {
        let Some(t) = self.tracked.get(&id).cloned() else {
            return;
        };
        let moved_files = t.preview_files.is_some() && t.preview_files != self.files_tip;
        let moved_root = t.preview_root.is_some() && t.preview_root != self.refs.root;
        match &t.state {
            State::Queued { number, tip, .. } => {
                if poll_forge && let Some(head) = t.approved_head {
                    match self.forge.reviews(id) {
                        Ok(reviews) => {
                            if let Some(trigger) =
                                withdrawal(&t.request, head, self.approver, &reviews)
                            {
                                self.run(id, Observation::Withdraw(trigger));
                                return;
                            }
                        }
                        Err(e) => eprintln!("agentfs-bridge: request {id}: reviews: {e}"),
                    }
                }
                match self.volume.verdict(*number, *tip) {
                    Ok(Some(verdict)) => {
                        let moved = self.volume.moved_count().unwrap_or(0);
                        self.metrics.moved_in_a_row(moved);
                        self.metrics.live_verdict(verdict_label(&verdict));
                        self.run(
                            id,
                            Observation::Verdict {
                                number: *number,
                                tip: *tip,
                                verdict,
                                moved_in_a_row: moved,
                            },
                        );
                    }
                    Ok(None) => {}
                    Err(e) => eprintln!("agentfs-bridge: request {id}: verdict: {e}"),
                }
            }
            State::Withdrawing { number, tip, .. } => {
                self.act_run(
                    id,
                    Action::Skip {
                        number: *number,
                        tip: *tip,
                    },
                );
            }
            State::Refused(_)
            | State::CheckFailed { .. }
            | State::Held { .. }
            | State::Reported(_)
                if moved_files =>
            {
                self.run(id, Observation::RequestMoved);
            }
            State::Published { .. }
            | State::Refused(_)
            | State::Previewed { .. }
            | State::Validated { .. }
            | State::CheckFailed { .. }
            | State::Approved { .. }
                if moved_root || moved_files =>
            {
                self.run(id, Observation::InputChanged);
            }
            State::Published { .. } => self.act_run(id, Action::Preview),
            State::Previewed { key, .. } => {
                let key = *key;
                self.act_run(id, Action::PostPreview(key));
                self.act_run(id, Action::RunCheck(key.input));
            }
            State::Validated { .. } if poll_forge => self.act_run(id, Action::JudgeRule),
            State::Approved { .. } => self.act_run(id, Action::ReadFresh),
            _ => {}
        }
    }

    /// `observation` stepped through the machine, then every action it
    /// gives, each action's own observation stepped in turn.
    fn run(&mut self, id: RequestId, observation: Observation) {
        let mut queue = VecDeque::from([observation]);
        while let Some(observation) = queue.pop_front() {
            let Some(t) = self.tracked.get_mut(&id) else {
                return;
            };
            let (state, actions) = step(&t.state, &observation);
            if state != t.state {
                eprintln!(
                    "agentfs-bridge: request {id}: {} -> {}",
                    t.state.as_str(),
                    state.as_str()
                );
            }
            t.state = state;
            for action in actions {
                match self.act(id, action) {
                    Ok(Some(next)) => queue.push_back(next),
                    Ok(None) => {}
                    Err(()) => return,
                }
            }
        }
    }

    /// One action, then the observation it makes stepped.
    fn act_run(&mut self, id: RequestId, action: Action) {
        if let Ok(Some(observation)) = self.act(id, action) {
            self.run(id, observation);
        }
    }

    /// One action, through its port: the observation it makes, if any.
    /// `Err` when it failed, logged; the state's resume tries it again.
    fn act(&mut self, id: RequestId, action: Action) -> Result<Option<Observation>, ()> {
        let Some(t) = self.tracked.get(&id).cloned() else {
            return Ok(None);
        };
        let head = t.request.head;
        let log = |what: &str, e: &dyn fmt::Display| {
            eprintln!("agentfs-bridge: request {id}: {what}: {e}");
        };
        match action {
            Action::Preview => {
                let Some(root) = self.refs.root else {
                    return Ok(None);
                };
                let Some(files_tip) = self.files_tip else {
                    return Ok(Some(Observation::Previewed(Err(Refusal::NoProjection))));
                };
                self.forge.fetch(Some(id)).map_err(|e| log("fetch", &e))?;
                let ask = PreviewAsk {
                    request: id,
                    head,
                    files_tip,
                    root,
                };
                let result = self.volume.preview(&ask).map_err(|e| log("preview", &e))?;
                let t = self.tracked.get_mut(&id).ok_or(())?;
                t.preview_root = Some(root);
                t.preview_files = Some(files_tip);
                Ok(Some(Observation::Previewed(match result {
                    Ok(previewed) => {
                        let key = previewed.key;
                        t.previewed = Some(previewed);
                        Ok(key)
                    }
                    Err(refusal) => Err(refusal),
                })))
            }
            Action::PostPreview(key) => {
                let Some(previewed) = t.previewed.as_ref().filter(|p| p.key == key) else {
                    return Ok(None);
                };
                let runs = self.forge.previews(head).map_err(|e| log("previews", &e))?;
                let latest = runs.runs.iter().max_by_key(|p| p.started_at);
                if latest.is_some_and(|p| p.key == key) || runs.runs.len() >= MAX_RUNS {
                    return Ok(None);
                }
                self.forge
                    .post_preview(head, previewed)
                    .map_err(|e| log("post the preview", &e))?;
                Ok(None)
            }
            Action::RunCheck(input) => {
                let runs = self.forge.checks(head).map_err(|e| log("checks", &e))?;
                if let Some(found) = runs.runs.iter().find(|c| c.input == input) {
                    return Ok(Some(Observation::CheckConcluded(*found)));
                }
                if runs.runs.len() >= MAX_RUNS {
                    return Ok(None);
                }
                let (verdict, output) =
                    self.validator.check(input).map_err(|e| log("check", &e))?;
                self.metrics.check(verdict.passed);
                self.forge
                    .post_check(head, verdict, &output)
                    .map_err(|e| log("post the check", &e))?;
                Ok(Some(Observation::CheckConcluded(verdict)))
            }
            Action::JudgeRule => {
                let judged = self.judge(&t).map_err(|e| log("judge", &e))?;
                Ok(Some(Observation::Rule(judged.map(|_| ()))))
            }
            Action::ReadFresh => {
                if !self.next(id) {
                    return Ok(None);
                }
                let fresh = self.fresh(&t).map_err(|e| log("read fresh", &e))?;
                Ok(Some(Observation::Fresh(fresh)))
            }
            Action::Submit(slot) => {
                let Some(previewed) = &t.previewed else {
                    return Ok(None);
                };
                let tip = previewed.tip;
                let number = self
                    .volume
                    .submit(tip, slot)
                    .map_err(|e| log("submit", &e))?;
                eprintln!("agentfs-bridge: request {id}: submitted {tip} as patch {number}");
                Ok(Some(Observation::Submitted { number, tip }))
            }
            Action::WatchRows => Ok(None),
            Action::Skip { number, tip } => match self.volume.submit(tip, Slot::Skip(number)) {
                Ok(_) => Ok(Some(Observation::SkipAnswered)),
                Err(e) if V::answered(&e) => {
                    log("the skip was refused", &e);
                    Ok(Some(Observation::SkipAnswered))
                }
                Err(e) => {
                    log("skip", &e);
                    Err(())
                }
            },
            Action::ReadRows { number, tip } => {
                self.refs = self.volume.refs().map_err(|e| log("refs", &e))?;
                let verdict = self
                    .volume
                    .verdict(number, tip)
                    .map_err(|e| log("rows", &e))?;
                Ok(Some(Observation::Rows(verdict)))
            }
            Action::ProjectMerged => {
                let at = match &t.state {
                    State::Landed { at, .. }
                    | State::Reported(Outcome::LandedBeforeWithdrawal { at }) => *at,
                    _ => return Ok(None),
                };
                let merged = t.approved_head.unwrap_or(head);
                self.project_root(at, Some(merged));
                Ok(None)
            }
            Action::Report(outcome) => {
                let text = report(&outcome);
                let key = format!("{head} {text}");
                if self.reported.get(&id) != Some(&key) {
                    self.forge
                        .comment(id, &text)
                        .map_err(|e| log("comment", &e))?;
                    self.reported.insert(id, key);
                }
                Ok(matches!(t.state, State::Landed { .. }).then_some(Observation::Reported))
            }
            Action::Alert(alert) => {
                eprintln!("agentfs-bridge: request {id}: alert {alert:?}");
                Ok(None)
            }
        }
    }

    /// The approval rule on what the forge shows now.
    fn judge(&mut self, t: &Tracked) -> Result<Result<Approval, RuleRefusal>, F::Error> {
        let Some(previewed) = &t.previewed else {
            return Ok(Err(RuleRefusal::NoPreviewSeen));
        };
        let head = t.request.head;
        let reviews = self.forge.reviews(t.request.id)?;
        let previews = self.forge.previews(head)?;
        let checks = self.forge.checks(head)?;
        let judged = approve(&RuleInput {
            head,
            author: t.request.author,
            bridge: self.forge.bot(),
            approver: self.approver,
            reviews: &reviews,
            previews: &previews,
            checks: &checks,
            current: previewed.key,
            clock: Clock::Forge,
        });
        let id = t.request.id;
        if let Some(t) = self.tracked.get_mut(&id) {
            match judged {
                Ok(approval) => {
                    if t.approved_head != Some(head) || t.approval.is_none() {
                        t.approval = Some((approval, Instant::now()));
                    }
                    t.approved_head = Some(head);
                    t.refusal = None;
                }
                Err(refusal) => {
                    self.metrics.review_refused(refusal.as_str());
                    if t.refusal != Some(refusal) {
                        eprintln!(
                            "agentfs-bridge: request {id}: not approved: {}",
                            refusal.as_str()
                        );
                    }
                    t.refusal = Some(refusal);
                    t.approval = None;
                }
            }
        }
        Ok(judged)
    }

    /// The head, the reviews and the root's head read fresh, and the rule
    /// judged again, just before a submit.
    fn fresh(&mut self, t: &Tracked) -> Result<Result<(), RuleRefusal>, String> {
        let requests = self.forge.requests().map_err(|e| e.to_string())?;
        let now = requests.iter().find(|r| r.id == t.request.id);
        if now.is_none_or(|r| r.head != t.request.head || !r.open || !r.on_files_branch) {
            return Ok(Err(RuleRefusal::NotAtHead));
        }
        self.refs = self.volume.refs().map_err(|e| e.to_string())?;
        if self.refs.root != t.preview_root {
            return Ok(Err(RuleRefusal::NotApproved));
        }
        Ok(self.judge(t).map_err(|e| e.to_string())?.map(|_| ()))
    }

    /// Whether `id` is the request to submit now: none queued or
    /// withdrawing, and the earliest approval.
    fn next(&self, id: RequestId) -> bool {
        let busy = self
            .tracked
            .values()
            .any(|t| matches!(t.state, State::Queued { .. } | State::Withdrawing { .. }));
        let approved: Vec<(RequestId, i64, u64)> = self
            .tracked
            .values()
            .filter(|t| matches!(t.state, State::Approved { .. }))
            .filter_map(|t| {
                t.approval
                    .map(|(a, _)| (t.request.id, a.submitted_at, a.review))
            })
            .collect();
        next_to_submit(&approved, busy) == Some(id)
    }

    /// The root's head projected onto the files branch, when it moved.
    fn project(&mut self) {
        let Some(root) = self.refs.root else {
            return;
        };
        if self.projected == Some(root) {
            self.unprojected_since = None;
            return;
        }
        self.unprojected_since.get_or_insert_with(Instant::now);
        self.project_root(root, None);
    }

    /// One projection of `root` pushed, leased on the files branch's tip.
    fn project_root(&mut self, root: CommitId, merged: Option<CommitId>) {
        let previous = self.files_tip;
        let commit = match self.volume.project(root, previous, merged) {
            Ok(commit) => commit,
            Err(e) => {
                eprintln!("agentfs-bridge: projection of {root}: {e}");
                return;
            }
        };
        match self.forge.push_files(commit, previous) {
            Ok(true) => {
                eprintln!("agentfs-bridge: projected {root} as {commit}");
                self.files_tip = Some(commit);
                self.projected = Some(root);
                self.unprojected_since = None;
                self.metrics.files_branch_diverged(false);
            }
            Ok(false) => {
                eprintln!(
                    "agentfs-bridge: the files branch moved under the projection of {root}: \
                     not overwritten (docs/runbooks/files-bridge.md)"
                );
                self.metrics.files_branch_diverged(true);
                // Read it again at the next poll.
                self.started = false;
            }
            Err(e) => eprintln!("agentfs-bridge: push of the projection of {root}: {e}"),
        }
    }

    fn gauges(&self) {
        let mut by_state: BTreeMap<&'static str, u64> = BTreeMap::new();
        let mut oldest = 0.0_f64;
        for t in self.tracked.values() {
            *by_state.entry(t.state.as_str()).or_default() += 1;
            if matches!(t.state, State::Approved { .. } | State::Queued { .. })
                && let Some((_, since)) = t.approval
            {
                oldest = oldest.max(since.elapsed().as_secs_f64());
            }
        }
        self.metrics.requests(&by_state);
        self.metrics.oldest_approved(oldest);
        self.metrics.projection_lag(
            self.unprojected_since
                .map_or(0.0, |since| since.elapsed().as_secs_f64()),
        );
    }

    /// Each request's state, for tests and logs.
    pub fn states(&self) -> BTreeMap<RequestId, State> {
        self.tracked
            .iter()
            .map(|(id, t)| (*id, t.state.clone()))
            .collect()
    }
}

/// A report's comment.
fn report(outcome: &Outcome) -> String {
    let what = match outcome {
        Outcome::Landed { at } => format!("Landed in the volume at `{at}`."),
        Outcome::LandedBeforeWithdrawal { at } => format!(
            "Landed before withdrawal: the volume took this request at `{at}` before it was \
             withdrawn, and the landing stands."
        ),
        Outcome::Withdrawn(trigger) => format!(
            "Withdrawn ({}): its patch is skipped and nothing landed.",
            match trigger {
                Trigger::HeadMoved => "the head moved",
                Trigger::Dismissed => "the approval was dismissed",
                Trigger::ChangesRequested => "changes were requested",
                Trigger::Closed => "the request was closed",
                Trigger::Retargeted => "the request no longer targets the files branch",
            }
        ),
        Outcome::Held(reason) => {
            format!("Held by the volume ({}): nothing landed.", reason.as_str())
        }
        Outcome::NothingToLand => {
            "Nothing to land: the volume already holds this change.".to_owned()
        }
        Outcome::CheckFailed => {
            "The check failed: see the `agentfs-bridge/check` run. Push a fix.".to_owned()
        }
        Outcome::Refused(refusal) => format!("Refused: {refusal}."),
    };
    format!("**agentfs-bridge**: {what}")
}

#[cfg(test)]
mod tests;
