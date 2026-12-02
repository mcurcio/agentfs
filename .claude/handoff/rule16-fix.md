# Rule 16 fix pass: every finding of the model review, decided (architect, 2026-12-01)

Answers `.claude/handoff/model-review-rule16.md` (coherence C, fidelity F; both FAIL at b1238ab), at f718ea6 (line numbers are f718ea6's). Working
state for the fix pass, not a product doc. Inputs: database-groups.md, storage-forms.md, db2-recut.md, the errata of
2026-12-01, OWNER-GUIDANCE.md. Since b1238ab, 2d90b56 and 27eb02a replay group calls on the library and on one-writer
mounts (conformance), so a model change is now also judged against the engine there.

**The bar.** The owner, 2026-12-01: "if the solution is obvious and clean, then yes, go for it". Read literally: a
decision is built here only if it follows from an approved rule (ledger `owner`/`approved`), an AGENTS.md principle or
SQLite's documented behaviour, with no new trade-off the owner has not seen. VERIFYING.md "Fix passes" binds too:
delete, or correct toward an approved rule. Each row says which rule it corrects toward. One item fails the bar (§9,
multi-database transactions): it is asked, not built. So **clean = false**.

**Precedence used.** Owner's words (R16 to R16.4 "yes, im good with this proposal", 2026-11-30; "A makes sense",
2026-12-01; "Whole seems best, right? A partial application has unknown side effects", 2026-10-16) outrank A1', which
is the agent's decided choice (2026-12-01: "i dont have enough context to answer this"), revisable.

## 1. "In use" (A1'), made exact: the one decision everything else leans on

A1' as recorded: in use = a transaction in flight, judged from the `-journal`'s header as SQLite judges it; no point
of any kind meanwhile; a zeroed or absent header = not in use. Read literally it fails its own goal, one point per
transaction: at `synchronous=FULL` SQLite writes a new journal's header with its magic **zeroed** and writes the magic
only after the first journal fsync (pager.c `writeJournalHdr`: `memset(zHeader, 0, sizeof(aJournalMagic)+4)` unless
`noSync` or `SAFE_APPEND`; atomiccommit.html §3.7, §6.2). A header test alone would point at that first fsync: two
points per transaction in Hermes' own mode (`delete` at `FULL`). The exact reading, from SQLite's own rules:

