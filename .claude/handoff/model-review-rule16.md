# Model review of rule 16 (database groups), 2026-12-01

VERIFYING.md step 4, at b1238ab: two reviewers who took no part in the design, lenses coherence and fidelity. Both verdicts FAIL. Working state for the model fix pass; not a product doc.

## Coherence lens

## Coherence review of rule 16 (database groups) in the model, at b1238ab

**Verdict: FAIL.** Rule 16 does not contradict R1.1, R12, the landing rules R6–R11 or rule 3e as written. The problem is coverage: three of its approved clauses have no invariant behind them. I planted a bug in each, and the scenarios plus the groups random runs stayed green, at the regression seeds and in one case across the full 64-seed sweep. The engine as built (DB2) also departs from the model in four places, and the model has no counterpart for db2-recut §1.1.

How I ran it: model-verification and model-runs skills loaded. Docker is not available, so I ran `cargo nextest` directly instead of through `ci/model-docker.sh`. I used `CARGO_TARGET_DIR=/home/user/agentfs/target`, `/usr/local/bin/git` 2.47.3, and `TMPDIR` in the scratchpad. The baseline on the clean tree passed: 16 `r16` scenarios, `random_interleavings_groups` at seeds 2, 3 and 13, and the groups unit test (17 of 17).

### P0: an approved rule or invariant that nothing checks

**1. R16.2's "the upstream wins" is not checked.**
- Plant: `groups.rs:335` changed to `if o != b && o != t && g != "r.db"`, so a fork's point of `r.db` always lands over the upstream's version it never saw.
- Result: all `r16` scenarios pass, the regression tier passes, and the **full sweep passes too: 64 seeds, 697 s, "1 passed"**.
- Why: `group_lost` (`check.rs`, added in 176ab0e) only checks losses that were recorded. No check asks whether a landing should have lost. The scenarios use only `q.db`.
- With the loss removed for every group, the only failure is the tally floor `group_collisions > 0` (`interleavings.rs:2287`), not any named check.

**2. R16.2's sync clause ("a sync keeps the fork's undecided version") is not checked.**
- Plant: `groups.rs:355` changed to `if false && !decided(g)`. All `r16` scenarios and the regression seeds pass. The rule 16 row names no scenario for this clause.
- The consequence, shown by an added scenario (`zz_probe_a_sync_and_the_forks_undecided_point`):
  - Unplanted: the fork keeps `P1` and there is no collision.
  - Planted: the sync reverts the fork's database to `v0`. The fork's next point then loses to its own earlier `P1` ("group collisions 1"), and every check accepts it.
- Why that false loss passes: `group_lost` only requires the upstream's version to differ from the change's first parent. Rule 13's `entry_lost` requires that "its writer saw neither", and `group_lost` has no such check.

**3. Principle 1 for members (no member change left unrecorded) has no invariant.**
- G3 covers only an fsync, the `-journal`'s unlink and its cut to nothing. `points::converged` (`check/points.rs:410-428`) compares versions only.
- Plant `forget_last_close`: the last close clears the change without making a point. In the added scenario `zz_probe_take_over_an_unrecorded_change`, m1's closed bytes `MM` on the root are overwritten by the fork's `FF`. Result: "group collisions 0; root q.db [70,70]", and every check passes, convergence included.
- Plant `no_fork_recovery`: recovery points dropped in forks only.
  - The regression tier passes.
  - The sweep fails 11 of 64 seeds, all on the model's own self-assert at `groups.rs:742` (reported as "harness panic: a take writes q.db … unrecorded"), never on a named check.
- Plant `forget_fork_recovery`: recovery in forks clears the change instead of making a point.
  - The regression tier passes.
  - The sweep fails 1 of 64 seeds (seed 10), caught only incidentally by G1.

### P1: gaps that can hide a bug, and contradictions

