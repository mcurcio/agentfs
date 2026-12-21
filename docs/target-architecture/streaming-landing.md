# Streaming landings and the file table on disk

**Proposed, not built.** This page proposes that a take, a fork's start and an Apply step land with memory that does
not grow with the files they change, and that a tree view's per-file state lives on disk. Each slice's commit moves
what it builds into [trees](../trees.md), [patches](../patches.md) and the library pages; the last one deletes this
page.

**Layer: module** (Domain · System · Service · **Module** · Interfaces · Implementation): the tree engine
(`agentfs-engine`) and the landing rules (`agentfs-referee`). The domain and the system are as built. No rule of the
[git model](git-model.md) changes, and no commit, ref or history layout changes.

> "Agentfs should always be streaming, even into its own queue. Do we need a local leveldb type cache to protect
> memory?" (the owner, 2026-12-21)

We read "its own queue" as the journal, where every step waits for history, and the take queue each fork's change
lands from: both stream under this design. That reading is ours. The second question's answer is yes, and the design
is shaped as that kind of store ([the shape](#the-shape)).

| Open question | Kind | Where |
|---|---|---|
| Q1. Build S4 (streaming for landings that judge lines) now, or defer it until a figure needs it? | absolute requirement | [S4](#s4-landings-that-judge) |

## Before and after

The goal that orders the slices: a consumer seeds about 120,000 small files as one patch into a CSI volume whose
hosts pod has a 1 GiB memory limit (the chart's `hosts.resources`), shared by every `agentfs host` on the node. S0
delivers it; S1 to S3 make what is left fixed.

| One local run, release build: a 4.6 GB patch of 116,858 files | Today | S0 | S1 | S2 | S3 |
|---|---|---|---|---|---|
| Peak anonymous memory while it lands | 783 MB | ~400 MB | ~130 MB | ~60 MB + working set | working set + table cache |
| Resident, reopened with nothing to land | ~330 MB | ~330 MB | ~60 MB | ~60 MB | the table's cache |
| Largest patch | 131,072 paths (`MAX_PATCH_PATHS`); a take past ~280,000 files fails `TooLarge` at the 96 MiB frame | same | same | no limit from memory | same |
| The patch's bytes written to the journal | twice (the Apply step's pieces, then the take's) | twice | twice | never: bodies name git blobs | never |
| A fast-forward landing reads | three whole snapshots; the tree walked whole twice | the change's difference | same | same | same |

Figures after "Today" are design estimates; each slice's measure replaces them. Today's 974 MB RSS is 783 MB
anonymous plus ~190 MB of clean pack pages, which the owner does not count (2026-11-20). The 783 MB: ~330 MB resident
(every file's name, value and line map in the actor's and the builder's trees; 342 MB RSS at a reopen) and 454 MB of
transients: the take as one JSON record (67) and its frame copy (41), the incoming snapshot with every line map (87),
line bytes (55), the diff (28), tree clones (76), the builder's whole-tree rebuild (100). Figures count the host
process; its `git fast-import` child is in the same pod, which S0's kind check measures whole.

## Requirements and background

| # | Requirement | Source |
|---|---|---|
| R1 | A change is recorded before its call returns; a take is recorded at its step record, never before | AGENTS.md principle 1 |
| R2 | History is never rewritten; every commit stays as the git model says | AGENTS.md principle 7 |

Background, the owner's guidance ([OWNER-GUIDANCE.md](../../OWNER-GUIDANCE.md)), not requirements:

- The quote above (2026-12-21): a question and a direction, not a stated rule.
- "I dont have a number in mind. Im just looking to cut waste", and a memory bar counts only what the kernel cannot
  reclaim (2026-11-20). No fixed memory target binds this page.
- State formats: "drop support. we are pre-production" (2026-11-06); "go ahead and break things. we are not at a
  1.0.0 release yet" (2026-11-12); the CSI plugin and its hosts are always one release, "Q3. no" (2026-12-09). So a
  slice that changes the state format refuses an older volume and the operator starts a new one, as today
  ([upgrading](../runbooks/upgrading-the-sidecar.md#when-the-state-format-changes)). No conversion, no runbook that
  opens a volume with the old release.

| New term | Means | Why needed | Existing term it could be |
|---|---|---|---|
| body | everything one take, fork start or Apply step changes, as one immutable sorted file in the state area that its step record names | the part of a step that grows with files leaves the record | the step's `Change` (today inside the record) |
| walk | reading two or three commits' trees side by side in history's own order, skipping a folder whose git id agrees | replaces whole snapshots | none |
| file table | the per-file state at a durable built point, on disk; it is the checkpoint | bounds the resident state | the builder's trees and the checkpoint's objects and locals |
| working set | what a landing holds whatever its file count | names the bound | none |
| frozen layer | a body's face in the overlay: its block indexes and filters, dropped once built | lookups before the build | the term [latency and upkeep](future/latency-upkeep.md) defines |

## The shape

```text
 take worker, no lock                 body file,     actor, lock held for fixed work
 ┌────────────────────────────────┐   fsynced,      ┌──────────────────────────────────┐
 │ walk: base ║ incoming ║ current │   named by      │ journal: … Step { head, body }   │
 │ judge one identity (S4)        │ ──digest──────▶ │ the step record is the commit    │
 │ body writer: external sort     │                 │ overlay: frozen layer per body   │
 └───────────────┬────────────────┘                 └─────────────────┬────────────────┘
                 │ reads trees and blobs                              │ steps in order
 ┌───────────────▼────────────────┐     commits     ┌─────────────────▼────────────────┐
 │ history.git: names, values,    │ ◀────────────── │ builder: fast-import, table rows │
 │ bytes (the source)             │                 │ per batch; the checkpoint at B   │
 └────────────────────────────────┘                 └──────────────────────────────────┘
  a view's lookup ─▶ in-memory layers (small steps) ─▶ body layers ─▶ file table (redb)
```

| A LevelDB-style store has | Here |
|---|---|
| a write-ahead log | the journal: fixed-size step records, each the commit point (R1) |
| a memtable | the overlay's in-memory entries of small steps (saves, renames, points), as today |
| immutable sorted tables with fence keys and filters | bodies |
| a base level, compacted from the tables | the file table, written by the builder at each built batch |

## Design rules (design choices)

1. **Pack, then ref.** A step record is fixed-size. Whatever grows with files is in its body, durable under a digest
   name before the record names it; a body no record names records nothing.
2. **One source per fact.** History holds names, values and bytes; the journal after the checkpoint and the file
   table at it hold what history does not (times, object and directory numbers, forms). Caches of blobs, leaves and
   table pages never win.
3. **Nothing under the actor's lock grows with a step's files.** Deciding, sorting and writing run on the take worker;
   the lock checks what changed since the decision, appends one record and pushes one layer.

## Canonical shape

- **Domain.** A take, a fork's start and an Apply step keep their meaning and their one commit point. Their change
  moves from inside the record to a body the record names. The built trees become the file table, which is the
  checkpoint. No ledger rule and no model change.
- **Patterns.** Objects before refs (git's pack, then ref; the builder's own order); a log-structured merge tree
  (LevelDB, RocksDB: above); the store as its own checkpoint (SQLite's WAL checkpoint); external merge sort; git's
  `traverse_trees` walk, skipping folders whose ids agree (merge-ort); a read-through, content-addressed cache.

## Bodies

| | Parts in the journal | Body files, pack then ref (chosen) |
|---|---|---|
| A take refused, or failed part way | its parts stay in the journal, dead, until compaction; a commit-frame or `Abandoned` record must name them | its file is unlinked; one never named is removed at open |
| A workload's `fsync` | waits for every take byte appended before it | never waits for a body |
| The disk fills while a take writes | the journal append fails: a recording failure | the take fails and stays queued; saves keep recording |
| Compaction | carries live parts | unchanged |
| Cost | none beyond the records | two fsyncs per body step (the file, its directory), off the lock |

- **Written.** The take worker streams the walk's entries into fixed sort buffers, spills sorted runs and merges them
  (external merge sort), writes `bodies/tmp-<n>`, fsyncs it, renames it to `bodies/<digest>` and fsyncs the
  directory. Only then does the actor append the record naming the digest. The same decision writes the same file.
- **Indexed.** Three sections, each sorted by its own key: identities (a file's identity, path, metadata, form, value
  as a side's `lines/` leaf id or, merged in S4, inline, and bytes), names by directory then name (point lookups and listings) and directories by path. Each section is 64 KiB
  blocks, an index of each block's first key and a Bloom filter (10 bits a key). A lookup is a filter check in memory
  and at most one block read and decode per layer that may hold the key.
- **Bytes are not copied.** A body names each file's bytes as ranges of git blobs, already durable: a take's are
  history's, reachable from its queue, collision or fork refs until the step is built; an Apply step's are history's
  or the inbox's, whose `inbox/<n>` ref stays until the patch's verdict. The builder names a blob history holds and
  feeds only those it lacks. A copy would only buy random reads of deltified blobs, which the existing read-through
  cache gives (up to 8 MiB through 16 MiB; larger blobs streamed once to an unlinked file).
- **Lifetime.** A body is live while a record after the checkpoint names it. The compactor unlinks bodies its new
  checkpoint covers; open unlinks every other file under `bodies/`. No record names a dead body.
- **Every body step alike.** A take, a fork's start (its upstream's head to its start commit) and an Apply step. A
  save, point, rename or replace keeps today's record: none grows with a tree's files.

## The file table

| | (a) history's trees on demand | (b) an embedded B-tree: redb (chosen) | (c) a log-structured store: fjall, RocksDB | (d) LMDB through `heed` |
|---|---|---|---|---|
| A directory's listing | paths are hashed into 256 by 256 folders: a listing reads them all | one range read | one range read over levels | one range read |
| Times, object and directory numbers | not in history | rows | rows | rows |
| Readers while the builder writes | git objects never change | MVCC: readers keep the last commit | snapshots | MVCC |
| Memory | grows with the files | its page cache, a fixed size | fixed, plus background compaction | clean mapped pages, not counted |
| Against | fails the listing | a new library; the file never shrinks without an offline compaction | a second log-structured layer under bodies, with its own compaction threads | a C library and a fixed map size; a long reader pins pages |

redb because the base level is written in batches and read by point and range: a B-tree with MVCC readers fits, its
two commit levels map onto "rows at every batch, durable at the checkpoint", and its cache size is fixed. S3 records
this under [Technology choices](../architecture.md#technology-choices).

<details><summary>Rows</summary>

| Table | Key | Holds |
|---|---|---|
| names | tree, directory, name | object |
| objects | tree, object | identity, metadata, form, freshness, length, the blob ids of its `files/` entry and `lines/` leaf, times |
| identities | tree, identity | object |
| dirs | tree, path | number, metadata, times |
| decisions | tree, lost version | winner (S4) |
| checkpoint | none | the rest of today's checkpoint: the built point, pointers, upstreams, opens, page writes, unread chunk and point batches, groups, step heads, carried files |

</details>

- **The table is the checkpoint.** Today's checkpoint already holds every file's times, objects and forms, which
  history does not. The table takes that place, so per-file state at B is written once. The builder commits each
  batch's rows without an fsync (`Durability::None`); a compaction's commit at B is durable (`Immediate`) and holds
  the small fields folded at the same B. A crash reopens at the last durable commit, which is the checkpoint: the
  fold and the builder replay the records after it, as recovery does from a checkpoint today. The journal and the
  built log are trimmed only to that point. A missing or unreadable table refuses the open, as a missing checkpoint
  does now.
- **Under the overlay.** Every read goes through the overlay first. At a built event the actor drops the layers the
  batch covers and swaps in a read transaction opened after the batch's commit, in one hold: a lookup finds a step
  in a layer or in the table, never in neither.
- **A failed commit** is a failed batch: the built point does not move, the layers stay, and history raises its
  alarm as a failed builder does today.
- **Forks.** A fork's rows are copied from its upstream's inside the batch's write transaction, at the fork step's
  position, so they are the upstream's at that step. Until then the fork reads its upstream's rows under the layers
  at or before its fork step. The copy costs builder time in proportion to the upstream's files, which the lag gate
  counts toward its 120 s.
- **Its schema is part of the state format.** A test derives a digest of the table definitions and fails when it
  changes without the format moving.

## Under the actor's lock

| Work when a take lands | Today | After S2 |
|---|---|---|
| the refusal check: did a step after the decision touch a key it read | every read key against the touched set | each key touched since the decision, looked up in the decision's sorted key run |
| numbering files new to the tree, forms, the trial transition (D1) | per file | none per file: a number follows from the step and the identity's rank (a member's is minted as today); forms and D1 are checked on the worker, each changed path's directories among the read keys, so a later removal refuses the take |
| writing the record and its bytes | the whole record and every byte | one fixed record |
| applying it | per file, twice | one frozen layer pushed; the view's page drops run off the lock from the body |

## Contracts

| Module | Takes | Gives | Never | Errors, ordering |
|---|---|---|---|---|
| walk | two or three commits and the store | identities and directories that differ, in history's order, each with its value on each side | reads a folder whose id agrees on the sides it compares; holds more than one folder per level per side (3 + path depth levels) | a read error ends the take, which stays queued |
| body writer | entries in any order | `bodies/<digest>`, durable | is named before its directory's fsync; writes the journal | ENOSPC or EIO fails the take and unlinks its temporary file |
| body reader | a digest | point lookups and ranges per section; entries in order for the builder | holds more than one block and its index and filter | a short or corrupt body is a format error, the same as a corrupt frame |
| overlay | steps in record order | a lookup's newest answer: in-memory layers, then body layers, then the table (before S3, the built trees) | drops a layer before the table commit holding its last row | none of its own |
| file table | the builder's rows per batch; the checkpoint at B | reads at one committed point | is written by anything but the builder; wins over a layer | a failed commit fails the batch |
| judge (S4) | one identity as met on three sides, and `Lookups` | applies, with its candidates; or nothing to do | reads another file except through one named lookup | a lookup's error, unchanged |

## Slices

Two format bumps, not one: S3's table replaces the checkpoint, itself a state format change, and folding it into S2
would make S2 the whole project. Every slice's fast tests run at small N (1,000 against 10,000 files); large sizes
are release figures only, which warn and do not fail (the owner, 2026-11-13 and 2026-11-20).

### S0, the tracer (no format change)

A patch landing, cut so that what it holds beyond the tree's resident state does not grow with the files: its fork
start, its Apply step and its fast-forward take. Non-goals: the resident state, the record's own size, takes that
judge, syncs.

- The decision walks base against incoming. It asks the crossing rules only of the changed paths, looking up each
  path's directories for `HEAD`, `objects` and `refs` on both sides, and takes the plan's keys and the consulted keys
  from the same walk. No whole snapshot, no line map beyond the record's, no diff.
- Each file's bytes come from its store's reader on the incoming commit: a lines or whole file's blob, a database
  member's pieces. No line bytes are read.
- The record is serialized once, straight into its frame; no tree clone beyond the one the transition writes.
- The builder moves the ref and edits its trees by the take's lists: no whole snapshot, no install. A fork made at
  its upstream's head writes its first commit as edits, not whole.
- The fork start and the Apply step's plan read the base by walking it, not as a whole snapshot.

Done when:

- **A hard transient bar.** A counting allocator, as `crates/agentfs-engine/tests/tree_overlay_alloc.rs` counts,
  measures the peak live bytes during a patch landing minus the live bytes just before it, at 1,000 and 10,000 files.
  It stays under 2 times the step record's encoded length (today's is about 7 times), and the bytes per added file
  between the two sizes stay under a fixed slope. The test runs red on today's code before S0 starts.
- **A full oracle.** The test `fast_forward_matches_the_judge` compares the streamed decision with
  `agentfs_referee::land`, `touches` and `consulted` on generated cases. It compares the whole take record (files,
  names, directories, lengths), the plan's and the read keys, and every file's bytes. Cases: nested repositories with
  locks changed and unchanged, deletes the crossing rules keep, deep and keyed `.git` paths, database groups,
  directory metadata changes, symbolic links and renames. The oracle is a cargo feature of the engine's tests
  (`oracle`), on in the conformance replay and off in the allocator test, where it would count the snapshots it
  builds.
- **The builder's tree checked.** After a fast-forward, and after a fork made at a commit, the next commit's tree id
  equals the tree id a whole listing gives (the oracle and the conformance replay check it).
- **Crash and regression tests.** The crash-point and failpoint tests (kills at `tree.take_decide` and
  `tree.take_apply`) and the phase-1 regression tier pass.
- **The consumer's goal, numerically.** A kind job seeds 120,000 small files as one patch into a volume whose hosts
  pod has a 1 GiB memory limit (an example limit), beside a second idle host, then sends a re-seed that changes 1% of
  them. It reads the hosts pod's cgroup anonymous high-water mark and asserts it stays under a stated bar well below
  today's figure. The job is shown red on the release before S0. It runs in its own workflow, its time stated.

Docs: trees.md "Takes" and "The Apply step"; patches.md "Landing a patch"; performance.md's landing figure, and a
release figure in `image.yml`.

### Open review findings on S1 to S3

A second review (2026-12-21) found these still open; S1 to S3 do not start until a design pass settles them:
the file table cannot be the checkpoint while the builder commits rows past B (who owns the built point); bodies
named by digest can be unlinked while live; a room rule for body writes and live body bytes in the compaction
trigger; the cost of not copying take bytes (page fills inflate whole blobs; large images copied to disk); a builder
contract, and the rule that neither history nor the inbox is pruned while a record names their blobs; a body key by
object number; and an alternative to weigh, a sorted base level in the body format itself, which keeps forks cheap
(every patch is a fork).

| Slice | Delivers | Done when | Docs it moves |
|---|---|---|---|
| **S1** (no format change) | Line maps out of the resident state: a built file's value is its `lines/` leaf's blob id, parsed on demand through a fixed-size cache keyed by that id; saves since the built point keep theirs in the overlay | the allocator's live bytes per file after a reopen, at 1,000 and 10,000 files, under a bar set from the first measure; phase-1 regression and the conformance replay pass; the reopen figure warns above its bar | trees.md "File maps" and "The view"; performance.md |
| **S2** (format `agentfs-trees-16`) | Bodies for takes, fork starts and Apply steps; no byte copies; fixed step records; a frozen layer per body; the builder reads bodies in order; the inbox's plan streams into the body; `MAX_PATCH_PATHS` dropped from the contracts, the inbox's admission and `serve-git`'s pre-receive (its reason was memory) | the allocator's peak during a patch landing and a fork's start grows less than 1.75 times from 1,000 to 10,000 files; kills before a body's fsync, before its directory's fsync and after its record each reopen consistently, with no body left unnamed; a refused take unlinks its body; ENOSPC while writing a body fails the take and a save beside it records; format 15 is refused naming the runbook; phase-1 and conformance pass; a release figure lands 300,000 files | trees.md "The journal", "Takes", "The Apply step"; patches.md (no path limit); the upgrading runbook (format 16); architecture.md's module map |
| **S3** (format `agentfs-trees-17`) | The file table as the checkpoint; the actor's and the builder's built trees deleted; reads under the overlay; forks' rows; the read transaction swapped at each built event | the allocator's resident bytes after a reopen grow less than 1.2 times from 1,000 to 10,000 files; a kill at each point of a batch (pack, rows, built log, refs) and of a compaction (durable commit, trim) reopens with the same files; an unclean open replays only records after the durable point; a fork's rows equal its upstream's at its fork step; phase-1 and conformance pass | trees.md "The journal", "Recovery", "History trails the files"; architecture.md Technology choices; the recovery runbook |
| **S4** (gated on Q1) | Landings that judge lines, streamed: [below](#s4-landings-that-judge) | the frozen oracle agrees on every generated case below; the allocator's peak during a colliding landing grows less than 1.75 times from 1,000 to 10,000 files; phase-1 and conformance pass | trees.md "Takes" and "Collisions"; the engine library page |

### S4: landings that judge

After S3, a landing that is not a fast-forward still reads three whole snapshots and judges them whole, and so does
every sync. S4 streams landings: the judge takes one identity at a time from the walk and asks named lookups for
anything else. Syncs stay whole in either answer: their name fixed point, orphan loop and kept groups, and R6.1's
"shows the same" test, are not designed to stream; a later slice takes them if a figure shows the need.

**Q1 (absolute requirement).** *Must a landing that judges lines hold memory that does not grow with the files it
changes, even at the cost of S4 now?* Binding sentence if yes: "Every landing, colliding ones included, lands in the
working set." It rules out shipping S0 to S3 alone as the finished design.

| | No: defer S4 until a figure shows a judged landing over budget (recommended) | Yes: build S4 after S3 |
|---|---|---|
| Gives | the measured case (a seed, a patch on an unmoved head) and the resident state fixed, soonest | every landing bounded |
| Costs | a large patch onto a moved head, or a large colliding fork landing, still holds three snapshots: hundreds of MB at 100,000 files | the largest slice, about S2 and S3 together (an estimate): the referee's entry points rewritten, every engine call site of them moved |
| The owner sees | the same history; large judged landings can still take hundreds of MB | the same history; any landing fits the working set |

The answer decides whether S4 is planned work or a parked slice.

<details><summary>What S4 must get right (the merge rules, the review's corrections)</summary>

| Rule | Streamed as |
|---|---|
| Folders skipped | only where base and incoming agree; nothing is taken whole but a true fast-forward (taking one side's folder whole fails `names/`, keyed by identity, R11.2 partners in other folders, and R3e) |
| Crossing (R17) | a transform of each identity before the judge, not of the whole change; the file pass writes a run of the directories a kept delete keeps, which the directory pass joins (`an_objects_delete_never_lands_and_never_syncs`, a nested `git gc`) |
| Rule 14 | a lookup `entries_under(side, dir)` over the names section; the base's seen entries a run keyed by directory, from the walk; the directory pass runs after the file passes (the case: the upstream adds `d/new`, the change removes `d`) |
| R3e, whole or not at all | pass 1 writes every candidate to a run sorted by `Order` (`verdicts.rs`), de-duplicated (directory and metadata losses are sets); `Applies` carries its candidates; pass 2 writes what applied, or every collision in `Order` |
| P1 and the sync cut | merge-joins of each plan's sorted key run with the held keys: one run per queued entry on disk |
| Prior decisions | the `decisions` table, per tree, along the first parent, newest winning (as `prior_decisions` reads them); looked up only for an identity current lacks |
| Current | the table at the decision's built point, never the actor's names; a new file's object follows from the step and its rank |
| The judge's surface | `Lookups` with `type Error: From<Error>` (as `Landed` in `undecided.rs`); a referee-owned decided file, not the engine's `DecidedFile`; `Met`; a judge for directories; the lookups each changed path costs, stated |
| The oracle | today's `land`, `touches` and `consulted`, frozen as a test-only oracle; compared on commit tree ids, the `Agentfs-Collisions` trailer byte for byte, plan keys and reads; generated cases forcing shared fan-out folders, keyed `.git` paths, deep paths, a directory removed under an upstream's add, a nested `gc`, R11.2 across folders, swaps, rename-overs, prior-decision chains |

</details>

## Costs and deferrals

- Two format bumps (S2, S3); each makes an operator start a new volume.
- Disk: bodies until their step is in a checkpoint; the table, about 300 bytes a file a tree (an estimate), a copy per
  fork, never shrinking without an offline compaction. Two fsyncs per body step.
- A first page fill of a taken file inflates its blob; a cold save or lookup parses a leaf or reads a table page.
- The bound as met: each unbuilt body keeps its block index and filters in memory, about 2 bytes an entry (1.25 MB a
  section at 1,000,000 entries); a judged file is expanded line by line; `git fast-import` holds its own object table.
- Not covered: a sync reads whole snapshots, so a fork syncing after a large upstream change (a seed into a volume
  with forks) still holds three of them. Given up: forks sharing the built state in constant time.

Deferred: a two-level index of a body's blocks (partitioned index and filters) until a figure needs it; syncs
streamed; the producer's `patch submit --dir`, which holds every path in its own process, outside the host's limit; a losing change's trailer naming every line (history's format, git
model §7). A save's and a large file's speed stays [save and take speed](future/save-and-take-speed.md)'s.

For the code architects (parked): the sort buffer, block and cache sizes; who folds the checkpoint's small fields for
the builder's durable commit at B; how the lag gate and the overlay limit count a body layer (its index and filters,
or its entries); the view's page drops for a large body off the lock; `fast-import`'s memory on a large tree.

## Reconciling with the code

| Code today | Change | Cost |
|---|---|---|
| `journal/mod.rs`: `TakeRecord`, `ForkStart`, `Change::Apply` hold every file; `Entry::Bytes` holds their bytes; `MAX_FRAME` caps them | S0 serializes them once; S2 gives them a fixed head and a body digest, and drops `Bytes` for them | large: the record types, `fold.rs`, `compaction.rs`, `built_log.rs` |
| `takes.rs` `decide`, `record_take`: three snapshots, clones, a trial transition, every byte appended under the lock | S0 walks a fast-forward; S2 moves numbering, forms and D1 to the worker and appends one record | large |
| `history/take.rs` `plan_landing`, `decide_landing`, `take_bytes`; the `cfg(debug_assertions)` check | S0's walk and the oracle test; S4's judge and `Lookups` | medium in S0; large in S4 |
| `history/builder.rs` `take`, `fork_start`: `snapshot()`, `install`, a pass over every name; `whole` for a fork at a commit | S0 edits by the take's lists; S2 reads bodies; S3 writes rows | large |
| `tree.rs` `Tree`, `Files`, `Names`, `Dirs`: imbl maps of every file, values included; `journal/compaction.rs` `Checkpoint` with `objects` and `locals` | S1 drops values; S3 makes the built layer a table handle and the checkpoint the table's durable commit | large, in S1 and S3 |
| `MAX_PATCH_PATHS` in `agentfs-contracts`, `inbox.rs`, `admit.rs` | S2 drops it; the recording engine's own cap stays until it is deleted | small |

---
History: drafted 2026-12-21 from the measured landing and the owner's question of that day; revised the same day.
