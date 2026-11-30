# Database groups on tree volumes

**Proposed, not built.** This page proposes recording a database and its journal files on a tree volume as one
**group**: recorded at each of the database's commits as one point in time, as a crash would leave its files, and
landed and synced whole. The commit that lands the last slice deletes this page and moves the behaviour into
[trees](../../trees.md), the [library pages](../../library/agentfs.md) and the operator docs.

**Layer: Module** (Domain · System · Service · **Module** · Interfaces · Implementation). The modules are the Rules
domain, the tree engine, the views and the landing rules.

**What you are asked:** three choices, each general guidance.

| # | Question | Recommended |
|---|---|---|
| Q1 | May the database rules below enter the ledger as approved: a database's files stay ordinary Linux files, recorded at each commit? | A: yes, as listed |
| Q2 | When a database commits faster than history can store it, what gives way? | A: its own commits wait |
| Q3 | Are the app's secret files beside its databases recorded? | A: no, they stay `-agentfs` |

**What changed since your last look:** members are ordinary files copied at each point (both shapes compared); the
rollback journal's removal, Hermes' commit, is a point; nothing is folded; Q1 asks the ledger rules; costs have numbers.

## Today

```text
 state.db          open ─ write ─ fsync ─ write ─ fsync ─ ··· held open for the program's life ··· ─ close ─▶ save
 state.db-journal  made ─ write ─ fsync ─ close ─▶ save ─ unlink ─▶ save              (once per transaction)
                   ✗ history holds every journal, and state.db only at exit: no commit is one point of the database
 app.log           open ─ append ─ append ─ ··· never closed ···                       ✗ never saved
 info/attributes   *.db* agentfs.commit=fsync agentfs.group=sqlite                    ✗ volume refused at open
```

