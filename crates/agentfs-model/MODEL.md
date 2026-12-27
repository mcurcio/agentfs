# The landing model, in plain words

This crate runs the owner's landing rules on the real `git` program. The root (the tree with no upstream, branch
`refs/heads/root`; forks are `fork/<n>`, transactions `txn/<id>`) and each fork are git branches. Every save is a commit that names its one writer. A file is a byte buffer and a program's
calls are byte calls, as POSIX gives them (rule 8). Each line of a file gets an identity when a save first
records it, derived from the bytes at close, and keeps it through later edits around it (rule 10); a file's
name and existence are one more line (rule 11). Tests in
`tests/` check the rules after every step. How a change to these rules is verified (commands, seeds, planted
bugs, review, reading a failure) is in [VERIFYING.md](VERIFYING.md).

The owner's words this model rests on:

- 2026-11-02: "I generally like the metaphor of a typical Linux filesystem. I want to try that out." On
  transactions: "Frozen snapshot was my intention, yes. That's why I said “new branch” earlier."
- 2026-11-07, answering findings 36, 37 and 38: "1. A 2. B 3. B" (revisable; below, and ledger R8.2, R8.3, R9.3).
- 2026-11-08, answering finding 48: "A"; and finding 49: "Without any other information, B sounds reasonable. Obviously
  atomic operations are more reliable" (revisable; below, and ledger R11.5, R9).
- 2026-11-08, on finding 50 (general guidance): "shouldnt a fork receive all changes from its upstream? barring transactions and
  locks, a fork configured to sync should stay up to date"; and on the model: "from the perspective of f2, f1 is its upstream.
  remember, there is no "main" in this new model of upstreams and forks".
- 2026-11-02, agreeing to the upstream rule below (every collision between a fork and its upstream is decided in
  one place, the upstream's landing queue; the fork adopts that decision): "ok, that tracks".
- 2026-11-03, on who wins there: "i think i would assume main wins. because if sandbox forked from main and
  then main moved forward, the sandbox is working from an out-of-date copy. so even though its history can
  be preserved for posterity, i think the updated main should win in a conflict." This replaces his answer
  of 2026-11-02 that the incoming change wins.
- 2026-11-03, on squashing: "the sandbox commits could be squashed to one changeset (if they are the naive
  simple commits) and merged into upstream as one unit. if its a smarter integration that is creating
  transactions, it might be best to leave the transaction commits as they are"; and "every sandbox commit
  stays stored ... that makes sense, because thats basically the design we want". Squashing itself is dropped:
  2026-11-05, "drop squashing"; "every sandbox commit stays stored" stands.
- 2026-11-03, on losing changes: "yes, \"losing\" patches should still be part of the history. i want to know
  who changed what when".
- 2026-11-03, on a save against a sync: "if the program saves after the sync has landed, then arguably the
  sandbox was the last writer and its change should take effect. wouldnt the upstream then detect the shared
  lineage and allow the sandbox to \"win\"?"
- 2026-11-03, on what a save records: "if we're trying to emulate a traditional linux filesystem, then
  wouldnt this depend on how the write occurred? Like an append vs a write? I dont think that agentfs should
  try to do anything beyond record the actions through the filesystem".
- 2026-11-03, on locks, after asking "If the sandbox has edited line 5 (the file is open) then doesnt that
  imply that the sandbox has a lock on the file and the upstream commit landing would be queued waiting for
  that lock?": "A sync should acquire a lock on every file that it aims to overwrite, yes". And 2026-11-02:
  "freezing only the files that a landing touches sounds reasonable".
- 2026-11-03, "Go", in reply to the recommended next steps: accept close-to-open visibility for open files;
  trim the superseded older pages; settle what a "line" is in a real file; a rule for deletes and renames.
  Close-to-open is therefore his decision; rules 10 and 11 below answer the last two, as design choices.
- 2026-11-03, on how much of a change a collision costs, after reading that under the per-line rule "one line
  loses": "“One line loses” sounds like a collision, and I thought we had already decided that each commit was a
  transaction"; then "some commits represent a transaction, and some commits represent a collection of changes.
  Those two could have different operational models"; then, on what a plain save is: "The whole file, right? That
  was the “traditional Linux fs” model we had discussed". He then asked "Wouldn’t a squashed changes still be
  merged file-by-file? Or does the squashing happen after the merge decisions are made — so only the winning
  changes get squashed? What happens to the losing files?", was told rule 7's answer below (each save judged on
  its own first, only winners squashed, losers kept as their own commits under collision refs), and did not
  object. That answer went with squashing (2026-11-05: "drop squashing"). Rule 3e replaces the per-line application the model had before, with no setting to keep it.
- 2026-11-04, on finding 24 (P3 made cooperating programs deadlock): "that sounds backward from normal fs
  semantics. In a normal file system, two programs can both open a file simultaneously and the “last writer
  wins” rule would apply. And “landings” are an agent’s concept, and as such, it seems low risk for them to be
  indefinitely delayed while an application is keeping the fs busy with real work. In the worst case, the
  landing never occurs in a child fork, and the parent is left to resolve the commits." So P3 is deleted: no
  program's open or path call ever waits on a waiting landing. His lock rule of 2026-11-03 stays: while a sync or
  landing is writing its held files (a bounded step, not a wait), a new write-open of them waits for it.
- 2026-11-04, on P2 (the prefix sync, a sync that delivers the upstream's changes in order up to the first that
  touches a file the fork has open for writing): "agreed — that sounds like the rule we had discussed. Every
  commit can be landed independently (according to the rules of the commit vs transaction, etc)."
- 2026-11-05, on finding 27 (a delete that agrees with the upstream's delete of the same line was dropped: no
  change, no record): "(a) agree -- why would it be dropped? it sounds like some optimization was injected which
  is causing problems". So such a delete is an ordinary change of its save (rule 3e).
- 2026-11-05, ledger rule R10.3 (two deletes of one line agree): "i want minimal "special cases", so if both
  deletes are recorded and then agree, my hope is that a merge reports no conflicts and life is good".
- 2026-11-05, on a transaction's commit while files are open: "if a file is held by program A, and program A tries to
  commit a transaction, then it should be able to acquire a file lock"; "additional I/O on that file must be
  prohibited/locked/deferred until the transaction is complete. else we risk a client trying to write the transaction
  while also writing the the file"; "deferred, obviously. thats what i mean by "lock" -- its about ordering the
  operations so that agentfs has a change to mutate the filesystem without a client fighting it". The commit goes ahead
  while that program holds files open; those files stay open and their writes save into the fork at close as an
  ordinary later save (ledger R5.3).
- 2026-11-05, on what a program has seen, ledger R3c.2, replacing two earlier readings: "i think we can only say that a
  client has had a chance to "see" a landing is if the file was closed when the landing occurred. that is -- only if the
  client can read the updated content through normal file I/O procedures."
- 2026-11-30, on database groups (ledger R16 to R16.4), shown an expert panel's measurements and asked to adopt the
  rules, fix the piece size at 4 KiB and keep the secrets beside the databases out: "yes, im good with this proposal".
