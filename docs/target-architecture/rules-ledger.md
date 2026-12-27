# The rules ledger

Every rule that decides an outcome in agentfs's landing model, in plain words: what a tree shows, what lands,
what loses, what waits and what history records. Each rule has an ID and one status:

| Status | Means |
|---|---|
| `owner` | the owner's own words, quoted and dated |
| `approved` | proposed by an agent, then approved by the owner (his answer quoted and dated) |
| `proposed` | written by an agent, not yet approved: **the ledger check fails while any rule is `proposed`** |
| `rejected` | the owner said no: the check fails while the model still has it (the `Gone when` names) |
| `parked` | the owner's words for a design he set aside, kept for when it is reopened; not in force and not built |

How it is enforced (`crates/agentfs-model/tests/ledger.rs`, run in CI with the workspace tests):

- no rule may be `proposed`;
- a `rejected` rule's `Gone when` names may not appear anywhere in `crates/agentfs-model`;
- every `rule N` or `rule Nx` cited in the model's code, `MODEL.md` and `git-model.md` must be a rule here;
- every test a rule names must exist;
- every check exception in `src/check.rs` (a line marked `// excuse:`) must cite an `owner` or `approved` rule.

**Every decision here is binding only until a blocking consideration is found.** The owner, 2026-11-05: "i want
it noted that these decisions are only binding _until_ we later discover a blocking consideration. my concern is
that a future author starts building hacks into some code in order to abide by these decisions, when i would
instead want those hacks to be escalated as a code smell that demands the architecture be reopened to account for
some new case". So when keeping a rule needs a workaround (an exception, a special case, a flag, a check taught to
excuse something), do not build it. Escalate it to the owner as a reason to reopen the architecture.

Only an outcome is a rule. How the model stores a decision (ref names, the notes ref, the graft) is not, unless it
changes what a tree shows or what lands. A new rule, a new exception or a weaker check goes to the owner as a
question first ([VERIFYING.md](../../crates/agentfs-model/VERIFYING.md) §"Fix passes"). It is never added as
`proposed` and then built.