A tree saves a file at its last close ([trees](../../trees.md#what-a-tree-does)), so the Hermes example marks its
databases, sessions and logs `-agentfs` ([Hermes rules](../../../deploy/examples/hermes/README.md)). On FUSE, upstream
Hermes uses a rollback journal (`journal_mode: delete`, [its CI config](../../../ci/hermes/hermes/config.yaml)).

## Requirements and background

**Requirements** (asked as absolute and answered yes): **R1** (2026-11-09) this page lives only until its slices are
built; **R2** (2026-11-20, "A") a point holds the bytes the workload wrote, whatever history's rebuild says.

**Background** (the owner's guidance, revisable; [OWNER-GUIDANCE.md](../../../OWNER-GUIDANCE.md)):

- "what if we just added all the files to agentfs including SQLite?": he picked "B", database groups on tree volumes
  before the first deploy on a CSI claim (2026-11-30).
- Close stops waiting for the disk, fsync keeps its POSIX promise: "A" (2026-11-21). "My biggest concern right now
  is latency" (2026-11-21). Slowing the workload's new writes to the builder's pace past a budget: "yes" (2026-11-20).
- "drop squashing" (2026-11-05; the model's rule 7, full lineage). Close-to-open, ledger R1.1: "Go" (2026-11-03).
- "Whole seems best, right? A partial application has unknown side effects" (2026-10-16). A held file may delay
  landings: "it seems low risk for them to be indefinitely delayed" (2026-11-04). "It's all event driven" (2026-10-24).

**New terms**

| Term | Meaning | Why needed | Could be |
|---|---|---|---|
| group | a database and its journal files, recorded, landed and synced as one; a path with `agentfs.commit=fsync` and no `agentfs.group` is a group of one | a database is several files valid only together | the recording engine's group, same lines |
| member | one file of a group | to say what is copied and what is skipped | — |
| group kind | the suffixes a kind of database uses (`sqlite`: `""`, `-wal`, `-journal`, `-mj*`; `-shm` never recorded) | Rules must know the members without reading the files | `agentfs.group`'s value |
| point | every member's bytes and names at one instant, one journal step and one commit naming one writer | the unit history restores | a save of several files |

## The proposed shape, designed twice

Both shapes give history the same points; they differ in where a member lives between points.

| | **B. Ordinary files, copied at each point (current choice)** | A. Journaled shared files (the last draft) |
|---|---|---|
| a member's bytes | an ordinary Linux file, served as an [untracked file](../../trees.md#rules-and-the-untracked-area) is | the journal and a file map shared by every open |
| a write | a Linux write; the view notes its range | journaled before it returns |
| a point | the ranges written since the last point (whole files at the first point and after a recovery), copied to the state area while the group's own calls wait, appended before the call returns | a journal record number |
| an fsync costs | the bytes written since the last point | one record |
| writes between points | in the file only, as the recording engine's class promises ([guarantees](../../guarantees.md#files-changed-in-place)) | in the journal, though history keeps only points |
| new machinery | the point copy (the fork's [one-instant copy](../../trees.md#rules-and-the-untracked-area) exists) | a second way to show a recorded file, the largest piece |
| gives up | journaling of each member write (the model's rule 12) | close-to-open for members (R1.1) |

B is chosen: SQLite needs only one instant of every file, per-write journaling adds nothing history keeps, and B
builds on what the untracked half already proves. Tracked files are untouched by either.

**Module contracts** (who owns what):

| Module | Takes | Gives | Never |
|---|---|---|---|
| Rules (`agentfs-rules`) | the operator's `info/attributes` | a name's group and role; the group kinds' one home; a line recording a member without the rest refused, naming it | reads a file |
| Views (`agentfs-fuse`) | calls on members | each write's range and writer, each fsync, close, unlink, rename and truncate, to the actor | decides a point |
| Tree engine (`agentfs-engine`) | those events | the point decision (the actor's, one place), the copy, the step before the call returns; history builds it as one commit, opaque (no line map); recovery's point | holds other files' calls for a copy |
| Landing rules (`agentfs-referee`) | a group's point | one lock key; one version that lands, syncs and loses whole, the upstream winning | merges lines inside a member |
| Volume, Clients, Replication | — | nothing new: a point's commit is pushed as any commit | — |

**The change to the save model.**

```text
 A TRACKED FILE (unchanged)              A MEMBER                          THE POINT
 open ── writes, private ──┐             open ── writes ── at once ──┐    every member's ranges since the last
 close ──▶ save, lines     │             to every open (Linux)        │    point, copied at one instant, then
   aligned and merged ─────┘             fsync, the -journal's unlink ┼──▶ one journal step, one commit, one
                                         or truncate, the last close, │    writer, before the call returns;
                                         another writer, a fork,      │    -shm never; history builds it as
                                         64 MiB written, a recovery ──┘    one opaque version
```

### Q1 (general guidance): may these rules enter the ledger as approved?

The ledger admits a new rule only with your answer. These are shape B's rules; A's would swap R16 for an exception to R1.1.

| Option | What it gives | What it costs | What you would see |
|---|---|---|---|
| **A. Yes, as listed (recommended)** | the model and library can be built | members' writes between commits are in the file, not the journal | the app runs as on a local disk; history has a commit per database commit (Q2) |
| B. Shape A's rules instead | every member write journaled | an exception to R1.1; the largest new piece | the same history, slower to build |
| C. No | nothing changes | databases stay unrecorded; the 2026-11-30 pick undone | as today |

The rules: **R16** a member is an ordinary file of its tree, recorded only by points (R1.1 and the model's rule 12
govern the tracked half); **R16.1** a point at every trigger below, none dropped; **R16.2** a group is one version that lands,
syncs and loses whole, the upstream winning; **R16.3** a group is one lock key; **R16.4** a fork starts from a point
taken at its step. Your answer is recorded with them, as the 2026-11-18 batch was.

## Canonical shape

**Domain.** The [Rules domain](../domains/rules.md#2-database-groups-size-and-store-hints) already names groups and
RU4 ("a database group is shown, hidden and recorded whole"); this page builds it on trees. A member joins no
transaction: its calls are the tree's, as an untracked file's are, so R5.5 never stages part of a group.

**Patterns and prior art.**

| Prior art | What it proves | Used here as |
|---|---|---|
| [SQLite's atomic commit](https://www.sqlite.org/atomiccommit.html) and [WAL](https://www.sqlite.org/wal.html) | SQLite recovers from any state a crash leaves if every file is taken at one instant; a rollback commit is the journal's deletion (or truncation, or zeroed header); a WAL commit is the log's fsync at `synchronous=FULL`, a checkpoint's at `NORMAL`; `-shm` is rebuilt | the triggers below; one instant per point; `-shm` skipped |
| The recording engine's [fsync class](../../recording.md#files-changed-in-place-the-fsync-class) | groups copied at one instant, run in CI against SQLite | the same lines, kinds and copy; not its timer, nor its mount-wide rename hold (the hold here is the group's names only) |
| The tree's fork copy | a held-open database copied as a power cut would leave it, made durable under `.staging/` before its step | the point copy's mechanism |
| [LiteFS](https://fly.io/docs/litefs/how-it-works/) | a FUSE filesystem can find a rollback commit at the journal's deletion; it reads WAL frames for the rest | the journal-deletion trigger; not its reading of SQLite's format |
| [Litestream](https://litestream.io/how-it-works/) | shipping log frames restores to any transaction | not used: it reads SQLite's format and owns checkpoints |

## Design rules (design choices)

1. **A member is an ordinary Linux file of its tree, and only a point records it.** Its own close saves nothing.
2. **A point is one instant of the whole group**, recorded before its call returns, durable before an fsync returns.
3. **After its point, a group is one unit**: one lock key, one version that lands, syncs and loses whole.

## When a point is made

| Trigger | The commit it catches |
|---|---|
| the unlink of `-journal`, or its truncation to zero | a rollback-journal commit (`delete`, `truncate` modes), at once |
| an `fsync`, `fdatasync` or `O_SYNC` write of a member | a WAL commit at `FULL`; a checkpoint; in `persist` mode the previous commit, at the next transaction's first sync |
| the group's last close; a stop; a recovery after a kill | the last state, as the files hold it |
| the first write by another writer than the last point's | none: a commit names one writer |
| a fork made of the tree | the fork's base |
| 64 MiB written since the last point (a constant, a placeholder to measure) | commits that never sync (`synchronous=OFF`, or WAL at `NORMAL` between checkpoints) |
| a rename into or out of a group's names | the new membership: the point after the rename holds it |

`agentfs.commit=fsync` alone makes a group of one: a log held open is recorded at each fsync, every 64 MiB and its
close. `agentfs.group` alone refuses the volume at open, naming the line.

### Q2 (general guidance): when a database commits faster than history can store it, what gives way?

Each point stores the whole database in history again, and a busy app can commit faster than history builds it.

| Option | What it gives | What it costs | What you would see |
|---|---|---|---|
| **A. Its own commits wait (recommended)** | every commit a point, full lineage; other files never wait | with two of its points unbuilt, the database's next commit waits for one build (about a second per 100 MiB, a placeholder) | a busy large database commits at history's pace; a quiet app never waits |
| B. Unbuilt points fold into the newest | the app never waits | commits under load never reach history, against "drop squashing"; folds must never cross a writer, a fork's point or another file's commit | fewer commits than the app made |
| C. A point only after the database's own size has been written | history grows about as fast as the app writes | most commits are no point; "recorded at fsync" lost | a few points per day for a quiet app |

The answer becomes R16.1's wording. Storage costs the same per point in every option (below).

## Forks, landing and syncs

| Case | What happens |
|---|---|
| a fork's point, upstream's group unchanged since the fork's base | lands whole |
| both changed the group without seeing each other | the upstream's version wins whole; the fork's point stays in history as the loser |
| a landing or sync that writes a member | waits until no member is open in that tree (one lock key), as for any held file |
| a new fork | starts from a point at its step; its untracked copy is taken as today |

**The landing stall.** Hermes holds its database open for life, so a fork's point lands only once the upstream
program exits, and the fork's later saves wait behind it (P1). A fork that never writes those databases is not held.

### Q3 (general guidance): are secret files beside the databases recorded?

Hermes keeps an `.env` and a token store (`auth.json`, refreshed by the app) beside its databases. The example marks
both `-agentfs`, so they never reach history, remotes or forks. "All the files" would record them too.

| Option | What it gives | What it costs | What you would see |
|---|---|---|---|
| **A. Kept out, as today (recommended)** | no credential in history or on any remote | a restored point brings back the databases, not that moment's tokens | the app keeps its live tokens after a restore |
| B. Recorded like any file | a restored point carries its tokens | every token on every remote for good; removing one is a [manual rewrite](../../runbooks/history-rewrite.md) | tokens in the chart's git server |
| C. Recorded encrypted (a clean filter) | tokens restorable, unreadable without a key | new machinery and a key to manage | deferred |

The answer sets the example's `attributes`. **Adopting an existing database:** rules decide only for new names, so
stop the program and move its directory out of the mount and back in; one call, so the group arrives whole.

## The model, the ledger and git-model.md

This changes save semantics, so it follows [VERIFYING.md](../../../crates/agentfs-model/VERIFYING.md): model first.

| Where | What it gains |
|---|---|
| Rules ledger | R16 to R16.4 (Q1); R1.1 and the model's rule 12 scoped to the tracked half |
| `MODEL.md` | rule 16; a group kind on some paths, an `fsync` call, the triggers; invariants **G1** a point equals the byte oracle's members at one call; **G2** no commit holds part of a group or a `-shm`; **G3** a member's fsync or `-journal` unlink is covered by a point before it returns; **G4** a point names one writer |
| `git-model.md` | §3 the point step; §6 members and points; §7 a group as one version; §8 the prefix sync over a group; §12 recovery's point; §15 G1–G4; §16 costs. Numbering kept |

**What the full run must show**, once at the end: the regression tier green with `r16_*` scenarios; a second random
generator (every existing call plus the group calls) under new run names, so every existing digest in
`baseline/digests.txt` stays unchanged and the new runs add theirs; the full sweep and `ci/model-digest.sh check
--all` green; the regression seeds re-measured with `ci/regression-seeds.py`; the planted corpus caught whole, with
these added: a point taking two members at different calls, a member saved by its own close, a group merged by lines,
a sync writing an open member, a point with two writers, `-shm` recorded. Power loss is the tracer's (MODEL.md rule 12).

## Costs and deferrals

- **History grows by the whole database per point.** A version over 8 MiB enters history whole, compressed; a
  roll-up may store one under 64 MiB as a delta (not measured); one over 64 MiB stays whole for good
  (`core.bigFileThreshold`), in the store and on every remote. A 100 MiB database committing once a minute adds up to
  about 140 GiB a day before compression. Nothing prunes ([space limits](space-limits.md)).
- **A full state area stops recording for the whole volume**; a point that cannot be copied fails its fsync loudly.
  An fsync costs the bytes written since the last point (whole files after a recovery); the group's calls wait.
- **Two databases are two groups**: a transaction across attached ones is two points. Record locks hold within one
  view, as for untracked databases today.
- Deferred: `restore` and `revert` of groups on trees (M6, [one engine](one-engine.md)); until then a point is
  restored by checking out its commit (slice 3's runbook). Not planned: reading SQLite's format, merging databases.

## What happens next

**The tracer.** A tree volume with `*.db* agentfs.commit=fsync agentfs.group=sqlite` runs three SQLite writers, each
committing numbered rows: `journal_mode=delete` at `synchronous=FULL` (Hermes' mode), WAL at `FULL` with
`wal_autocheckpoint=10` so checkpoints and log restarts happen, and WAL at `synchronous=OFF`. The view host is killed
at a seeded moment, reopened and pushed to a local bare remote. Every point's members, checked out into an empty
directory, pass `PRAGMA integrity_check` and hold rows 1..k with no gap; every commit that returned is held exactly by
a point other than recovery's (the `OFF` writer excepted); and the last point holds every returned commit. A
power-cut leg on phase 1's `dm-log-writes` replay (`ci/power-loss-trees.sh`) checks, at each replayed fsync, that
history holds a point taken at or after it. Non-goals: forks, landing, restore.

**Mutation probes**, each must fail it: no point at the `-journal`'s unlink (the delete writer's exact-k check); no
point at fsync (the WAL writer's); the `-wal` copied one call later than the database (integrity, across a log
restart); the `-wal` left out; recovery with no point (the `OFF` writer's last point); a member saved at its own
close; `-shm` recorded; the point appended after the fsync returns (the power-cut leg).

| Slice | Delivers | Goal served |
|---|---|---|
| 1. Model and ledger | R16 (per Q1, Q2), rule 16 and G1–G4, git-model.md | the model is touched first |
| 2. Groups on one tree (the tracer) | Rules accepts the lines; members as ordinary files; points, triggers and the copy; recovery; groups of one; the tracer, its probes and power-cut leg; a figure: other files' `close_4k` and `create` with a 64 MiB database committing flat out stay within their [release bars](../../performance.md) | restorable at every point; recorded at each commit; pushed like any save; principle 1; no unbounded slowdown |
| 3. Forks, landing, Hermes | the landing rules for groups; a fork's point; the Hermes example's rules (databases, sessions, held-open logs; secrets per Q3) and its CSI run; a runbook for restoring and adopting a database; the full model run; docs moved, this page deleted | forks and landing treat a group whole; the first consumer |

Scope: B is smaller than the last draft, near the recording engine's port this milestone was first sized as.

## Reconcile with existing code

| Code | Today | Change | Cost |
|---|---|---|---|
| `agentfs-rules` `RuleSet::build` | refuses every `agentfs.*` attribute | accepts `agentfs.commit=fsync` and `agentfs.group`; the group kinds' one home | small; the recording engine's `fsync_class` keeps its copy until M9 deletes it |
| the untracked half | ordinary files; the fork's one-instant copy | members served the same way; the copy reused per group, with written ranges | medium |
| the actor and history's builder | one commit per step, one file per save | a point step of several files, one opaque commit | medium |
| `agentfs-referee` | lines aligned per file; lock keys per file | a group as one key and one version | medium; the model leads |
| the recording engine | copies a group under a mount-wide hold | not reused; deleted at M9 | none |

*History: 2026-11-30, first draft; revised after review: ordinary-file members, journal-mode triggers, no folding.*
