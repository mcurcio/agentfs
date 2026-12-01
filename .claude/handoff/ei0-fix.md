# agentfs-ei0: a take numbers the files it adds (frozen fix page, code architect, 2026-12-01)

Bead `agentfs-ei0`; base `79784f7`, branch `claude/bold-hopper-72ixu2`; one slice. Frozen: a wall is an erratum (`.claude/errata.md`, STOP). Commands FOREGROUND.

## 0. The defect as today's code has it (verified, not copied from the bead)

`history/take.rs` reads other trees' commits through that tree's object map *as built now* (`plan_landing`,
`decide_landing`: `snapshot.objects(source)`; `plan_sync`, `decide_sync`: `snapshot.objects(upstream)`); `read_snapshot`
falls back to the identity's number. The referee only carries `File::object` (no rule reads it), so the number lands in
the receiving tree. Fork: create `a` (57), create `temp` (69), rename over (atomic save: 57 on object 69, 69 ends); the
lagging root lands 57 on 69 (current map), then 69 on 69 (fallback): `Shape::take` gives `Error::Format`, retried forever,
logged only as `tree SaveFailed` by both `progress`es. **Sync too**: `queue::cut` stops before the first upstream commit
a fork's open file holds, and the commits before it are read with the upstream's later map.

## 1. The rule (one rule, one home)

**Every file a take adds to a tree (an identity the tree's built snapshot has no file for: new, or back after the tree
ended it) is on a number the take's own step mints. Every file the tree holds stays on the tree's object. No take ever
reads another tree's object map.** Object numbers stay the journal's (git-model §3): git history bytes do not change.

## 2. Failing tests first (all fail on 79784f7 for the stated reason; write them before the fix)

New module `crates/agentfs-engine/tests/it/tree_take_objects.rs` (+ `mod tree_take_objects;` in `tests/it/main.rs`):