- 2026-12-01, on database groups, asked whether in rollback-journal mode a group makes no point while its `-journal`
  is in use and one point when the `-journal` is deleted or truncated (one point per transaction), instead of a point
  at every fsync (3 or 4 per transaction): "A makes sense" (rule 16's fsync trigger, R16.1).
- 2026-12-23, asked as an absolute requirement how an approved change reaches a running consumer, picked "Land live
  when the bridge asks", lifting "No live landing yet" (2026-10-29) for patches an integrator asks to land now; the same
  day, of the details the designer chose and the three questions: "Yes: details + 1A, 2A, 3A" (rule 19, ledger R19 to
  R19.4).
- Still binding from earlier: forks stay, kept in step by syncing quickly; forks are peers; a failed
  transaction is an implicit rollback.

## The rules

A "fork" is a tree made from another tree, its "upstream"; a fork inside a fork has that fork as its upstream, and
the root is the tree with no upstream (the owner's terms, 2026-11-08: "Terminology: upstream/fork"; his older words say
"sandbox" for a fork, "parent" for an upstream and "main" for the root). The writer labels `m1`, `m2`, ... of the
root's clients are opaque data: every line id (`m1.1`) is in blobs and so in the digest, which pins them. A "sync" brings the upstream's
version into a fork; a "landing" brings a fork's saved change into its upstream. Two lines "collide"
when each was written without seeing the other. Rows marked *choice* were decided here, not by the owner;
each is open for him to change.

| # | Rule | Source | Tests |
|---|---|---|---|
| 1 | Works like a Linux filesystem. A close is never refused and its save is in the tree at once, unless an open transaction has its file (rule 5: R5.3 defers it) (the model has no reads through an open file: what a writer reads back through its own open file is the target's matter, views.md); no collision holds a sync, landing or transaction commit (the only waits are rule 9's locks). Changes flow both ways without anyone asking. A save's first parent is its tree's head when it is made. What its program has seen is R3c.2 (the owner, 2026-11-05): a version it could read through normal file I/O, because the file was closed when that version arrived. Rule 9 makes the first parent agree with that: no sync or landing writes a file open for writing, so what an upstream brought to a file arrived while it was closed; another program's save in the tree while it was open leaves this save the later close, final inside the tree (R9.16). | Owner | `r1_writes_never_wait_and_forks_sync_both_ways` |
| 2 | Order without clocks. Each tree has one queue, taken in order. Which of two lines is newer is read from git, never from a clock. | Owner | `r2_one_queue_fixes_the_landing_order`, `r2_no_clock_commit_dates_decide_nothing` |
| 3a | Every collision between a fork and its upstream is decided in exactly one place, the upstream's landing queue, and recorded once, there: one decision per losing change, kept by one collision ref, with a record under it for each file and cause it lost by. A sync never decides one: the fork keeps its own line until the upstream's queue has decided it, then takes the upstream's decision. So a fork's line changes at most once per collision: never its own, then the upstream's, then its own again. | Owner | `r3_a_collision_is_recorded_once_at_the_upstreams_queue`, `r3_a_fork_never_flips_back_to_its_own_edit` |
| 3b | There, the upstream's version wins a collision. The fork's losing line stays in history (kept under `refs/collisions/<n>`, which the mirror's push carries to the mirror, so its writer and its place stay readable there), the collision names both lines, and the fork then takes the upstream's line. A save made before the upstream's sync arrived is concurrent with it and loses. At every level: a fork is the upstream of the forks inside it. | Owner | `r3_landing_collision_the_upstream_wins`, `r3_a_save_before_the_sync_arrives_loses_to_the_upstream`, `r4_nested_forks_follow_the_same_rules` |
| 3c | A line written on top of the upstream's current line (its writer saw it) is not a collision; it replaces it. So a save made after a sync brought the upstream's line wins upstream by lineage. What its writer saw is R3c.2: a version it could read through normal file I/O. An upstream's line a sync kept out of the fork's view is not one: the fork showed its own line, so its next edit is written over that, not the upstream's. The model reads this from git (the line maps and first parents), never from which commits a version merged. | Owner | `r3_fast_forward_when_the_base_is_current`, `r3_a_save_after_the_sync_wins_upstream_by_lineage`, `r3_an_edit_over_the_decided_line_replaces_it`, `r3_an_edit_over_an_undecided_line_still_collides` |
| 3d | A sync carries the upstream's current decided version, never a stale one. *Choice:* the fork keeps exactly its lines whose writing commit the upstream's queue had not decided when the sync read the upstream's head: the upstream's history does not reach it; when none is left and nothing of it waits in the upstream's queue, the fork's branch moves to the upstream's commit (a fast-forward). | Owner; how is a choice | `r3_a_sync_carries_the_upstreams_current_version`, `r3_a_sync_keeps_the_undecided_saves` |
| 3e | A change lands whole or loses whole at its upstream's queue: if any of its lines collides and the upstream wins, the whole change loses, its lines that did not collide included, and nothing of it lands; it stays in history, kept by its collision ref, and every line of it is named (a line that did not collide, `By::Whole`, for the upstream's line that decided). An ordinary save is the whole file as written at one close (a rename-over, one call, its two name lines); a transaction's commit is all its files, and its answer tells the program (rule 5). Each later save is judged whole on its own. A loss by a file rule (rule 11) costs the whole change the same way, its other files included. Only a lost line costs a change: a line that is dropped (the upstream has that version, or one written over it) costs nothing. A delete that agrees with the upstream's delete of the same line is an ordinary version of its change (the owner, 2026-11-05; R10.3: the merge reports no collision and the line stays deleted): it applies when its change wins, is named when it loses, and is carried upward and judged again at the next upstream. Within one change, lines are still judged per line (rules 3c, 10, 11): neighbouring lines of two different changes both apply. | Owner, 2026-11-03 | `r3_a_save_loses_whole_with_its_clean_lines`, `r3_a_change_whose_delete_agrees_lands_whole`, `r3_a_transactions_agreeing_delete_is_part_of_its_change`, `r3_a_nested_forks_agreeing_delete_is_carried_upward`, `r3_a_later_save_after_a_losing_one_is_judged_on_its_own`, `r3_a_transaction_loses_whole_and_is_told`, `r3_a_committed_transaction_loses_whole_at_the_root`, `r3_a_file_rule_loss_costs_the_whole_change`, `r4_nested_changes_land_whole_or_lose_whole_at_every_level`, `r3_neighbouring_lines_merge_per_line` |
| 4 | Nothing waits behind a collision: every fork commit is taken, in order, and lands or loses whole. | Owner | `r4_nothing_waits_behind_a_collision` |
| 5 | Transactions, opt-in. Begin opens a new branch frozen at the fork's version, which never moves, and an index on its tree; the program's saves stage in the index, making no commit, and it sees its own edits there while the fork keeps syncing. Rollback, abandon, the client dying or a crash drops the branch and the index. The transaction is recorded as one commit (R5.5, the owner, 2026-11-13: "a transaction should be recorded as one commit"): at its commit, T, one parent the commit it began at, its tree the index as one save over begin's (`content::one_save`: each line's last staged version written over begin's, begin's version where it was written back, new lines re-keyed to their last version, a file created and ended as begin has it), named for the fork with `Agentfs-Cause: Transaction t<n>` and one `Agentfs-Open` per open it staged a save of; none, `Empty`, if that changes nothing over begin. T lands in the fork as a fork lands in its upstream, whole or not at all (rule 3e, owner; R10.11): a fast-forward if the fork is still at begin (R6.2), else the fork's line wins a collision (one a sync brought in since begin) and then none of the transaction applies; no collision refuses the commit; its answer says it lost and names every line of T (`TxnOutcome::Lost`). *Choice:* a transaction that lost still writes its merge commit, with the fork's tree, so history shows the decision. The fork's new head then lands upstream like any change, whole or not at all. *Choice:* a file open before begin keeps writing to the fork. Nothing refuses a commit (R5.2 rejected): it goes ahead while programs hold files open, those files stay open, and their writes (a transaction's opens now write in the fork) save at close as ordinary later saves; an open of a file only a lost transaction made saves nothing (R11.3). R5.3: while a transaction is open, other I/O on its files in the fork (a save at close, so a truncate or rewrite too; an unlink; a rename onto or away from one) is accepted and returns at once, keeps its file locked as an open does (rule 9), at a crash applies after the crash rolls its transaction back (R5.3, the owner's pick), and otherwise applies in the order made after the commit or rollback, a client's death included: a save as any later close, on the head then. Nothing waits on a program. *Choice:* a transaction's files are those it has saved or has open for writing; each deferred call's files join them, so a file's calls keep their order. The model has no reads, so a file it only reads is none of them; while deferred, a reader sees the file as it was. Only a program other than the client that began it (`Client::Outside`) can make I/O in the fork after begin, apart from a file open before begin. | Owner (R5, R5.5); the losing merge commit, what its files are, T's form (one save over begin, its `Agentfs-Open`s, `Empty` for no change) and `Client::Outside` are choices | `r5_a_transaction_is_recorded_as_one_commit`, `r5_a_line_staged_twice_is_one_version_over_begin`, `r5_a_transaction_that_changes_nothing_makes_no_commit`, `r5_open_files_and_transactions`, `r5_a_commit_goes_ahead_with_the_programs_own_files_open`, `r5_an_open_of_a_file_only_a_lost_transaction_made_saves_nothing`, `r5_io_on_a_transactions_files_is_deferred_past_its_commit`, `r5_a_rollback_applies_what_it_deferred`, `r5_a_clients_death_applies_what_its_transaction_deferred`, `r5_a_crash_rolls_back_and_applies_what_it_deferred`, `r5_a_deferred_save_holds_back_a_sync_of_its_file`, `r5_transaction_commits_clean`, `r3_a_transaction_loses_whole_and_is_told`, `r5_sync_before_or_after_the_commit_ends_the_same`, `r5_a_committed_transaction_then_lands_like_any_change`, `r5_transaction_rollback_and_client_death_leave_nothing` |
| 6 | *Choice:* every change traces back to one writer. A sync commit (the merge a sync makes when the fork has commits of its own the upstream has not taken, so it cannot fast-forward) is labelled `Sync`, credited to `agentfs`, with the upstream's commit second; it has no edits of its own: a merge carries only lines an upstream holds. | Choice | `r6_a_sync_is_a_merge_with_the_upstream_second`, every test |
| 7 | Full lineage: every fork commit, a transaction's included, is taken on its own and stays in its upstream's history, and so in the root's, a losing one included. Every fork commit stays stored. | Owner (2026-11-05: "drop squashing"; "every sandbox commit stays stored ... that makes sense", 2026-11-03) | `r7_every_fork_commit_lands_on_its_own_in_the_roots_history`, `r7_the_root_reaches_a_losing_commit_and_its_ref_keeps_it` |
| 8 | A save records what the program's write calls did, applied at close to the tree's head. POSIX gives byte calls only, and so does the model: an `O_APPEND` write (which the save knows), `pwrite` at an offset (a gap past the end reads as NUL bytes), `ftruncate`, and an `O_TRUNC` open (a truncate at open). A line is its bytes up to and including a newline, or the bytes after the last newline (a partial last line: the file has no final newline). An append's bytes go after the file's last byte as it is at close, another writer's concurrent append included: each line they start is a new line after the file's last line, so it writes over none; but if the file then ends in a partial last line, the appended bytes up to and including their first newline finish that line, a new version of it written over it, not a new line (*choice*: "foo" and an append of "bar" is one line, "foobar"). Offset writes change bytes; every line they leave unchanged keeps what the tree holds (a line a sync brought included). An open with any call but an append is a rewrite whichever call wrote its bytes (R8.3). A save that changes no byte commits nothing (R8.2). A truncate and rewrite replaces the whole file, so a stale rewrite really puts old content back, recorded as that program's write over what it replaced, the replaced version kept in history. Which lines the bytes changed is rule 10's alignment. | Owner; the append onto a partial line and the alignment are choices | `r8_concurrent_appends_never_overwrite_each_other`, `r8_an_append_after_the_sync_keeps_the_synced_line`, `r8_an_offset_write_elsewhere_keeps_the_synced_line`, `r8_a_stale_rewrite_overwrites_the_synced_line_and_history_keeps_it`, `r8_an_append_onto_a_partial_last_line_finishes_it`, `r8_concurrent_appends_onto_a_partial_last_line_collide`, `r8_split_and_overlapping_writes_make_one_version`, `r8_truncates_holes_and_an_empty_o_trunc` |
| 9 | A sync into a tree acquires a lock on every file it will overwrite: it waits until no client of that tree has the file open for writing, holds the files while it writes, and a new write-open of them waits until it finishes. A take is one atomic step, in the model as in the library: it chooses its entry, locks its files and writes them with no call in between, so that wait is the order of the calls (owner, 2026-11-08, finding 49: "Without any other information, B sounds reasonable. Obviously atomic operations are more reliable"). Every wait ends on an event (a close, a client's death), never a timer. *Choice:* the same for a landing into a tree, whose lock is every file its changes touch, a losing change's included (R9.1), so it waits for an open writer of such a file too; a take waits for all its files at once (all or nothing, so it never holds one file while waiting for another), and its queue waits behind it in order; a client's death (its end event, a fork's client or one of the root's) closes its open files, saving their write calls as the kernel's close on exit would; the lock covers every call that changes a held file: `unlink` and `rename(2)` onto or away from it come after the take like a write-open (path `truncate(2)` too, not modelled). Progress (git-model.md §6): P1 (*choice*), an entry waits only for its own files and for earlier waiting entries it shares a file or a source with (one fork's entries, or the syncs, keep their order), so a long-held file holds back only the changes that touch it. No P3 (owner, 2026-11-04): no program's open, `unlink` or `rename(2)` ever waits on a waiting take; a waiting take is woken once none of its files is open, and a new open of one of them before its step keeps it waiting, as long as overlapping writers keep the file open (it may never land; the upstream then resolves its commits). P2, the prefix sync (owner, 2026-11-04): a sync delivers the upstream's commits in order (its first parents since the fork last had them), each one change as the upstream took it (a save, a transaction's commit whole, a landing), up to, not including, the first whose delivery would overwrite a file open for writing in the fork (*choice*: the sync's own write, so a commit that leaves the fork's file as the fork has it, such as its own save come back, touches nothing), and holds back that commit and every later one, the decisions in them included, waiting for the files that commit adds to close. A file open inside a fork's transaction counts as open in the fork for every take into it, its syncs and its own forks' landings (R9.18; the owner, 2026-11-12, picking "every take"), each file named as the transaction has it, and its close wakes the fork's waiting takes. A held-back commit's decisions are held back with it in causal order (the review of 2026-11-04 at `d552b3d`, P0-1): a decision from a tree further up (the root's, on a nested fork's line) is not delivered while the upstream's commit that carried the losing change up is held back, so a decision never arrives before the change it decided. A live patch's take (rule 19) that finds the root's head is not the patch's parent ends as a hold, `moved`: one atomic step that removes its entry, ends its fork and records its verdict, writes no file and locks nothing, so no open file holds it back (R19.1). | Owner (the locks; no P3; P2); a transaction's open file holding back every take into its fork approved by the owner (R9.18, 2026-11-12: "every take"); landings, all or nothing, death, path calls, P1 and what "touches" means are choices | `r9_a_sync_waits_for_an_open_writer_then_applies`, `r9_a_landing_waits_for_the_upstreams_open_writer`, `r9_a_landing_holds_the_files_of_its_losing_changes`, `r9_a_write_open_after_a_sync_shows_the_synced_file`, `r9_client_death_releases_its_locks`, `r9_a_now_dead_root_client_releases_its_locks`, `r11_an_unlink_or_rename_of_a_held_file_runs_after_the_take`, `r9_a_long_lived_root_writer_holds_back_only_its_own_file`, `r9_new_writers_postpone_a_waiting_take`, `r9_a_writer_holding_a_waited_file_is_not_made_to_wait`, `r9_cooperating_programs_never_deadlock`, `r9_a_held_file_holds_back_only_its_saves`, `r9_a_sync_delivers_up_to_the_first_change_to_an_open_file`, `r9_a_prefix_sync_holds_back_a_transaction_whole`, `r9_a_prefix_sync_delivers_no_upstream_decision_before_its_commit`, `r9_a_prefix_sync_holds_back_the_decisions_of_the_commits_it_holds_back`, `r5_a_decision_is_in_its_result_commit_with_its_tree`, `r9_a_file_open_in_a_transaction_holds_back_the_forks_sync`, `r9_a_file_open_in_a_transaction_holds_back_a_landing_into_its_fork`, `r19_a_moved_root_holds_it_and_writes_nothing` |
| 10 | *Choice:* at close the save derives line identity from the bytes: it aligns the program's bytes with the head's lines once, by git's histogram diff, and records the result beside the bytes (a line map): unchanged lines keep their versions; a changed region pairs old and new lines in order, each new one a new version of its old one, written over the version the writer saw; extra new lines get new identities; extra old ones get a hidden deleted version. A line's bytes include its newline, so adding or removing the final newline changes the last line; a line written in two calls is one version, and of two overlapping writes the later bytes count. An append needs no alignment (rule 8). A move is read as a delete plus a new line; among identical lines, which one changed is the diff's pick. From then on the referee (rule 3) and a sync compare versions of one identity, never positions or bytes: a line new to the upstream applies; two deletes agree, and the incoming one applies (rule 3e, R10.3); of two inserts at one place the upstream's comes first; an applied version is placed after the nearest line before it that both sides hold. A version of a line the upstream holds keeps that line's place (R10.7). A line a take would put after the upstream's unfinished last line (no final newline) collides with it and the upstream wins; agentfs never adds a newline no program wrote (the owner, R10.4: "collide"). An unfinished line a take would put in front of a line the upstream keeps collides with that line and the upstream wins (R10.8). A take is a landing or a transaction's commit into its fork, which is the transaction's upstream: every landing rule applies there, for every file, open or not (R10.5, R10.11; the owner, 2026-11-12: "A"), and the referee is given no direction to tell the two apart. Until the upstream decides, a sync hides the upstream's unfinished last line in front of the fork's undecided line (R10.6) and the upstream's lines behind the fork's undecided unfinished line (R10.9). | Choice, asked for by the owner's "Go"; a transaction's commit landing under every landing rule approved by the owner (R10.5, R10.11, 2026-11-12: "A") | `r10_an_edited_line_keeps_its_place_before_an_append`, `r10_an_unfinished_line_before_a_kept_line_loses_whole`, `r10_an_unfinished_save_after_the_upstreams_last_line_lands`, `r10_an_append_after_a_finished_line_still_lands`, `r10_a_sync_hides_the_upstreams_unfinished_line_before_an_undecided_one`, `r10_a_sync_hides_the_upstreams_lines_after_an_undecided_unfinished_line`, `r10_an_insert_shifts_lines_without_changing_their_identity`, `r10_concurrent_inserts_at_one_place_keep_both_the_upstreams_first`, `r10_a_delete_against_a_concurrent_edit_the_upstream_wins`, `r10_a_move_is_a_delete_plus_an_insert`, `r10_repeated_identical_lines_align_by_the_diff`, `r10_a_line_after_the_upstreams_unfinished_line_collides`, `r10_an_append_over_the_synced_unfinished_line_finishes_it`, `r10_a_transactions_line_after_the_forks_unfinished_line_loses_whole`, `r10_a_transactions_unfinished_line_before_a_kept_line_loses_whole`, every random run (`placed_and_unlinked`, `no_joined_lines`) |
| 11 | *Choice:* a file's identity is fixed at create and kept by a rename (as an inode); its path and existence are its name line, decided by rule 3 like any line: a rename is a new version, an unlink a deleted one, a rename-over both in one save. Coupled with the content, the upstream winning: an unlink loses whole if the upstream has a live line its writer never saw; an edit of a file the upstream unlinked loses, all of it; a rename and an edit both apply (the edit follows the file); two files renamed to one path, the upstream's keeps it; until the upstream's queue decides that, a sync into the fork keeps the fork's own name and shows the upstream's file under the name it has in the fork (its previous name; a file the fork never had is not shown), so a tree never shows two files at one path (finding 11, a choice recommended on 2026-11-04 without objection); on a chain (the upstream then gave that previous name to a third file) the same rule applies again, each file showing its name in the fork until no two clash (*choice*, the same rule's reading, review of `d552b3d`, P1-1). A rename-over is one save holding both name lines, so it applies or loses whole by rule 3e, with no rule of its own: the path its unlink half would free is no claim against its rename half, so when the unlink loses, the rename loses with its change (`By::Whole`, finding 25). A create (`O_CREAT` of a new path) makes a new identity at once, one save of its name line, with no lines; its content is a later save. The atomic save (git-model.md §7): a rename-over from a file new since its create (an unborn identity whose name version is still its create's, never renamed; read from git, so it does not depend on whether the upstream has taken the create yet: finding 21) is a rewrite of the replaced file with the new file's bytes: the replaced file keeps its identity and merges per line, and the new file ends. A file created and ended inside one change (a transaction's atomic save) changed nothing anyone sees: none of its versions are in the change. Objects apart from identities (git-model.md §7): an open holds an object (the inode), fixed at open; a rename moves it, an unlink or a rename-over leaves it named by no path, an atomic save moves the new file's object to the replaced path; a close saves to the file its object is named by, and an open no path names (an orphan) saves nothing: its calls are dropped with an `OrphanDropped` event (writer, path, bytes). An orphan has no file open, so no take waits for it. | Choice, asked for by the owner's "Go"; creates, objects and the atomic save are choices (review point 3) | `r11_an_unlink_against_a_concurrent_edit_the_upstream_wins`, `r11_an_unlink_after_the_sync_wins`, `r11_a_rename_and_a_concurrent_edit_both_apply`, `r11_concurrent_renames_the_upstream_wins`, `r11_two_renames_to_one_path_keep_the_forks_name_until_decided`, `r11_a_chain_of_renames_to_one_path_keeps_every_previous_name`, `r11_a_rename_over_applies_or_loses_whole`, `r11_a_losing_rename_over_loses_its_rename_with_its_change`, `r11_a_rename_over_whose_rename_loses_keeps_the_replaced_file`, `r11_an_open_file_follows_a_rename_and_an_unlinked_one_saves_nothing`, `r11_a_create_lands_like_any_save`, `r11_an_atomic_save_keeps_the_files_identity_and_merges_per_line`, `r11_an_old_writer_after_an_atomic_save_saves_nothing`, `r11_an_open_on_the_new_file_follows_it_through_the_atomic_save`, every random run (`placed_and_unlinked`) |
| 12 | *Choice* (git-model.md §3, review point 1): every write call is in its tree's journal before it returns, and publication stays at close (rule 1). A crash of every agentfs process saves each open from the journal as its close would have, before any tree is served again, and the opens end with the mount; a save names its open (`Agentfs-Open: <n>`), so the replay never saves an open twice (a crash between a close's save and the journal dropping its records included). A take is one step (finding 49), so none is in progress at a crash, and neither is a `moved` hold or a live patch's verdict (rule 19): each is in its take's own step (R19.4), so a crash finds a live patch in the inbox, in flight (its fork made and its landing queued: the start judges it again by its own rule, R19.2) or judged, never part way. An at-start patch's verdict is a row step after its take (rule 18), so a crash can come between them; the next start records it from history first. An orphan's close records nothing in git, so a crash during it raises its `OrphanDropped` event again (events are at least once). A crash first rolls back every open transaction (R5: "a failure is an implicit rollback"; R5.3, the owner's pick): an open in one ends unsaved, as at a rollback, and the calls it deferred apply, in order, before the replay. The object table is journaled with the calls that move objects and rebuilt from the journal, never by file identity, so a dead handle stays an orphan; open numbers never repeat across restarts (git-model.md §3; the review of 2026-11-04, P1-d and P2-e). The model's crash is a process death: every journaled call and the object table survive; power loss before an `fsync` is not modelled. | Choice; AGENTS.md principle 1, no dated owner quote | `r12_a_crash_saves_every_open_from_the_journal`, `r12_a_crash_during_a_close_saves_the_open_once`, `r12_a_crash_rolls_back_an_open_transaction`, every random run (`crash_checked`; crashes come more often while a transaction has a file open, and CI's seeds assert that some do), `r19_a_crash_after_a_moved_hold_leaves_one_verdict_no_fork_no_entry`, `r19_a_crash_after_a_live_landing_leaves_it_landed_once`, `r19_a_crash_with_the_fork_open_judges_it_again_fast_forward_only`, `r18_a_start_records_a_taken_at_start_patch_from_history` |
| 13 | Metadata (`entries.rs`). A file's or a directory's metadata is one value: its kind (file, link or directory), mode bits, owner and group; history records no file times. `chmod` and `chown` (`World::set_meta`) write a new value, one commit. At the upstream's queue the change's value lands when the upstream holds the value its writer saw (in its first parent) or the same new value; otherwise the upstream wins and the change loses whole (rule 3e), recorded as `metadata`, naming the entry, the change's value and the upstream's. Being there or not is part of the value, so an unlink loses to an unseen `chmod`, and two trees making one directory with one value agree. Metadata follows a file's identity, so a rename and a `chmod` both apply; an atomic save (rule 11) carries the new file's metadata. A sync keeps the fork's undecided values, as it keeps undecided lines (rule 3d). A consequence, not a rule of its own: a value is compared, not its history, so an upstream that went from the seen value to another and back counts as unchanged and the change lands, and an unlink lands over an unseen `chmod` that was undone. *Choice:* the layout: `meta.<identity>` beside the file's blob, there only when the value is not the default (`file:0644:0:0`), and `dir.<path>` per directory (`/` written `%2F`); the root directory has none. | Approved by the owner (R13, 2026-11-18: "Yes"); the layout is a choice | `r13_a_chmod_lands_over_the_value_it_saw`, `r13_concurrent_chmods_the_upstream_wins_and_the_change_loses_whole`, `r13_the_same_new_value_agrees`, `r13_a_rename_and_a_chmod_both_apply`, `r13_an_atomic_save_carries_the_new_files_metadata` |
| 14 | Directories. A directory is its path, with no identity (`World::mkdir`, `World::rmdir`, one commit each); an empty one is kept. A directory's rename (`World::rename` of a directory) is one change: each file under it a new name version (rule 11), each directory under it moved. At the upstream's queue a change loses whole, recorded as `directory-not-empty`, when it removes or moves a directory under which the upstream has an entry its first parent lacks, or moves a directory (with entries) onto a path where the upstream has an entry its first parent lacks; and, recorded as `directory-gone`, when it puts an entry into a directory the upstream no longer has, unless it made that directory. A sync keeps the fork's undecided directory changes and every directory one of its undecided entries needs, until the upstream's queue decides; a decided upstream `rmdir` or rename then reaches the fork. *Choice:* an entry onto a path where the upstream has an entry of the other kind its writer never saw (a file where a directory is) loses whole as `directory-not-empty`. | Approved by the owner (R14, 2026-11-18: "Yes"); the other-kind clash is a choice | `r14_two_trees_make_one_directory_and_agree`, `r14_an_empty_directory_is_kept`, `r14_renaming_a_directory_moves_everything_under_it_whole`, `r14_removing_a_directory_the_upstream_filled_loses_whole`, `r14_moving_a_directory_the_upstream_filled_loses_whole`, `r14_moving_onto_a_path_the_upstream_filled_loses_whole`, `r14_a_create_into_a_directory_the_upstream_removed_loses_whole`, `r14_a_sync_keeps_the_directory_of_an_undecided_entry`, `r14_an_upstream_rmdir_reaches_the_fork` |
| 15 | Symbolic links. A link (`World::symlink`, one commit) is a file whose bytes are its target and whose kind is a link; every file rule applies, so of two concurrent retargets (each an atomic replace) the upstream's wins, and replacing a file by a link keeps its identity and changes its kind (rule 13). | Approved by the owner (R15, 2026-11-18: "Yes") | `r15_a_link_is_a_file_whose_bytes_are_its_target`, `r15_concurrent_retargets_the_upstream_wins`, `r15_replacing_a_file_by_a_link_changes_its_kind` |
| 16 | Database groups (`groups.rs`, `world/points.rs`). A group is a database and its journal files; its kind `sqlite` names its members (`<db>`, `<db>-wal`, `<db>-journal`, a super-journal `<db>-mj*`, one name in the model: `-mj1`) and a `-shm` that is never recorded. A group exists from its first member file; a point that finds no member removes its records (the group is unadopted). A member is an ordinary file of its tree: a write is in the file at once for every open (no close-to-open: R1.1 and rule 12 govern tracked files), and history records it only by points (R16). A point is every recorded member's bytes at one instant, one commit (`Point by <writer>`) on its tree's head naming one writer, made before the call that triggered it returns, at every trigger of the table below, none dropped or folded (R16.1); a trigger with nothing changed since the group's last point makes none (that point holds the instant, as R8.2's save of nothing commits nothing). A group is one version, its point's: at the upstream's queue a change's point lands when the upstream still holds the version its writer saw (its first parent's) or the same one, else the upstream's wins whole, recorded as `group`, the fork's point kept under its collision ref; a sync keeps the fork's undecided version, as it keeps undecided lines (R16.2). A group is one lock key, `group:<db>`: a take writing any member waits until no member of it is open in that tree, and a member's open or close is such a write-open (R16.3). A fork starts from a point taken at its step (R16.4). A member joins no transaction. *Choice* (0.3 of the slice pages): a rename between a tracked file and a member, or a member and a `-shm`, and a `link(2)` of or onto a member, fail with `EXDEV` and change nothing, as across the untracked area; a rename between two members' names moves the member, a point after it; across two groups it is one point commit holding both, which lands or loses whole with every group it holds (rule 3e; "Whole seems best"). *Choice:* a member's unlink that leaves none of its group open is the group's last close. In rollback-journal mode no point of any kind is made while the group's `-journal` is in use, except before another writer's change and at a rename across two groups; the journal leaving use is the commit, one point per transaction (R16.1, the owner, 2026-12-01: "A makes sense"). *In use* (A1', a design choice, revisable) is read as SQLite reads it: with no member of the group open the journal is not in use; at an open with none open it is in use when it is not empty and its first byte is not zero (SQLite's hot-journal byte test); it enters use at a write to it, and leaves use at its unlink, its cut to nothing, or a write that makes its first byte zero (`delete`, `truncate`, `persist`, EXCLUSIVE locking; at `synchronous=FULL` the header's magic is written zeroed first, which is a write to a journal already in use). A fork made while in use starts from the group's last point, what SQLite recovers to. A crash keeps only bytes: the restart's recovery point holds every group whose members differ from its head's point, whole, and names the volume (`agentfs`), since member writes are not journaled and no one knows who wrote them. A take into a tree is a change of no group there. | Approved by the owner (R16 to R16.4, 2026-11-30: "yes, im good with this proposal"; one point per rollback transaction, 2026-12-01: "A makes sense"); the triggers' moments, `EXDEV`, the unlink's last close, the layout, `POINT_AFTER`, "in use" (A1'), the volume naming a recovery point, one commit for a rename across groups, and a trigger with nothing changed making no point are choices | `r16_a_member_is_an_ordinary_file_recorded_only_at_points`, `r16_a_rollback_transaction_makes_one_point_at_the_journals_unlink`, `r16_a_truncate_mode_transaction_makes_one_point_at_the_journals_cut`, `r16_a_crash_mid_transaction_restores_the_hot_journal_beside_its_database`, `r16_a_wal_commit_is_one_point_at_its_fsync`, `r16_a_write_by_another_writer_makes_a_point_first`, `r16_the_last_close_and_enough_bytes_make_points`, `r16_a_crash_makes_a_recovery_point`, `r16_a_shm_is_never_recorded`, `r16_rename_and_link_across_forms_fail_with_exdev`, `r16_2_a_forks_point_lands_whole_over_an_unchanged_group`, `r16_2_both_changed_the_upstreams_group_wins_whole`, `r16_3_a_landing_of_a_group_waits_for_its_last_member_to_close`, `r16_3_a_sync_of_a_group_waits_for_the_forks_member_to_close`, `r16_4_a_fork_starts_from_a_point_taken_at_its_step`, `r16_1_no_point_of_any_kind_while_the_journal_is_in_use`, `r16_1_a_full_transaction_is_in_use_from_its_zeroed_header`, `r16_1_a_persist_transaction_makes_one_point_at_its_header_zeroed`, `r16_1_exclusive_locking_makes_one_point_per_transaction`, `r16_1_a_hot_rollback_at_open_makes_one_point`, `r16_1_another_writer_inside_a_transaction_points_first`, `r16_2_a_sync_keeps_the_forks_undecided_point`, `r16_2_r_db_the_upstream_wins_whole`, `r16_2_a_loss_needs_a_version_the_writer_never_saw`, `r16_a_rename_across_groups_lands_whole`, `r16_a_rename_across_groups_loses_whole`, `r16_a_tracked_rename_onto_a_member_name_fails_with_exdev`, `r16_a_recovery_point_holds_every_group_whole_named_by_the_volume`, `r16_a_first_file_then_a_kill_is_recorded_at_recovery`, `r16_a_point_with_no_member_leaves_the_group_unadopted`, `r16_a_super_journal_is_recorded`, `r16_a_point_inside_a_transaction_commits_on_the_forks_branch_at_once`, `r16_a_transactions_rollback_keeps_a_members_point`, `random_interleavings_groups` |
| 17 | Nested repositories (`nested.rs`). A git repository inside a tree is recorded like any file (R17). A file created inside a `.git` is kept whole (R17.1): its bytes are one line, made empty at its create, so each save is one new version of it written over the version its writer saw, and rule 3 judges that one line: it lands over the upstream's version, or the whole file loses to it, never merged by lines; a file moved into a `.git` keeps its lines. The model saves at close, so a renamed file's content is in history before its rename (R17.2). A git directory is a `.git` (the component exactly, as git names it on Linux) or a bare repository, a directory holding `HEAD`, `objects/` and `refs/` in either snapshot judged (the tree's root among them); the innermost one above a path judges it, so a submodule's `.git/modules/<name>` judges its own files. Under its `objects/` a delete never lands and never syncs (R17.3): a landing keeps the upstream's object, a sync keeps the fork's own delete and its own object the upstream lacks. A lock (`*.lock`) anywhere in it and a temporary object (`objects/**/tmp_*`, `.tmp-*`) never land and never sync (R17.4): each tree keeps its own; a lock renamed onto a path that crosses lands as the file there. A new fork never holds one (R17.4, `World::without_locks`): when its upstream's head holds a lock or a temporary object, the fork's first head is one `Sync` commit by `agentfs` on that head holding each such file unborn, as the fork never had it, and a sync shows the upstream's file once it is where it crosses. A fork sees its own commit (finding 53): a sync keeps a file the fork made at a lock, its own bytes at its own name, while any version of it (its name's or its line's) is undecided, even where the upstream made the same name; the upstream's file there, which the fork never had, stays hidden while a kept file holds its path, as rule 11's names hide it (`World::crossing_sync`; the checker's one copy is `keeps_its_own`). *Representation:* the model's files are fixed slots, so "the fork never had file `g`" is spelled as `g`'s root record, unborn; the `one_writer` excuse (a one-parent `Sync` commit by `agentfs` adding exactly that unborn root record of an unborn path) and `crossing_sync`'s clause (a file the fork holds unborn shows the upstream's once it is where it crosses) are that spelling of absence, as a new file the upstream made reaches a fork that never had it, and cover nothing wider. The invariants except exactly these files (`check.rs`, `excuse: R17.1`, `R17.3`, `R17.4`). | Owner (2026-12-03, "that generally sounds correct"; a new fork's locks, 2026-12-04: "ok"; a fork sees its own commit, 2026-12-04: "ok"); *choice:* the one-line whole file, a fork's own object delete kept at a sync | `r17_a_nested_repositorys_files_are_recorded_like_any_other`, `r17_1_*`, `r17_2_*`, `r17_3_*`, `r17_4_*`, `f53_a_forks_own_ref_shows_its_own_bytes_until_its_rename_lands`, `random_interleavings_nested` |
| 18 | Patches and reverts (R18). A patch or a revert is a fork's one change made at the commit it was written against, landed whole by rules 3 and 3e; a lost one stays in history. A fork made at an old commit decides as a fork made when the head was that commit whose sync was not taken before its save, which the model ran before it had patches. Since rule 19 the model has them (`patches.rs`, `World::submit_patch`): a producer's commit on a commit of the root's line, taken by a run as a keyed fork of the root (`refs/heads/patch/<n>`) whose landing queues in the root; an at-start patch lands only at a start (`World::start`), after what is queued lands, judged whole like any fork, held `conflict` when its change lost. As built (patches.md), its take ends its fork and leaves the queue, and its verdict comes in a row step after (`TreeStep::Record`), which reads it from history: landed, naming the root's commit that brought its tip, or held `conflict` when a collision ref keeps the tip. A crash between the two leaves a take with no verdict; the next start records it from history before it judges anything else, so a replacement pushed meanwhile is never landed. `World::replace_patch` is `patch submit --replace N`: a new tip for a number none of whose tips landed, judged afresh; the row keeps each verdict by number and tip (`refs/patches/<n>/<tip>`). The library's `create_at` makes the fork at the commit; its test shows the same snapshot and collisions as the model's equivalent. | Owner (2026-12-04, "ideally, patches are just a kind of a fork") | `r18_a_change_made_at_an_old_base_keeps_the_agents_lines`, `r18_an_at_start_verdict_comes_in_a_row_step_after_its_take`, `r18_a_start_records_a_taken_at_start_patch_from_history` |
| 19 | Live patches (R19 to R19.4; `patches.rs`). A producer's patch whose tip carries `Agentfs-Land: live` lands while the volume serves, whole, only as a fast-forward of the root from its parent: the live run (a `TreeStep::Apply` while the root serves) takes the next patch in number order as a keyed fork made at its parent and queues its landing in the root; its take, if the root's head is the patch's parent, moves the root to the patch's own commit, judging no line, and if a client of the root has one of its files open for writing it waits like any landing (rule 9). If the head is anything else, the take holds it `moved`: one step removes its entry, ends its fork and records its verdict naming the head found, writes no file and locks nothing (R19.1). A take that began to wait, the head then its parent, stays waiting when the root moves; the close wakes it, and that take holds it `moved`. A held patch is never judged again for its tip; `World::replace_patch` gives its number a new tip, which the live run takes like any patch. The expected root is the parent, read from the tip's trailer at every take, so a fork a crash left open is judged again on the same terms (R19.2). A run judges in number order; the live run stops at the first at-start patch it has not judged, so no later patch overtakes it, and a start judges each patch by its own rule (R19.3). A live patch's verdict, landed or `moved`, is recorded in its take's own step, with the entry's removal and the fork's end (R19.4); an at-start patch's comes in a row step after its take (rule 18). The model's verdicts are refs (`refs/patches/<n>/<tip>`), its inbox `refs/inbox/<n>`; the take is one step, so the library's refusal of a fast-forward whose head moved after its decision (`HeadMoved`) is the order "applied on its parent, then the root moved, then the take". | Owner (R19, 2026-12-23, asked as an absolute requirement: "Land live when the bridge asks"); R19.1 to R19.4 approved by the owner (2026-12-23: "Yes: details + 1A, 2A, 3A") | `r19_lands_on_its_parent_as_a_fast_forward`, `r19_a_moved_root_holds_it_and_writes_nothing`, `r19_a_head_moved_after_the_decision_is_held_moved`, `r19_a_write_open_holds_it_then_its_close_moves_the_root`, `r19_a_rename_over_after_the_landing_replaces_it_and_history_keeps_both`, `r19_a_live_run_stops_at_an_at_start_patch`, `r19_a_live_patch_at_a_start_is_judged_by_the_same_rule`, `r19_a_crash_after_a_moved_hold_leaves_one_verdict_no_fork_no_entry`, `r19_a_crash_after_a_live_landing_leaves_it_landed_once`, `r19_a_crash_with_the_fork_open_judges_it_again_fast_forward_only`, `r19_a_moved_patch_replaced_on_the_new_head_lands`, `random_interleavings_live_patches` |

### Rule 16: when a point is made

Each trigger makes a point of its group in its tree, at the moment named (0.3 of the storage-forms slice pages,
"Event moments"): `writing` before the call's bytes change; every other call after its effect and before it returns.

| Trigger | Moment | The commit it catches |
|---|---|---|
| the `-journal` leaves use: its unlink, its cut to nothing, or a write that makes its first byte zero while in use (`World::unlink_member`, `World::member_truncate`, `World::member_write`) | after | a rollback-journal commit (`delete`, `truncate`, `persist`, EXCLUSIVE locking) |
| an `fsync`, `fdatasync` or `O_SYNC` write of a member (`World::member_fsync`); none while the `-journal` is in use | after | a WAL commit at `FULL`; a checkpoint; a database fsynced with no transaction open |
| the group's last close (`World::close_member`; a member's unlink or rename leaving none open) | after | the last state |
| a restart after a crash (`World::recover`, before any call): every group whose members differ from its head's point, named by the volume | after | the last state |
| a change by another writer than the group's change since its last point (in use or not) | before | none: a point names one writer |
| a fork made of the tree (`World::create_fork`); none while the `-journal` is in use | before the fork's base | the fork's base (R16.4) |
| a write that takes the bytes written since the last point past `groups::POINT_AFTER` (24 bytes, the model's scale of the engine's 64 MiB, docs/library/forms.md); none while in use | before (`writing`) | commits that never sync (`synchronous=OFF`; WAL at `NORMAL`) |
| a rename into or out of a group's names (`World::rename_member`); within one group none while in use | after; across two groups one commit holding both | the new membership |