**4. The owner's "A makes sense" is recorded more broadly than the model encodes it.**
- `OWNER-GUIDANCE.md:110` and ledger R16.1 record the question as "makes no point while its `-journal` is in use".
- The model scopes it to the fsync trigger. The other triggers still fire while the journal is hot, and the random runs even require such points: the floor `hot_journal_points > 0` (`interleavings.rs:2292`).
- Added scenario `zz_probe_points_while_the_journal_is_in_use`: "points while the -journal was in use: 1; in the transaction: 2". The byte trigger fires inside a large rollback transaction, for example a VACUUM in delete mode.
- forms-pages §0.8 a's option A also named "zeroed header" as a commit. The model and ledger dropped it.
- The errata deferred `journal_mode=persist` to "DB2 before its `AtPoints`", but `AtPoints` is already built. `crates/agentfs-forms/src/when/at_points.rs:7-11` treats a persist-mode journal as always hot, so that decision was taken by default with no model run.
- Needs one of: the ledger text narrowed to the question actually asked in forms-pages §0.8 a, or the owner's confirmation.

**5. The owner's A is guarded only by scenarios.** Plant `fsync_b`: the hot-journal guard removed in `world/points.rs:230-232` (that is, behaviour B). `random_interleavings_groups` passes; only 3 scenarios fail (point counts 4 against 1). G3 only checks that owed points exist; nothing checks that no point is made at an fsync while the journal is hot.

**6. A rename across two groups lands in part.**
- `world/points.rs:312-331` makes one point commit per group, and `groups::land` judges each commit on its own.
- Added scenario `zz_probe_a_rename_across_groups_lands_in_part`: the `q.db` half landed and the `r.db` half lost. Output: "root q.db-wal None r.db-wal None; fork … None None". The `-wal`'s bytes are gone from every live tree and kept only under the collision ref.
- This is one call applied in part. It goes against rule 3e and the owner's "Whole seems best" (2026-10-16), and rule 16's text does not cover it.

**7. EXDEV across forms is a convention, and db2-recut §1.1 (adoption) has no counterpart in the model.**
- `World::rename` (`world.rs:1758`) and the `TreeCalls` replay `rename` (`world.rs:3230`) never consult `groups::form`.
- Added scenario `zz_probe_tracked_rename_onto_a_member_name`: a tracked `q.db` and a member `q.db` coexist, and "every check passed".
- In the model, membership is a fixed list of names (`groups.rs:33`, `99-105`). So it cannot express §1.1's decisions:
  - a group is adopted whole by one durable record;
  - a group whose name is already taken is unadoptable, and its new files are left unrecorded (`tree Unadopted`);
  - a point with no member leaves the group unadopted.