| Test | Sequence | Asserts | Fails today with |
|---|---|---|---|
| `a_fork_rename_over_lands_when_the_root_lags` | fork: put `a` (`b"one"`), put `temp` (`b"replacement"`), `rename(fork, "temp", "a", Replace)`, put `isolation` (`b"fork"`); `settle`; then `while v.progress()? {}` | root reads `a == b"replacement"`, `isolation == b"fork"`, no `temp`; `v.files(ROOT)`: objects pairwise distinct; each object of a file the root took has bits 63 and 62 set (`>> 62 == 3`) and differs from the fork's object for that path; `take_failures().counts() == {failing: 0, failed: 0}` | `Err(Format)` at the second landing |
| `a_sync_reads_older_upstream_commits_without_the_upstreams_map` | root has `s`; fork made; fork opens `s` for writing and holds it; root: put `a`, put `temp`, put `s`, rename `temp` over `a`; `settle`; `take_next(fork)` | `Took::Taken`, fork shows `a` and `temp` from the cut (stops before `s`), objects distinct; close `s`, drain: fork shows `a == replacement`, no `temp` | `Err(Format)` (two identities on root's object of `temp`) |
| `taken_numbers_survive_restart_crash_and_checkpoint` | the first test's sequence, record `files(ROOT)` and `files(fork)` | equal after `reopen`, after `reopen_after_kill`, and after a compaction (`compacting()`, `compacted_through`) then `reopen`: the record holds the numbers, the replay, the builder and the checkpoint agree | today: the first test's error |
| `a_failed_take_is_counted_named_and_cleared` (`#[cfg(feature = "failpoints")]`) | failpoint `tree.take_decide` set to error; fork saves `x` | `take_next(ROOT)` is `Err`; `progress()` is `Err`; counts `{failing: 1, failed: 1}`; `metrics().failed_takes == 1`, `failing_takes == 1`; clear the failpoint: lands, counts `{failing: 0, failed: 1}` | no failpoint, no counts |

Unit tests: `tree.rs` `taken_numbers_never_meet` (replaces `taken_directory_numbers_never_wrap`: for steps 1, 7,
`TAKEN_STEPS - 1` and indexes 0, `TAKEN_INDEX - 1`, a directory's number never equals a file's; both have bit 63, only a
file bit 62; `taken_number(Dir, 7, 3) == (1 << 63) | (7 << 20) | 3`, today's value; `TooLarge` at `TAKEN_STEPS` and
`TAKEN_INDEX`); `journal` `numbered_gives_new_files_their_steps_numbers` (Held keeps its object, New files get
`taken_number(File, step, i)` in `files` order, and a numbered record's JSON round-trips as `TakeRecord`);
`telemetry/tests.rs` `failed_takes_are_observed_zero_included`; `agentfs-fuse` `tracked_inodes_stay_out_of_the_untracked_range`
gains a taken file's number (still tracked). Extend `takes.rs` `a_sync_under_a_directory_..._waits`: `Unruled` counts no
failure. Every existing `while v.progress().unwrap() {}` now surfaces a failed take; a test that newly fails there is a
finding to report, never to silence.

## 3. Frozen signatures (bodies are the implementer's)
`crates/agentfs-engine/src/tree_actor/tree.rs` (replaces `taken_dir_number`, `TAKEN_DIRS`):
```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)] /// What a take adds to its tree and numbers.
pub(super) enum Taken { Dir, File }
/// How many of each kind one take may add: the index field of [`taken_number`].
pub(super) const TAKEN_INDEX: u64 = 1 << 20;
/// A take adding an entry at a step past this is [`Error::TooLarge`].
pub(super) const TAKEN_STEPS: u64 = 1 << 41;
/// `(1 << 63) | (kind << 62) | (step << 20) | index`, kind 0 a directory, 1 a file: unique by construction, apart
/// from every create's object (`EventNumber::object`, bit 63 clear) and from the view's untracked inodes
/// `[1 << 62, 1 << 63)`. A directory's number is today's for every step below `TAKEN_STEPS`.
pub(super) const fn taken_number(kind: Taken, step: EventNumber, index: u64) -> Result<u64>;
```
`journal/mod.rs`: `TakeRecord` becomes `pub(super) struct TakeRecord<F = agentfs_referee::File>` with
`pub files: Vec<(MergeFileIdentity, Option<F>)>`; every other field unchanged (the journal's JSON is unchanged);
`maps`/`chunks_for` stay on `TakeRecord` (= `TakeRecord<File>`).
```rust
/// A file a decided take leaves: `Held`, one the tree's built snapshot holds, on the tree's object for it (whatever
/// the decision carried); `New`, one it lacks, whose object the take's step gives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum DecidedFile { Held(agentfs_referee::File), New { value: agentfs_referee::Value, meta: Meta } }
impl DecidedFile { pub(super) fn value(&self) -> &agentfs_referee::Value; }
impl TakeRecord<DecidedFile> {
    /// The record step `step` appends: the i-th `New` file in `files` order on `taken_number(Taken::File, step, i)`.
    /// [`Error::TooLarge`] past `TAKEN_INDEX` new files or `TAKEN_STEPS`.
    pub(super) fn numbered(self, step: EventNumber) -> Result<TakeRecord>;
}
```
`takes.rs`: `Decision::take: TakeRecord<DecidedFile>`; `TakeDiff`'s files are `Vec<(MergeFileIdentity, Option<DecidedFile>)>`;
`take_diff(mine, decided)` makes `Held(File { object: mine's object, ..decided })` for an identity `mine.files` holds
(listed only when value or meta differ) and `New` for one it lacks. `record_take` calls `take.numbered(event)` with
`event = EventNumber::new(self.next + take.chunks)` **before** it builds `Change::Take`, so the record, the trial apply, the
actor, the replay (`journal/fold.rs`) and the builder all read one number. The trial apply's error becomes
`Error::TakeDoesNotApply { entry, source }`. Failure bookkeeping (in `takes.rs`, re-exported from `tree_actor`):
```rust
/// Failed takes, shared with the gauge, which reads them without the actor's lock.
#[derive(Clone, Debug, Default)]
pub struct TakeFailures { inner: Arc<Mutex<FailedTakes>> }
/// `failing`: trees whose last take failed, none landed since; `failed`: takes failed since the volume opened.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TakeFailureCounts { pub failing: u64, pub failed: u64 }
impl TakeFailures {
    pub fn counts(&self) -> TakeFailureCounts;
    /// Writes `tree TakeFailed: tree=<t>: <error>; its entry stays queued` (stderr), counts it, marks `tree` failing.
    pub(in crate::tree_actor) fn failed(&self, tree: TreeId, error: &Error);
    pub(in crate::tree_actor) fn cleared(&self, tree: TreeId); // `tree` took, or its queue is empty
}
impl TreeActor { pub fn take_failures(&self) -> TakeFailures; }
```
`take_one` is the one place that classifies: `Err(Stopped | Unruled)` is not a failure; any other `Err` calls `failed`
then returns it; `Ok(Taken | Empty)` calls `cleared`. `TreeActor::progress(&mut self) -> Result<bool>`: `Unruled` passes
to the next tree, any other error is returned (no more swallowing). `Recording::progress` keeps its signature: a
failed tree passes to the next (already counted and written), `Stopped` returns. Both drop their `tree SaveFailed` lines.
`mod.rs`: `Metrics { failed_takes: u64, failing_takes: u64 }` from `take_failures().counts()`; `Error::TakeDoesNotApply
{ entry: String, #[source] source: Box<Error> }` ("take of {entry} does not apply to its tree: {source}", errno `EIO`).
A failpoint `agentfs_failpoints::hit("tree.take_decide")?` at the top of `takes::decide`.

`history/built.rs` (replaces `BuiltSnapshot::objects`, the only raw-map accessor):
```rust
/// A tree's head as built with that head's object numbers: the only input that gives a snapshot's files their tree's
/// objects. Only history makes one, from one point's pointers and objects, so a map never meets another commit.
#[derive(Clone, Copy, Debug)]
pub(in crate::tree_actor) struct TreeAt<'a> { head: Oid, objects: &'a Objects }
impl<'a> TreeAt<'a> { // `tree`'s branch in `pointers` with `objects` of the same point; NotFound for no branch
    pub(in crate::tree_actor::history) fn of(pointers: &Pointers, objects: &'a Objects, tree: TreeId) -> Result<Self>; }
impl BuiltSnapshot { pub(in crate::tree_actor) fn tree_at(&self, tree: TreeId) -> Result<TreeAt<'_>>; }
```
`history/format.rs`: `read_snapshot` becomes private; public are
`read_tree(repo: &TreeGit, at: TreeAt<'_>) -> Result<Snapshot>` (each file on `at`'s object; a named file the map lacks is
`Error::Format`, the check moved from `history::tree_snapshot`) and `read_commit_snapshot(repo: &TreeGit, commit: Oid) ->
Result<Snapshot>` (no tree's objects: each file carries its identity's number, which the referee carries and
`DecidedFile` never reads). `history::tree_snapshot(repo, at: TreeAt<'_>)` and `read_trees` build `TreeAt::of`.

Consumers to change, all of them: `history/take.rs` (`plan_landing`, `decide_landing` and its comment "A file new to
`tree` comes on the object its writer's tree has it on", `plan_sync`, `last_values`, `decide_sync` to
`read_commit_snapshot`; `take_bytes(.., files: &[(MergeFileIdentity, Option<DecidedFile>)], ..)`), `takes.rs` (`decide`
via `tree_at`), `history/mod.rs`, `history/built.rs`, `format.rs`, `tree.rs` (`Shape::take` calls
`taken_number(Taken::Dir, ..)`), `journal/mod.rs`, `mod.rs`, `call_path.rs`, `telemetry.rs`; `agentfs-cli/src/launcher`:
`observe_unverified` becomes `observe_volume(meter, domains) -> Result<VolumeGauges>` holding both gauges' handles, at
both call sites (`host.rs`, `mod.rs` mount); `agentfs-fuse/src/tree_view/untracked.rs` doc comment (a taken file's number).
Nothing relies on a landed file sharing its source's object: objects are per tree everywhere (`Shape`, `BuiltObjects`,
`changed`, the view's inodes, conformance's `Objects`), and the referee judges no object; the first test proves it.

## 4. Visibility

- `telemetry.rs`: `pub fn observe_takes(meter: &Meter, counts: Weak<dyn Fn() -> TakeFailureCounts + Send + Sync>)`:
  `agentfs.takes.failing` (u64 observable gauge, unit `{tree}`) and `agentfs.takes.failed` (u64 observable counter,
  unit `{take}`), both always observed, zero included. Names in `mod names`.
- `deploy/alerts/agentfs.rules.yml`: `AgentfsTakeFailing`, `expr: agentfs_takes_failing > 0`, `for: 5m`, severity
  `critical` (later forks' changes wait behind the entry and the stop's drain never ends), runbook
  `recording-failures.md#10-a-tree-views-take-keeps-failing`. `agentfs.rules.test.yml`: fires at 5m on `1x10`, not on
  `1x3 0x7`, resolves when the gauge returns to 0. Regenerate `prometheusrule.yaml` with `ci/alerts-prometheusrule.sh`
  (the chart reads the file through its link). `ci/e2e-alerts.sh` needs nothing: the gauge is observed at 0.
- Docs: `telemetry.md` (both instruments; metrics-file keys `failed_takes`, `failing_takes`), `trees.md` ("node number":
  a file or directory a take adds gets a new number from the take's step, never the source tree's, at most 2^20 of each;
  "Takes": `tree TakeFailed`, retried at each built event, counted), `library/engine.md` (`progress` returns a failed
  take; `take_failures`), `deployment.md` alerts table, `runbooks/recording-failures.md` symptoms row + §10 (preserve the
  state area, collect the log and the metrics file, upgrade; a restart re-decides the entry; no queue surgery).
  `git-model.md` §7: a file back in a tree that ended it is on a new object "numbered by the take that brings it back"
  (it was the ending event's number; still a fresh object, R11.3 holds). MODEL.md rule 11: name the two new scenarios.

## 5. The e2e wait (events, not a 10 s poll)

`ci/trees-figures.py`: `at_rest(metrics, cap)`, sharing `drain`'s loop (one helper `_after_now(metrics, cap, done)`:
`seq` floor two past the file read now, inotify `Renames`): returns once one file shows `pending_saves == 0`,
`queued == 0`, `history.built_through == history.appended`, `history.pointers_at_steps == 0`; raises at once with the
file when `failed_takes > 0` or `failed_saves > 0`; `cap` (120 s) only ends a hang. `ci/e2e-trees.sh`: pass
`"$work/metrics.json"` to the heredoc, load figures as `trees-untracked.py`'s `early_fork` does, and
`delivered(path, expected)` becomes `at_rest(metrics, 120)` then `assert path.read_bytes() == expected`.

## 6. Why conformance never made this schedule, and the cheap close

The library replay lags only where the model's steps delay takes, and the schedule needs a fork-created file atomically
replaced by another fork-created file before the root takes the first create. No scenario does it (every atomic save,
`r11_an_atomic_save_...` and `r13_an_atomic_save_...` included, replaces a root-born file the root holds); the generator
caps creates at three (`UNBORN`) and must also pick one as the atomic target with the root behind, and PRs replay only
the regression seeds (the 500-seed sweep was NOT RUN for it). Close: model scenarios
`r11_a_rename_over_of_a_new_file_lands_while_the_root_lags` and, if the model records it,
`r11_a_sync_cut_short_by_an_open_file_reads_older_commits_alone` (`crates/agentfs-model/tests/scenarios.rs`); their traces
into `crates/agentfs-conformance/tests/rules/` (`AGENTFS_MODEL_TRACE_DIR`, copy these two only), `rules.rs` `SCENARIOS`
17 to 19 and its doc, two lines in `crates/agentfs-model/baseline/digests.txt` (no rule or generator change: no sweep),
`ci/e2e-tree-replay.sh`'s mountable count if they mount. Biasing the generator: rejected (every digest, 80-minute sweep).

## 7. Goldens and digests

- Git history (commit, message, leaf lines): byte-identical for every trace; numbers never enter history.
- `crates/agentfs-engine/tests/it/forms_baseline.txt`: predicted unchanged (its two takes add no file new to the tree).
- `crates/agentfs-conformance/tests/baseline.txt`: **changes, and must**: the text holds the journal, the checkpoint and
  the built log, which hold object numbers, and every trace whose takes add a file to a tree now records the minted
  number. Proof the implementer commits in the message: run the baseline test on 79784f7 and after, diff the texts under
  `$CARGO_TARGET_TMPDIR/baseline`: only `entry`/`checkpoint`/`built` lines differ, and replacing each old number by its
  minted one (the map read from the old and new take records) turns every old text into the new one. Plus two new lines.
- Model digests: two new scenario lines only. **The owner must hear the baseline change** (§9).

## 8. Mutation probes (each must fail a named test; revert after)

| Probe | Caught by |
|---|---|
| `take_diff` keeps the decision's object for every file (no `New`) | both library tests, the two conformance traces |
| `decide_sync` reads `target` through the upstream's map again (re-add a map arg) | the sync test |
| `taken_number` ignores `kind` | `taken_numbers_never_meet` |
| `record_take` applies minted numbers but appends the record unnumbered | `taken_numbers_survive_restart_crash_and_checkpoint` |
| `take_one` stops calling `failed` / `TreeActor::progress` swallows again | `a_failed_take_is_counted_named_and_cleared` |
| alert `> 1` | the promtool test (CI `alerts.yml`; locally if promtool is present) |
| `at_rest` ignores `failed_takes` | CI only (FUSE): NOT RUN locally |

Gates: fmt; clippy and nextest for `agentfs-engine` (also `--features failpoints`), `agentfs-fuse`, `agentfs-cli`,
`agentfs-conformance`, `agentfs-model --test scenarios --test ledger`, `agentfs-repo`. CI judges FUSE, the e2e and alerts.

## 9. For the owner (plain words)

1. The conformance golden `baseline.txt` changes where a change reaches a tree without the file: the journal now records
   that tree's own new number. Git history is byte-for-byte the same. This is the golden's "hand edit", flagged.
2. A file back in a tree after it lost there gets its number from the take, not the event that ended it (git-model §7
   wording); same guarantee, a fresh number. General guidance.
3. `AgentfsTakeFailing` critical after 5 minutes: a design choice, revisable.
4. Follow-up, not done: the referee still computes `File::object`, which the engine now ignores; removing the field
   (the journal's JSON kept by an engine type) ends that double computation.