A *fork* is a tree made from another tree, its *upstream*; a fork inside a fork has that fork as its upstream. A
tree with no upstream is the root; its branch is `refs/heads/root`, and the name it is published under is configured
([remotes](../remotes.md#the-published-branch)). A *sync* brings the upstream's version
into a fork. A *landing* brings a fork's save into its upstream. Two lines *collide* when each was written
without seeing the other. MODEL.md's rules table holds the full wording; this page is the authority on status.

The terms are the owner's, 2026-11-08: "the terminology of sandbox/main/parent is nebulous. We should be discussing a
pure model of parent/child or upstream/fork." Then: "Terminology: upstream/fork". His older words below keep the terms
of their day: "main" is the root, a "sandbox" is a fork, a "parent" is an upstream.

## 1. Like a Linux filesystem

- **R1** · owner · A program's close is never refused, and its save is in its own tree at once. No collision
  holds back a sync, a landing or a transaction's commit. Changes flow both ways without anyone asking.
  Source: "I generally like the metaphor of a typical Linux filesystem. I want to try that out." (2026-11-02).
  Open conflict: a call deferred by R5.3 is not in its tree at once (git-model, Questions for the owner).
  Tests: `r1_writes_never_wait_and_forks_sync_both_ways`
- **R1.1** · owner · An open file is private until close: other readers see only saved content (close-to-open).
  It governs tracked files; a database group's member is an ordinary file, its writes seen at once (R16).
  Source: "Go" (2026-11-03), accepting that recommendation. The replay does not compare reads (VERIFYING.md);
  the mounted page-cache job (`ci/trees-pagecache.py`) does.
  Tests: `two_writers_in_every_combination`, `a_writable_descriptor_reads_page_writes_and_a_read_only_one_keeps_its_snapshot`
- **R1.2** · rejected · Whatever a tree held when a save was made counts as seen. Owner, 2026-11-05: "yes, replace
  it" (by R3c.2).
- **R1.3** · approved · A program reads its own unsaved writes back through its own open file, as on Linux.
  Approved by the owner, 2026-11-05 (approval page). The replay does not compare reads (VERIFYING.md); the mounted
  byte and page-cache jobs do (`ci/trees-ordering.py`, `ci/trees-mmap.py`).
  Tests: `byte_calls_match_a_plain_linux_file_and_publish_only_at_release`,
  `a_writable_descriptor_reads_page_writes_and_a_read_only_one_keeps_its_snapshot`
- **R1.4** · approved · A shared memory mapping behaves as on Linux, so R1.1 holds for descriptors, not mappings. All
  mappings of a file in one tree share its pages: another mapping can read unsaved stores, and each close saves what
  the kernel has flushed, which can include another program's mapped stores. No writer's bytes are lost that Linux would
  keep, with one gap on record, open for the owner: a mapped store that writes the bytes its page last held records no
  run, so a descriptor write made meanwhile stands where Linux would keep the store. Owner, 2026-11-06, accepting that recommendation with the evidence on the [tree views page](../trees.md#limits): "we can take those recommendations
  for now, and i might change my mind later".
  The kernel keeps one size and one set of pages per file, so R1.1 holds for `read` and `pread` on read-only
  descriptors. While a file is open for writing, `stat` reports the writers' size to everyone, a writable descriptor also
  reads flushed mapped stores, and `sendfile`-family calls read what a mapping reads, which can include unsaved bytes.
  Owner, 2026-11-06, choosing option A of three: "A is fine. but im still on the fence about memory mapped files, because
  they seem to be causing issues. Go with (A) for now". Revisable: option C was to refuse shared mappings.
  Tests: `a_fill_reads_every_opens_calls`, `a_stale_page_does_not_revert_a_descriptor_write`,
  `the_first_close_saves_what_the_kernel_flushed`, `a_later_close_keeps_newer_mapped_stores`,
  `a_later_close_does_not_revert_a_third_save`, `a_recovery_close_keeps_a_store_whose_handle_closed`,
  `a_recovery_close_does_not_reapply_a_saved_store`, `two_writers_in_every_combination`
- **R2** · owner · No clocks. Each tree takes its queue in order, and which of two lines is newer is read from
  git's ancestry, never from a date. Source: his premise, asking how last-writer-wins works with no shared
  clock (2026-11-02). Tests: `r2_one_queue_fixes_the_landing_order`, `r2_no_clock_commit_dates_decide_nothing`

## 2. Collisions: the upstream rule

- **R3a** · owner · Each collision between a fork and its upstream is decided once, at the upstream's landing
  queue. A sync never decides one: the fork keeps its own line until then, then takes the decision. So a
  fork's line never flips back. Source: "ok, that tracks" (2026-11-02).
  Tests: `r3_a_collision_is_recorded_once_at_the_upstreams_queue`, `r3_a_fork_never_flips_back_to_its_own_edit`
- **R3b** · owner · There, the upstream's version wins. The losing version stays in history, readable on the shared
  remote, naming its writer. A save made before the upstream's sync arrived loses. The same at every level of
  nesting. Source: "i think the updated main should win in a conflict" (2026-11-03); "yes, "losing" patches should
  still be part of the history. i want to know who changed what when" (2026-11-03).
  Tests: `r3_landing_collision_the_upstream_wins`, `r3_a_save_before_the_sync_arrives_loses_to_the_upstream`,
  `r4_nested_forks_follow_the_same_rules`
- **R3c** · owner · A line written on top of the upstream's current line is no collision: it replaces it. So a
  save made after a sync wins upstream. Source: "if the program saves after the sync has landed, then arguably
  the sandbox was the last writer and its change should take effect" (2026-11-03).
  Tests: `r3_a_save_after_the_sync_wins_upstream_by_lineage`, `r3_an_edit_over_the_decided_line_replaces_it`
- **R3c.1** · rejected · "Seen" is judged per line, not per commit: a line counts as seen only if the new line
  was written over it. Owner, 2026-11-05 (in chat, round 2): "this doesnt feel right"; replaced by R3c.2.
- **R3c.2** · owner · A program has seen a version only if it could read it through normal file I/O: the file was
  closed when that version arrived, so the program's next open reads it. Owner, 2026-11-05: "i think we can only say
  that a client has had a chance to "see" a landing is if the file was closed when the landing occurred. that is --
  only if the client can read the updated content through normal file I/O procedures."
- **R3d** · owner · A sync carries the upstream's current decided version, never a stale one, and keeps only the
  fork's own undecided lines (R3a). Tests: `r3_a_sync_carries_the_upstreams_current_version`,
  `r3_a_sync_keeps_the_undecided_saves`
- **R3e** · owner · A change lands whole or loses whole. A plain save is the whole file as written at one close.
  A transaction is all its files, and the program is told the outcome. If any line collides and the upstream
  wins, nothing of the change lands. Each later save is judged on its own. Source: "I thought we had already
  decided that each commit was a transaction"; "some commits represent a transaction, and some commits represent a
  collection of changes"; "The whole file, right?" (2026-11-03).
  Tests: `r3_a_save_loses_whole_with_its_clean_lines`, `r3_a_later_save_after_a_losing_one_is_judged_on_its_own`,
  `r3_a_transaction_loses_whole_and_is_told`, `r3_a_file_rule_loss_costs_the_whole_change`
- **R3e.1** · owner · Within one landing, lines of two different changes are judged per line, so neighbouring
  lines of two changes both apply. Source: "Let’s go back to the previous model" (2026-11-03), after git's own
  merge, which treats neighbouring lines as one conflict, was tried and failed.
  Tests: `r3_neighbouring_lines_merge_per_line`
- **R3e.2** · approved · A version the upstream already holds, or has already written over, is not a collision
  and costs the change nothing. Approved by the owner, 2026-11-05 (approval page). 
- **R3e.3** · rejected · A delete that agrees with the upstream's delete of the same line is dropped: no change,
  no record. Owner (2026-11-05), on finding 27: "(a) agree -- why would it be dropped? it sounds like some
  optimization was injected which is causing problems". The delete is now an ordinary change of its save.
  Gone when: `lost_delete`, `r3_a_dropped_agreeing_delete_follows_the_delete_it_agreed_with`,
  `r3_a_nested_forks_dropped_delete_follows_the_delete_that_lost`
- **R3f** · owner · Trees are never kept in step by ordering them. There are always periods when two trees do not hold
  the same commits. What agentfs guarantees is that every tree applies the same reconciliation rules, so histories
  eventually settle, consistently. Owner, 2026-11-05: "we can’t control the order that remotes synchronize. There are
  guaranteed to be periods where they don’t have the same commits. Our rules are about them sharing the same
  reconciliation rules so that the histories eventually settle, consistently."
- **R4** · owner · Nothing waits behind a collision: every fork commit is taken in order and lands or loses
  whole. Source: "Every commit can be landed independently (according to the rules of the commit vs transaction,
  etc)." (2026-11-04). Tests: `r4_nothing_waits_behind_a_collision`

## 3. Transactions

- **R5** · owner · Opt-in. Begin opens a new branch frozen at the fork's version. The program's saves stage in the
  transaction's index (R5.5) and it sees its own edits while the fork keeps syncing. Rollback, abandon or the client dying drops the branch. Commit lands it
  in the fork whole or not at all, and tells the program. Source: "Frozen snapshot was my intention, yes.
  That's why I said “new branch” earlier." (2026-11-02); "It’s a transaction, so a failure is an implicit
  rollback." (2026-11-02). Tests: `r5_transaction_commits_clean`, `r5_transaction_rollback_and_client_death_leave_nothing`,
  `r3_a_transaction_loses_whole_and_is_told`
- **R5.1** · approved · A transaction that lost still writes a commit with the fork's files, so history shows
  the decision. Approved by the owner, 2026-11-05 (approval page); his note: "its also necessary to record it with enough metadata so we know where that commit fits in the history. for example, which remote? did it "win" or "lose" a conflict? this cannot be a flat git history where any arbitrary checkout is a "correct" representation -- each commit is contextual to a branch/fork/remote". 
- **R5.2** · rejected · A transaction's commit is refused while the same program holds open a file the commit
  would write. Owner, 2026-11-05: "if a file is held by program A, and program A tries to commit a transaction, then
  it should be able to acquire a file lock." Replaced: the commit goes ahead, and files still open save at close as
  ordinary later saves. His question, whether a transaction declares its program, is answered by R5.4: it does not.
  Gone when: `OpenFiles`
- **R5.3** · owner · While a transaction is in progress, other I/O on its files is prohibited, locked or deferred
  until it completes. Owner, 2026-11-05: "additional I/O on that file must be prohibited/locked/deferred until the
  transaction is complete. else we risk a client trying to write the transaction while also writing the the file".
  Deferred: other writes to those files are accepted and applied in order after the transaction completes. Owner, 2026-11-05: "deferred, obviously. thats what i mean by "lock" -- its about ordering the operations so that agentfs has a change to mutate the filesystem without a client fighting it".
  Its files, owner, 2026-11-05: "The changes that it adds to the transaction." A deferred call and a sync: the sync
  waits until the transaction ends (owner picked this, 2026-11-05, cost stated). A deferred call at a crash: the crash
  rolls the transaction back and applies the call (owner picked this, 2026-11-05). The model rolls back every open
  transaction at a crash, deferred call or not: its choice, revisable, the owner to confirm (git-model, Questions for
  the owner). Cost: a staged save whose close returned is lost at a crash and leaves no trace in git; every call was
  still journaled before it returned (R12). The model does not match the rest yet: it counts files open for writing, and a sync does
  not wait for the transaction. Tests: `r5_a_crash_rolls_back_and_applies_what_it_deferred`
- **R5.4** · owner · A transaction has no owner program. Owner, 2026-11-05: "There is no “who” in a transaction —
  transactions stage file changes"; "A transaction is an agentfs concept, not a property of the local/shared fs."
  Not built: the model still binds a transaction to a client and adds `Client::Outside`, which no rule supports.
  The API of the integration that creates one is not defined (his question, 2026-11-05: "I hat is the API of an
  integration that can create transactions?").
- **R5.5** · owner · A transaction is recorded as one commit. Its saves make no commit: they stage in its index, and its
  commit makes one commit of its own, T, of everything staged, on the commit it began at, which then lands in the fork
  as any change lands (R10.11): a fast-forward if the fork has not moved (R6.2), so the fork gains T alone; else the
  fork also gains the landing's merge `[fork, T]` (the model's choice, the owner to confirm: git-model, Questions for
  the owner). Owner, 2026-11-13, asked as general guidance whether
  saves inside a transaction are commits on `txn/<n>` or staged: "a transaction should be recorded as one commit";
  2026-11-12: "the "save" operation isnt creating git commits; instead the changes are being accumulated and only get
  committed when the transaction itself closes/commits". Revisable: guidance, not a rule. The commit's form is the
  model's choice, not his words: one save over begin (a line's last staged version written over begin's, begin's
  version where written back), one `Agentfs-Open` per open it staged a save of, and no commit, told `Empty`, when it
  changes nothing over begin (git-model, Questions for the owner). Tests: `r5_a_transaction_is_recorded_as_one_commit`,
  `r5_a_line_staged_twice_is_one_version_over_begin`, `r5_a_transaction_that_changes_nothing_makes_no_commit`

## 4. Who wrote what

- **R6** · owner · Every commit names its one writer (a client of any tree, or agentfs); no commit mixes writers.
  Source: "Agentfs history shouod distinguish between the various containers" and "THE EDITS CAN LAND IN ONE
  COMMIT?!?" (2026-11-01). Tests: `r6_a_sync_is_a_merge_with_the_upstream_second`
- **R6.1** · approved · A sync that cannot fast-forward is a merge commit credited to `agentfs`, with no edits of
  its own. Approved by the owner, 2026-11-05 (approval page).
  Owner, 2026-11-09, asked whether a sync may fast-forward past the fork's own sync merge: "A". Cost: no ref reaches that
  merge any more, against the letter of never rewriting history (47 of 168 local traces). Revisable.
  The replay compares each take's new head with the model's: its `Agentfs-Cause` and parent count (`history_shape`).
  Tests: `finding_51_a_sync_after_a_lost_save_fast_forwards`, `finding_51_a_sync_that_cannot_show_the_upstreams_commit_merges`,
  `a_fast_forward_takes_the_upstreams_line_maps`,
  `a_fast_forward_takes_the_upstreams_names`
- **R6.2** · owner · A landing on the upstream's current head is a fast-forward, in the model and the library: the fork's
  commit is the upstream's head, with no landing commit. Owner, 2026-11-07: "1 b 2 a 3 a 4 a is fine 5 a sounds correct, right? 6 a". This is his 4, option (a) of finding 45.
  Revisable: option (b) was that the model always merges. Cost: the history does not show when that landing happened, or that
  a queue took it; the commit still names its writer and its tree, and it is in the upstream's history.
  Tests: `r3_fast_forward_when_the_base_is_current`, `finding_45_a_landing_on_the_parents_head_is_a_fast_forward`,
  `a_landing_on_the_parents_head_is_a_fast_forward_across_restart`

## 5. History settings

- **R7** · owner · Full lineage only: every fork commit is in its upstream's history, and so in the root's (squashing dropped, owner 2026-11-05:
  "drop squashing"). Transaction commits stay as they are. Every fork
  commit stays stored. Source: "one setting per volume" (2026-11-02); "the sandbox commits could be squashed to
  one changeset (if they are the naive simple commits) ... leave the transaction commits as they are"; "every
  sandbox commit stays stored ... that makes sense" (2026-11-03). Tests: `r7_every_fork_commit_lands_on_its_own_in_the_roots_history`
- **R7.1** · rejected · Squashing happens after judging: each save is judged on its own, only the winners are
  squashed, and a loser stays its own commit. Approved by the owner, 2026-11-05 (approval page); his note: "if my squashing optimization idea causes too many issues, we can drop it entirely. it is mostly veneer to cut down on noise in the git history.". Owner, 2026-11-05 (in chat, round 2): "drop squashing". Gone when: `Squashed`
- **R7.2** · rejected · The history setting never changes an outcome: the same calls decide the same trees and
  collisions under either setting. Owner, 2026-11-05 (in chat, round 2): "drop squashing": with one history mode there is no setting to compare. Gone when: `Squashed`
## 6. What a save records

- **R8** · owner · A save records what the program's write calls did (an append adds, a write at an offset
  replaces that range, a truncate and rewrite replaces the file) and applies them at close. agentfs infers
  nothing beyond that. Source: "I dont think that agentfs should try to do anything beyond record the actions
  through the filesystem" (2026-11-03). Tests: `r8_concurrent_appends_never_overwrite_each_other`,
  `r8_a_stale_rewrite_overwrites_the_synced_line_and_history_keeps_it`