A trigger whose group is as its last point holds it, its members and their bytes, makes no point, whatever calls
were made since (R16.1, by R8.2's save of nothing: `r16_a_group_as_its_last_point_holds_it_makes_none`). The engine
also compares what the model has not: that each member is the same file, its mode and owner, and that the last point
is built; where one of them differs it makes the point.

The model has no clean stop: a stop's point is the library's (DB2). Points per transaction at `synchronous=FULL`,
each a scenario:

| Mode | Points | Scenario |
|---|---|---|
| rollback (`delete`): journal written and fsynced twice, database written and fsynced, journal unlinked | 1, at the unlink, the database alone | `r16_a_rollback_transaction_makes_one_point_at_the_journals_unlink` |
| rollback (`truncate`): the same, the journal cut to nothing | 1, at the cut, the database beside the empty journal | `r16_a_truncate_mode_transaction_makes_one_point_at_the_journals_cut` |
| rollback (`persist`): the same, the journal's header zeroed and kept | 1, at the zeroing write | `r16_1_a_persist_transaction_makes_one_point_at_its_header_zeroed` |
| rollback, EXCLUSIVE locking: the journal kept, its header zeroed at each commit, unlinked at the close | 1 per transaction | `r16_1_exclusive_locking_makes_one_point_per_transaction` |
| rollback (`delete`) whose header's magic is written zeroed first and set after the first fsync | 1, at the unlink | `r16_1_a_full_transaction_is_in_use_from_its_zeroed_header` |
| a hot journal rolled back at the next open (after a crash) | 1, at the journal's unlink | `r16_1_a_hot_rollback_at_open_makes_one_point` |
| WAL: a commit's log fsync | 1, the log beside the database | `r16_a_wal_commit_is_one_point_at_its_fsync` |
| WAL: a checkpoint's database fsync | 1 | `r16_a_wal_commit_is_one_point_at_its_fsync` |

While the `-journal` is in use no trigger fires (`r16_1_no_point_of_any_kind_while_the_journal_is_in_use`) but
two, each a call SQLite's locks never make inside a transaction: another writer's change points first (R16.1, one
writer: `r16_1_another_writer_inside_a_transaction_points_first`), and a rename across two groups points both (rule
3e). The last close and a crash's restart are never in use (nothing is open): a recovery point taken while a
transaction was in flight holds the hot journal beside its database, which SQLite rolls back to the transaction's
start on open, so it restores the last committed state
(`r16_a_crash_mid_transaction_restores_the_hot_journal_beside_its_database`).

## What must always hold

Checked after every step, in every scenario and random run (`check.rs`). They hold
for the modelled executions (the scenarios and the seeds run): evidence about these rules, not a proof, and
nothing about what the model leaves out (below).

| Invariant | Check |
|---|---|
| No tree silently loses a change: every version that reached a tree is still its line's version there, or replaced by a version written over it, or a delete that agrees (R10.3) with a delete of it, or of a version written over it, that entered that tree or one upstream and no collision names lost, or named lost by a collision in that tree or one upstream. | `no_silent_loss` |
| No stale version reverts a newer one, unless a collision decided against the newer one: its lost version and winner really collided (a lost unlink gives the file back), or it is a line of a change that lost whole because another of its lines really collided (rule 3e: a losing save's clean line goes back to the upstream's). A version lost by no real collision of its change is still a stale revert. | `no_silent_loss` |
| No flip-flop: a version, once replaced in a tree, never shows there again, unless a collision decided against the version replacing it. | `no_flicker` |
| The upstream's version wins every collision, decided only at the upstream's queue: read from git, the result is that tree's own landing (or transaction) commit and the losing commit was made in a fork below it; the result holds no lost version, keeps the tree's own version of every lost line and holds every winner; the two versions really collided (for a file rule, at least one pair; for a line lost only with its change, a real collision of that change); the losing commit stays reachable under its ref; and the decision is in git: the take's own result commit holds it (a trailer `Agentfs-Collision` per record), and that commit's `Agentfs-Tree` names the tree it belongs to (R5.1, R9.9). | `upstream_wins` |
| Every patch (rules 18 and 19), read from its refs in git, is in the inbox, in flight (its keyed fork at the tip its entry lands, and that entry queued, with no verdict for the tip) or out of flight, never part of one; a verdict, kept by number and tip, never changes; a new verdict comes only once every earlier number has one, so no live patch is judged past an earlier at-start one; a live patch is never held `conflict` and an at-start one never `moved`; no live patch reaches the root's history without its verdict. Across each step: a live patch's verdict is recorded in the step that took its entry, and only then (R19.4); an at-start patch's take records none, and its verdict comes only in a start's row step, which changes neither the root nor its queue and matches history (landed naming the root's commit that brought the tip, or held `conflict` when a collision ref keeps it and that commit wrote nothing); an apply step makes the fork of the lowest patch not judged, never while a tip of it was taken with no verdict, and while the root serves only a live one; a live patch lands only as the root's move from its parent to its own commit, its verdict naming that commit; a `moved` hold finds a head other than the parent, names it and leaves the root as it was, and a live patch whose parent is not the head never begins to wait for an open file (R19.1); an at-start patch is taken only at a start, the root's next commit bringing its tip whole or, lost, writing nothing; a start serves only with the root's queue empty and every patch judged. | `expect_held` |
| No partial save or transaction ever reaches an upstream: each change a take judged lost (named by a collision of that take) or won, never both; every version its own edit set (read from git) is, if it lost, absent from the take's result and named lost, and if it won, in the result (or a version written over it). | `changes_whole` |
| Each take's change and whether it won, re-derived from git alone, match the model's record (`Landed`): the harness rebuilds every tree's landing queue from the branch moves it observes, reads which change a take judged (the second parent or the fast-forwarded commit), and the losers from the collision refs that step created; a change won or lost, never both; a take whose change lost leaves the tree unchanged; every new collision ref belongs to a take. | `interleavings.rs` `gitledger` |
| A sync records no collision, and carries the upstream's head as it was when its take ran (read before the step, not from the model's record), or under P2 one of that head's first parents (`prefix_cut`). What the upstream had decided then is read from git: its history. | `step_checked`, `syncs_deliver` |
| Every sync delivers the upstream's decided version: the fork holds the upstream's version of every line except its own versions the upstream's queue had not taken when the sync's take began, or had taken only in takes whose result commit is not in the commit a prefix sync delivered (P2, read from git), and the name of an upstream's file at a path the fork's own undecided rename holds (finding 11); it drops none of the upstream's lines. | `syncs_deliver` |
| Nothing else waits: every close and commit returns at once; every queue step takes its queue's first entry and leaves the rest in order, or records that it waits. | `interleavings.rs` `take` |
| No sync or landing writes a file open for writing in that tree, or one it did not lock. | `step_checked` |
| A landing, taking or waiting, locks every file its changes touch, a losing change's included, read from git (not only what its plan writes): a take's in `step_checked`, a waiting one's in `locks`. No lock outlives its holder (any tree's client, its transaction, a tree); every lock wait ends on an event: a waiting take waits only while one of the files it waits for is still open for writing; none is left once writes stop. | `step_checked`, `locks`, `check_converged` |
| No program's call ever waits (owner, 2026-11-04: none on a waiting landing; 2026-11-08, finding 49: a take is one step, so none on a take): every handle the model keeps is an open the harness saw made or a path call it saw a transaction defer (R5.3); judged by the harness's own record, not the model's; the model's own reading too (`locks`). Cooperating programs therefore never deadlock (finding 24, `r9_cooperating_programs_never_deadlock`). | `interleavings.rs` `Oracle::no_call_waits`, `locks`, `run_all` |
| A sync never delivers past the first change to an open file (P2, owner, 2026-11-04): what a sync delivers is the upstream's head or one of its first parents, read from git, so it delivers the upstream's commits in order and none after its cut; its take overwrites no file open for writing in the fork (so no change to an open file is delivered); and if it holds commits back, the first it holds back touches an open file (its own change or a collision record in it names the file, and its version differs from the fork's: a necessary condition, since the fork may keep its own undecided lines over it). Across the CI seeds a sync delivers a prefix and holds the rest back. A decision reaches a fork only with its commit (causal order): `no_silent_loss` and `no_flicker` accept a move by a collision only once it is delivered, read from git (the upstream's commit carrying it, its result for the upstream's own, the upstream's commit that carried the losing change up for one further up, is reached by a commit a sync delivered into the fork, or the upstream's head no longer reaches it). | `step_checked` (`prefix_cut`, and the take's write), `delivered`, `run_all` |
| A transaction ends as the program was told, whole, judged on its one commit T read from git (the fork's head, or its merge's second parent): T has one parent, the commit the transaction began at, names in its `Agentfs-Open` trailers exactly the opens it staged a save of, in order, and sets only versions the transaction staged; a committed one has every version of T in the fork and no collision; one that lost has none of T's versions in the fork, a real collision, and every version of T named in the answer and by a collision; an empty one made no commit and staged nothing, or its index holds begin's bytes and names; rolled-back ones, a crash's included, leave no version in any tree or history (bytes a program read and writes back later are its new write, rule 8). The harness's own leg: T holds the bytes the oracle says the program staged, and its parent is begin as the transaction's ref held it. | `transactions_end_as_told`, `discarded_leave_no_trace`, `interleavings.rs` `oracle_txn_commit` |
| No commit before a transaction's commit (R5.5): while it is open, its ref `txn/<n>` holds the commit it held when first seen, and no commit names a transaction's branch or an open transaction's cause; each staged save meets rule 10's alignment and rule 8's `O_APPEND`, read from the index before and after it; T passes `save_aligned` against begin. | `transactions_frozen`, `one_writer` |
| R5.3: while a transaction is open, no save reaches its fork on a file it has staged, read from git; each deferred call is the harness's own (its reading of a transaction's files, from git and its object table), applies in that order once it ends, and the fork then holds the oracle's bytes; a deferred call lives only behind its open transaction. | `transactions_undisturbed`, `locks`, `interleavings.rs` `Oracle::defers`, `apply_deferred_checked` |
| Every change traces back to one writer. | `one_writer` |
| An append writes over no line, unless it finishes a partial last line: read from the save's blobs and the byte calls its program made (recorded as made, not the replay's output), the appends after a save's last other call wrote the file's tail; in a save of appends only, every line starting in those bytes is a new line after every line of the upstream, and a line the appends finished starts with the partial line's bytes and is the upstream's last line, one version on. Any other save is a rewrite (R8.3). | `appends_exact` (in `one_writer`) |
| A save's line map is a valid alignment, read from its blob and its first parent's alone: every line identity the upstream holds is still there, in the same order, unchanged or one new version written over the upstream's; every other line is new and live. | `save_aligned` (in `one_writer`) |
| Bytes: an independent oracle (the harness's own byte array per tree, per open transaction and per file, and each open's calls, updated by the same calls by its own byte code) says what every close saves: the model's save holds exactly those bytes, or nothing if the file was unlinked meanwhile; after every step but a referee's (a queue step, a transaction's commit), every tree holds the oracle's bytes, and a take changes only the tree it finished in. | `interleavings.rs` `Oracle`, `close_checked`, `take` |
| Rule 10's placement and rule 11's unlinked file, read from git in every take: a new line a winning change added goes after the nearest line before it in the change's file that the result holds, past only lines the change never saw, and no line the upstream added that the change never saw directly follows it (of two inserts at one place the upstream's comes first); a change that edits a file the tree had unlinked (and does not unlink it too) loses, by a file rule. And no take, a transaction's commit included, leaves a line after the upstream's unfinished last line (R10.4, R10.5). Across the CI seeds both really happen. | `placed_and_unlinked`, `interleavings.rs` `run_all` |
| A take writes no file open for writing in its tree or in that tree's open transaction (rule 9, R9.18), judged by the harness's own reading of the opens (its object table, each file named in its own target), not by the model's locks. | `interleavings.rs` `oracle_locks`; `step_checked` and `locks` read the model's `write_open` |
| No tree and no open transaction shows a joined line: in every file at every head, read from git, only the last live line may lack its newline (R10.4, R10.5, R10.6, R10.8, R10.9, R10.11). | `no_joined_lines` |
| Progress, P1: a queue step acts on the first entry no earlier waiting entry (or one waiting behind it) shares a file or a source with, the files read from git (a landing's own changes, a sync's every file its tree and the upstream's head differ in), and takes it alone; a landing waits only when one of its own change's files is open (the harness's own object table), so a held file holds back only the saves that touch it; an entry free to go is offered as a step, so an unrelated change never waits on another file's writer; read from git alone, no take ever takes a fork's commit ahead of an earlier one of the same fork. | `step_checked`, `locks` (`p1_first`), `interleavings.rs` `take`, `gitledger` |
| Objects: every close saves what an independent object table (the harness's own: each file's object per target, each open's object, moved by its own reading of each path call) says: the bytes of the live file its object is named by, or, for an orphan, nothing and exactly one `OrphanDropped` event naming its writer, path and bytes; across the CI seeds atomic saves and orphans really happen. | `interleavings.rs` `Oracle`, `close_checked`, `dropped` |
| Journal: every save from an open names it, once; no open is saved twice across all history, crashes included; after a crash every granted open's calls are in the trees, as the byte oracle closes them, and no open survives. | `one_writer`, `interleavings.rs` `crash_checked` |
| A rename-over applies whole: a file unlinked by one has the renamed file at that save's name or a later one (in a fork, unless the name it holds for that file is not its upstream's, or is a fork's version its upstream has not taken: finding 17). | `rename_overs_whole` |
| Every losing change is replicated, eventually, and stays: once the mirror's push (`service::Step::Push`, its own step, never part of a take) has drained, the commits of the mirror's root history hold exactly the run's collisions, each in its result commit, and each is read on the mirror alone: its collision ref names the losing commit, and each lost version is in it and was written by a commit naming that version's writer. | `losers_pushed` (in `check_converged`) |
| The mirror's push timing (*choice*, git-model.md §4): the mirror (`mirror::Mirror`, outside `World`) reads tree history's moves (`world::TreeMoved`), and whenever it lacks the local root's tip or a collision ref, a fork's included before that fork ever lands, the history service lists its push; after the push it lacks none. Read from git on both sides, not from the mirror's own record. | `mirror_current` (after every step), `step_checked` (after a push) |
| Trees converge when writes stop: every fork equals its upstream, its directories and metadata included. | `check_converged` |
| D1 (rule 14): in every live tree, read from git, every entry's parent is a directory of that tree, and no path names two entries. | `d1_entries` |
| Rules 13 and 14 whole (rule 3e), read from git: a take whose change won writes exactly the records of directories and metadata the change wrote against its base; one that lost writes none. A loss by rule 13 or 14 has its cause in git: for `metadata`, the change's value and the upstream's differ, and its writer saw neither; for `directory-not-empty`, the upstream had an entry there its first parent lacked; for `directory-gone`, the upstream lacks the directory its first parent had. On the mirror, its losing change holds what it lost. | `entries_whole`, `upstream_wins` (`entry_lost`), `losers_pushed` |
| Full lineage, read by ancestry alone: a tree's history reaches every change it took, won or lost. Across the CI seeds, changes really lose whole with clean lines in them. | `full_lineage`, `interleavings.rs` `run_all` |
| G1 (rule 16): a point is one instant: the members a point holds, read from git, are exactly the recorded members of its group in its tree at its moment, by the checks' own member oracle (each tree's names and bytes and each open, updated from the group calls as made, `World::group_calls`, by the checks' own byte code; read from git only after a take wrote the group). Its moment is `writing`'s (before the call's bytes) when it names another writer than the call's of a group the call changes, else after the call. | `g1_point_is_one_instant` |
| G2 (rule 16): no commit holds part of a group or a `-shm`: in every commit a tree's head reaches, read from git, every member record of a group names the group's version, the group's record lists exactly the members recorded with their lengths, and no `-shm` is recorded. | `g2_no_part_of_a_group` |
| G3 (rule 16): every trigger the oracle finds due (by its own byte count, writers, opens and journal use) is covered by a point at its moment: before the call, another writer's change or bytes past `POINT_AFTER` not in use; after it, the journal leaving use, an fsync not in use, the last close (a close, or a path call leaving none open), a rename (both groups in one commit across two, else not in use), a fork's step not in use, a recovery (every group): when the call returns, its tree's head holds the group's members as the oracle has them. | `g3_every_trigger_covered` |
| G4 (rule 16): a point names one writer: every change of its group in its tree since the group's last point, by the oracle's record of who made each call, is its writer's; a recovery point names the volume (`agentfs`), which made it. | `g4_point_one_writer` |
| G5 (rule 16, R16.2), read from git: at each landing, each group the change made a point of lands iff the upstream before the take held the version the change's first parent held (its writer saw it) or the change's own; else a `group` collision names the change's version lost and the upstream's won, and the result keeps the upstream's. No group collision without that cause. | `group_upstream_wins` |
| G6 (rule 16, R16.2), read from git: at each sync into a fork, a group whose version in the fork is one the upstream has not decided (no commit of the upstream's history holds it from the fork's lineage) keeps it; a removal (a point with no member, no version) is such a version, so an undecided removal keeps the group absent. | `group_sync_keeps_undecided` |
| G7 (rule 16; principle 1, R16.1 "none dropped"): after every step, in every live tree, each group none of whose members is open there is recorded: its members as the oracle has them (names and bytes) equal its head's point. | `group_recorded` |
| G8 (rule 16; R16.1, "A makes sense"): no point of a group while its `-journal` is in use (by the oracle's own reading), except before another writer's change and at a rename across two groups; at most one point of a group after one call; no point with nothing changed since the last, but a recovery's; no point of a group whose last point holds the same members and bytes, but one of two at a rename across them. | `group_one_point_per_transaction` |
| G2 widened and rule 3e for groups: no commit holds a tracked file at a group's name; a change holding points of two groups lands or loses whole with every group and line it holds. | `g2_no_part_of_a_group`, `changes_whole` |
| R16.3: a take that writes a group into a tree (a move no group call made whose group version differs, read from git) holds no open member of it there, by the oracle's opens. | `group_locks` |
| Groups converge when writes stop: no member is open, and every live tree holds the root's version of each group. | `check_converged` |
| No clock is read: the same calls with every commit dated before its parents decide the same trees. | `r2_no_clock_commit_dates_decide_nothing`, `random_interleavings_commit_dates_decide_nothing` |

The checks' record of who saw what (`Lineage`) is read from the version records in git's blobs, which the model
wrote (the save's replay, and the rename and unlink paths for a name version), so on its own it cannot see a wrong
alignment; `save_aligned`, `appends_exact` and the byte oracle are the checks that do not derive from the
replay. The random runs open files (a sixth with `O_TRUNC`) and make byte calls: `O_APPEND` writes, some of a
partial line; raw `pwrite`s at any offset, some past the end (a hole); split writes (a line's bytes in two calls)
and overlapping ones; `ftruncate`s shrinking and growing; and the byte calls a program makes for a line written in
place, inserted, deleted or moved (a third of the new lines repeating other lines' bytes: a blank or a brace), or
a whole-file rewrite of a read taken earlier (often stale by then). They close them, so takes wait for
write-opens, opens wait for takes, and two opens append to one file at once; they unlink files and rename them,
to new paths or over another file. While a take holds files in a tree, a client of that tree often opens, saves,
unlinks or renames a file the take's changes touch, mostly on a line in contention (one the take's change or the
tree's head set over the change's base, read from git), often removing it: the pattern the 2026-11-03 review found
by hand. While an entry waits, a client of that tree often opens, saves, unlinks or renames one of its files (each
open postpones it),
and a fork of that tree often saves a file it does not lock, followed by a queue step there (P1's overtaking). The root's clients die (a new one starts) as forks' clients do. They create files and make atomic saves (a new
file written and renamed over a file), half of them while an old writer of the replaced file stays open and
writes on; every agentfs process crashes now and then, half the time during a close, and more often while a
transaction has a file open. A client blocked in a call
that waits makes no other call until it returns (it may still die), as a program does. The random runs replay seeds 1 to
64 in CI (each record on its own hunk, and every record on a neighbouring git line). A second generator, `rounds` (CI: seeds 1 to 16), makes
many calls with no queue step between them, drained to convergence each round, so a change meets many others queued
behind it (it found findings 25 to 28; it went with the settings comparison and came back on 2026-11-05). CI's seeds
assert that takes really wait for write-opens and opens for takes. Half the time a write goes to the line a fork wrote last, so runs
often build "a fork edits over its own undecided line while its upstream writes it" (finding 8). Run more with `AGENTFS_MODEL_SEEDS=500`, or one with
`AGENTFS_MODEL_SEED=<n>`.

A third generator, `groups` (rule 16; seeds 1 to 64 in the sweep, its regression seeds by cover), makes database
groups' calls on the root and its forks, nested ones included, each checked: member opens that make a member,
writes at any offset (holes included), truncates (to nothing included), fsyncs, closes, unlinks, renames between two
groups' names and across forms (`EXDEV`), links (`EXDEV`), a tracked file's rename onto a member's name (`EXDEV`);
whole SQLite transactions in rollback mode (`delete`, `truncate`, `persist`, EXCLUSIVE locking, the header's magic
zeroed first, a hot journal rolled back at the next open), some cut by a crash or a fork's step while the journal is
in use, and in WAL mode (a commit, a checkpoint); runs of bytes past `POINT_AFTER`; saves of tracked files between
them; queue steps, so points land, lose whole and sync, and takes wait for an open member; client deaths; and
crashes, each followed, before any call, by every tree's recovery point (`World::crash`'s order). Its test is
`random_interleavings_groups`. Its floors, counted from the calls as made and git once a schedule completed, assert
points before another writer's change, at restarts (in a fork too), at forks' steps, at each call that ends a
rollback transaction (unlink, cut, header zeroed), past `POINT_AFTER`, at last closes and renames (one holding two
groups among them); rollback transactions in each journal mode whose journal left use at the call that should end
it, with a point there; WAL commits (fsync points of a `-wal`) and checkpoints (fsync points of a database whose point
holds its `-wal`); recovery points holding a `-journal`, and forks' steps while a journal was in use; groups lost whole; takes that waited for a group, and for its key alone;
and renames and links that failed with `EXDEV`. It makes no transaction: a member joins none.

A fourth generator, `nested` (rule 17; seeds 1 to 64 in the sweep, its regression seeds by cover), makes git's own
calls on a nested repository in phase 1's scope: the root makes `r/.git` and its `objects/` and `refs/` first; then
the root's clients and forks of the root write an object through `objects/ab/tmp_obj_*` renamed into place (or
unlinked, where the object is there), a branch and the index through their `.lock` renamed onto them, rewrite the
index and refs in place, delete objects as `git gc` does, and save any file, among queue steps. A run makes three
creates at most (the unborn identities). Its test is `random_interleavings_nested`; its floors assert each of those
calls, and a fork that ends converged with its own object delete its upstream still holds (R17.3). Every tree writes
the same object names, `refs/heads/main` and the index, so two trees make one new name apart (finding 53).

## Coherence findings

Findings written while the model had two history settings name seeds of a squashed run or of a settings comparison.
Both went with squashing (the owner, 2026-11-05: "drop squashing"), so those seeds replay nowhere now.

An open or rejected finding has a test marked `#[ignore = "coherence finding N: <what fails>"]`; run them with
`--ignored` ([VERIFYING.md](VERIFYING.md) says what each is expected to show).

1. **git's own merge cannot tell decided from undecided (open, for git's merge).** A sync built by git's
   three-way merge, keeping the fork's side of a conflict: once a fork and the root have each merged the
   other, git finds two merge bases and keeps a fork line the root already decided against.
   `finding_1_git_merge_base_on_crossing_merges`, `random_interleavings_git_merge_base` (40 of 64 seeds with
   the calls of programs outside a transaction, 2026-11-05; 34 with no P3 and the prefix sync, 2026-11-04; 35 after the fix pass of the review of 2026-11-04; 36 with creates, crashes and the progress rules; 32 with the byte calls alone; before them 39, in 2 of which git's line merge left one line identity twice in a file, so it
   cannot carry the line map either).
2. **Gone with squashing (the owner, 2026-11-05): a squashed history hid what a sync needs.** A sync could not tell
   that the root's queue had taken a fork's line, which took a graft to read back. Full lineage has no such gap.
3. **Resolved by the owner (2026-11-03): a losing change's clean lines.** Under per file, the root's whole file
   won, so the fork's clean line in it was dropped and the fork then took the root's older line over its
   newer one, which the checks counted as a stale revert. Rule 3e makes that the rule, for the whole change:
   the owner chose that a save or transaction lands whole or loses whole ("The whole file, right?"), so the
   clean line is decided lost, named by its change's collision (`By::Whole`), and the revert is that decision
   (`r3_a_committed_transaction_loses_whole_at_the_root`, the case the finding's test built). The per-line and
   per-file settings are gone, and with them `finding_3_per_file_keeps_clean_lines` and
   `random_interleavings_per_file_full_lineage`; the checks still count a revert that no real collision of
   its change decided as a stale revert.
4. **Resolved: the flicker.** Under "the incoming change wins" a fork showed x, then the root's m, then x.
   The upstream rule removes it, and `no_flicker` asserts it in every run.
5. **git reads commit dates when it walks a range.** `git rev-list A --not B` stops early by date, so the
   model reads ancestry only (`merge-base --is-ancestor`, parents, whole-history `rev-list`). An
   implementation must do the same.
6. **git's hunk is not a line (open, for git's merge).** Neighbouring changed lines form one git hunk;
   keeping the fork's side of it withholds the root's decided neighbouring line.
   `finding_6_git_hunks_on_neighbouring_lines`.
7. **The merge an implementation needs is not a git merge strategy.** Findings 1 and 6: so the rule lives in
   the model's own code (the referee, `src/referee/`: `land` and `sync`), using git only to store commits and
   answer "who wrote this line" and "does this history reach that commit". An implementation needs the same.
8. **Resolved: "saw" cannot be read from commit ancestry (R3c.2).** A sync that keeps a fork's undecided line x
   still makes the root's commit (with m) a parent of the fork's next commit. Read by commit ancestry, the
   fork's next edit y over x looks "made on m", so y replaces the root's winning m with no collision: a
   silent loss. The program could never read m (R3c.2, the owner, 2026-11-05): the fork showed x. The model reads
   the versions y was written over (x, and what x was written over), so y collides with m and the root wins. The checks
   read it the same way; by commit ancestry they could not see this loss. `r3_an_edit_over_an_undecided_line_still_collides`.
9. **Resolved: open files.** A save is the program's write calls replayed at close on the tree's head (rule
   8), and an incoming change never writes a file open for writing (rule 9), so an append or a write at an
   offset never puts back a line it did not write. Only a truncate and rewrite of an earlier read does, as
   that program's write (`r8_a_stale_rewrite_overwrites_the_synced_line_and_history_keeps_it`). Its new
   line is written over the line it replaced, so `no_silent_loss` and `no_flicker` hold: the model's line
   is a new version holding the copied bytes.
10. **Resolved: a "slot" is a line identity (rule 10).** Fixed slots compared positions and bytes, which real
   files shift and repeat. A version is unique and written once, so its writing commit is exact: the model
   finds it by stepping to an upstream that holds it. `git blame` cannot be used on the model's blobs: among
   repeated separator lines, git's diff showed a record whose neighbours moved as rewritten, and blame named
   the wrong commit under all three of git's diff algorithms. Whether blame is exact on a real line map is
   not tested.
11. **Resolved (2026-11-04): two renames to one path before the upstream decides.** The referee decides it (rule
   11), but a fork that synced first showed two files at one path, and the model stopped there. Rule (a
   choice, recommended in the overnight report of 2026-11-04 without objection): the fork keeps its own name
   until the upstream's queue decides it, and shows the upstream's file under the name it has in the fork
   (`Referee::keep_own_names`, `src/referee/names.rs`); `syncs_deliver` allows exactly that name line to differ
   from the upstream's.
   `r11_two_renames_to_one_path_keep_the_forks_name_until_decided` reproduces it (a rename and a rename-over);
   seeds 253 (every principal random run) and 216 (the settings comparison) of 1 to 500, which stopped there, pass.
   Cost: until the decision the fork shows the upstream's file at its old path, and a file the fork never had
   is not shown at all.
12. **Resolved: no write call says "insert" or "move".** POSIX gives byte writes, an `O_APPEND` flag and
   `ftruncate`, so a save cannot be told which lines a program meant; it aligns the bytes once at close
   (rule 10) and records that. Under the earlier model's insert, delete and move calls, nothing checked the
   alignment except through the replay that made it; `save_aligned` and `close_checked` now do. git's
   histogram diff can also put lines whose bytes did not change at the ends of a region (among repeated
   lines): the save keeps their versions, or every blank-line edit would version its neighbours too.
13. **Rejected: save files as written and let git merge them (2026-11-03).** A variant committed each file's
   bytes as written, merged with git's own merge (`merge-ort -X ours`) and rebased the fork onto its
   upstream at every sync. It fails for two reasons that come from how git works, not from the variant's code.
   (a) A rebase makes the fork resolve a conflict itself, at the sync, so the upstream's queue no longer
   decides alone (rule 3a): if the upstream's side wins at the rebase, the fork drops its own line before
   the upstream has decided it, and shows it again if the upstream's queue then lets it through (343, 342 and
   348 of 500 seeds failed under full lineage, squashed and per file); if the fork's side wins, the sync
   withholds lines the upstream has already decided (42 of 64 seeds, as the variant's builder measured it; not
   re-measured). (b) git merges by content: when the upstream writes a line from A to B and back to A, the
   upstream equals the merge base, so a fork's concurrent write lands over the upstream's newer write and no
   collision is recorded, a silent loss. Its code cannot land, so neither can its tests: the variant is the
   unmerged branch `experiment/native-merge-variant` (commit `2bd9716`), whose ignored tests are tagged
   `coherence finding 14` (the variant numbers (a) and (b) 14a and 14b, and uses 13 for its own
   rename-pairing finding), among them `finding_14_the_upstreams_write_back_to_the_base_is_lost_silently`.
   The per-line referee stands (git-model.md §14).
14. (Number used by the unmerged variant branch of finding 13 for its own findings; not used here.)
15. **Resolved by the owner (2026-11-05), at a landing: a line after a partial line (2026-11-04, the byte oracle).** With bytes modelled, a merge can put a
   line after another writer's partial last line: the root appends `}` with no final newline while a fork appends a
   line; rule 10 puts the upstream's first, and the two line identities then make one line of bytes (`}n9`). The
   alignment, which diffs bytes by git line, then paired the wrong records, and a later truncate saved bytes its
   calls never left (seed 2 of the settings comparison; the oracle reported it). The owner chose (2026-11-05,
   R10.4: "collide"): the fork's line collides with the upstream's unfinished last line and the upstream wins, and
   agentfs never adds a newline no program wrote (`r10_a_line_after_the_upstreams_unfinished_line_collides`). Reading
   the line as terminated, this finding's first answer, is gone (R10.2). Findings 29 and 30 are what that leaves open.
16. **Resolved: Replication was due only after a collision (2026-11-04).** The push was an event of a recorded
   collision only, so a run without one never pushed the root. Replication is now due on every
   move of the root too. Since module-cut step 6 a mirror outside `World` reads tree history's moves and is due on a
   move of the root or on any move whose take recorded a collision; `mirror_current` checks that timing after every step.
17. **A fork can show its upstream's rename-over in part, nested forks included (2026-11-04, seed 124).** The root
   renames `d` over `b` while a fork renames `a` over `d`. A sync keeps the fork's undecided unlink of `d`
   and takes the root's unlink of `b`, so the fork shows neither file `b` nor file `d` (only `a`, at path `d`) until
   the root's queue decides (the cost of rule 3d's keep-undecided rule on a one-call change, already excused in the
   fork). A fork nested in it
   fast-forwards to that state and holds its upstream's name for `d`, which the check's exception (its upstream's
   name only) did not excuse: a check bug, not a model change. The exception now also covers a fork's version
   the root has not taken. Found at seed 124 of 1 to 500 under every random run (the harness before the during-take
   bias); with the fix, that harness passes seed 124.
18. **Resolved: a check was stricter than rule 3e (2026-11-04, seeds 144 and 398 of the widened comparison).** A
   transaction writes a line, then deletes it in a later save of the same transaction, while the fork deletes
   it too. At commit the transaction's version of that line is its delete, which agrees with the fork's and
   costs nothing (rule 3e), so the answer does not name it; `transactions_end_as_told` still asked the answer to
   name the earlier, superseded version. A check bug, not a model change: the check now judges each staged edit
   by the transaction's last staged version of its line. An answer that omits a line still fails three
   scenarios (planted). Since the owner's decision of 2026-11-05 (finding 27) the transaction's delete applies and
   is named like any version, so the check's agreeing-delete clauses are deleted. Since R5.5 (2026-11-13) the check
   judges the transaction's one commit T, which holds only each line's last staged version, so no superseded version
   is asked for.

19. **Resolved by the owner (2026-11-05): an agreeing delete was dropped and followed the delete it agreed with
   (2026-11-04, seed 47 of the squashed run).**
   A transaction deletes a line the fork has deleted too; at commit the two deletes agree and the transaction's
   costs nothing (rule 3e), so its answer is `Committed` and no record names it. The fork's delete then loses
   whole at the root (another line of its save collided), the line comes back, and the program's delete is gone with no
   record naming it. Nothing this round added is involved: the check (`no_silent_loss`) was stricter than rule 3e
   and now excuses exactly that case (a dropped delete whose agreeing delete a collision names lost); without the
   excuse the new scenario fails (planted). The owner rejected the drop ("(a) agree -- why would it be dropped?",
   2026-11-05): the transaction's delete now applies in the fork, part of its change, and is carried upward
   with the transaction's commit, judged on its own (rule 4); when its change loses, the answer names it. The
   check's excuse is deleted. `r3_a_transactions_agreeing_delete_is_part_of_its_change`.
20. **Gone with P3 (2026-11-04): P3 as designed deadlocked a program waiting on itself.** P3 made a new
   write-open of a file a waiting take locks wait behind it, so a program holding file A open (the take waits for
   A) that opened B (also the take's) blocked and never closed A; the model let such a call go ahead
   (`Handle::jumped`). With P3 deleted (finding 24) no call waits behind a waiting take, so the exemption went
   too; `r9_a_writer_holding_a_waited_file_is_not_made_to_wait` still shows the program is never made to wait.
21. **The atomic-save rule as worded depended on timing (2026-11-04).** git-model.md §7 said a rename-over is an
   atomic save when its source is "a file the parent has never had (created since the fork last synced)". An
   editor writes the temporary file, closes it (a save, which queues a landing) and renames it: whether the upstream
   has taken the create by then is a race, so the same calls would sometimes merge per line and sometimes replace
   the file's identity. The model reads it from git instead: the source is new since its create (its name version
   is still the one its create wrote), whatever the upstream has taken; in the upstream the rename then lands as a
   rewrite plus the new file's end, merged per line. A choice.
22. **An unlinked file's open no longer holds back a take (2026-11-04).** Before objects, an open of a file unlinked
   in its tree still counted as an open of that file, so a take writing it waited for its close. With objects
   (git-model.md §7) no path names that open's object and its close saves nothing, so it has no file open and no
   take waits for it; an unlink, rename-over or atomic save in a tree wakes a take that waited for it.
23. **Gone with P3 (2026-11-04): P3's "opens granted before it began waiting" was per file** (seeds 167 to 171
   and 426 of 500): under squashing a waiting landing's run grew and its lock set gained files after it began
   waiting. With no P3 a waiting take waits for every open of its files (`Waiting::before` went), so there is
   nothing to protect per file.
24. **Resolved by the owner (2026-11-04): P3 made a call wait on another client's close, so cooperating
   programs deadlocked** (the review's P0-1). The root's client m1 kept `log` open; a fork's change to `log` waited
   for m1's close; m1 started m2 and waited for it; m2's open of `log` waited behind the take under P3: m2 for the
   take, the take for m1, m1 for m2. The owner deleted P3 ("it seems low risk for them to be indefinitely delayed
   while an application is keeping the fs busy with real work", owner's words above): no program's open ever
   waits on a waiting landing. The finding's test is now `r9_cooperating_programs_never_deadlock` and passes;
   `Oracle::no_wait_on_waiting` checks every run. Cost: a file kept open by overlapping writers postpones its
   take for as long as they overlap, possibly forever; a fork's
   landing that never happens leaves its commits for the upstream to resolve.
25. **Resolved (2026-11-04): a rename-over losing by a file rule named its rename half lost "by File"** (seeds
   287 and 436 of 1 to 500 of the settings comparison). A fork renames `b` to `e2` (save 1), then `c` over `e2`
   (save 2: `c` named `e2`, `b` replaced). The root edited `b` unseen, so save 2's unlink of `b` loses by the file rule
   and save 2 loses whole; but the path rule then saw `b` keep `e2` and recorded `c`'s rename as lost `By::File` to
   save 1's name of `b`. The
   model was wrong, not the check: the path a rename-over's own unlink would free is no claim against its rename
   half (rule 3e: one call, whole), so `c`'s rename now loses with its change (`By::Whole`).
   `r11_a_losing_rename_over_loses_its_rename_with_its_change` reproduces it; both seeds pass.
26. **Resolved by the owner (2026-11-05), first in the checks (2026-11-04): a stale revert in a nested fork after a sibling fork's client
   died** (seed 332 of 1 to 500 of the settings comparison). Under full lineage a nested fork f3 deletes a line;
   its upstream f2 deletes it too, in a save that loses whole at the root; f2 then takes f3's save, whose delete agrees
   with f2's and is dropped (finding 19), and later syncs bring the line back into f3. That is finding 19's rule
   (a dropped agreeing delete follows the delete it agreed with), which the "entered" half of `no_silent_loss`
   already allowed; its move half, the stale-revert check and `no_flicker` did not, so they called it a stale
   revert. They were taught to allow it the same way. The death only steered the seed there. Fixing it uncovered
   finding 27. With the owner's decision of 2026-11-05 f3's delete applies in f2, part of its change, and the
   check excuses are deleted. `r3_a_nested_forks_agreeing_delete_is_carried_upward` runs the calls.
27. **Resolved by the owner (2026-11-05): a nested fork's dropped agreeing delete was decided by the history
   setting (2026-11-04, seed 332 of the settings comparison).** With finding 26's calls, full lineage judges f2's landing of f3's save at the root as
   its change in f2, where the dropped delete is no change, so the line comes back in the root; the squashed history
   judged the saves its graft named, so f3's delete, written over the root's line, applied in the root. The owner chose that
   the delete is not dropped ("(a) agree", 2026-11-05): it applies in f2 and is carried upward, and it applies in
   the root, written over the root's line. `r3_a_nested_forks_agreeing_delete_is_carried_upward` runs the calls.
28. **Resolved by the owner's rule R10.3 (2026-11-05): an applied agreeing delete replaced the upstream's delete,
   which the checks called a loss (found removing R3e.3; seed 15 of 1 to 64 of the settings comparison, seeds 44
   and 60 of 1 to 64 of the squashed run; seed 221 of 1 to 500 of the principal random runs).** The root edits line 1 and then deletes it; a fork deletes line 1
   concurrently: its delete applies, and `no_silent_loss` called the root's edit, which entered the root, lost. Under
   squashing, a save's edit lost to the root's delete and a later save of the same take deleted the line over that
   edit, and `upstream_wins` found the root's winning delete missing from the result; that reading went with squashing. A fork that held
   the root's edit and syncs after both deletes moves from the edit straight to the agreeing delete (seed 221). R10.3: two deletes of
   one line agree, both are recorded, no collision is reported, the line stays deleted. So the checks read it:
   the root's edit is not lost (the root's own delete, written over it, replaced it first, and the applied delete agrees
   with that one; in the fork, that delete entered the tree upstream). The model is unchanged.
   `r10_two_deletes_of_one_line_agree_over_an_unseen_edit`, `r10_a_later_delete_agrees_with_the_winning_delete`.

29. **Resolved by the owner's rule R10.6 (2026-11-05, "1 a"; built 2026-11-06): a sync kept a fork's undecided line
   after the upstream's unfinished last line.** R10.4 decides it at the upstream's queue, and a sync decides nothing (R3a), so
   until then the fork held the root's `}` and its own `n9`: with no reading as terminated, two line identities on one
   line of bytes, `}n9`. The sync now hides the root's unfinished line until the upstream decides; `syncs_deliver` excuses
   exactly that line (R10.6: "does not show"). `r10_a_sync_hides_the_upstreams_unfinished_line_before_an_undecided_one`.
30. **Resolved by R10.5 and R10.11 (the owner, 2026-11-05: "A"; 2026-11-12: "A"): a transaction's line after its fork's
   unfinished last line.** At commit the two identities made one line of bytes, as in finding 29, because the referee
   switched R10.4 and R10.8 off at a transaction's commit. The referee is now given no direction: a commit is a take of
   the transaction into its fork under every landing rule, so the line collides, the fork's line wins and the
   transaction loses whole and is told. `r10_a_transactions_line_after_the_forks_unfinished_line_loses_whole`; every
   step checks that no tree or open transaction shows a joined line (`no_joined_lines`).

31. **Resolved by the owner's extension of R10.3 (2026-11-06): an agreeing delete of a file a rename-over named (seed 309
   of 1 to 500, every principal random run).** The root renames d over c and then unlinks d; a fork unlinks d. The two deletes
   agree and the fork's applies (R10.3), so d's name is a version not written over the rename-over's, which
   `rename_overs_whole` called half a rename-over. R10.3 says it is not; the check excuses a delete agreeing with one
   written over the rename, and still fails on a live name. `r10_an_agreeing_delete_of_a_rename_overs_file_agrees`.
32. **Resolved by R10.8 (the owner, 2026-11-06): a landing left a line unfinished before the upstream's next line (seed 128 of
   1 to 500 of `rounds`, no transaction involved).** A fork cuts a file to one unfinished line; the root edits a line that
   save deleted, so it loses whole (rule 3e); the fork's next save, written over its own first line, landed on its own
   (rule 3c), and the upstream's next line then followed it: `n6n5`, bytes nobody wrote, two line identities on one line of
   bytes. A later non-append save then paired the wrong records. Now that save collides with the upstream's next line and
   loses whole. `r10_an_unfinished_line_before_a_kept_line_loses_whole`.
