//! The lag gate's arithmetic, pure: each tree's lag (the builder's estimated
//! work for its steps past the built point), the builder's measured rates and
//! health, and whether a tree's new work may start (docs/trees.md, "History
//! trails the files"). History holds it under its lock and waits on its
//! events; nothing here waits or reads a clock but the caller's `now`.

use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

use super::super::journal::durable::RecordNo;
use super::builder::MAX_BATCH_STEPS;
use super::built::{Health, TreeLag};
pub(in crate::tree_actor) use crate::tree_actor::stages::GateCause;
use agentfs_contracts::TreeId;

/// Over this, `tree HistoryLagging` is logged once (a placeholder, one home).
pub(in crate::tree_actor) const LAG_ALARM: Duration = Duration::from_secs(30);
/// Over this, a tree's calls that start new work wait for the builder.
pub(in crate::tree_actor) const LAG_LIMIT: Duration = Duration::from_secs(120);
/// Over this much overlay, a tree's calls that start new work wait for the
/// builder (`agentfs.overlayLimit`'s default, docs/configuration.md): the
/// memory the actor holds for changes history has not built yet. One home:
/// the operator settings' default is this value.
pub(in crate::tree_actor) const OVERLAY_LIMIT: u64 =
    crate::operator_settings::DEFAULT_OVERLAY_LIMIT;
/// The builder's rates before it has measured a batch.
const INITIAL_NS_PER_STEP: u64 = 5_000_000;
const INITIAL_NS_PER_BYTE: u64 = 10;
/// A full batch's steps: the most one builds. A backlog is built in full
/// batches.
const FULL_STEPS: u64 = MAX_BATCH_STEPS as u64;
/// The bytes that take the builder as long as a full batch's steps, at the
/// rates it starts from: 128 MB.
const FULL_BYTES: u64 = FULL_STEPS * INITIAL_NS_PER_STEP / INITIAL_NS_PER_BYTE;

/// Whose unbuilt steps a lag counts: a tree's own files (`None`), or one
/// group's points in it, so no file waits for a group's points and a
/// group's calls wait for its own (docs/trees.md, "Members and points").
type LagKey = (TreeId, Option<String>);

/// Each tree's and group's unbuilt steps and the bytes each adds, the
/// builder's last measured rates, and its health.
pub(in crate::tree_actor) struct LagGate {
    unbuilt: BTreeMap<LagKey, VecDeque<(RecordNo, u64)>>,
    ns_per_step: u64,
    ns_per_byte: u64,
    limit: Duration,
    alarm: Duration,
    failed: bool,
    /// Each tree's overlay as the actor last reported it, in estimated
    /// bytes; a tree with none reported is absent.
    overlay: BTreeMap<TreeId, u64>,
    /// Over this overlay, a tree's new work waits.
    overlay_limit: u64,
    /// The last health logged, so each entry into a state logs once.
    logged: Health,
}

impl Default for LagGate {
    fn default() -> Self {
        Self::with_limits(LAG_ALARM, LAG_LIMIT)
    }
}

impl LagGate {
    /// A gate with these levels: the alarm and the limit.
    pub(in crate::tree_actor) fn with_limits(alarm: Duration, limit: Duration) -> Self {
        Self {
            unbuilt: BTreeMap::new(),
            ns_per_step: INITIAL_NS_PER_STEP,
            ns_per_byte: INITIAL_NS_PER_BYTE,
            limit,
            alarm,
            failed: false,
            overlay: BTreeMap::new(),
            overlay_limit: OVERLAY_LIMIT,
            logged: Health::Current,
        }
    }

    /// The overlay limit: over it, a tree's new work waits ([`OVERLAY_LIMIT`]
    /// until set).
    pub(in crate::tree_actor) fn set_overlay_limit(&mut self, bytes: u64) {
        self.overlay_limit = bytes;
        self.log();
    }

    /// The actor's overlay of `tree` is `bytes` now (its last report wins);
    /// true when that changed whether `tree` is admitted. O(log trees) unless
    /// the report crosses the limit: the actor reports at every release of
    /// its lock, and a tree's lag is a sum over its unbuilt steps.
    pub(in crate::tree_actor) fn overlay(&mut self, tree: TreeId, bytes: u64) -> bool {
        let crossed = (self.overlay_of(tree) > self.overlay_limit) != (bytes > self.overlay_limit);
        let before = crossed && self.admits(tree);
        if bytes == 0 {
            self.overlay.remove(&tree);
        } else {
            self.overlay.insert(tree, bytes);
        }
        if !crossed {
            return false;
        }
        self.log();
        self.admits(tree) != before
    }