- **R8.1** · approved · An append to a file with no final newline finishes its last line ("foo" plus "bar" is one
  line, "foobar"), a new version of that line, so two such appends collide. Owner, 2026-11-05 (in chat, round 2): approved. Tests: `r8_an_append_onto_a_partial_last_line_finishes_it`, `r8_concurrent_appends_onto_a_partial_last_line_collide`
- **R8.2** · owner · A save that leaves the file's bytes as they were commits nothing and makes no queue entry. Owner,
  2026-11-07, answering three questions at once: "1. A 2. B 3. B". This is his 1, option (a) of finding 36: the library
  skips the commit, as the model does. Revisable: option (b) was to commit every save that made calls. Cost: the history
  does not show that the program saved.
  Tests: `finding_36_a_save_that_changes_nothing_commits_nothing`, `a_save_that_changes_no_byte_commits_nothing`
- **R8.3** · owner · An open whose calls are not all appends is a rewrite, whichever call wrote the bytes: the bytes its
  calls leave align with the file's lines once (R10), `O_TRUNC` then appends and an append mixed with offset writes
  included. Only an open of appends alone adds new lines. Owner, 2026-11-07: "1. A 2. B 3. B". This is his 2, option (b)
  of finding 37: the model changes, not the library. Revisable: option (a) was that trailing appends always make new
  lines. Cost: after a truncate, a repeated line the program appended can be an old line in the diff's reading, so a
  fork's edit of that line lands instead of colliding.
  Tests: `finding_37_a_truncate_then_an_append_is_a_rewrite`, `finding_40_an_append_mixed_with_an_offset_write_is_a_rewrite`,
  `finding_41_an_offset_write_then_an_append_is_one_alignment`

## 7. Locks and waiting