| SQLite's documented rule | What agentfs judges (design rule D) |
|---|---|
| Hot journal (atomiccommit §4.2): exists, not empty, header not zeroed, **no RESERVED lock**, super-journal clause | A lock needs an open file: with **no member of the group open in that tree, the journal is not in use**. agentfs sees opens, not locks |
| A transaction starts by writing the journal header at offset 0 (zeroed magic at `FULL`, real magic at `OFF`) | The journal **enters use** at a write to it while not in use (its creation's first write included) |
| "the commit occurs as soon as the header is sufficiently changed to make it invalid. Typically ... the first byte of the header is zeroed" (§3.11); `delete`, `truncate`, `persist` (§7.6); EXCLUSIVE locking keeps the journal and zeroes its header (pager.c `pager_end_transaction`; measured by F5: 8720 bytes left, header zeroed) | It **leaves use** at its unlink, its cut to nothing, or a write that makes its first byte zero **while in use**: that is the commit, **one point, after the call** |
| A new connection plays back a hot journal at open, then deletes, cuts or zeroes it | At a group's first open with none open (a restart, after a take or a fork's start), **in use iff the journal is non-empty and its first byte is non-zero** (`hasHotJournal`'s byte test); calls follow from there |

While in use **no point of any kind** (fsync, bytes, a fork's step, a rename within one group), with two exceptions,
each an approved rule's and each a call SQLite's locks never make inside a transaction: **another writer's change
points first** (R16.1, "one commit naming one writer"), and **a rename across two groups points both** (rule 3e, "Whole
seems best"). A fork made while in use starts from the group's last point: in rollback mode every earlier commit made
a point, so that point is exactly what SQLite recovers to at the step (R16.4 met; the fork's program sees the same
database either way). The last close and the recovery point are never in use (no open). Result: one point per
transaction in `delete`, `truncate`, `persist` and EXCLUSIVE locking, at every `synchronous` level, and a hot rollback
at open is one point. Why clean: every row is SQLite's documented behaviour, the owner's "A makes sense" and A1''s
stated purpose ("so PERSIST and EXCLUSIVE locking mode work"); no new trade-off. It replaces the model's "there, not
empty" (`groups.rs:603`) and the engine's call lengths (`at_points.rs:54`, 8d).

## 2. Invariants added or changed (`src/check.rs`, `src/check/points.rs`; MODEL.md "What must always hold")

All read from git and the checks' own member oracle (its own byte code, opens, writers and journal use), never from
`World`'s bookkeeping (VERIFYING.md "Adding ... an invariant").

| Id | Rule text (MODEL.md) | Source rule | Must turn red |
|---|---|---|---|
| **G5** `group_upstream_wins` | At each take into an upstream, each group a change pointed lands iff the upstream's version before the take is the change's own or one a commit of the change's lineage held (its writer saw it); else the result keeps the upstream's and a `group` collision names both. Replaces one-way `group_lost` (`check.rs:283`), judged as rule 13's `entry_lost` | R16.2 | C1/F1 `r_never_loses` (`groups.rs:335` `&& g != "r.db"`), p6 (`&& b.is_some()`), p6b `never_lose`, C2's false loss after `sync_overwrites` |
| **G6** `group_sync_keeps_undecided` | At each sync into a fork, a group whose fork version is the fork's own point still undecided (no landing in the upstream's lineage, no collision ref naming it, read from git) keeps it | R16.2 | C2/F2 `sync_overwrites` (`groups.rs:355` `if false &&`), `sync_overwrites_all` |
| **G7** `group_recorded` | After every step, in each tree, each group none of whose members is open there, and every group after each recovery: the oracle's live members (names, bytes) equal the head's point of it | principle 1; R16; R16.1 "none dropped" | C3 `forget_last_close`, `no_fork_recovery`, `forget_fork_recovery`; F3 p3, p3b, p9, p12; a point with no member keeping the old records |
| **G8** `group_one_point_per_transaction` | While a group's journal is in use (D, by the oracle's own reading), no point of it except before another writer's change or at a rename across groups; at its leaving call exactly one point after it (none if nothing changed) | R16.1, "A makes sense", A1' | C5/F4 `fsync_b` / p1 (`world/points.rs:303` guard removed); `bytes_point_in_use`; `fork_point_in_use`; `no_header_zero_point`; `point_at_first_fsync` (header test only) |
| **G3** widened: `g3_every_trigger_covered` | Each trigger row the oracle finds due (its own byte count, writers, opens, use) is covered by a point at its moment: leaving use, fsync not in use, last close, recovery, another writer (before), a fork's step not in use, `POINT_AFTER` (before, §4 8a), rename (after; one commit for two groups) | R16.1 | F3 p2, p4, p9, p11, p12; `rename_point_per_group` |
| **G4** changed | A point names one writer, every change of its group since its last point his; a **recovery point names the volume**, which made it (member writes are not journaled, so no one can know who wrote them before a kill) | R16, R16.1 | Cp4 `point_names_two_writers` (now by G4, not a scenario assert); `unlink_no_point_first` (8b in the model) |
| **G2** widened | Also: no commit holds a tracked file (`files/`) at a group's name, nor a group's record at a tracked name | 0.3 choice (EXDEV across forms), now a check | C7 `tracked_rename_no_exdev` (`world.rs:1758` and replay `world.rs:3259` without `groups::form`) |
| `change_whole` on groups | A change holding points of two groups (a rename across them) lands or loses whole with every group and line it holds | rule 3e, R3e | C6 `land_per_group` (the coupling at `world.rs:1218` skipped); F9 p13 (now reachable) |
| `group_locks` unmasked | The self-asserts at `groups.rs:744` (`follow`; the review's 742) and `world/points.rs:215` (`follow_groups`) are **deleted**: G7 and `group_locks` name what they caught, so `run.py` counts it | R16.3 | F6 p8c by `group_locks` at a regression seed; F3 p3 by G7, never a harness panic |

## 3. The model (`crates/agentfs-model`): changes, each toward a named rule

| # | Change | Toward | Lands |
|---|---|---|---|
| M1 | D (§1): per group and tree, `in_use` judged at a first open from the header, then by calls; replaces `journal_hot`; no point while in use but the two exceptions; a fork's step in use makes none | R16.1, A1', SQLite | `groups.rs`, `world/points.rs`, MODEL.md rule 16 row and trigger table |
| M2 | Header-zero commit row ("a write that zeroes the journal's first byte while in use", after); generator arms `persist`, EXCLUSIVE+`delete` (header zeroed, journal kept), `truncate` (Cp6), `FULL` zero-magic-first, a hot rollback at open | D | `world/points.rs`, `tests/interleavings.rs` |
| M3 | `-mj*` is a recorded member (`Role::SuperJournal`, as `agentfs-contracts` `forms.rs:104` and database-groups.md's group kind); its unlink is a change, not a commit row | approved page (Q1 "as listed") | `groups.rs`; MODEL.md "Left out" loses `-mj*` |
| M4 | Crash keeps only bytes: `crash_groups` drops `dirty`, `writer`, `written` (F8). Recovery points **every** group the tree holds a member of, whole, committed only if its members differ from the head's point (R8.2's save of nothing), named by the volume | R16 (writes not journaled), 8c | `world/points.rs:461-490`, `groups.rs:378` |
| M5 | Byte trigger before the write, as the engine (`writing`): dirty and `written + len > POINT_AFTER` points the earlier bytes first | 0.3 "Event moments" (`writing` is before) | `world/points.rs:250-270`; MODEL.md table "before" |
| M6 | A rename across two groups is **one** point commit holding both, after it; the change lands or loses whole (§6) | rule 3e, R16.2 "whole" | `world/points.rs:366-430`, `world.rs:1208-1218` |
| M7 | EXDEV in the tracked path: `World::rename` and the `TreeCalls` replay `rename` consult `groups::form` | 0.3 choice made a check (G2) | `world.rs:1758`, `world.rs:3259` |
| M8 | Adoption whole (db2-recut §1.1), as far as the model's calls reach: a group exists from its first file; a point that finds no member removes its records (unadopted); recovery covers it (M4). The "name taken" arm needs a Rules change mid-life, which the model never makes: MODEL.md "Left out" names it and trees.md's built behaviour | R16, principle 1 | `groups.rs`, MODEL.md |
| M9 | Delete `groups::Moment` (F12; fix the module doc) and the two self-asserts (§2); one restart path: the groups harness calls `World::crash`'s order (recovery before any call, MODEL.md:132) instead of its own (F13, `interleavings.rs:2156-2162`) | delete; DRY | `groups.rs`, `tests/interleavings.rs` |
| M10 | Doc comment `interleavings.rs:2018-2020` says what `MEMBER_NAMES` holds (Cp3); the corpus bug `point_after_the_fsync_returns` renamed `inverted_hot_test`, and a new `point_before_not_after` (F10) | clarity | `tests/interleavings.rs`, `planted/corpus.toml` |

Scenarios (`tests/scenarios.rs`, each asserting what each tree shows): `r16_2_a_sync_keeps_the_forks_undecided_point`,
`r16_2_r_db_the_upstream_wins_whole`, `r16_2_a_loss_needs_a_version_the_writer_never_saw`,
`r16_1_no_point_of_any_kind_while_the_journal_is_in_use` (fsync, bytes, a fork's step: VACUUM-sized),
`r16_1_a_full_transaction_is_in_use_from_its_zeroed_header`, `r16_1_a_persist_transaction_makes_one_point_at_its_header_zeroed`,
`r16_1_exclusive_locking_makes_one_point_per_transaction`, `r16_1_a_hot_rollback_at_open_makes_one_point`,
`r16_1_another_writer_inside_a_transaction_points_first`, `r16_a_rename_across_groups_lands_whole`,
`r16_a_rename_across_groups_loses_whole`, `r16_a_tracked_rename_onto_a_member_name_fails_with_exdev`,
`r16_a_recovery_point_holds_every_group_whole_named_by_the_volume`, `r16_a_first_file_then_a_kill_is_recorded_at_recovery`,
`r16_a_point_with_no_member_leaves_the_group_unadopted`, `r16_a_super_journal_is_recorded`, and C9's two:
`r16_a_point_inside_a_transaction_commits_on_the_forks_branch_at_once`, `r16_a_transactions_rollback_keeps_a_members_point`.

## 4. The engine's four departures (C8 a-d), resolved

| | Departure | Resolved | Reason | Lands; must turn red |
|---|---|---|---|---|
| 8a | Byte trigger: engine before the write, model after | **Model follows the engine** (M5) | storage-forms 0.3: `writing` is before the call's bytes; the forms contract has no after-write hook for it | model; plant `bytes_point_after` red on G3 |
| 8b | Unlink/rename by another writer: engine makes no point first | **Engine fixed**: `unlinked` and `renamed` point first when dirty by another writer, as `writing` | R16.1 one writer (G4 forbids the engine's) | `agentfs-forms` `at_points.rs` (+ unit test), `agentfs-engine` `due.rs:949-1019`; test `an_unlink_by_another_writer_points_first`; plant the check removed, red |
| 8c | Recovery: engine points every group whole, model only dirty ones | **Model follows the engine** (M4), plus the engine commits a recovery point only if its pieces differ from the head's | member writes are not journaled: after a kill nothing knows what changed; R8.2 | model; engine `points.rs` `point_here`; test `a_recovery_point_of_an_unchanged_group_commits_nothing`; G7, G4 red on `recover_only_dirty` |
| 8d | Hot judged from call lengths (engine) or bytes (model) | **Both move to D** (§1) | A1' and SQLite's header rule; a journal a sync brings in or a rename onto `-journal` is judged at the group's next first open | forms: `GroupState.journal` becomes a use state; the engine reads byte 0 and the length at a first open (I/O at the edge, a fact handed to the trigger); the view says when a journal write zeroes byte 0. Unit tests per §1 row; `persist`, EXCLUSIVE, `FULL` zero-magic, a synced-in hot journal. Plants: length-only test, red on the `FULL` and `persist` tests; G8 on conformance |

The header-zero row needs a point **after** a write: the forms contract gives `writing` a before-moment only. The
mechanism (a flag on `Written`, or an after-write event) is the code architects' (§10). Also engine, M6: a rename
across groups becomes **one** `Point` step holding both groups (DB2c test 6 `a_rename_between_two_groups_makes_a_point_in_each`
becomes `..._makes_one_point_of_both`); the referee's "a change with two groups lands or loses whole" is DB3a's.

## 5. Floors that count what they claim (`tests/interleavings.rs:2286-2298`)

Counted by the harness from the oracle's record when the schedule **completed**, never from model bookkeeping.
`hot_journal_points > 0` goes (G8 forbids such points). Each must be > 0 over the regression seeds, else the cover
(`ci/regression-seeds.py`) is recomputed:

| Floor | Counts | Answers |
|---|---|---|
| `rollback_txns{delete,truncate,persist,exclusive}` | transactions whose journal left use | F7 p14 (arms disabled: red) |
| `wal_commits`, `wal_checkpoints` | WAL log fsync points; checkpoint database fsync points | F7 |
| `unlink_points`, `cut_points`, `zero_points` | points at each leaving call | F7 |
| `point_after_points`, `last_close_points`, `rename_points`, `cross_group_renames` | points of those rows | F7 |
| `fork_recovery_points` | recovery points in a fork | C3, F3 p3 |
| `crashes_in_use` | crashes while a journal was in use, whose recovery point holds it (replaces "random bytes in a journal") | F7 |
| `fork_steps_in_use` | forks made while in use, starting from the last point | D |
| `group_waits_by_key_alone` | takes held only by `group:<db>`, no other key | F6 (seed 13 shows waits held by other keys) |
| kept: `points`, `writer_points`, `recovery_points`, `fork_points`, `group_collisions`, `exdevs` (both paths) | | |

## 6. Rename across two groups, adoption, EXDEV (C6, C7)

- **Across two groups: land whole, not EXDEV.** Rule 3e and "Whole seems best" are met by one commit holding both
  groups' points, which lands or loses as one change; the model's coupling (`lost_already`, `world.rs:1218`) exists already. EXDEV
  would be a new refusal (VERIFYING.md forbids one in a fix pass) with an owner-visible cost: `rename("new.db",
  "state.db")`, the usual way to put a rebuilt database in place, would fail. Land whole is also the engine's shape
  (one worker holds both gates, db2-recut §1.2). A directory rename that moves a group (C's unproven item) is the same
  call: one point holding every group it moves; the view test `a_directory_rename_moves_its_groups_whole` is DB2c2's
  (FUSE, CI only).
- **Adoption** (M8). The "taken" arm (new names of a group whose name another form holds stay untracked, said as
  `tree Unadopted`) follows the existing rule that a file's form is fixed when it is made (trees.md, "The record
  carries the form") and keeps the group whole; it is built and documented, so it is a cost here, not reopened.
- **EXDEV** stays only where it is today: across forms, and links (M7 makes the tracked path check it).

## 7. Every finding, its decision and home

| Finding | Decision | Lands |
|---|---|---|
| C1 / F1 upstream wins unchecked | fix model: G5; `r.db` scenarios | model, MODEL.md, git-model §15 |
| C2 / F2 sync clause unchecked | fix model: G6; scenario | model, ledger R16.2 tests |
| C3 / F3 nothing unrecorded; 3 of 8 triggers | fix model: G7, G3 widened; self-asserts deleted; M4 | model, git-model §12, §15 |
| C4 / F5 "in use" narrower than recorded; `persist`, EXCLUSIVE | fix model and engine: D (§1); ledger R16.1 gains D as a labelled design choice under the owner's text (the text unchanged); errata: "persist decided by default" closed | model, ledger, git-model §3, forms, database-groups.md, trees.md, docs/library/forms.md |
| C5 / F4 A guarded by scenarios only | fix model: G8 | model |
| C6 rename across groups in part | fix model and engine: one commit, whole (§6) | model, engine (DB2c), referee (DB3a) |
| C7 EXDEV convention; no adoption | fix model: M7 + G2; M8; adoption's taken arm a cost | model, MODEL.md "Left out" |
| C8 a-d engine departures | §4 | model, forms, engine |
| C9 groups in a transaction | fix model: two scenarios pin it; git-model §16 drops "groups in a transaction" from not-modelled; §7's "carries its begin's group" reworded "changes no group" | model, git-model |
| F6 group lock masked | delete the asserts; floor `group_waits_by_key_alone` | model |
| F7 floors | §5 | model |
| F8 crash keeps what the engine cannot know | fix model: M4. A kill inside a point (between copy and append, a failed copy, EIO) is a cost: the model's point is one step inside its call; the engine's failpoint tests (`tree.point_copy`, DB2c tests 15-17) and the power-loss leg cover it | model, MODEL.md "Left out" |
| Cp1 no-change shortcut not a listed choice | MODEL.md rule 16 row's choices gain it; ledger R16.1 note | MODEL.md, ledger |
| Cp2 "another writer than the last point's" | fix the page: "than the writer of the group's change since its last point" (model and engine agree) | database-groups.md, trees.md table |
| Cp3, F10, F12 | M10, M9 | model, corpus |
| Cp4 no rule-16 regression seed | keep a seed per rule-16 bug in `regression-seeds.txt` (`--must`), and the corpus's group bugs counted per invariant in `matrix.tsv` | model |
| Cp5 directory wait missing from Costs | one line in MODEL.md Costs naming trees.md "The directory wait" (the library's, not a rule) | MODEL.md |
| Cp6 truncate mode only in a scenario | M2 | model |
| F9 dead rule-3e coupling | live after M6; p13 caught by `change_whole` | model |
| F11 trace label `policy` | already gone at f718ea6 (2d90b56 traces `RecordedCall::Group`); nothing to do | none |
| F13 restart order | M9 | model |
| F14 shared target hazard | each planted copy builds in its own target (`run.py` does); a reviewer's last build is a clean one; added to the model-runs skill | `.claude/skills/model-runs` |
| F unproven `-mj*` torn restore | M3 records them; the residual is §9, **answered A (2026-12-02): a stated cost, not built** | owner |
| C unproven directory rename | §6, engine test (CI) | engine |

## 8. Order, commands, what can be seen here

1. Model first (VERIFYING.md "The procedure"): §2 checks, each planted bug red **before** its fix (run.py, its own
   target per copy, rails allow); M1-M10; scenarios; floors; cover recomputed. `cargo nextest run -p agentfs-model`
   (regression tier), `planted/run.py`, then the full sweep once (`AGENTFS_MODEL_SWEEP=1`): a rule change. The digest
   moves: `ci/model-digest.sh record`, run **directly** with `/usr/local/bin/git` 2.47.3, no docker (say so in the
   commit); `check --all` NOT RUN unless time allows.
2. Ledger R16.1/R16.2 tests and notes, MODEL.md, git-model.md §3, §7, §12, §15, §16; `-p agentfs-model --test ledger`.
3. Forms and engine (§4): `-p agentfs-forms`, `-p agentfs-engine --features failpoints`.
4. Conformance: the new root scenarios replay on the library (`-p agentfs-conformance`); fork scenarios stay
   `group-fork` (DB3); mounts, power loss: **CI only**.
5. Docs: database-groups.md's trigger table and persist paragraph, trees.md's table, docs/library/forms.md; errata entry.

## 9. Not obvious: one question for the owner, nothing of it built

**Answered, 2026-12-02: A** (the owner: "1 a, 2a"; this question was his 2). The cost is stated in
docs/guarantees.md ("Tree views") and docs/trees.md ("Members and points"), and database-groups.md's costs; nothing
is built. The question as asked:

**Transactions across two attached databases.** SQLite commits one by deleting a super-journal (`<db>-mj…`), whose
full path every database's journal names; a journal naming a missing super-journal is not rolled back (atomiccommit
§5.5). agentfs points one database (group) at a time. If the program is killed in the middle of such a commit, the
last closes make one point per database in the kernel's close order: a commit between them can hold one database
half-written beside a journal whose super-journal it lacks, and so restores torn; a fork or a restore at another path
can never find the named super-journal. The owner has seen only "a transaction across them is two points".
Options: **A** (recommended) a stated cost in docs/guarantees.md and trees.md, "one database per transaction is safe
after a kill; across attached databases a kill mid-commit may leave a torn point", nothing built (principle 8);
**B** when a journal names a super-journal, point every group of the tree in one commit (reads more of SQLite's
format than byte 0, which database-groups.md does not plan; a recovery and a last close then wait for every group);
**C** refuse attached-database transactions (no way to see them before the fact; out). General guidance asked.

## 10. For the code architects (parked)

The header-zero row's after-moment in the forms contract; where the engine reads byte 0 at a first open (an area
`pread` under the group's gate); the view's "this write zeroes byte 0" flag; one `Point` step holding two groups
(`Change::Point` carries a list); the recovery point's unchanged check (piece ids against the head's); the
directory rename's group list; `POINT_AFTER` as a test parameter so conformance can replay the byte row
(`point-after` is out of scope today).

## Reconcile with existing code, and the cost

| Code | Change | Cost |
|---|---|---|
| `agentfs-model` groups, points, checks, generator | §2, §3, §5 | large; digest re-recorded without docker |
| `agentfs-forms` `at_points.rs` | use state D, 8b, header-zero row | medium; contract touch |
| `agentfs-engine` due, points, call_path | first-open header read, 8b, one step for two groups, recovery skip | medium; DB2c tests 6 and the gate test revised |
| `agentfs-fuse` views (DB2c2, unbuilt) | the zero flag; directory rename | small, in DB2c2 |
| referee (DB3a, unbuilt) | a change with two groups whole | small, in DB3a |

**New terms:** *in use* (§1, D; existing term "hot", which it replaces in rule 16 because SQLite's "hot" means
"needs rollback", a different thing); *leaves use* (the journal's commit: unlink, cut to nothing, header zeroed).

**Not run for this page:** nothing was built or run; every result above is what must turn red, not what did.