33. **Resolved by R10.9 (the owner, 2026-11-06, "a"): a sync would put an upstream's line after a fork's undecided unfinished
   line.** `y` then `m7\n` reads `ym7\n`. R10.8 forbids bytes nobody wrote, R1 holding the sync back, R3a the sync deciding,
   and R3d says it carries the upstream's decided version. The sync now hides the upstream's later lines until the upstream
   decides, and R3d's decided version waits for that decision; `syncs_deliver` excuses exactly those lines.
   `r10_a_sync_hides_the_upstreams_lines_after_an_undecided_unfinished_line`.
34. **Open (2026-11-05): the model does not match the owner's transaction answers.** `Client::Outside` and binding a
   transaction to a client have no rule behind them (ledger R5.4). `txn_files` also counts files open for writing; R5.3
   says otherwise. Not changed, because the integration's API is undefined (git-model, Questions for the owner). No test
   records this yet. Since R5.5 (2026-11-13) a crash rolls an open transaction back and applies its deferred calls, as
   R5.3's pick says (`r5_a_crash_rolls_back_and_applies_what_it_deferred`).
35. **Resolved by the owner (2026-11-06, "A is fine"): R10.6 hides a line the fork already held (seed 133 of 1 to 500 of
   `full_lineage`, seed 233 of `rounds`).** The root cuts a line the fork holds to an unfinished last line, in front of the
   fork's undecided line. R10.6 covers it: that line leaves the fork's file until the upstream decides, then the
   upstream's version arrives. No behaviour changed. `no_silent_loss` excuses exactly a line the tree's last sync hid this way
   (`// excuse: R10.6`), and still fails if the next sync does not bring it back or it left any other way. Revisable: the
   rejected options were to keep showing the older version in front of the fork's line until decided, and to have the
   fork's save lose at once. `finding_35_a_sync_hides_a_line_the_fork_already_held`.