- **R9** · owner · A sync locks every file it will overwrite: it waits until no program has the file open for
  writing, holds the files while it writes, and new write-opens wait for it to finish. Every wait ends on an event,
  never a timer. Source: "A sync should acquire a lock on every file that it aims to overwrite, yes" (2026-11-03).
  In the model, as in the library, a take is one atomic step: it chooses its entry, locks its files and writes them with
  no call in between, so a write-open waiting for it is the order itself. Owner, 2026-11-08, choosing between excluding
  the traces of finding 49 and this: "Without any other information, B sounds reasonable. Obviously atomic operations
  are more reliable". Revisable: option A was to exclude and count those traces. Cost, recorded 2026-11-08: since a take is
  one step, the waits of R9 and R9.7 are the order of the replay and hold for any order of calls, so no test makes a
  client call wait on a running take; the real system does (the actor's mutex), and the mounted P1 and P2 cases are its
  only evidence.
  Tests: `r9_a_sync_waits_for_an_open_writer_then_applies`, `r9_a_write_open_after_a_sync_shows_the_synced_file`,
  `finding_49_a_take_is_one_step_so_its_trace_replays`
- **R9.10** · owner · Locks order agentfs's own writes against clients only. Clients are never locked or
  serialized against each other (two programs on one file: last writer wins); agentfs only tracks their opens to
  know when it has the runway to sync or land. Locking must never deadlock and should starve as little as possible.
  Owner, 2026-11-05: "the lock mechanism only really applies to agentfs interactions -- we do not need to
  lock/serialize multiple clients from competing with one another. we only need to track those clients so that
  agentfs knows when it has the runway to commit/land work"; "we absolutely must avoid deadlocking, while also trying
  to minimize starvation". A sync or landing waits for a moment when all its files are closed, tried again at each close (R9.4). Owner,
  2026-11-05, choosing between that and another round of snapshot opens: "Locks, keep snapshots on file". The cost
  stays: overlapping opens can delay a landing indefinitely. The tree library measures how often; snapshot opens
  ([parked design](snapshot-opens.md), R9.11 to R9.15 and R9.17) are the next step if that is a real problem.
- **R9.11** · parked · Snapshot opens. A sync or landing never waits for a program's open file: it applies at once,
  as one atomic step. Each open keeps the version of the file it opened; at close its save is merged line by line
  against that version (R3c.2: it has not seen what arrived while it was open). Owner, 2026-11-05: "alright, lets
  try option 4 until it becomes a problem." Parked, 2026-11-05: "Locks, keep snapshots on file". The design failed two reviews
  ([snapshot-opens.md](snapshot-opens.md)); R9, R9.1, R9.3, R9.4, R9.5, R9.7 and R9.9 stay in force.
- **R9.12** · parked · A close works in stages. First agentfs builds the edit the program just made, against the
  version it opened, knowing nothing of what has landed since. Reconciling that edit with what has landed comes
  after. Owner, 2026-11-05: "when the client closes the file, the first stage is simply trying to build the edit that
  the client just made, either for a commit or for the impending transaction. The reconciliation with the prior
  landed commits occurs _after_ that edit has been calculated."
- **R9.13** · parked · A client's view stays on the commit from before a landing. It moves forward only after the
  landings are fully resolved, and only when the client opens a file again. Owner, 2026-11-05: "whenever a landing is
  about to occur, the client view becomes sticky to whatever commit predates the client landing. And the client view
  can only be fast-forwarded after the landing(s) have been fully resolved and also only when the client opens a file
  again."
- **R9.17** · parked · The view moves forward per file, per open. agentfs tracks each open file against the commit it
  opened; a file opened after a landing sees it, and a file already open stays on its own commit. Owner, 2026-11-05:
  "the view can only move forward for each file that has opened after the landing. so we would likely need to track
  each open file against the SHA that it opened".
- **R9.14** · parked · A file deleted or replaced by an incoming change while a program has it open: the program's
  save still counts as an edit of that file, judged by R11 (an edit of a file the upstream deleted loses, kept in
  history). Owner, 2026-11-05: "(a) sounds correct to me". R11.3 covers deletes made inside the same tree only.
- **R9.15** · parked · A program's truncate and rewrite replaces the file, even if a landing changed it while it was
  open: last writer wins, both versions kept in history. Owner, 2026-11-05: "a".
- **R9.16** · owner · Two programs in one tree: the later close is final inside that tree. Only lines a sync brought
  are left for the upstream to decide. Owner, 2026-11-05: "a".
  This orders descriptor writes. When a program overwrites another's `pwrite` through a shared mapping, flushes and
  closes, and the first program closes later, the mapped bytes stand (R1.4). Owner, 2026-11-06: "if the mapped bytes were
  written second in this shared fs, then i would expect them to win".
- **R9.1** · owner · A landing locks the files its changes touch, the same way, and the names those files have on either
  side of the change, because two files can compete for one name. A sync locks the same way (R9). Source: "freezing only
  the files that a landing touches sounds reasonable" (2026-11-02). The names: owner, 2026-11-07: "1 b 2 a 3 a 4 a is fine 5 a sounds correct, right? 6 a". This is his 5,
  option (a) of finding 46; asked whether (a) is correct, the main session answered yes and said the cost is an occasional
  unneeded wait. Revisable: option (b) was that the library locks files alone. Cost: a landing can wait on an open file it
  does not change, one that took a name the change touches.
  Tests: `r9_a_landing_waits_for_the_upstreams_open_writer`, `r9_a_landing_holds_the_files_of_its_losing_changes`,
  `r9_a_landing_waits_for_an_open_file_that_took_a_name_it_touches`,
  `finding_46_a_landing_waits_for_an_open_file_that_took_a_name_it_touches`
- **R9.2** · owner · No program's open ever waits on a landing that is still waiting; a landing may wait
  forever, and the upstream then resolves its commits. Source: "it seems low risk for them to be indefinitely delayed
  while an application is keeping the fs busy with real work. In the worst case, the landing never occurs in a
  child fork, and the parent is left to resolve the commits." (2026-11-04).
  Tests: `r9_cooperating_programs_never_deadlock`
- **R9.3** · owner · A sync delivers the upstream's commits in order up to the first one that touches a file open
  in the fork, and holds back that one and the rest until the file closes. Source: "agreed — that sounds like
  the rule we had discussed" (2026-11-04). What touches the file is any change to its line map, even where its bytes
  would read the same because the fork keeps its own undecided line there. Owner, 2026-11-07: "1. A 2. B 3. B". This is
  his 3, option (b) of finding 38: the model changes, not the library. Revisable: option (a) was to count only a change to
  what the file shows. Cost: a fork holding a file open waits longer for later commits.
  Tests: `r9_a_sync_delivers_up_to_the_first_change_to_an_open_file`, `finding_38_a_sync_past_an_open_file_waits_for_any_line_map_change`
- **R9.18** · approved · A file open inside a transaction on a fork holds back every take into that fork, its syncs from
  its upstream and its own forks' landings, until it closes, as a file open on the fork does under R9.3 and R9.1. Asked,
  2026-11-08, whether a file held open inside a transaction should hold back syncs as an open on the fork does under
  R9.3, the owner answered: "Yes. “Waiting longer” is a feature of locks and transactions, not a bug". Asked, 2026-11-12,
  whether it holds back every take into its fork or only syncs, he picked "every take" (the option, worded by the agent:
  "A file open inside a transaction holds back every take into its fork until it closes"). Revisable: it is his answer,
  not a rule. Cost: a transaction that keeps a file open delays the fork's syncs, and its own forks' landings, for as
  long.
  Tests: `r9_a_file_open_in_a_transaction_holds_back_the_forks_sync`,
  `r9_a_file_open_in_a_transaction_holds_back_a_landing_into_its_fork`
- **R9.4** · approved · A sync or landing waits for all its files at once, never holding one while it waits for
  another. Approved by the owner, 2026-11-05 (approval page); he asked whether a fast writer can starve a landing (open, with R9.8). 
- **R9.5** · approved · A waiting entry waits only for its own files, and for earlier entries that share a file
  or a source with it (P1). Owner, 2026-11-05 (in chat, round 2): "i think approve". Tests: `r9_a_long_lived_root_writer_holds_back_only_its_own_file`
- **R9.6** · approved · A client's death closes its open files and saves them, as Linux's close on exit does.
  Approved by the owner, 2026-11-05 (approval page). Tests: `r9_client_death_releases_its_locks`
- **R9.7** · approved · `unlink` and `rename` of a locked file wait like a write-open.
  Approved by the owner, 2026-11-05 (approval page). In the model a take is one step (R9), so such a call runs after it.
  Tests: `r11_an_unlink_or_rename_of_a_held_file_runs_after_the_take`
- **R9.8** · rejected · Each open that keeps a waiting landing waiting raises an alarm event. Owner, 2026-11-05:
  "no alarm is needed". Gone when: `Delayed`
- **R9.9** · approved · A held-back commit's decisions are held back with it, so a decision never arrives before
  the change it decided. Owner, 2026-11-05 (in chat, round 2): approved; decisions to be recorded in the commit they belong to (with R5.1). Tests: `r9_a_prefix_sync_delivers_no_upstream_decision_before_its_commit`

## 8. Lines, files and names

- **R10** · approved · At close, a save matches the program's bytes to the file's old lines once, by git's
  histogram diff. Matched lines keep their identity. From then on collisions compare line identities, never
  positions. A moved line counts as a delete plus a new line. Owner, 2026-11-05 (in chat, round 2): approved. Tests: `r10_an_insert_shifts_lines_without_changing_their_identity`
- **R10.3** · owner · Two deletes of one line agree: both are recorded as ordinary changes of their saves, the
  merge reports no collision, and the line stays deleted. Owner, 2026-11-05: "i want minimal "special cases", so
  if both deletes are recorded and then agree, my hope is that a merge reports no conflicts and life is good".
  This holds for a file a rename-over named: an agreeing delete of it is not half a rename-over (finding 31). Owner,
  2026-11-06, accepting that recommendation: "we can take those recommendations for now, and i might change my mind later".
  A file's name is one more line (R11), so a fork's unlink agrees with the upstream's unlink of that file over an edit the
  fork never saw (finding 47, seed 484).
  Tests: `r10_an_agreeing_delete_of_a_rename_overs_file_agrees`, `r10_two_deletes_of_one_line_agree_over_an_unseen_edit`,
  `finding_47_two_unlinks_agree_over_an_unseen_edit`, `finding_47_a_rename_over_agrees_with_an_unlink_over_an_unseen_edit`
- **R10.8** · approved · A fork save whose unfinished last line would land in front of a line the upstream keeps
  collides: the upstream wins and the save loses whole, retained in history. No tree shows bytes nobody wrote, and line
  order does not change (R10.7) (finding 32). Owner, 2026-11-06, accepting that recommendation: "we can take those
  recommendations for now, and i might change my mind later".
  The same at a transaction's commit, with the transaction as the fork (R10.11).
  Tests: `r10_an_unfinished_line_before_a_kept_line_loses_whole`, `r10_a_transactions_unfinished_line_before_a_kept_line_loses_whole`, `r10_an_unfinished_save_after_the_upstreams_last_line_lands`,
  `a_save_with_an_unfinished_line_before_a_kept_line_loses_whole`
- **R10.10** · owner · One release of `git` aligns saves everywhere agentfs is built and tested: the image and CI run the
  release in `ci/git-release`, and each fails if it has another. An upgrade is a known change: it changes how later saves
  align repeated lines, and it changes no stored bytes or line identities. Owner, 2026-11-07: "1 b 2 a 3 a 4 a is fine 5 a sounds correct, right? 6 a". This is his 1, option (b)
  of finding 42. Revisable: option (a) was to accept two releases and record it, and option (c) a Rust histogram diff, so
  that identity no longer depends on the release. Cost: an upgrade can make a concurrent edit of a repeated line land
  elsewhere or collide, and CI builds git from source, once per release.
- **R10.9** · approved · Until the upstream decides, a fork holding an undecided unfinished last line shows that line
  and hides the upstream's later lines that a sync would put after it, the mirror of R10.6. Nothing is lost: the fork
  gets the upstream's version once decided, so R3d's decided version waits for that decision. Owner, 2026-11-06, choosing
  between this, showing the joined bytes and holding the sync: "a" (finding 33). It also covers a line the fork holds
  only as its own delete, and no other line it holds. Owner, 2026-11-07: "1 b 2 a 3 a 4 a is fine 5 a sounds correct, right? 6 a". This is his 2, option (a) of finding 43.
  Revisable: option (b) was to keep the check and have the sync show those lines.
  Tests: `r10_a_sync_hides_the_upstreams_lines_after_an_undecided_unfinished_line`,
  `a_sync_hides_the_parents_later_lines_behind_an_undecided_unfinished_line`,
  `finding_43_a_sync_hides_a_line_the_fork_deleted_in_a_lost_save`,
  `finding_43_model_and_library_agree_on_a_hidden_line_the_sandbox_deleted`
- **R10.4** · owner · A line appended after the upstream's unfinished last line (no final newline) collides with it,
  and the upstream wins. agentfs never adds a newline no program wrote. Owner, 2026-11-05: "collide".
- **R10.6** · owner · Until the upstream decides, a fork holding an undecided line does not show the upstream's
  unfinished last line in front of it: the file shows the fork's line alone, then the upstream's version once decided.
  No tree shows bytes nobody wrote. Owner, 2026-11-05: "1 a" (finding 29). This also covers a line the fork already
  held: it leaves the fork's file until the upstream decides, then the upstream's version arrives. Owner, 2026-11-06:
  "A is fine" (finding 35). Revisable: option b was to keep showing the older version.
  Tests: `r10_a_sync_hides_the_upstreams_unfinished_line_before_an_undecided_one`,
  `a_sync_hides_the_parents_unfinished_line_until_decided`, `finding_35_a_sync_hides_a_line_the_fork_already_held`
- **R10.7** · owner · An edited line keeps its place. When an upstream appends a line after a line a fork edits, the
  merged file reads the edit, then the append. Owner, 2026-11-05: "B seems more correct. The magic words there are
  “edit” and “append”. From the perspective of each writer, their operations merged together naturally look like
  option b". Tests: `r10_an_edited_line_keeps_its_place_before_an_append`
- **R10.5** · owner · The same inside a transaction: a line the transaction appended after the fork's unfinished
  last line collides at commit, the fork's line wins, and the program is told (R5). Owner, 2026-11-05: "A" (finding 30).
  R10.8 applies at that commit too (R10.11).
  Tests: `r10_a_transactions_line_after_the_forks_unfinished_line_loses_whole`
- **R10.11** · approved · A transaction's commit is a landing of the transaction into its fork, under every landing rule,
  R10.8 included, for every file, open or not: the transaction is the fork and the tree it began from is its upstream
  (R3f: every tree applies the same rules). An unfinished line the transaction would put in front of a line the fork
  keeps collides, the fork wins, the transaction loses whole and the program is told (R3e, R5). The owner, 2026-11-08:
  "If the file is not open, then it follows the normal merge rules". Asked, 2026-11-12, whether a transaction's commit
  lands into its fork under every landing rule, R10.8 included, for every file, open or not, the owner answered: "A". His
  model of a transaction, the same day: "when a transaction is open, the "save" operation isnt creating git commits;
  instead the changes are being accumulated and only get committed when the transaction itself closes/commits".
  Asked whether saves inside a transaction are commits on `txn/<n>` or staged, the owner answered, 2026-11-13: "a
  transaction should be recorded as one commit" (R5.5): the commit lands that one commit, T, into the fork, a
  fast-forward when the fork has not moved. Cost: some commits that would commit with R10.4 and R10.8 switched off lose whole. The
  model's referee is given no direction, so it cannot tell a landing from a transaction's commit.
  Tests: `r10_a_transactions_unfinished_line_before_a_kept_line_loses_whole`,
  `r10_a_transactions_line_after_the_forks_unfinished_line_loses_whole`
- **R10.1** · approved · Of two inserts at one place, the upstream's comes first. Approved by the owner, 2026-11-05 (approval page); he asked whether this is only inserts: yes; two edits of one line are a collision the upstream wins (R3b). Tests: `r10_concurrent_inserts_at_one_place_keep_both_the_upstreams_first`
- **R10.2** · rejected · A partial last line that a merge puts another line after reads as ending in a newline. Owner, 2026-11-05 (in chat, round 2): "collide": a line appended after the upstream's unfinished last line collides with it (R10.4). Gone when: `r10_a_line_after_a_partial_line_reads_terminated`
- **R11** · approved · A file keeps its identity through renames (like an inode). Its name and existence are one
  more line, judged like any other: an unlink loses against an upstream's edit it never saw; an edit of a file the
  upstream unlinked loses; a rename and an edit both apply. Approved by the owner, 2026-11-05 (approval page). Tests:
  `r11_an_unlink_against_a_concurrent_edit_the_upstream_wins`, `r11_a_rename_and_a_concurrent_edit_both_apply`
- **R11.1** · owner · When two files are renamed to one path, the upstream's queue decides it like any collision:
  the upstream's name wins and the fork's save loses. Until then the fork shows its files as they were without
  the upstream's clashing rename, so the upstream's file keeps the name it has in the fork; on a chain, the same
  until no two files share a path. Owner, 2026-11-05: "before the landing, the filesystem should show the state of
  the files without the landing". Tests:
  `r11_two_renames_to_one_path_keep_the_forks_name_until_decided`, `r11_a_chain_of_renames_to_one_path_keeps_every_previous_name`
- **R11.5** · owner · A file the upstream unlinked, which a fork keeps under its undecided rename, keeps its lines until
  the upstream decides. Owner, 2026-11-07: "1 b 2 a 3 a 4 a is fine 5 a sounds correct, right? 6 a". This is his 3, option (a) of finding 44: the library changes. Revisable: option
  (b) was that the model shows the file empty. Where the upstream edited the file before the unlink, the fork never touched
  its contents, so it shows the upstream's last edit (R3d), in the model and the library; the library's sync commit then
  holds a line neither of its git parents holds, and the replay's `one_writer` accepts exactly that: a line of the
  upstream's last version of a file the upstream ended, in a commit the replay reads as a sync, and nothing wider. Owner,
  2026-11-08, finding 48: "A". Revisable: option B was the contents before that edit.
  Tests: `finding_44_a_kept_rename_of_a_file_the_parent_unlinked_keeps_its_lines`,
  `finding_48_a_kept_file_takes_the_upstreams_last_lines_and_keeps_its_own`
- **R11.2** · approved · An editor's atomic save (write a new file, rename it over the old one) is a rewrite of
  the old file, so the file keeps its identity and merges per line. Approved by the owner, 2026-11-05 (approval page). Tests: `r11_an_atomic_save_keeps_the_files_identity_and_merges_per_line`, `finding_39_a_losing_atomic_save_keeps_two_files_apart`,
  `r11_a_losing_atomic_save_keeps_two_files_apart`
- **R11.3** · approved · Writes through a handle whose file was unlinked or replaced reach no file, and raise an
  `OrphanDropped` event. Owner, 2026-11-05 (in chat, round 2): approved. Tests: `r11_an_old_writer_after_an_atomic_save_saves_nothing`,
  `an_old_writer_stays_orphaned_when_the_unlink_loses`, `an_old_writer_stays_orphaned_when_the_rename_over_loses`,
  `r11_an_old_writer_stays_orphaned_when_the_change_that_ended_its_file_loses`
- **R11.4** · approved · A tracked file arriving at a path an untracked file holds wins the path; the untracked
  file stays hidden and shows again if the tracked one goes. Owner, 2026-11-05 (in chat, round 2): option 1, the tracked file shows.

## 9. Crashes

- **R12** · approved · Every write call is in its tree's journal before it returns. After a crash, each open
  file is saved from the journal as its close would have saved it, exactly once, before any tree is served again.
  It governs tracked files; a database group's member is recorded only by points, a crash's recovery point
  among them (R16, R16.1).
  An open inside a transaction is not: the crash rolls its transaction back first, so it ends unsaved
  (`r12_a_crash_rolls_back_an_open_transaction`). That exception is the model's choice, not part of the approval:
  it extends R5.3's pick to every open transaction, revisable, the owner to confirm (R5.3).
  Approved by the owner, 2026-11-05 (approval page). A compaction keeps that fold: only the page writes memory still
  holds stay in the journal, so a recovery close never lays a closed open's page write over later saves
  (`a_compaction_keeps_a_closed_opens_page_write_out_of_recovery`, a unit test in `tree_actor/mod.rs`). Tests: `r12_a_crash_saves_every_open_from_the_journal`, `r12_a_crash_during_a_close_saves_the_open_once`, and on the real journal `a_step_killed_before_its_record_saves_at_restart`, `a_step_killed_after_its_record_is_not_saved_again`, `a_failed_save_keeps_serving_and_saves_at_the_next_step`

## 10. Directories, metadata and links

The owner, 2026-11-18, asked whether these rules may go into the ledger as approved (metadata as one value per file
and directory, landing only over the value the writer saw; a directory is its path, a directory rename is one
change, removing or moving a directory loses whole over entries its writer never saw; a symbolic link is a file
whose content is its target; no file times in history), with hard links past the first, lines moved between files,
non-UTF-8 names, devices, pipes, sockets and extended attributes left out: "Yes".

- **R13** · approved · A file's or a directory's metadata is one value: its kind (file, symbolic link or
  directory), its mode bits, its owner and its group. History records no file times. `chmod` and `chown` write a
  new value. At the upstream's queue the change's new value lands when the upstream still holds the value its
  writer saw (in the change's first parent), or already holds the same new value; otherwise the upstream's value
  wins and the change loses whole (R3e), recorded as `metadata`. Making or removing an entry is a value too, so an
  unlink loses to an upstream's `chmod` its writer never saw. A rename and a metadata change of one file both
  apply: metadata follows the file's identity (R11). An atomic save (R11.2) carries the new file's metadata to the
  file it rewrites. Owner, 2026-11-18: "Yes". A consequence, not part of the approved text: a value is compared,
  not its history, so an upstream that went from the seen value to another and back counts as unchanged.
  Tests: `r13_a_chmod_lands_over_the_value_it_saw`,
  `r13_concurrent_chmods_the_upstream_wins_and_the_change_loses_whole`, `r13_the_same_new_value_agrees`,
  `r13_a_rename_and_a_chmod_both_apply`, `r13_an_atomic_save_carries_the_new_files_metadata`
- **R14** · approved · A directory is its path, with no identity. Two trees making one directory agree, and
  different metadata is decided by R13. An empty directory is kept. Renaming a directory is one change: each file
  under it gets a new name version (R11), and every directory under it moves. A change that removes or moves a
  directory loses whole when the upstream has an entry under it that the change's first parent lacks, and a change
  that moves a directory onto a path loses whole when the upstream has an entry there that the first parent
  lacks; both are recorded as `directory-not-empty`. A change that adds or moves an entry into a directory loses
  whole when the upstream no longer has that directory and the change did not make it, recorded as
  `directory-gone`. A sync keeps the fork's undecided directory changes, and every directory one of its undecided
  entries needs, until the upstream's queue decides them; a decided upstream `rmdir` or rename then reaches the
  fork. In every tree every entry's parent is a directory there, and a path names at most one entry (invariant D1).
  Owner, 2026-11-18: "Yes".
  Tests: `r14_two_trees_make_one_directory_and_agree`, `r14_an_empty_directory_is_kept`,
  `r14_renaming_a_directory_moves_everything_under_it_whole`,
  `r14_removing_a_directory_the_upstream_filled_loses_whole`,
  `r14_moving_a_directory_the_upstream_filled_loses_whole`, `r14_moving_onto_a_path_the_upstream_filled_loses_whole`,
  `r14_a_create_into_a_directory_the_upstream_removed_loses_whole`,
  `r14_a_sync_keeps_the_directory_of_an_undecided_entry`, `r14_an_upstream_rmdir_reaches_the_fork`
- **R15** · approved · A symbolic link is a file whose bytes are its target and whose kind is a link; every file
  rule applies to it. Of two concurrent retargets the upstream's wins. Replacing a file by a link changes its kind
  (R13). Owner, 2026-11-18: "Yes".
  Tests: `r15_a_link_is_a_file_whose_bytes_are_its_target`, `r15_concurrent_retargets_the_upstream_wins`,
  `r15_replacing_a_file_by_a_link_changes_its_kind`

## 11. Database groups

The owner, 2026-11-30, shown an expert panel's measurements and asked three questions on the database groups design
(adopt R16 to R16.4; the piece size fixed at 4 KiB with no key; secrets beside the databases kept out), each
recommended as yes, and whether pieces should apply globally, told they suit only files changed in place: "yes, im
good with this proposal" (`OWNER-GUIDANCE.md`). A group is a database and its journal files: `agentfs.commit=fsync`
and `agentfs.group` in `info/attributes`. Which calls make a point is MODEL.md's rule 16.

- **R16** · approved · A member of a database group is an ordinary file of its tree, its writes seen at once by
  every open, and history records it only by points (R1.1 and R12 govern tracked files). Owner, 2026-11-30: "yes, im
  good with this proposal".
  Tests: `r16_a_member_is_an_ordinary_file_recorded_only_at_points`, `r16_a_shm_is_never_recorded`,
  `r16_rename_and_link_across_forms_fail_with_exdev`, `r16_a_tracked_rename_onto_a_member_name_fails_with_exdev`,
  `r16_a_super_journal_is_recorded`, `r16_a_point_with_no_member_leaves_the_group_unadopted`,
  `r16_a_first_file_then_a_kill_is_recorded_at_recovery`,
  `r16_a_recovery_point_holds_every_group_whole_named_by_the_volume`,
  `r16_a_point_inside_a_transaction_commits_on_the_forks_branch_at_once`,
  `r16_a_transactions_rollback_keeps_a_members_point`
- **R16.1** · approved · A point is made at every trigger, none dropped or folded: every recorded member's bytes at
  one instant, one commit naming one writer, made before the call that triggered it returns. In rollback-journal
  mode an fsync while the `-journal` is in use makes no point; its deletion or truncation is the commit, one point
  per transaction. Owner, 2026-11-30: "yes, im good with this proposal"; 2026-12-01, asked whether a group makes
  no point while its `-journal` is in use and one when it is deleted or truncated, instead of a point at every
  fsync: "A makes sense". *Design choice* (the agent's, revisable, not the owner's words: asked what "in use"
  means, the owner, 2026-12-01: "i dont have enough context to answer this"; decided as A1', `OWNER-GUIDANCE.md`):
  "in use" is read as SQLite reads it. With no member of the group open the journal is not in use; at an open with
  none open it is in use when it is not empty and its first byte is not zero; it enters use at a write to it, and
  leaves use at its unlink, its cut to nothing, or a write that makes its first byte zero, which is the commit, one
  point after the call. While it is in use no point of any kind is made, except before another writer's change and
  at a rename across two groups. *Design choice:* a trigger whose group is as its last point holds it, its members
  and their bytes, makes none, whatever calls were made since (that point holds the instant, as R8.2's save of
  nothing). The engine makes one still where a member is another file with those bytes, its mode or owner differs, or
  the last point is not built into history yet: a point too many, never one too few.
  Tests: `r16_a_rollback_transaction_makes_one_point_at_the_journals_unlink`,
  `r16_a_truncate_mode_transaction_makes_one_point_at_the_journals_cut`,
  `r16_a_crash_mid_transaction_restores_the_hot_journal_beside_its_database`,
  `r16_a_wal_commit_is_one_point_at_its_fsync`,
  `r16_a_write_by_another_writer_makes_a_point_first`, `r16_the_last_close_and_enough_bytes_make_points`,
  `r16_a_crash_makes_a_recovery_point`, `r16_a_group_as_its_last_point_holds_it_makes_none`, `r16_1_no_point_of_any_kind_while_the_journal_is_in_use`,
  `r16_1_a_full_transaction_is_in_use_from_its_zeroed_header`,
  `r16_1_a_persist_transaction_makes_one_point_at_its_header_zeroed`,
  `r16_1_exclusive_locking_makes_one_point_per_transaction`, `r16_1_a_hot_rollback_at_open_makes_one_point`,
  `r16_1_another_writer_inside_a_transaction_points_first`
- **R16.2** · approved · A group is one version that lands, syncs and loses whole, the upstream winning: a fork's
  point lands when the upstream still holds the version its writer saw; otherwise the upstream's version wins and
  the fork's stays in history. Owner, 2026-11-30: "yes, im good with this proposal".
  Tests: `r16_2_a_forks_point_lands_whole_over_an_unchanged_group`,
  `r16_2_both_changed_the_upstreams_group_wins_whole`, `r16_2_r_db_the_upstream_wins_whole`,
  `r16_2_a_loss_needs_a_version_the_writer_never_saw`, `r16_2_a_sync_keeps_the_forks_undecided_point`,
  `r16_a_rename_across_groups_lands_whole`, `r16_a_rename_across_groups_loses_whole`
- **R16.3** · approved · A group is one lock key: a sync or landing writing any member waits until no member is open
  in that tree. Owner, 2026-11-30: "yes, im good with this proposal".
  Tests: `r16_3_a_landing_of_a_group_waits_for_its_last_member_to_close`,
  `r16_3_a_sync_of_a_group_waits_for_the_forks_member_to_close`
- **R16.4** · approved · A fork starts from a point taken at its step. Owner, 2026-11-30: "yes, im good with this
  proposal".
  Tests: `r16_4_a_fork_starts_from_a_point_taken_at_its_step`

## 12. Nested repositories

The owner, 2026-12-03, asked as general guidance to approve R17 to R17.4 and to have the crossing rules also
recognise a bare repository, a folder holding `HEAD`, `objects/` and `refs/`: "that generally sounds correct"
(`OWNER-GUIDANCE.md`). A nested repository is a git repository inside a tree, such as a skill cloned with
`git clone`; its `.git` holds git's objects, refs, `HEAD`, the index, and short-lived locks and temporary files.
Which file is kept whole and how the crossing rules read a path is MODEL.md's rule 17.

- **R17** · approved · Every file of a nested repository is recorded like any other file, its `.git` included:
  each call is in the journal before it returns, each close a save. Owner, 2026-12-03: "for the love of god, i want
  to record everything"; asked how: "Whatever delivers the fastest operations"; and, the rule shown: "that generally
  sounds correct".
  Tests: `r17_a_nested_repositorys_files_are_recorded_like_any_other`
- **R17.1** · approved · A file inside a `.git`, or one `info/attributes` marks `-merge` or `binary`, is kept whole:
  each save is one version that lands, syncs and loses whole, the upstream winning a clash, as a database's version
  does (R16.2). It is never merged line by line. Where a file is made decides it: a file moved into a `.git` keeps its
  lines. Owner, 2026-12-03: "that generally sounds correct". The model has no attributes; the rules' own tests show
  `-merge` and `binary` (`crates/agentfs-rules`).
  Tests: `r17_1_a_whole_file_lands_over_the_version_its_writer_saw`,
  `r17_1_both_changed_a_whole_file_the_upstreams_wins_whole`, `r17_1_a_sync_keeps_the_forks_undecided_whole_file`
- **R17.2** · approved · History records a renamed file's content before its rename: a save of the file begun before
  the rename (or of any file under a renamed folder) is committed just ahead of the rename. The rename still returns at
  once; history waits for the save. Owner, 2026-12-03: "that generally sounds correct". The model saves at close, so
  its history holds this order; the library's builder is tested in `crates/agentfs-engine` (`tree_rename_order.rs`).
  Tests: `r17_2_a_renamed_files_content_is_in_history_before_the_rename`
- **R17.3** · approved · A delete of a file under the `objects/` of a `.git`, or of a bare repository (`HEAD`,
  `objects/` and `refs/`), never lands in the upstream and never syncs into a fork: each tree prunes its own objects.
  Owner, 2026-12-03: "that generally sounds correct", the bare repository included. *Design choice* (the agent's,
  revisable): a fork's own delete there stays the fork's after a sync, as the upstream's does, so neither tree's prune
  is undone; trees that differ only there have converged.
  Tests: `r17_3_an_object_delete_never_crosses`, `r17_3_objects_refs_and_the_index_cross_as_any_file`,
  `r17_3_a_bare_repositorys_object_deletes_never_cross`
- **R17.4** · approved · A lock file (`*.lock`) anywhere in a `.git` or a bare repository (`HEAD`, `objects/` and
  `refs/`), and a temporary file under its `objects/` (git's `tmp_*` and `git repack`'s `.tmp-*`), never lands and
  never syncs. A fork and its upstream need not agree on them. A lock renamed onto a path that crosses lands as the
  file there. Owner, 2026-12-03: "that generally sounds correct". A new fork never holds one: when the commit it
  starts from holds a lock or a temporary object, the fork's branch starts with one agentfs commit removing it, and
  the fork shows such a file only once it is renamed where it crosses. Owner, 2026-12-04, asked whether a new fork
  never copies git lock files: "ok". A fork sees its own commit: a file the fork made at a lock keeps its own bytes at
  its own name in the fork while any version of it is undecided, even where the upstream made the same name (both
  commit on `refs/heads/main`); the upstream's file there is hidden from the fork while they clash, and once the
  fork's rename loses to it, the next sync shows the upstream's. Owner, 2026-12-04, asked whether a fork sees its own
  commit (MODEL.md, finding 53): "ok".
  Tests: `r17_4_locks_and_temporary_objects_never_cross`, `r17_4_a_lock_renamed_into_place_lands_as_the_file_there`,
  `r17_3_a_bare_repositorys_object_deletes_never_cross`, `r17_4_a_new_fork_holds_no_lock`,
  `a_new_fork_copies_no_lock_file`, `f53_a_forks_own_ref_shows_its_own_bytes_until_its_rename_lands`

## 13. Patches, reverts and live patches

The owner, 2026-12-04, asked with background whether an iac patch and a revert are judged as a fork made at the
commit they were written against: "ideally, patches are just a kind of a fork" (`OWNER-GUIDANCE.md`). A restore is
not judged: it writes a commit's files whole on a stopped volume.

- **R18** · approved · A patch or a revert is a fork's one change made at the commit it was written against, landed
  whole by rules 3 and 3e; a lost one stays in history. The fork is made at that commit of the root's line, as a fork
  made when the root's head was that commit whose sync was not taken before its save. Owner, 2026-12-04: "ideally,
  patches are just a kind of a fork".
  Tests: `r18_a_change_made_at_an_old_base_keeps_the_agents_lines`,
  `r18_a_fork_made_at_b_decides_as_one_made_when_the_head_was_b`,
  `r18_an_at_start_verdict_comes_in_a_row_step_after_its_take`,
  `r18_a_start_records_a_taken_at_start_patch_from_history`

The owner, 2026-12-23, asked as an absolute requirement how an approved change reaches a running consumer, picked
"Land live when the bridge asks", which lifts his "No live landing yet" (2026-10-29) for patches an integrator asks to
land now, and for nothing else (`OWNER-GUIDANCE.md`). The same day he approved the details below with "Yes: details +
1A, 2A, 3A". A *live patch* is one whose tip carries the trailer `Agentfs-Land: live`; any other patch is an
*at-start* patch, which lands only at a start, as before.

- **R19** · owner · A live patch lands while the volume serves, whole, only as a fast-forward of the root from its
  parent: when its take runs and the root's head is its parent, the root's next commit is the patch's own and no line
  is judged. Otherwise it is held and nothing of it is written. Owner, 2026-12-23, asked as an absolute requirement:
  "Land live when the bridge asks".
  Tests: `r19_lands_on_its_parent_as_a_fast_forward`, `r19_a_moved_root_holds_it_and_writes_nothing`,
  `r19_a_write_open_holds_it_then_its_close_moves_the_root`,
  `r19_a_rename_over_after_the_landing_replaces_it_and_history_keeps_both`, `random_interleavings_live_patches`
- **R19.1** · approved · A live patch whose parent is not the root's head when its take runs is held `moved`: one
  step removes its queue entry, ends its fork and records its verdict, naming the head found. It writes no file and
  takes no lock, so no write-open holds it back. A take that found the head was the parent and waits for a write-open
  of its files (R9.1) stays waiting when the root moves meanwhile; the close wakes it, and that take holds it `moved`.
  Like every hold, it is never judged again for its tip. Owner, 2026-12-23: "Yes: details + 1A, 2A, 3A".
  Tests: `r19_a_moved_root_holds_it_and_writes_nothing`, `r19_a_head_moved_after_the_decision_is_held_moved`,
  `r19_a_write_open_holds_it_then_its_close_moves_the_root`,
  `r19_a_crash_after_a_moved_hold_leaves_one_verdict_no_fork_no_entry`, `r19_a_moved_patch_replaced_on_the_new_head_lands`
- **R19.2** · approved · The root a live patch expects is its parent, read from its tip, not a separate expected
  commit: a fork a crash left open is judged again by the same rule, fast-forward only. Owner, 2026-12-23: "Yes:
  details + 1A, 2A, 3A".
  Tests: `r19_a_crash_with_the_fork_open_judges_it_again_fast_forward_only`,
  `r19_a_live_patch_at_a_start_is_judged_by_the_same_rule`
- **R19.3** · approved · A run judges patches in number order. While the volume serves, the live run stops at the
  first at-start patch it has not judged: no later patch overtakes it, and the live patches behind it wait for the
  next start, where each is judged by its own rule. Owner, 2026-12-23: "Yes: details + 1A, 2A, 3A".
  Tests: `r19_a_live_run_stops_at_an_at_start_patch`
- **R19.4** · approved · A live patch's verdict is recorded in its take's own step: landed, naming the root's commit,
  with its entry removed and its fork ended; or held `moved` (R19.1). A crash never finds one of these without the
  others. Owner, 2026-12-23: "Yes: details + 1A, 2A, 3A".
  Tests: `r19_a_crash_after_a_live_landing_leaves_it_landed_once`,
  `r19_a_crash_after_a_moved_hold_leaves_one_verdict_no_fork_no_entry`

The owner, 2026-12-26, on the design of files branches ([branches](../branches.md)), asked as an absolute requirement,
answered yes. It covers the folder agentfs keeps on such a branch. It takes the place of R19's "only as a
fast-forward" for a change that reaches a running volume from a branch; R19 stays for live patches while they exist.

- **R20** · owner · A commit someone else puts on a files branch is a fork's change, made at the version its base
  shows. It lands while the workload runs, whole or not at all, by rules 3 and 3e: beside live edits of other lines,
  and with nothing of it landed where a line or an entry changed on both sides. Owner, 2026-12-26, asked as an
  absolute requirement: "A commit someone else puts on the branch is a fork's change. It lands while the app runs,
  whole or not at all. If a line changed on both sides, nothing of it lands.": yes.
  Tests: `r20_it_lands_beside_a_live_edit_and_leaves_no_fork`, `r20_it_stays_queued_across_a_restart`
- **R20.1** · approved · A commit made on top of a refused one is judged on the refused change, as a fork made of a
  refused fork (R3e): it lands where its own lines are free, and the refused change stays refused. Owner, 2026-12-26,
  of the recommended option on the module design's page: "yes and yes".
  Tests: `r20_a_clash_lands_nothing_and_the_next_is_judged_on_it`
- **R20.2** · approved · A commit holding a path agentfs cannot record is refused whole, on a root that never moved
  too: what can be recorded is kept in history, and nothing of it lands. The rule applies R20's "whole or not at all"
  to such a path; it stood in the module design's table, on the page the owner answered on 2026-12-26 ("yes and yes",
  to its two questions, neither about this row).
  Tests: `r20_a_path_it_cannot_record_refuses_the_whole_change`,
  `r20_a_name_the_volume_could_not_write_refuses_the_whole_change`,
  `r20_a_directory_with_hidden_files_is_never_replaced`

## 14. Homes

A remote-backed volume's history lives on a git remote, its *home*, and a node holds only a cache of it. Its one
lock is the ref `line` under the volume's prefix on the home: one commit naming the pod that holds the volume (its
*hold*), the value it replaced, and the tips it carries. A *take* moves `line` to a new hold; a *stage* sends new
tips; a *release* frees the line at a planned stop. What is built is in [remotes](../remotes.md#homes) and
[csi](../csi.md#15-remote-backed-volumes); the owner approved its design and slice plan on 2026-12-09 ("Approved",
`OWNER-GUIDANCE.md`); the model of it is `crates/agentfs-model/src/home.rs`, on the real
`git` program, its tests `crates/agentfs-model/tests/home.rs`.

A push larger than the home takes sends parts of itself ahead, to refs under `steps/<hold>/`
([remotes](../remotes.md#a-remotes-largest-push)). Those are storage, not a write to the home: no line names them,
nobody reads them, and what only they hold is not on the home for H1 to H4. The write is the one atomic push after
them. Test: `parts_sent_ahead_are_no_write_to_the_home`.

- **H1** · owner · R1 of the rework: a planned move (a drain) waits until the home holds everything. A cache answers
  NodeUnpublish OK only once its release has landed with the cache's tips, or, overtaken by another hold, once its
  journal is built and the line reaches every cache tip; otherwise it is fenced and saves under `fenced/<hold>/`
  what the home lacks. Owner, 2026-12-07, asked as an absolute requirement "Must a planned move (a drain) wait until
  the git server has everything?": "Yes".
  Tests: `a_planned_move_waits_for_the_home`, `a_drain_under_a_live_writer`,
  `an_overtaken_leaving_cache_the_line_lacks_is_fenced`, `an_overtaken_leaving_cache_still_building_is_fenced`
- **H2** · approved · Rule L: every write to a home moves `line`, leased at the value its writer last landed, in one
  atomic push with every tip it changes, each tip sent plain, so the home's compare-and-swap is the lock and a writer
  that no longer holds the line lands nothing. A take needs the grant a Publish carries (or an operator's command
  naming the hold it replaces), and no take is resumed from disk. A tip the home holds at an ancestor of
  the writer's moves forward: the home went behind. One another writer moved elsewhere keeps its value; the
  writer's goes to `diverged/<ref>/<found>`, create or forward, or, where a save it does not follow is there,
  beside that one (`diverged/<ref>/<that save>`), and the line still moves. Followers (mirrors, the
  published branch) get landed values only. Owner, 2026-12-09, of the design and its slice plan: "Approved".
  Tests: `a_forced_detach_and_a_return`, `a_death_while_laying_out_never_resumes_the_take`,
  `a_divergence_is_saved_and_forwarded`, `a_follower_gets_only_landed_values`, `random_home_runs`
- **H3** · approved · One pending, sent again until resolved: a writer records its next `line` value in its phase
  record before sending it. A write not reported landed is judged by reading `line`: equal to the pending, landed;
  equal to the pending's previous value, sent again; any other value of the writer's own hold, *behind*; anything
  else, overtaken. Behind means the home lost writes it had taken: one host at a time writes as a hold, so the
  writer goes on from that value, its pending dropped (it is leased at a value the home does not hold), and sends its
  cache's tips again. No new pending is made while one is unresolved, so a push that lands late is the one awaited.
  Owner, 2026-12-09: "Approved"; for behind, 2026-12-26, a volume resumes over its own older save: approved.
  Tests: `a_lost_reply_is_sent_again_and_lands_once`,
  `a_plugin_restart_and_host_crashes_resume_from_the_record`,
  `a_home_that_goes_back_under_an_idle_writer_is_brought_forward`,
  `a_home_that_goes_back_under_a_write_is_brought_forward`, `random_home_runs`,
  `random_runs_on_a_home_that_goes_back`
- **H4** · approved · The NodeUnpublish table: a serving or leaving cache, or one laying out after its take landed
  or while one is pending, answers `Aborted` until it settles; a fenced cache answers `Aborted` until its view is
  closed and every recorded change is saved under `fenced/`; a cache laying out with no take, a settled or removed
  cache, or none, answers OK. A cache is removed only once settled, or fenced with its view closed and saved. Owner,
  2026-12-09: "Approved".
  Tests: `a_drain_under_a_live_writer`, `a_forced_detach_and_a_return`,
  `a_plugin_restart_and_host_crashes_resume_from_the_record`