    /// Drops the overlay of every tree `keep` refuses (a tree the actor no
    /// longer has); true when that changed whether some tree is admitted.
    pub(in crate::tree_actor) fn retain_overlays(&mut self, keep: impl Fn(TreeId) -> bool) -> bool {
        let gone: Vec<TreeId> = self
            .overlay
            .keys()
            .copied()
            .filter(|tree| !keep(*tree))
            .collect();
        let mut changed = false;
        for tree in gone {
            changed |= self.overlay(tree, 0);
        }
        changed
    }

    /// `tree`'s overlay as last reported: 0 before any report.
    pub(in crate::tree_actor) fn overlay_of(&self, tree: TreeId) -> u64 {
        self.overlay.get(&tree).copied().unwrap_or(0)
    }

    /// The actor appended `step` in `tree`, a point of `group` or (`None`)
    /// any other step, which adds about `bytes` for the builder to write.
    pub(in crate::tree_actor) fn appended(
        &mut self,
        tree: TreeId,
        group: Option<String>,
        step: RecordNo,
        bytes: u64,
    ) {
        self.unbuilt
            .entry((tree, group))
            .or_default()
            .push_back((step, bytes));
        self.log();
    }

    /// A batch through `through` is built in `elapsed`. A batch has a cost
    /// of its own whatever its size (its `git`, its flushes), over a second
    /// on a network disk, which a full one spreads over its steps. So each
    /// rate is the batch's time over at least a full batch's work: a smaller
    /// batch says what a full one costs at the least, never that each step
    /// costs all of it. The next full batch corrects a rate too low.
    ///
    /// Each rate bears the whole time: one batch cannot split its time
    /// between steps and bytes, and [`LagGate::lag`] takes the larger
    /// estimate.
    pub(in crate::tree_actor) fn built(&mut self, through: RecordNo, elapsed: Duration) {
        let (mut steps, mut bytes) = (0_u64, 0_u64);
        for queue in self.unbuilt.values_mut() {
            while let Some((_, added)) = queue.front().copied().filter(|(step, _)| *step <= through)
            {
                queue.pop_front();
                steps += 1;
                bytes = bytes.saturating_add(added);
            }
        }
        self.unbuilt.retain(|_, queue| !queue.is_empty());
        let elapsed = u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX);
        if steps > 0 {
            self.ns_per_step = (elapsed / steps.max(FULL_STEPS)).max(1);
            self.ns_per_byte = (elapsed / bytes.max(FULL_BYTES)).max(1);
        }
        self.failed = false;
        self.log();
    }

    /// A batch failed: the gate holds nothing while the builder has failed.
    pub(in crate::tree_actor) fn failed(&mut self) {
        self.failed = true;
        self.logged = Health::Current;
    }

    /// `tree`'s lag: its unbuilt steps' estimated build time, the larger of
    /// their count at the step rate and their bytes at the byte rate.
    pub(in crate::tree_actor) fn lag(&self, tree: TreeId) -> Duration {
        self.lag_of(&(tree, None))
    }

    /// The lag of one key's unbuilt steps.
    fn lag_of(&self, key: &LagKey) -> Duration {
        let Some(queue) = self.unbuilt.get(key) else {
            return Duration::ZERO;
        };
        let bytes: u64 = queue.iter().map(|(_, bytes)| *bytes).sum();
        let nanos = (queue.len() as u64)
            .saturating_mul(self.ns_per_step)
            .max(bytes.saturating_mul(self.ns_per_byte));
        Duration::from_nanos(nanos)
    }

    /// Whether `tree`'s new work may start now: its lag and its overlay are
    /// under their limits, or the builder has failed (a failed builder holds
    /// nothing back: the overlay cannot shrink while it has failed). The
    /// journal's length holds nothing: compaction runs behind the call path
    /// at history's built point (docs/trees.md, "History trails the files").
    pub(in crate::tree_actor) fn admits(&self, tree: TreeId) -> bool {
        self.failed || (self.lag(tree) <= self.limit && self.overlay_of(tree) <= self.overlay_limit)
    }

    /// Whether a member call of `group` in `tree` may start now: the
    /// group's own points' lag is under the limit, or the builder has
    /// failed. No other file's steps hold it.
    pub(in crate::tree_actor) fn admits_group(&self, tree: TreeId, group: &str) -> bool {
        self.failed || self.lag_of(&(tree, Some(group.to_owned()))) <= self.limit
    }

    /// Why `tree`'s new work waits now, or None when it may start: the
    /// overlay limit first, then the lag limit.
    pub(in crate::tree_actor) fn refusal(&self, tree: TreeId) -> Option<GateCause> {
        if self.admits(tree) {
            None
        } else if self.overlay_of(tree) > self.overlay_limit {
            Some(GateCause::Overlay)
        } else {
            Some(GateCause::Lag)
        }
    }

    /// Every tree's lag, worst first.
    pub(in crate::tree_actor) fn trees(&self) -> Vec<TreeLag> {
        let mut trees: Vec<TreeLag> = self
            .unbuilt
            .iter()
            .map(|(key, queue)| TreeLag {
                tree: key.0,
                seconds: self.lag_of(key).as_secs_f64(),
                steps: queue.len() as u64,
            })
            .collect();
        trees.sort_by(|a, b| b.seconds.total_cmp(&a.seconds));
        trees
    }

    /// The health the lags and overlays give, failure aside: stalled over
    /// the lag limit or with an overlay over its limit, lagging over the
    /// alarm level.
    pub(in crate::tree_actor) fn health(&self) -> Health {
        let worst = self
            .unbuilt
            .keys()
            .map(|key| self.lag_of(key))
            .max()
            .unwrap_or_default();
        let overlaid = self
            .overlay
            .values()
            .any(|bytes| *bytes > self.overlay_limit);
        if worst > self.limit || overlaid {
            Health::Stalled
        } else if worst > self.alarm {
            Health::Lagging
        } else {
            Health::Current
        }
    }

    /// The largest overlay of a tree, in estimated bytes; 0 with none.
    pub(in crate::tree_actor) fn overlay_max(&self) -> u64 {
        self.overlay.values().copied().max().unwrap_or(0)
    }

    /// What the health's line says: the worst lag with its tree and steps,
    /// and the largest overlay, each against its limit, so the line names
    /// which of the two holds new work.
    fn why(&self) -> String {
        let lag = self.trees().into_iter().next().map_or_else(
            || "lag 0s".to_owned(),
            |worst| {
                format!(
                    "lag {:.1}s in {} over {} step(s)",
                    worst.seconds, worst.tree, worst.steps
                )
            },
        );
        format!(
            "{lag} (limit {}s), overlay {} bytes (limit {})",
            self.limit.as_secs(),
            self.overlay_max(),
            self.overlay_limit
        )
    }

    fn log(&mut self) {
        let health = self.health();
        if health != self.logged {
            match health {
                Health::Lagging => eprintln!("tree HistoryLagging: {}", self.why()),
                Health::Stalled => eprintln!("tree HistoryStalled: {}", self.why()),
                Health::Current | Health::Failed(_) => {}
            }
            self.logged = health;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree_actor::journal::STEP_LISTINGS;

    #[test]
    fn a_stall_names_the_limit_it_crossed() {
        let mut gate = LagGate::with_limits(Duration::from_secs(30), Duration::from_secs(120));
        gate.set_overlay_limit(100);
        gate.overlay(TreeId::Root, 101);
        assert_eq!(gate.health(), Health::Stalled);
        assert_eq!(
            gate.why(),
            "lag 0s (limit 120s), overlay 101 bytes (limit 100)"
        );
        gate.appended(TreeId::Root, None, RecordNo::new(1), 0);
        assert!(gate.why().starts_with(&format!(
            "lag 0.0s in {} over 1 step(s) (limit 120s)",
            TreeId::Root
        )));
    }

    const A: TreeId = TreeId::Root;
    const B: TreeId = TreeId::Fork(1);

    fn step(n: u64) -> RecordNo {
        RecordNo::new(n)
    }

    #[test]
    fn the_gate_holds_only_its_tree() {
        let mut gate = LagGate::with_limits(Duration::from_millis(5), Duration::from_millis(10));
        for n in 1..=3 {
            gate.appended(A, None, step(n), 0);
        }
        assert_eq!(gate.lag(A), Duration::from_millis(15));
        assert!(!gate.admits(A), "A is over its limit");
        assert!(gate.admits(B), "B has no unbuilt step");
        assert_eq!(gate.health(), Health::Stalled);
        gate.built(step(2), Duration::from_millis(256));
        assert_eq!(
            gate.lag(A),
            Duration::from_millis(1),
            "one step at a full batch's rate"
        );
        assert!(gate.admits(A));
        assert_eq!(gate.health(), Health::Current);
    }

    /// A group's points hold its own calls, never the tree's other files;
    /// the tree's other steps never hold the group.
    #[test]
    fn a_groups_points_hold_the_group_only() {
        let mut gate = LagGate::with_limits(Duration::from_millis(5), Duration::from_millis(10));
        for n in 1..=3 {
            gate.appended(A, Some("s.db".into()), step(n), 0);
        }
        assert!(gate.admits(A), "the tree's files do not wait for points");
        assert!(!gate.admits_group(A, "s.db"));
        assert!(gate.admits_group(A, "t.db"), "another group does not wait");
        for n in 4..=6 {
            gate.appended(A, None, step(n), 0);
        }
        assert!(!gate.admits(A));
        gate.built(step(3), Duration::from_millis(3));
        assert!(gate.admits_group(A, "s.db"));
    }

    #[test]
    fn a_failed_builder_holds_nothing_back() {
        let mut gate = LagGate::with_limits(Duration::from_millis(5), Duration::from_millis(10));
        for n in 1..=5 {
            gate.appended(A, None, step(n), 0);
        }
        assert!(!gate.admits(A));
        gate.failed();
        assert!(gate.admits(A));
        gate.built(step(5), Duration::from_millis(5));
        assert!(gate.admits(A));
        assert!(gate.trees().is_empty());
    }

    /// 2.8: unbuilt steps under the limits hold no tree, however long the
    /// journal behind them: the gate has no journal term, and a tree with no
    /// unbuilt step of its own is never held by another's.
    #[test]
    fn a_long_journal_holds_no_tree() {
        let mut gate = LagGate::default();
        for n in 1..=10 {
            gate.appended(A, None, step(n), 1 << 20);
        }
        assert!(gate.lag(A) <= LAG_LIMIT);
        assert_eq!(gate.refusal(A), None, "A is under its limits");
        assert_eq!(gate.refusal(B), None, "B has no unbuilt step");
        assert!(gate.admits(A) && gate.admits(B));
    }

    #[test]
    fn bytes_count_at_the_byte_rate() {
        let mut gate = LagGate::default();
        gate.appended(A, None, step(1), 1_000_000);
        assert_eq!(
            gate.lag(A),
            Duration::from_nanos(INITIAL_NS_PER_STEP.max(1_000_000 * INITIAL_NS_PER_BYTE))
        );
        assert_eq!(gate.trees()[0].steps, 1);
    }

    /// A gate whose builder just took `took` for each of `batches` batches of
    /// `steps` steps of `bytes` bytes, and the last step's number.
    fn measured(batches: u64, steps: u64, bytes: u64, took: Duration) -> (LagGate, u64) {
        let mut gate = LagGate::default();
        for batch in 0..batches {
            for n in 1..=steps {
                gate.appended(A, None, step(batch * steps + n), bytes);
            }
            gate.built(step((batch + 1) * steps), took);
        }
        (gate, batches * steps)
    }

    /// A batch of one small save takes over a second on a network disk, all
    /// of it the batch's own cost: the hundreds of saves after it are not
    /// estimated at a second each, nor a large save by its bytes.
    #[test]
    fn a_slow_batch_of_one_step_stalls_nothing() {
        let slow = Duration::from_millis(1_200);
        let (mut gate, last) = measured(50, 1, STEP_LISTINGS, slow);
        for n in 1..=329 {
            gate.appended(A, None, step(last + n), STEP_LISTINGS);
        }
        assert_eq!(gate.health(), Health::Current, "{}", gate.why());

        for saves in [1, 256] {
            let (mut gate, last) = measured(1, saves, STEP_LISTINGS, slow);
            gate.appended(A, None, step(last + 1), 1_000_000_000);
            assert_eq!(gate.health(), Health::Current, "{}", gate.why());
        }
    }

    /// One large save's time is its bytes', not what each small save after
    /// it costs.
    #[test]
    fn a_large_save_stalls_no_small_ones() {
        let (mut gate, last) = measured(1, 1, 1_000_000_000, Duration::from_secs(10));
        for n in 1..=329 {
            gate.appended(A, None, step(last + n), STEP_LISTINGS);
        }
        assert_eq!(gate.health(), Health::Current, "{}", gate.why());
        gate.appended(A, None, step(last + 330), 13_000_000_000);
        assert!(!gate.admits(A), "{}", gate.why());
    }

    /// A builder slow at full batches holds the steps after them.
    #[test]
    fn a_slow_full_batch_holds_the_next_steps() {
        let (mut gate, last) = measured(1, FULL_STEPS, STEP_LISTINGS, Duration::from_secs(256));
        for n in 1..=120 {
            gate.appended(A, None, step(last + n), STEP_LISTINGS);
        }
        assert!(gate.admits(A), "{}", gate.why());
        gate.appended(A, None, step(last + 121), STEP_LISTINGS);
        assert!(!gate.admits(A), "{}", gate.why());
    }

    /// A step's bytes count beside its number: after a full batch of saves
    /// of 1 MB, saves ten times as large are estimated at ten times the cost.
    #[test]
    fn larger_saves_are_estimated_by_their_bytes() {
        let (mut gate, last) = measured(1, 256, 1_000_000, Duration::from_millis(256));
        for n in 1..=100 {
            gate.appended(A, None, step(last + n), 10_000_000);
        }
        assert_eq!(gate.lag(A), Duration::from_millis(1_000));
    }

    #[test]
    fn the_overlay_holds_only_its_tree() {
        let mut gate = LagGate::default();
        gate.set_overlay_limit(1_000);
        assert_eq!(gate.overlay_of(A), 0, "no report yet");
        assert!(gate.overlay(A, 1_001), "A is held now");
        assert!(!gate.admits(A));
        assert!(gate.admits(B), "B has no overlay");
        assert_eq!(gate.overlay_of(A), 1_001);
        assert!(!gate.overlay(A, 2_000), "still held: no change");
        assert!(gate.overlay(A, 1_000), "at the limit: admitted");
        assert!(gate.admits(A));
    }

    /// A held tree's cause: the overlay limit over the lag limit; none once
    /// admitted.
    #[test]
    fn a_refusal_names_its_cause() {
        let mut gate = LagGate::with_limits(Duration::from_secs(1), Duration::from_secs(2));
        gate.set_overlay_limit(1_000);
        assert_eq!(gate.refusal(A), None);
        for n in 1..=1_000 {
            gate.appended(A, None, step(n), 0);
        }
        assert_eq!(gate.refusal(A), Some(GateCause::Lag));
        gate.overlay(A, 5_000);
        assert_eq!(gate.refusal(A), Some(GateCause::Overlay));
        assert_eq!(gate.refusal(B), None, "it holds only its tree");
        gate.failed();
        assert_eq!(gate.refusal(A), None);
    }

    #[test]
    fn a_failed_builder_admits_over_the_overlay_limit() {
        let mut gate = LagGate::default();
        gate.set_overlay_limit(1_000);
        gate.overlay(A, 5_000);
        assert!(!gate.admits(A));
        gate.failed();
        assert!(gate.admits(A), "a failed builder holds nothing back");
    }

    #[test]
    fn an_overlay_report_under_the_limit_admits() {
        let mut gate = LagGate::default();
        assert!(
            !gate.overlay(A, OVERLAY_LIMIT),
            "the default limit admits it"
        );
        assert!(gate.admits(A));
        assert!(gate.overlay(A, OVERLAY_LIMIT + 1));
        assert!(!gate.admits(A));
        gate.set_overlay_limit(OVERLAY_LIMIT * 2);
        assert!(gate.admits(A), "a raised limit admits it");
    }

    #[test]
    fn an_overlay_over_the_limit_is_stalled() {
        let mut gate = LagGate::default();
        gate.set_overlay_limit(1_000);
        gate.overlay(A, 1_000);
        assert_eq!(gate.health(), Health::Current);
        gate.overlay(B, 1_001);
        assert_eq!(gate.health(), Health::Stalled);
        gate.overlay(B, 10);
        assert_eq!(gate.health(), Health::Current);
    }

    #[test]
    fn a_tree_left_out_of_a_report_is_dropped() {
        let mut gate = LagGate::default();
        gate.set_overlay_limit(1_000);
        gate.overlay(B, 5_000);
        assert!(!gate.admits(B));
        assert!(
            gate.retain_overlays(|tree| tree == A),
            "B's admission changed"
        );
        assert_eq!(gate.overlay_of(B), 0);
        assert!(gate.admits(B));
        assert_eq!(gate.health(), Health::Current);
        assert!(!gate.retain_overlays(|tree| tree == A));
    }
}