36. **Resolved by the owner (2026-11-07, "1. A 2. B 3. B"; his 1, option a): a save that changes nothing commits nothing (R8.2).**
   Found by the replay. The model made no commit, the library made one and a queue entry, so the queues differed from then
   on (8 of 94 in-scope seed traces failed first on this; no scenario). The library now skips both when the bytes are
   unchanged. The close still ends the open and frees a waiting take, nothing claims a pending change, and a crash with such
   an open replays to the same result. Revisable: option b was to commit every save that made calls.
   `finding_36_a_save_that_changes_nothing_commits_nothing`, `a_save_that_changes_no_byte_commits_nothing`.
37. **Resolved by the owner (2026-11-07; his 2, option b): a truncate then writes is a rewrite whichever call wrote the bytes
   (R8.3).** The model read an append after a truncate as new lines with every old line deleted, against the library, which
   aligns, and git-model §6's row. The model now aligns unless every call is an append, so a fork's edit of a kept line
   lands (2 of 94). `appends_exact` follows: it checks line identities only for a save of appends alone, and the bytes for
   every save. Revisable: option a was that the appended lines stay new. `finding_37_a_truncate_then_an_append_is_a_rewrite`.
38. **Resolved by the owner (2026-11-07; his 3, option b): any change to the line map touches an open file (R9.3).** The model
   delivered an upstream's commit that left a fork's open file reading the same, because the fork keeps its own undecided
   line there; the library compares line maps and waits (2 of 94). The model now holds that commit back too
   (`World::new_lines_of`). Revisable: option a was to count only a change to what the file shows.
   `finding_38_a_sync_past_an_open_file_waits_for_any_line_map_change`.