- These change what gets recorded. database-groups.md says such changes go model first ("This changes save semantics, so it follows VERIFYING.md: model first"). §1.2 (member calls on a group's worker) is scheduling and needs nothing from the model.

**8. The built engine departs from the model's rules.**
- a. **The byte trigger's moment.** The engine makes its point before the write ("a point of them first", `at_points.rs:141-142`). The model makes it after (`world/points.rs:194-197`), and MODEL.md's table says "after".
- b. **Another writer at an unlink or rename.** The engine makes no point first: `due.rs:949-1019` and `at_points.rs` `unlinked`/`renamed` set the writer and then point. The model makes one first with `before_change` (`world/points.rs:272-275`, `322-326`). So an engine point can name one writer while holding another's change, which G4 forbids.
- c. **Recovery.** The engine always points every group whole (`at_points.rs:225-228`). The model points only groups "with a change since its last point" (`world/points.rs:395-405`, git-model §12). The engine cannot follow the model here: member writes are not journaled, so after a kill it cannot know what changed.
- d. **What makes a journal hot.**
  - The engine judges it from calls: a length that a take or recovery never sets, and that a rename of or onto `-journal` resets to 0 (`at_points.rs:54-55`, `207-211`).
  - The model judges it from bytes (`groups.rs:603-606`).
  - So after a sync brings in a hot journal, or after a rename onto `-journal`, the engine makes fsync points the model forbids.

**9. Groups inside a transaction: stated, but neither covered nor tested.**
- Rule 16 says "A member joins no transaction", and git-model §7 says a transaction's commit "carries its begin's group". Yet git-model §16 lists "groups in a transaction" as not modelled.
- The generator never mixes them, and no scenario does.
- Added scenario `zz_probe_a_point_during_a_transaction`: the commit carries both the save and the point, and a rollback leaves the member's point in place, consistent with the rule. But nothing pins either outcome.

### P2: clarity

- The no-change shortcut ("a trigger with nothing changed makes none") is not listed among the rule's choices in MODEL.md's rule 16 row, although R16.1 says "none dropped or folded".
- database-groups.md says "a write by another writer than the last point's". The model and engine use the writer of the change since the last point.
- `interleavings.rs:2018`: the doc comment says the names include "two tracked files' names"; the array has none.
- `point_names_two_writers` is caught by a scenario assert, not by G4 (`matrix.tsv`). No regression seed is kept for any rule 16 bug, so the invariants' own catching power is never measured.
- MODEL.md's Costs omit §1.2's directory wait (it is documented in trees.md).
- Truncate-mode transactions appear in one scenario only, never in the generator.

### Unproven, not reported as findings

- A rule 14 directory rename that moves members: the model has no groups inside directories, and in the views (`crates/agentfs-fuse/src/tree_view.rs:1460`) I did not trace whether member renames are reported or points made.

### What I ran

- Baseline: `cargo nextest run --locked -p agentfs-model -E 'test(/r16/) | test(random_interleavings_groups) | test(/groups/)'`, 17 passed.
- Plants at the regression tier (each the `r16` scenarios plus the groups random runs, then reverted):

| Plant | Result |
|---|---|
| `fsync_b` | scenarios only |
| `no_last_close` | scenarios, plus the self-assert in the random runs |
| `forget_last_close` | G4, seed 2 |
| `no_fork_point` | G1, seed 13, plus a scenario |
| `no_recovery` | two scenarios plus the floor |
| `no_fork_recovery` | missed |
| `forget_fork_recovery` | missed |
| `never_lose` | a scenario plus the floor |
| `r_never_loses` | missed |
| `sync_overwrites` (`r.db` only) | missed |
| `sync_overwrites_all` | missed |
| `no_group_lock` | caught by `step_checked` plus scenarios |

- Full sweeps (`AGENTFS_MODEL_SWEEP=1`, groups only): `no_fork_recovery` failed 11/64 on the self-assert; `forget_fork_recovery` failed 1/64 on G1; `r_never_loses` passed 64/64.
- Six added scenarios (`zz_probe_*`), appended to `tests/scenarios.rs` and removed afterwards; two of them also run under plants.

### NOT RUN

- Anything through `ci/model-docker.sh` (no docker).
- `ci/model-digest.sh check` and `check --all`; the `planted/run.py` corpus.
- The full `cargo test -p agentfs-model`; I ran only the `r16` scenarios and the groups random runs.
- Sweeps for the `sync_overwrites` and `fsync_b` plants; a sweep of the unplanted model.
- Conformance, fmt and clippy (I made no lasting edits).

### Worktree and scratch files

The worktree is left clean: `git status --porcelain` is empty at b1238ab.

Another reviewer was using the same scratch folder, `/tmp/claude-0/-home-user/96c198c0-df3d-58be-9194-5ef3b2794389/scratchpad/probe`. It overwrote my script while a run was going, so one plant stayed in my worktree for a while. I reversed it by hand and checked the tree was clean before any later result.

My probe files and logs are in `/tmp/claude-0/-home-user/96c198c0-df3d-58be-9194-5ef3b2794389/scratchpad/coh-r1/`. A few early copies (`plant.py`, `fsync_b.*`, `no_last_close.*`, `forget_last_close.*`) are still in the shared `/tmp/claude-0/-home-user/96c198c0-df3d-58be-9194-5ef3b2794389/scratchpad/probe/` folder, where the other reviewer's files also live.

### What must change to pass

- Invariants, read from git and the checks' own member oracle:
  - when no member is open, and after each recovery, each tree's head holds its members as they are on disk;
  - a group's landing loses exactly when the upstream holds a version the change's writer never saw, checked by lineage the way rule 13's `entry_lost` is;
  - a sync never replaces a fork's undecided version.
- Scenarios for R16.2's sync clause and for `r.db`.
- Either the ledger's R16.1 text narrowed to the question as asked, or the owner's confirmation of "other triggers while hot".
- A rule for renames across groups, and for adoption, in the model; EXDEV checked in the tracked rename path.
- Either the engine's four departures (8a–8d) fixed, or the model's rules changed to match them, with an errata entry.

## Fidelity lens

## Fidelity review of rule 16 (database groups) at b1238ab

**Mode and lens:** this is the model reviewer's step from VERIFYING.md step 4, with the FIDELITY lens. The question was whether the checks catch what they claim to catch.

**Bar:** `crates/agentfs-model/VERIFYING.md`, MODEL.md rule 16 and invariants G1 to G4, ledger R16 to R16.4, and `docs/target-architecture/future/database-groups.md`.

**Where I worked:** only in `/tmp/claude-0/-home-user/96c198c0-df3d-58be-9194-5ef3b2794389/scratchpad/modelreview2`. `git status --porcelain` is empty at the end and the worktree is still there.

**How I planted bugs:** each bug was one or two exact find-and-replace edits, built in the shared target, with the test binaries copied out, then reversed exactly. The final clean build is byte-identical (`cmp`) to my first clean build, which confirms every edit was restored. Docker is not available, so I ran the test binaries directly on local disk with TMPDIR in my scratchpad.

**Summary:** three approved rules can be broken with nothing failing (P0 1 to 3). Five of the eight point triggers have no invariant: only scenarios, or a model assertion that `run.py` does not count, catch a bug in them. The floors can be met without the rule being exercised.

### P0: a rule or invariant left unchecked

**1. R16.2 "the upstream winning" has no landing check for groups.**
- Bug p6: `groups.rs:335` `if o != b && o != t {` became `... && b.is_some()`. The fork now wins a group its first parent did not hold.
- It survives the r16 scenarios, the regression seeds and the 64-seed sweep.
- In the sweep, group collisions fell from 260 to 220, so the bug really ran, and nothing fired.
- `check.rs:283` `group_lost` only judges losses that were recorded. Nothing checks for a loss that should have happened.
- Bug p6b (`&& false`, the fork always wins) is caught only by the floor `group_collisions > 0` (`interleavings.rs:2293`) and one scenario.

**2. R16.2 "a sync keeps the fork's undecided version" is unchecked.**
- Bug p7: `groups.rs:355` `if !decided(g) {` became `if false && !decided(g) {`.
- It survives the scenarios, the regression seeds and the sweep. In the sweep, collisions went from 260 to 252 and waits from 99 to 142, and nothing fired.
- Groups have no equivalent of `no_flicker` or `no_silent_loss`.

**3. R16.1 "none dropped" is checked for only 3 of the 8 triggers.**
- G3 (`check/points.rs:360-391`) covers fsync and the journal's unlink or cut to nothing.
- **Recovery point in a fork (bug p3):** `world/points.rs:400`, recovery limited to the root.
  - No failure in the scenarios or the regression seeds.
  - In the sweep, 11 of 64 seeds fail, and every one of them by the model's own assertion at `groups.rs:742` ("a take writes q.db in T2, whose change since its last point is unrecorded"). `run.py` counts that as SURVIVED.
- **Recovery skipped everywhere (bug p3b):** caught only by the aggregate floor and two scenarios.
- **Last close (bug p9) and rename (bug p12):** caught only by scenarios; the random runs fail only with a harness panic at `groups.rs:742`.
- **`POINT_AFTER` (bug p11):** the random runs pass; one scenario catches it.
- **Fork step (bug p4):** caught by G1 only through a later symptom, at seed 13.
- When a fork is dropped, its unrecorded group changes are silently forgotten (`groups.rs:787`).
- `converged` (`check/points.rs:410-428`) compares versions only, never that each tree's live members equal its head's point.

### P1: gaps that can hide a bug

**4. "One point per rollback transaction" is not an invariant.**
- Bug p1 removes `&& !self.groups.journal_hot(t, g)` at `world/points.rs:231`, so a point is made while the `-journal` is in use.
- The groups random runs pass. Only three r16 scenarios catch it (left 4, right 1).
- The corpus bug `point_after_the_fsync_returns` (`corpus.toml:553`) is caught by G3 for its other half, the missing points outside a hot journal (`matrix.tsv`). So the corpus never shows that an extra point while the journal is in use can be detected.

**5. The model's "in use" test diverges from SQLite and from the owner's words.**
- I ran SQLite 3.53.1 directly. With `locking_mode=EXCLUSIVE` and `journal_mode=DELETE`, the `-journal` stays after every commit: 8720 bytes, header zeroed. It is deleted only at close. `PERSIST` behaves the same way.
- Under `groups.rs:603-606` (a journal is "hot" when it is there and not empty), such a database makes no fsync point and no journal point while it is open. A program that holds its database open for life (database-groups.md's own landing-stall example) is then recorded only by `POINT_AFTER` (64 MiB) or the other triggers.
- The Costs section (MODEL.md:608-611) and database-groups.md:142-144 name only `persist`. Exclusive locking mode is not mentioned anywhere.
- The owner's question as recorded (MODEL.md:83) was "a group makes no point while its -journal is in use". Ledger R16.1 (lines 498-503) narrows that to "an fsync".
- MODEL.md:148 lets the other triggers fire while the journal is hot, and the floor `hot_journal_points > 0` (`interleavings.rs:2292`) requires such points.
- No owner quote backs this narrowing, so it is a question for the owner.

**6. R16.3: the `group_waits` floor does not show the group lock deciding anything, and a model assertion masks `group_locks`.**
- Bug p8c: `world.rs:851`, open members hold no group key, together with the assertion at `world/points.rs:145` turned off.
- Regression seeds: only seed 2 fails, as a harness panic. Seeds 3 and 13 pass. For seed 13, `group_waits` went from 6 to 0 while points and collisions stayed identical: those waits were also held by other keys.
- Sweep: 18 of 64 seeds fail. 7 are `group_locks` and 11 are harness panics at `groups.rs:742`, which fires before the named check.
- The scenarios do catch it with `group_locks`.
- Bug p8 (`group_keys` returns nothing) is properly caught by `step_checked` at three regression seeds.

**7. The floors do not cover the SQLite schedules.**
- Bug p14 disables the rollback and WAL transaction arms (`interleavings.rs:2111`, `2134`). Every floor is still met and the regression seeds pass.
- No floor counts journal-unlink or cut points, WAL fsync points, `POINT_AFTER`, last-close or rename points.
- `hot_journal_points` is met by random bytes written into a journal, not by a crash in the middle of a transaction.

**8. A crash keeps state the engine would lose.**
- `crash_groups` (`world/points.rs:382-389`) only ends the opens.
- Each group's `dirty` flag and its writer (`groups.rs:378-382`) survive the crash.
- `recover` (`world/points.rs:395-405`) makes points only for groups marked dirty, and names the remembered writer. G4 checks recovery points against that remembered writer.
- MODEL.md:606-607 says nothing journals member writes. After a real kill, the engine knows neither whether a group changed nor who changed it.
- The model also cannot reach a kill between a call's effect and its point, between copy and append, or a failed copy (EIO, storage-forms.md:311). Its points are atomic inside a call.

### P2: clarity

9. **Dead path:** the rule-3e coupling at `world.rs:1252-1256` cannot be reached. Bug p13 (the group lands although its change lost) survives everything, because every point is a commit of one group.
10. **Misleading corpus name:** `point_after_the_fsync_returns` plants an inverted hot test, not a wrong moment. No planted bug covers a point taken before instead of after.
11. **Wrong trace label:** group calls are traced as `out_of_scope("policy")` (`world/points.rs:91`, `calls.rs:434`). Groups are not a merge policy.
12. **Dead code:** `groups::Moment` (`groups.rs:107-114`) is unused, though the module doc refers to it.
13. **Restart order differs:** the random harness recovers after the tracked replay (`interleavings.rs:2156-2162`). `World::crash` recovers before it (`world.rs:2436-2447`), and MODEL.md:132 says "before any call".
14. **Shared target hazard:** dep-info in `/home/user/agentfs/target` uses relative paths, so builds from every worktree share one set of binaries. Before my first build, the binary there had been built at 19:08 from another tree. A mutant built by one reviewer can be run by another. I rebuilt clean b1238ab sources last.

### Unproven suspicion (not tested)

- `-mj*` super-journals are left out (MODEL.md:842-843), although database-groups.md:57 lists them as members.
- As I recall SQLite's pager, a journal that names a missing super-journal is treated as not hot.
- If so, an `r.db` point taken in the middle of a multi-database transaction (at a fork step, a recovery or `POINT_AFTER`) would restore a torn `r.db`. That is worse than the "two points" cost stated at MODEL.md:611-612.

### What held up

- **G2:** bug p5 (a landing drops a member's removal) was caught at seed 13.
- **G3:** bug p2 (no point at the journal's cut to nothing) was caught at seed 3 and by a scenario.
- **G4 and G3:** bug p10 (creating a member is not counted as a change, so the group is adopted after its first file) was caught at seeds 3 and 13 and by a scenario.
- **G1:** the before/after moment logic held up when I traced it by hand.
- **step_checked:** bug p8 was caught at three regression seeds.

### What I ran

- Clean build, then the 15 r16 scenarios: pass in 3.2 s.
- `random_interleavings_groups` on the regression seeds: 3 seeds, pass in 45 s, 62 points.
- 64-seed sweep: pass in 810 s, 1178 points.
- 17 planted bugs (p1-p14, p3b, p6b, p8b, p8c), each against the r16 scenarios and the regression seeds.
- Sweeps for p3, p6, p7 and p8c.
- The SQLite journal-mode experiment.

### NOT RUN

- `ci/model-docker.sh`: docker is not available.
- `planted/run.py`: it creates a target directory per bug, which the brief forbids. So `matrix.tsv` was not reproduced.
- Scenarios other than r16, and the other random generators, against the planted bugs.
- Sweeps for p1, p9, p11, p12, p13, p14.
- `ci/model-digest.sh`, `ci/regression-seeds.py`, `agentfs-conformance`, fmt and clippy, the 500-seed sweep.
- A multi-database (`-mj`) experiment.

### Verdict

**FAIL.** What must change:
- R16.2 needs a group check that a loss which should have happened did happen.
- R16.2 needs a group check that a sync keeps the fork's undecided version, the equivalent of `no_flicker`.
- R16.1 needs coverage for every trigger, plus an end-of-run check that each tree's live members equal its head's point.
- "One point per transaction" needs an invariant.
- The in-use predicate and the triggers that still fire while the journal is hot go to the owner as a question.
- The floors need to count the schedules they claim to exercise.
- The `groups.rs:742` assertion should become a named check, or stop masking `group_locks`.