39. **Fixed: after a losing atomic save the library's view was wrong (R11.2, 2 of 94).** A fork creates `t` and renames it over
   `c`, so `c`'s identity takes `t`'s object there, and `t`'s identity ends. That save loses to the root's edit of `c`, and `t`
   comes back with its object number from the root: two identities on one object, so `c` read `t`'s bytes while the commit held
   the root's. Now a file that comes back to a tree that ended it takes a new object, numbered by the event that ended it, which
   numbers nothing else (`referee/placing.rs`), as the model mints a new one. Looking for other paths found one more with the same cause,
   a break of R11.3 rather than of the view: a fork's unlink or rename-over that lost brought its file back on its old object,
   so a writer that held the unlinked file reached it again (`an_old_writer_stays_orphaned_when_the_unlink_loses`,
   `an_old_writer_stays_orphaned_when_the_rename_over_loses`, fixed by the same line). No other path gives a view its own bytes:
   `Tree::install` writes each file's bytes from its line map, a save's commit from the same bytes it installs, and one object
   holding two files now fails the step before its record. The replay checks `commit_files_match_view` after every call,
   and `one_object_one_file` at every take. `finding_39_a_losing_atomic_save_keeps_two_files_apart`. Later the same failure
   came back by a third path: a landing read the fork's older commits through the fork's object map as it was now, so after
   the fork's own atomic save over a file it had just created, a root that lagged put two identities on one object and the
   take failed at every retry. Now the engine reads every other tree's commit with no object map, and the take's own step
   numbers each file it adds, new or back; the referee's number (`referee/placing.rs`) is no longer read
   (`a_fork_rename_over_lands_when_the_root_lags` in the engine's tests).
40. **Resolved with finding 37: a line's place among repeated lines (1 of 94).** `random_interleavings_phase1_scope.seed50`'s open
   appends `-` and then writes at offsets. The old model made the appended bytes a new line first, then aligned; the library
   aligned the whole result, so one `}` sat one line apart. The old trace's calls now read the library's bytes on today's model.
   No rule needed: this is the owner's "2. B" for an open that mixes calls. `finding_40_an_append_mixed_with_an_offset_write_is_a_rewrite`.
41. **Resolved with finding 37: not the way git was called (1 of 94, on CI only).** The old text blamed `git diff` on two blobs
   against `--no-index`. Tested on both releases (2.47.3, 2.56.0) with 436 pairs of repeated-line files: the two calls gave the same
   hunks on every pair, and all 12 pairs seed 58 sent both sides on 2.56.0 agreed. The difference was seed 58's save, a `pwrite` then
   an append of `}`: the old model aligned the bytes before the append and the library the whole result. On 2.47.3 those two diffs
   happen to name the same lines; on 2.56.0 they do not, so it showed only on CI. The model and the library now share one call,
   one environment and one program lookup (`agentfs_align`), so this cannot come from how git is called.
   `finding_41_an_offset_write_then_an_append_is_one_alignment`.
42. **Resolved by the owner (2026-11-07, "1 b 2 a 3 a 4 a is fine 5 a sounds correct, right? 6 a"; his 1, option b): one release of `git` everywhere (R10.10).** Line identity
   depends on the release: their histogram diffs differ, and 31 of 436 pairs of repeated-line files had different hunks between
   2.47.3 and 2.56.0 (six `-` lines against `x`, `-`, `y`, `-`, `-`, `-`: `-1,3 +1,3` on 2.47.3; `-0,0 +1` and `-2,2 +3` on 2.56.0).
   The image, the development image and CI now run 2.47.3, named in `ci/git-release`. The image's build and `ci/check-tree-git.sh` each
   fail on another release. Debian trixie ships 2.47.3, so the two images pay nothing, and CI builds that release's tarball once, cached;
   pinning 2.56.0 would have added a C build stage to the image and left it to carry git's security updates itself.
   Identities are written into each commit's line map at the save and never derived again, so an upgrade changes no stored line
   and no bytes. It does change how later saves align: the same save can pair different repeated lines. Revisable: option a was
   to accept two releases, and option c a Rust histogram diff.
43. **Resolved by the owner (2026-11-07, "1 b 2 a 3 a 4 a is fine 5 a sounds correct, right? 6 a"; his 2, option a): R10.9 hides a line the fork itself deleted in a save that lost
   (R10.9; seed 191 of 1 to 500 of `full_lineage`, `adjacent_lines` and `commit_dates_decide_nothing`).** A fork's save deletes the
   file's last lines and loses; before that decision reaches it, its next save leaves the line before them unfinished. The sync brings
   the upstream's version: those lines are live there and fall behind the undecided unfinished line, so R10.9 hides them, and they
   arrive with the decision. Model and library agreed on every byte. `syncs_deliver`'s excuse now also covers a line the fork holds
   only as its own delete, written by that fork, and nothing wider. Revisable: option b was that the sync shows those lines.
   `finding_43_a_sync_hides_a_line_the_fork_deleted_in_a_lost_save`.
44. **Resolved by the owner (2026-11-07; his 3, option a): a file the upstream unlinked keeps its lines in a fork whose rename of it is
   undecided (R11.5; 6 of 1,000 traces at seeds 1 to 500).** A fork renames a file and the root unlinks it. Until the upstream decides, the
   fork keeps its name (R3a, R11.1). The library's sync had no upstream's map once the upstream unlinked, and kept only undecided lines,
   so a program read an empty file with the right name. The library now reads the lines of the upstream's last version of that file
   from its history and syncs against them, as the model does (`Volume::last_lines`). Revisable: option b was that the model shows the
   file empty. `finding_44_a_kept_rename_of_a_file_the_parent_unlinked_keeps_its_lines`. The case where the upstream edited the file first
   is finding 48.
45. **Resolved by the owner (2026-11-07; his 4, option a): a landing on the upstream's head is a fast-forward in the library too (R6.2; 10 of
   1,000).** The library always wrote a merge commit, so a later sync had one more commit to deliver: past an open file `take_next`
   answered Taken where the model answered Waiting. Now the fork's commit becomes the head. The journal's record of the step moves
   the pointer as for any step, and a kill on either side of the commit point lands the commit once
   (`a_fast_forward_killed_at_any_step_lands_once`). What the history gives up is under Costs. Revisable: option b was that the model
   always merges. `finding_45_a_landing_on_the_parents_head_is_a_fast_forward`.
46. **Resolved by the owner (2026-11-07; his 5, option a): a landing locks names too (R9.1; 3 of 1,000).** The library's queue locks each
   name a change touches, because two files can compete for a name, and the model locked file identities only. The model now locks both,
   for a landing and a sync (`World::changed_keys`, `NAME_KEY`). R9.4 holds: a take acquires every key at once when none is open, and
   holds nothing while it waits; R9.2 holds, since no call waits on a waiting take. The wait ends on an event: a close, or an unlink or
   rename that leaves the name free, each wakes it (`wake`). Revisable: option b was that the library locks files alone.
   `r9_a_landing_waits_for_an_open_file_that_took_a_name_it_touches`,
   `finding_46_a_landing_waits_for_an_open_file_that_took_a_name_it_touches`.
47. **Resolved by the owner's "6 a" (2026-11-07): the same calls, other bytes (5 of 1,000: seeds 78, 164, 189, 428, 484 of the tree-library generator).** Shrunk and split by mechanism:
   - Seed 484, the model was wrong (R10.3). The root edits a file and unlinks it, and a fork unlinks it or names it in a rename-over. The
     model's unlink lost to the edit inside the file the root had also unlinked; the library's two deletes agreed. Fixed in the model.
     `finding_47_two_unlinks_agree_over_an_unseen_edit`, `finding_47_a_rename_over_agrees_with_an_unlink_over_an_unseen_edit`.
   - Seed 428 is finding 48.
   - Seeds 78, 164 and 189 are finding 49: neither side is wrong, the trace is.
48. **Resolved by the owner (2026-11-08, "A"): a kept file shows the upstream's last edit (R11.5; seed 428 and 7 more traces at seeds 1
   to 500 of the tree-library generators).** The root edits `a` and unlinks it, and a fork's rename of `a` is undecided. Until the upstream decides,
   the fork keeps the file under its new name (R11.5), and the fork never touched its contents, so a sync brings the upstream's last edit
   (R3d): the model and the library both show it, byte for byte. The library's sync commit then holds a line neither of its git parents
   holds, since an upstream that ended the file stores no map of it. The replay's `one_writer` ("a merge originates nothing") now also
   accepts, in a sync, a line of the upstream's last version of a file the upstream ended, and nothing wider: a superseded version, a file
   the upstream still holds, a merge that is not a sync and a line from nowhere all fail, through `one_writer` itself
   (`one_writer_refuses_anything_wider`, in `crates/agentfs-conformance/src/invariants.rs`). Revisable: option B was the contents before
   that edit. `finding_48_a_kept_file_takes_the_upstreams_last_lines_and_keeps_its_own`, `one_writer_accepts_a_line_of_the_upstreams_last_version`.
49. **Resolved by the owner (2026-11-08, "Without any other information, B sounds reasonable. Obviously atomic operations are more
   reliable"): a take is one atomic step in the model (seeds 78, 164, 189 of the tree-library generator).** The model's take was two steps, a
   hold and a finish, with calls between them, and a real take is one. The trace recorded a take after the calls made during its hold, and
   when one of those calls freed an earlier queue entry, a take at the recorded place picked that entry: the fresh model and the library
   agreed with each other and differed from the run that recorded the trace. Now `Step::Next` chooses its entry, locks its keys and writes
   in one step (`Step::Finish`, the hold, waiting opens and path calls, and the trace's reordering are gone), so the trace is the order the
   calls ran in. Every R9 rule still holds: R9.4 (all keys at once, nothing held while waiting) and R9.2 (no call waits on a waiting take)
   unchanged; R9 and R9.7's waits for a take are the order itself; R9.3's prefix sync delivers and waits in the one step; R9.9 unchanged.
   What a take locks, a losing change's files included (R9.1), is now checked at the step (`step_checked`) instead of on the hold
   (`locks`). The random runs no longer make calls during a take (none can be), so their floor on opens that waited for a take is gone;
   they still make calls, saves included, while an entry waits. Revisable: option A was to exclude those traces and count them.
   `finding_49_a_take_is_one_step_so_its_trace_replays`.
50. **Closed by the owner (2026-11-08, option A, general guidance: "shouldnt a fork receive all changes from its upstream? barring
   transactions and locks, a fork configured to sync should stay up to date"): a fork's prefix sync past its upstream's fast-forward (seed
   401 of `full_lineage`, `adjacent_lines` and `commit_dates_decide_nothing` at seeds 1 to 500; a fork of a fork, so outside the tree library's
   generators).** f2 is a fork of f1, made while f1's save x of `b` is undecided. The save m of `b` in f1's upstream wins against x, and
   f1, with no other commit, syncs by fast-forwarding to that landing, so f1's first parents are now its upstream's. f2 keeps `b` open, so
   its prefix sync of f1 (R9.3) delivers only an earlier commit, one with neither x nor the decision against x, and holds that decision
   back (R9.9). f2 keeps x, as R9.9 reads. Sync behaviour does not change: f2 gets the unlocked `c`; `b` and its decision wait; the rest
   arrives when the file closes. The check changes: `syncs_deliver`'s R9.3 excuse now covers any line whose decision a lock holds back,
   whoever wrote it, and nothing wider: the decision is in the head of f2's upstream and not in the commit delivered, and the first commit
   held back touches a file open in f2. Not caused by finding 49's fix: the model before it fails the same calls the same way (same
   commits); the random calls only now reach it, because the generator draws differently. Revisable: the alternative was to change the
   prefix sync's rule. `finding_50_a_prefix_sync_holds_back_a_decision_on_the_upstreams_line_until_the_close`,
   `finding_50_a_held_back_decision_is_excused_only_while_a_lock_holds_it`.
51. **Fixed (2026-11-08; the owner answered "A" on 2026-11-09, at the cost that no ref reaches the fork's earlier sync merge any more): the library merged a sync that could fast-forward (R6.1; CI seed 37 of the tree-library generator).** A fork's save
   loses to its upstream's; the fork's sync can then fast-forward to its upstream's landing, which holds the fork's commit, with nothing of
   the fork waiting. The model did. The library merged, because its fork's line map still listed the lost version in its ancestry, so its
   snapshot differed from its upstream's in that alone. The fork's next save then landed as a merge rather than a fast-forward (R6.2), and a
   later sync past an open file had that merge to deliver: the library answered Taken where the model waits. No byte differed. The
   library now fast-forwards when nothing of the fork waits and the sync shows what the upstream's commit shows, as the model does (`finding_51_a_sync_that_cannot_show_the_upstreams_commit_merges`), and takes that commit's line maps and names
   (`a_fast_forward_takes_the_upstreams_line_maps`, `a_fast_forward_takes_the_upstreams_names`), so a version the upstream
   decided against stays in history only. Each take's new head is compared with the model's: its cause and parent count (`history_shape`,
   in the replay's invariants). The model before finding 49's fix gives the same trace, so the change did not cause it; the
   random calls reach it now. `finding_51_a_sync_after_a_lost_save_fast_forwards`.

52. **Fixed (2026-12-04; the approved row R17.3, "each tree prunes its own objects"): the library undid a fork's own object delete at
   the sync after its landing (2 scenario traces and the nested generator at seed 24).** A fork deletes an object under
   `r/.git/objects/` (a `git gc`) and saves; its landing carries nothing of the delete, so the upstream keeps the object, as R17.3 says.
   The fork's view after the take is a sync of the upstream's landing. The model kept the fork's delete; the library showed the
   upstream's object again, because the referee's `crossing::syncing` kept only a fork's live file the upstream lacks, never a fork's
   delete of a file the upstream holds. The library now shows such a file ended, as the fork holds it, as the model does
   (`a_forks_object_delete_stays_its_own_after_the_sync`). `r17_3_an_object_delete_never_crosses`,
   `r17_3_a_bare_repositorys_object_deletes_never_cross` and `random_interleavings_nested` at seed 24 replay on the library.

53. **Closed by the owner (2026-12-04, asked whether a fork sees its own commit: "ok"): two trees that make one new name in a `.git`
   apart (R17.4; the nested generator at seeds 46 and 62, before its steering).** A fork writes a new ref as git does: `main.lock`
   created, written, renamed onto `refs/heads/main`; its upstream makes its own `refs/heads/main` the same way before the fork's rename
   lands. The landings of the lock's create and write carry nothing (R17.4), yet the upstream has taken them, so the model's sync judged
   the fork's ref's one line decided and showed the upstream's version of a file the fork never had. The rule now: a sync keeps the
   fork's own file, its own bytes at its own name, while any version of it is undecided (R17.1 keeps a whole file's undecided version;
   R16.2's kept names keep its name), and the upstream's file there is hidden from the fork while they clash; the fork's rename then
   loses to the upstream's ref (R11.2) and the next sync shows the upstream's. The library already did this; the model's
   `World::crossing_sync` and the checker's `keeps_its_own` changed. The nested generator's own names and its "only the root makes the
   index" steering are gone. `f53_a_forks_own_ref_shows_its_own_bytes_until_its_rename_lands`, and `random_interleavings_nested` at
   seeds 21, 46 and 62, replay on the library.

## Costs

- A group's point lands only once no member of it is open in the upstream (R16.3): a program that holds its database
  open for life holds back every fork's point of it, and the fork's later changes to it, until it exits (the landing
  stall; the owner, 2026-11-04: "it seems low risk for them to be indefinitely delayed").
- A member's writes between points are in the file only: a crash keeps them (the recovery point), but nothing
  journals them (R16; rule 12 is the tracked half's).
- A rollback transaction makes one point, at its commit (rule 16's table): a restore picks a committed state, never
  one between a transaction's fsyncs. While its journal is in use nothing records the group, however large the
  transaction (a `VACUUM` included): a fork made then starts from the group's last point, and a kill keeps the
  bytes, recorded at the restart. "In use" is judged from the journal's first byte at a first open and then by the
  calls (A1'); a journal a sync brings in, or a rename onto `-journal`, is judged at the group's next first open.
  Two databases attached to one connection are two groups: a transaction across them is two points.
- A recovery point names the volume, not a writer: after a kill no one knows who wrote the members' bytes. It holds
  every group whose members differ from its head's point, whole.
- A rename across two groups is one point commit holding both: it lands or loses whole, so a loss of either group
  costs the other's change too (rule 3e).
- The directory wait (trees.md, "The directory wait"): the library's, not a rule; the model has no groups inside
  directories.
- When both trees changed a group, the fork's whole point loses, every member of it, however little the two changed
  in common (R16.2).
- A sync of a file a fork keeps under an undecided rename, after the upstream unlinked it, reads the upstream's history back to its last
  version of that file (R11.5, finding 44). It costs one snapshot per commit walked, only in that case.
- A landing on the upstream's head leaves no landing commit (R6.2, finding 45). The history does not show when that landing happened or
  that a queue took it, and `git log --first-parent` on the upstream shows the fork's own commit, under its own writer and tree.
  Who wrote it, and that it is in the upstream's history, still show. The journal's record of the step goes at its next compaction.
- A landing or a sync can wait on an open file it does not change, one that took a name its change touches (R9.1, finding 46): an
  occasional unneeded wait.
- A fork holding a line only as its own delete, in a save that lost, can show neither that line nor the upstream's version of it until the
  upstream decides its later save (R10.9, finding 43).
- The history does not show that a program saved when its save changed nothing (R8.2, finding 36).
- After a truncate, or with any call but an append in the open, a repeated line the program wrote can be an old line in the
  diff's reading (R8.3, finding 37), so a fork's concurrent edit of that line lands in the rewrite instead of colliding.
- A fork holding a file open waits longer for later commits (R9.3, finding 38): an upstream's commit that writes that file holds
  back it and every later one, even when the fork's file would read the same after it.
- Which repeated line a save keeps depends on the `git` release, and all of agentfs is pinned to one (R10.10, finding 42). An upgrade
  keeps every stored byte and identity, and aligns later saves by the new release, so a concurrent edit of a repeated line can land
  elsewhere or collide. CI builds that release from git's release tarball where the image has Debian's package of it; Debian's
  `1:2.47.3-0+deb13u1` carries no patches, and a later Debian revision could.
- A program in a fork can see a line it already read go away for a while (R10.6, finding 35): when the upstream cuts that line to
  an unfinished last line in front of the fork's undecided line, the file shows neither version until the upstream decides.
- A change loses whole for one line (rule 3e): a save's or transaction's lines that collided with nothing are
  dropped too, and the fork then takes the upstream's version of them, newer lines of its own included. They
  stay in history, named by the collision. A program that wants a line to survive a collision elsewhere saves
  it in a separate close.
- The alignment can widen a save (rule 10): a byte-unchanged line between two changed lines of one changed
  region gets a new version with the same bytes (git's diff joins the region; only lines at its ends keep
  their versions), so an upstream's concurrent edit of that line collides with it, and the whole save loses for
  a line its program never changed (seen building `r3_a_save_loses_whole_with_its_clean_lines` on six
  identical lines; the test now gives them distinct bytes).
- A move is a delete plus a new line (rule 10). Against the upstream's concurrent edit of the moved line, the
  delete loses, so the whole save loses, its new line too: the upstream's edit stays at the old place and the
  program's move is gone, kept in history (`r10_a_move_is_a_delete_plus_an_insert`).
- In a run of identical lines, which one an edit added, removed or changed is the diff's pick (it trims the
  common prefix first, so an inserted blank line is the last of its run): a concurrent edit of a neighbouring
  identical line can then land one line off from where the program's bytes put it, with no collision
  (`r10_repeated_identical_lines_align_by_the_diff`).
- A changed region pairs old and new lines by position. A wholesale rewrite (a reformat, a reindent) pairs
  unrelated lines, so an upstream's concurrent edit of any of them makes the whole rewrite lose.
- Appends to a file with no final newline are not concurrent-safe: each finishes the last line, a version of it,
  so two trees appending to such a file collide, the upstream winning and the fork's save losing whole
  (`r8_concurrent_appends_onto_a_partial_last_line_collide`). Appends to a terminated file never collide.
- A line a fork appends after the upstream's unfinished last line loses to it, and the save with it, whole (R10.4):
  a concurrent append is lost for a missing newline, though it stays in history.
- A save that leaves its last line unfinished loses whole when the upstream keeps a line after it (R10.8), for a missing
  newline, though it stays in history.
- Until the upstream decides, a fork does not show the upstream's lines that R10.6 or R10.9 hide. A landing that waits long
  behind a writer on the upstream keeps them hidden as long: the fork reads older bytes, and nothing is lost. A fork's
  unlink in that window loses to the lines it did not see (rule 11).
- Replication pushes on every move of the root (finding 16), not only after a collision: one push per move unless
  Replication batches moves that land before its next step, as the model's eventual `service::Step::Push` does.
- Line maps keep every deleted version and unlinked file; no trim rule.
- A sync takes the upstream's decided unlink, so a fork's undecided edit inside that file leaves its view
  before the upstream's queue records the loss. An unlink or rename-over loses whole for one unseen line. A sync
  that keeps a fork's undecided rename can show an upstream's rename-over in part (finding 17): until the
  upstream's queue decides, the fork, and forks inside it, may show neither file.
- A transaction's answer covers its commit into its fork only. Committed there, it can still lose whole at
  the upstream's queue, later; that loss is a recorded collision (and its lines leave the fork at the next sync),
  not part of the commit's answer.
- Until the upstream's queue decides, a fork shows its own line, not the upstream's concurrent one, and keeps building
  on it. Once a sync has brought in the upstream's concurrent line (kept out of view), the outcome is already fixed:
  the fork's line will lose, and so will every save that edits that line again before the upstream's queue decides
  (each was made on the out-of-date copy), each whole. They stay in history and a collision names each,
  but none reaches the upstream (`r3_an_edit_over_an_undecided_line_still_collides`). This includes a
  save made after that sync, in the window after the fork closed its line and before the upstream's queue decided
  it: by commit ancestry it descends from the upstream's line, but its program could never read that line (R3c.2), and it
  loses.
- A landing waits for an open writer of every file its changes touch, even a file whose change loses (rule 9):
  the lock is fixed when the take begins, before it is known that the take writes nothing there.
- A program can hang on its own open file: a take is all or nothing, so a program that keeps file A open while
  it waits for a synced file B never gets B, if the sync that brings B also overwrites A. Linux has no such
  cross-file wait.
- While a transaction is open, a save, unlink or rename of its files by another program does not show (rule 5, R5.3), so
  that program's next read of the file misses its own close. A file with a deferred call counts as open, so a sync or
  landing of it waits for the transaction to end, as long as the program keeps it open.
- A commit that goes ahead with a program's offset writes open leaves them to apply at close to the commit's head, not
  the bytes the program read (rule 8, as any two writers in one tree: R9.16).
- A file held open for writing receives no syncs or landings while open: held open indefinitely, it drifts.
  Under P1 only the entries sharing a file or a source with the waiting one wait behind it. Under P2 a fork's
  open file holds back only the upstream's commits from the first that touches it on, but all of those, even the
  ones touching no open file (a prefix, so no change applies out of order); a commit touching an open file holds
  back its whole change (a transaction's other files too). With no P3 (the owner's decision) a busy file can
  postpone its landing forever: overlapping writers that never all close keep the take waiting; a fork's landing that never comes leaves its commits for the upstream to resolve. A program's
  open never waits on a waiting take, so programs never deadlock on one.
- Each queue entry keeps its file set, and a queue step scans the entries ahead of it (entries times files). The
  upstream's history lists landings in the order they landed, not the order they queued.
- An orphan's write calls leave no history (the `OrphanDropped` event names them), and after a crash during its
  close its event comes twice. A file created and ended in one transaction leaves nothing: the transaction's one
  commit holds it as begin had it.
- A transaction's history is its net change, one commit (R5.5): the saves inside it, and versions staged and then
  written over, are in no commit. A transaction whose staged saves change nothing over begin makes no commit
  (`Empty`), a choice put to the owner (git-model, Questions for the owner).
- The model's creatable files are a fixed pool of three identities, unborn in the root's first commit (a modelling
  device: a real create mints a new identity).
- A stale truncate and rewrite replaces a synced line in the upstream and, by sync, in every sibling, with
  no collision, credited to the program's writer. Both lines stay in history.
- Losing commits and their collision refs are pushed and kept forever: any trim rule must keep who changed
  what when. The mirror lags: a collision ref reaches it at its next push.

## Closed from the review of 2026-11-03

The last whole-model review (at `6454c47`) ranked these below P0, and they stayed open through the P0-only fix
pass. Closed 2026-11-04:

- **"Read from git" now rests on git where it can.** Each take that decides a collision records it in its own result
  commit (R5.1, R9.9; first built as a notes ref, removed 2026-11-05: the owner, "this cannot be a flat git history
  where any arbitrary checkout is a "correct" representation -- each commit is contextual to a branch/fork/remote"), a
  trailer per record (tree, file, cause, losing change, ref, lines, lost and won versions). `upstream_wins` holds every
  collision against its result commit; `losers_pushed` reads the remote root's history, not the model's list. Still from
  the model's record, each checked against git elsewhere: `changes_whole` and `full_lineage` take changes and
  winners from `Landed` (which `gitledger` re-derives from git in the random runs), and the ledger's fork topology
  comes from the harness's `create_fork` calls.
- **Rules 10 and 11 are checked in the random runs.** `placed_and_unlinked` checks rule 10's placement (two inserts
  at one place, the upstream's first) and rule 11's "an edit of a file the parent unlinked loses" in every take, read
  from git; `run_all` asserts that both happen across the CI seeds (seeds 1 to 64: 3 and 37 times under full
  lineage).
- **The dead rename-over arms are deleted.** A rename-over is one save, so rule 3e already makes it whole; rule 11
  now says so instead of carrying a rule of its own. Every test passes without the arms.
- **The random runs open files during takes** (above), the pattern 500 seeds missed: at seeds 1 to 64 about 300
  calls a run, 67 of them saves. The review's planted bug (a landing that locks only the files its plan writes) is
  caught by `locks`, which reads a landing's files from git (325 of seeds 1 to 500, 2026-11-05), and by its scenario
  (`r9_a_landing_holds_the_files_of_its_losing_changes`). Since finding 49 (2026-11-08) a take is one step, so these
  calls come while an entry waits, and `step_checked` reads a take's locks from git.

## The adversarial review of 2026-11-04 (at `ee29551`)

It found the model NOT SOUND: one P0, seven P1s, six P2s, from eight planted bugs. What changed:

- **P0-1, P3 deadlocks cooperating programs:** recorded as finding 24, open, with an ignored test, for the owner. Not
  redesigned here: the only P3 that cannot make a call wait on another client's close is no P3 for opens, which
  trades the deadlock back for starvation, his trade to make. He made it on 2026-11-04: no P3 (below).
- **P1-a, P3 checked against the model's own bookkeeping:** the harness now referees P3 from its own record (above:
  the entries it saw begin waiting, their files read from git, each client's opens from its own object table).
  It catches the review's planted M3 and M6 (the pull request body has the counts). That referee went with P3; its
  successor is `Oracle::no_wait_on_waiting`.
- **P1-b and P1-c, a squash's cut:** gone with squashing. The harness still fails a landing that waits while none
  of its own change's files is open; `r9_a_held_file_holds_back_only_its_saves`.
- **P1-d, the object table across a crash:** designed (git-model.md §3, §12): journaled with the calls that move
  objects, rebuilt never by identity. Not modelled beyond the model's crash keeping its table.
- **P1-e, a crash with a transaction's file open:** `r12_a_crash_rolls_back_an_open_transaction` (since R5.5 the
  crash rolls the transaction back), and the random
  runs crash more often then (asserted to happen at CI's seeds); it catches M4 at CI seeds.
- **P1-f, the landing lock only nominally covered:** `locks` reads every file a taking or waiting landing's changes
  touch from git and fails a lock set that misses one, so the planted bug (a landing locking only what its plan
  writes) fails an invariant at every take with a losing change, not the model's own guard at 500 seeds.
- **P1-g, P2 not modelled:** modelled after the owner's decision (below).
- **P2:** git-model.md's timing-dependent atomic-save wording (P2-a), its "checks nothing in §3 or §12" (P2-b) and
  finding 1's count (P2-c) are corrected; the pull request body is current (P2-d); open numbers never repeat
  (P2-e, git-model.md §3); rule 10's
  placement is still met only a few times per 64 seeds (P2-f).

## The owner's decisions of 2026-11-04, modelled

- **Decision 1, no P3** (finding 24): deleted. No program's open, `unlink` or `rename(2)` waits on a waiting
  landing; the 2026-11-03 lock (a take writing its files holds new write-opens back) stays. The alarm on a long wait
  went too (the owner, 2026-11-05: "no alarm is needed"). Finding 24's test passes as
  `r9_cooperating_programs_never_deadlock`; `Oracle::no_wait_on_waiting` judges every run from the harness's own
  record. Cost above.
- **Decision 2, P2, the prefix sync**: a sync delivers the upstream's commits in order up to the first that touches
  a file open for writing in the fork and holds the rest back until it closes; each commit is one change by its
  unit (a save, a transaction's commit whole). It needs no new record: the sync's second
  parent (or the commit it fast-forwards to) is the last upstream commit it delivered, and a decision in a commit it
  holds back is not in the history it delivers. `prefix_cut` checks it from git at every sync.
  The review of `d552b3d` (P0-1) found the held-back commits' decisions leaking from upstream through a record a sync
  read while squashing existed; it now reads history alone, and the checks judge a move by a collision only once it is
  delivered (`delivered`); `r9_a_prefix_sync_delivers_no_upstream_decision_before_its_commit` and
  `r9_a_prefix_sync_holds_back_the_decisions_of_the_commits_it_holds_back` reproduce both halves.
- **Older bugs now reachable, fixed**: findings 11 (and its chain, P1-1), 25 and 26, each with a scenario; seeds
  216, 253, 287 and 436 pass. Fixing 26 uncovered finding 27, resolved above.

## Open after the decisions of 2026-11-04

- **The design's P1 replay test** (replay the same calls first in, first out, in the order P1 took them) is not
  built.
- **Rule 10's placement** happens only a few times in 64 seeds (P2-f): thin evidence from the random runs.
- **P2's maximality is checked only as a necessary condition** from git (the first commit held back names an open
  file whose version differs from the fork's); whether the sync could have delivered it is the model's own
  merge, which the harness does not re-derive.
- **Still model memory:** `changes_whole` and `full_lineage` take changes and winners from `Landed` (which
  `gitledger` re-derives from git); a waiting take's "until" files are read from the model;
  `no_wait_on_waiting` takes a sync's held files from the model's hold (review of `d552b3d`, P2-2); `delivered`
  reads which upstream commit each sync delivered from the model's sync record (each is the sync's second parent
  or fast-forward target in git).
- **Whole-commit delivery is caught only by a scenario** (P2-3): a sync that splits a transaction's commit is
  caught by `r9_a_prefix_sync_holds_back_a_transaction_whole`, not by the random runs.
- **`syncs_deliver`'s held-back excuse** covers any version taken in a held-back landing, a sibling's included, and
  since finding 50 any line whose decision a lock holds back, in any tree's landing the upstream's head holds;
  a leak through a sibling's landing is unproven.
- **What the tree library must validate on a real filesystem** (git-model.md §18): `RELEASE` ordering against a reopen,
  journal durability under power loss and `ENOSPC`, the object table after a view-host restart, shared `mmap`,
  `O_TMPFILE`, stale offsets through the page cache, costs at scale, reftable under a crash, and how often real
  workloads keep a file open long enough to postpone a landing.

## Designed after the pull-request review of 2026-11-04, then modelled

The review asked for five contracts. Point 2, byte-level writes, is modelled (rules 8 and 10, the byte oracle,
findings 15 and 16). Points 1, 3 and 4 were designed in git-model.md and are now modelled in part, each with its
choices marked in the rules table:

- **Recording before return** (git-model.md §3): rule 12. Modelled: the journal as each open's calls, a crash that
  replays it as the opens' closes, once per open (`Agentfs-Open`), takes put back (none since finding 49 made a take
  one step). Not modelled: power loss before
  an `fsync` (the model's crash keeps every journaled call), a failed save retried, refusals at the write call.
- **Objects apart from file identities** (git-model.md §7): rule 11. Modelled: creates, objects, the atomic save as
  a rewrite, orphans and their event (findings 21 and 22).
- **Progress** (git-model.md §6): rule 9. Modelled: P1 and, after the owner's decisions of 2026-11-04, P2 as the
  prefix sync and no P3. **Not modelled:** the model test that replays the calls first in, first out in the order
  P1 took them.
- **Framing** (git-model.md §14, §15): "checked for the modelled executions".

## Left out

- **Files, in part.** Creates take one of three unborn identities (a device, above); no hard links past the first,
  `O_TMPFILE` with `linkat`, lines moved between files, names that are not UTF-8, devices, FIFOs, sockets or
  extended attributes; no path `truncate(2)` or `mmap`.
- **Directories, metadata and links, in part** (rules 13 to 15). The random runs make none of their calls: only
  the scenarios show them, so these rules do not meet every other rule in seeded interleavings, and the recorded
  traces mark the calls out of scope (`directories`, `metadata`, `symlinks`). Their calls are made in a tree, never
  in or beside an open transaction (the model stops loudly). A sync that would put an upstream's decided entry
  under a directory the fork's undecided change removed or moved stops loudly too: the rules do not decide what
  the fork shows until the upstream decides (`.claude/errata.md`). Its bytes are ASCII (so an offset is a character boundary); NUL bytes
  from a hole are modelled, other binary content is not.
- **Open files, in part.** An open file is private until close (close-to-open, the owner's decision): the
  model has no reads through an open file, and two writers' calls on one file meet at their closes, each
  applied to the head then. An offset write's position is read on the head at close, so the model's base for
  its alignment is that head, not the file as the program opened it (git-model.md §6). Appends never write over a line (checked); two offset writes to one
  line end with the last close's line, as two Linux writers at one offset end with the last write's.
- **Where the line map lives** in a real tree: the model keeps it in each file's blob (git-model.md §16).
- **Database groups, in part** (rule 16). One group kind, `sqlite`, and two groups (`q.db`, `r.db`); one super-journal
  name (`-mj1`), recorded but never read (a transaction across attached databases is an open owner question), no
  clean stop (its point is the library's), no reads of a member (every open sees its bytes at once, so
  there is nothing to compare). No Rules change mid-life, so a group whose name another form holds (left untracked,
  `tree Unadopted`, trees.md) is the library's. A point is one step inside its call: a kill inside a point (between
  its copy and its append, a failed copy) is the library's failpoint tests' and the power-loss leg's. An `O_SYNC` write is a write and an fsync. The model keeps a member's bytes whole in
  its record (`member.<path>`, beside `group.<db>`, a choice like rule 13's layout); the 4 KiB pieces of git-model.md
  §6 are the library's storage, not a rule. Groups run only under the per-line policy (git's merge of a group's
  records stops loudly). The recorded traces carry a group's calls (`RecordedCall::Group`), which the library
  replays (at the model's `POINT_AFTER`, a test parameter of the library's byte trigger), forks, landings and syncs
  of groups included.
- Binary files (the alignment diffs as text, so a NUL byte cannot hide a change, but no binary rule is
  designed; the model's bytes are ASCII); approvals (an integrator's reviews are outside agentfs: the model takes a patch once submitted) and when a fork's landings run; patches in part (rules 18 and 19: no `--replace` of a held patch, no integrator's ref watch or `live` right, no producer login; the inbox is a ref the model writes, and the home model of a remote-backed volume has no patch calls); restarts beyond the crash's journal replay (rule 12)
  and power loss; space limits; history truncation.
