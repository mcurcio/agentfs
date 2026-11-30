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
| Q2 | Is the size of the pieces history keeps a database in a setting? | A: no, always 4 KiB |
| Q3 | Are the app's secret files beside its databases recorded? | A: no, they stay `-agentfs` |

**What changed since your last look:** history keeps each member as 4 KiB pieces, saving only those written (the
expert panel's measured choice); the old Q2 is gone, as a point now costs the bytes written; a new Q2; new costs and bars.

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
  before the first deploy on a CSI claim (2026-11-30). On how history stores them: "im not qualified to answer this.
  send the question to expert agents: sqlite, git, replication technologies like DRBD" (2026-11-30).
- Close stops waiting for the disk, fsync keeps its POSIX promise: "A" (2026-11-21). "My biggest concern right now
  is latency" (2026-11-21). Slowing the workload's new writes to the builder's pace past a budget: "yes" (2026-11-20).
- "drop squashing" (2026-11-05; the model's rule 7, full lineage). Close-to-open, ledger R1.1: "Go" (2026-11-03).
- "Whole seems best, right? A partial application has unknown side effects" (2026-10-16). A held file may delay
  landings: "it seems low risk for them to be indefinitely delayed" (2026-11-04). "It's all event driven" (2026-10-24).

**New terms**

| Term | Meaning | Why needed | Could be |
|---|---|---|---|
| group | a database and its journal files, recorded, landed and synced as one; `agentfs.commit=fsync` without `agentfs.group` is a group of one | a database is several files valid only together | the recording engine's group |
| member | one file of a group | to say what is copied and what is skipped | — |
| group kind | a database's suffixes (`sqlite`: `""`, `-wal`, `-journal`, `-mj*`; `-shm` never recorded) | Rules know the members without reading files | `agentfs.group`'s value |
| point | every member's bytes and names at one instant, one journal step and one commit naming one writer | the unit history restores | a save of several files |
| piece | 4 KiB of a member at a fixed offset, one blob in history | history saves only what changed | a chunk |
| marker | a small blob beside the pieces: the piece size and the member's length | marks a folder as one file; holds an empty one | — |

## The proposed shape, designed twice

Both give the same points; they differ in where a member lives between them.

| | **B. Ordinary files, copied at each point (current choice)** | A. Journaled shared files (the last draft) |
|---|---|---|
| a member's bytes | an ordinary Linux file, served as an [untracked file](../../trees.md#rules-and-the-untracked-area) is | the journal and a file map shared by every open |
| a point | the ranges written since the last point (whole files at the first and after a recovery), copied to the state area while the group's calls wait, appended before the call returns | a journal record number |
| gives up | journaling of each member write (the model's rule 12): writes between points are in the file only ([guarantees](../../guarantees.md#files-changed-in-place)) | close-to-open for members (R1.1) |

B is chosen: SQLite needs only one instant of every file, and B reuses the fork's one-instant copy. Tracked files
are untouched by either.

| Module | Takes | Gives | Never |
|---|---|---|---|
| Rules (`agentfs-rules`) | the operator's `info/attributes` | a name's group and role; the group kinds' one home; a line recording part of a group refused | reads a file |
| Views (`agentfs-fuse`) | calls on members | each write's range and writer, each fsync, close, unlink, rename and truncate | decides a point |
| Tree engine (`agentfs-engine`) | those events | the point decision (the actor's), the copy, the step before the call returns; one commit per point, each member a folder of pieces | holds other files' calls; reads a whole member at a point |
| Landing rules (`agentfs-referee`) | a group's point | one lock key; one version that lands, syncs and loses whole, the upstream winning | merges inside a member |
| Volume, Clients, Replication | — | nothing new: a point's commit is pushed as any commit | — |

```text
 A TRACKED FILE (unchanged)   open ── private writes ── close ──▶ save, lines aligned and merged
 A MEMBER                     open ── writes, at once to every open (Linux) ── a trigger below ──▶ THE POINT
 THE POINT                    every member's written ranges at one instant: one step, one commit, one writer,
                              before the call returns; -shm never; history saves only the pieces written
```

### Q1 (general guidance): may these rules enter the ledger as approved?

The ledger admits a new rule only with your answer.

| Option | What it gives | What it costs | What you would see |
|---|---|---|---|
| **A. Yes, as listed (recommended)** | the model and library can be built | writes between commits are in the file only | the app runs as on a local disk; a commit per database commit |
| B. Shape A's rules instead | every member write journaled | an exception to R1.1; the largest new module | the same history, slower to build |
| C. No | nothing changes | databases unrecorded; the 2026-11-30 pick undone | as today |

The rules: **R16** a member is an ordinary file of its tree, recorded only by points (R1.1 and the model's rule 12
govern the tracked half); **R16.1** a point at every trigger below, none dropped or folded; **R16.2** a group is one
version that lands, syncs and loses whole, the upstream winning; **R16.3** a group is one lock key; **R16.4** a fork
starts from a point taken at its step. Your answer is recorded with them, as the 2026-11-18 batch was.

## Canonical shape

**Domain.** The [Rules domain](../domains/rules.md#2-database-groups-size-and-store-hints) already names groups and
RU4 ("a database group is shown, hidden and recorded whole"); this page builds it on trees. A member joins no
transaction: its calls are the tree's, as an untracked file's are, so R5.5 never stages part of a group.

| Prior art | What it proves | Used here as |
|---|---|---|
| [SQLite's atomic commit](https://www.sqlite.org/atomiccommit.html) and [WAL](https://www.sqlite.org/wal.html) | every file taken at one instant recovers; a commit is the journal's deletion, or the log's fsync; `-shm` is rebuilt | the triggers below; `-shm` skipped |
| The recording engine's [fsync class](../../recording.md#files-changed-in-place-the-fsync-class) and the tree's fork copy | groups copied at one instant, run in CI against SQLite | the same lines and kinds; the copy; not its timer or mount-wide hold |
| [LiteFS](https://fly.io/docs/litefs/how-it-works/) | a FUSE filesystem finds a rollback commit at the journal's deletion; keeping only changed pages is cheap | that trigger; only changed pages kept, git's blobs as its LTX files |

## Design rules (design choices)

1. **A member is an ordinary Linux file of its tree, and only a point records it.** Its own close saves nothing.
2. **A point is one instant of the whole group**, recorded before its call returns, durable before an fsync returns,
   complete in its one commit, and costing the bytes written since the last point, never the member's size.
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

`agentfs.commit=fsync` alone makes a group of one: a held-open log is recorded at each fsync, every 64 MiB and its
close. `agentfs.group` alone refuses the volume at open. When points outrun history's builder, the group's own
commits wait, never other files' ("drop squashing"; the 2026-11-20 budget); a point costs only the bytes written.

## How history stores a point

Each member is a folder of fixed 4 KiB pieces. A point hashes only the pieces its written ranges cover, and every
other piece keeps its blob id; each point is still a whole snapshot in one commit, with no replay or compaction.

```text
 point commit                    (100 MiB; names illustrative)
 └─ state.db/                    the member, a folder
    ├─ .agentfs-file             marker: piece size 4096, length 104857600
    ├─ 00/00                     piece 0x0000, bytes 0 .. 4095: offset/4096 in hex, the last
    └─ 63/ff                     piece 0x63ff, the last 4 KiB:  two digits the inner folder
 state.db-wal/ …                 the same; -shm never
```

The piece size is a constant, never read from the database. **The reader:** list the pieces, sort by index,
concatenate, cut to the marker's length (`agentfs restore`, or `git ls-tree -r` and `git cat-file --batch`).

**Why pieces.** SQLite, git and replication experts measured each shape on three synthetic workloads (60–85 MiB
databases, small transactions, rollback mode), not on Hermes.

| Measured | Whole file per point (today's settings) | Whole file with git's deltas on | **4 KiB pieces (current choice)** |
|---|---|---|---|
| history per routine point | 35–43 MiB | 0.6–0.9 MB amortised | **17–52 KiB**; 40–84 KiB in WAL mode |
| a day at one point a minute | 53–61 GiB | 1.2–1.8 GiB | **25–90 MiB** |
| full repack: time, peak memory | 25–166 s, 315–676 MiB | 30–73 s, **3.9–9.8 GiB** | **7–17 s, 196–423 MiB** |
| push of the last 100 points | 3.5–4.3 GB | 45 MB | **2.5–5.1 MiB** |
| time to make a point | 1.3–2.4 s | the same | **about 32 ms**, grows with bytes written |

All restored byte-identical and passed `integrity_check`. The tree engine stores a blob over 8 MiB whole
(`core.bigFileThreshold`); 64 KiB pieces cost 3–10x more; LiteFS's page sets need replay to read.

### Q2 (general guidance): is the piece size a setting?

A SQLite page is 4 KiB by default, so one changed page is one piece. Changing the size later rewrites every piece
once, and the panel measured only 4 KiB pages.

| Option | What it gives | What it costs | What you would see |
|---|---|---|---|
| **A. Always 4 KiB (recommended)** | no key; every volume and mirror alike | a database with 512-byte pages saves up to 8x its changed bytes | nothing to set |
| B. An attribute per path in `info/attributes` | matches an unusual page size | a new [configuration](../../configuration.md) key; volumes sharing a repository may differ | a line per database |
| C. Read from the database's header | matches every page size | reads SQLite's format, which this page does not plan | nothing to set; SQLite only |

The answer decides whether a key is added.

## Forks, landing and syncs

| Case | What happens |
|---|---|
| a fork's point, the upstream's group unchanged since its base | lands whole |
| both changed the group without seeing each other | the upstream's version wins whole; the fork's point stays in history as the loser |
| a landing or sync that writes a member | waits until no member is open in that tree (one lock key) |
| a new fork | starts from a point at its step; its untracked copy is taken as today |

**The landing stall.** Hermes holds its database open for life, so a fork's point lands only once the upstream
program exits, and the fork's later saves wait behind it (P1). A fork that never writes those databases is not held.

### Q3 (general guidance): are secret files beside the databases recorded?

Hermes keeps an `.env` and a token store (`auth.json`) beside its databases. The example marks
both `-agentfs`, so they never reach history, remotes or forks. "All the files" would record them too.

| Option | What it gives | What it costs | What you would see |
|---|---|---|---|
| **A. Kept out, as today (recommended)** | no credential in history or on any remote | a restored point brings back the databases, not that moment's tokens | the app keeps its live tokens after a restore |
| B. Recorded like any file | a restored point carries its tokens | every token on every remote for good ([manual rewrite](../../runbooks/history-rewrite.md) to remove) | tokens on the git server |
| C. Recorded encrypted | tokens restorable, unreadable without a key | new machinery and a key | deferred |

The answer sets the example's `attributes`. **Adopting a database:** stop the program, move its directory out of
the mount and back in (rules decide only for new names).

## The model, the ledger and git-model.md

This changes save semantics, so it follows [VERIFYING.md](../../../crates/agentfs-model/VERIFYING.md): model first.

| Where | What it gains |
|---|---|
| Rules ledger | R16 to R16.4 (Q1); R1.1 and the model's rule 12 scoped to the tracked half |
| `MODEL.md` | rule 16; group kinds, an `fsync` call, the triggers; invariants **G1** a point equals the byte oracle's members at one call; **G2** no commit holds part of a group or a `-shm`; **G3** a member's fsync or `-journal` unlink is covered by a point before it returns; **G4** a point names one writer |
| `git-model.md` | §3 the point step; §6 members, points and pieces; §7 a group as one version; §8 the prefix sync over a group; §12 recovery's point; §15 G1–G4; §16 costs. Numbering kept |

The full run, once at the end: `r16_*` regression scenarios; a second random generator under new run names; the
full sweep and digests green; the planted corpus caught whole, with group bugs added. Power loss is the tracer's.

## Costs and deferrals

- **History grows by the pieces written**: 0.4–0.6x the changed bytes, compressed; about 2x in WAL mode (checkpoints
  write pages twice; a 4,120-byte frame spans two pieces). A whole copy at the first point and each VACUUM, two in
  WAL mode; more with `auto_vacuum=FULL`, large BLOBs, pages under 4 KiB. Nothing prunes ([space limits](space-limits.md)).
- **History shows a member as a folder of pieces**, 16–100 objects a point: a mirror's reader needs the reader above.
  A plain `git merge` of two branches that both changed a member succeeds and corrupts it; agentfs never merges
  members, and no git attribute makes git take a folder whole.
- **A full state area stops recording for the whole volume**; a point that cannot be copied fails its fsync loudly.
- **Two databases are two groups**: a transaction across attached ones is two points.
- Not measured: over 1 GiB (a deeper fan-out), `auto_vacuum`, other page sizes, libgit2's push, the engine's own
  point time. Deferred: `restore` on trees (M6, [one engine](one-engine.md)). Not planned: reading SQLite's format.

## What happens next

**The tracer.** A tree volume with `*.db* agentfs.commit=fsync agentfs.group=sqlite` runs three SQLite writers, each
committing numbered rows: `journal_mode=delete` at `FULL` (Hermes' mode), WAL at `FULL` with `wal_autocheckpoint=10`,
and WAL at `synchronous=OFF`. The view host is killed at a seeded moment, reopened and pushed to a local bare remote.
Every point, read back, passes `integrity_check` with rows 1..k and no gap; every returned commit is held exactly by
a point (the `OFF` writer excepted). A power-cut leg (`ci/power-loss-trees.sh`) checks each replayed fsync is covered.
Non-goals: forks, landing, restore.

**Its bars**, on a 100 MiB database of 4 KiB pages, 1,000 points, both journal modes, the engine's real settings:

| # | Bar |
|---|---|
| 1 | a point's history at most 1.0x its changed pieces' raw bytes plus 8 KiB after a repack, 2x as built |
| 2 | WAL mode at most 2x bar 1 |
| 3 | a 20-piece point under 50 ms; no read of a whole member |
| 4 | a full repack with `pack.windowMemory=64m`, `core.bigFileThreshold=64m`: under 512 MiB and 60 s |
| 5 | pushing the last 100 points through `agentfs-transport` at most 1.5x the history they added |
| 6 | every sampled point byte-identical; a VACUUM point at most 1.2x the compressed database, 2.5x in WAL mode |

**Mutation probes**, each must fail it: no point at the `-journal`'s unlink, or at fsync; the `-wal` copied a call
late, or left out; no recovery point; `-shm` recorded; the point after the fsync returns; every piece hashed.

| Slice | Delivers | Goal served |
|---|---|---|
| 1. Model and ledger | R16 (per Q1), rule 16 and G1–G4, git-model.md | the model is touched first |
| 2. Groups on one tree (the tracer) | Rules accepts the lines; points, triggers, the copy; pieces and marker; recovery; the tracer, bars, probes; other files within their [release bars](../../performance.md) beside a busy database | restorable at every point; recorded at each commit; principle 1 |
| 3. Forks, landing, Hermes | landing rules for groups; a fork's point; the Hermes example (Q3) and CSI run; a runbook for reading and adopting a database; the full model run; docs moved, this page deleted | groups whole in forks and landing; the first consumer |

## Reconcile with existing code

| Code | Today | Change | Cost |
|---|---|---|---|
| `agentfs-rules` `RuleSet::build` | refuses every `agentfs.*` attribute | accepts `agentfs.commit=fsync` and `agentfs.group` | small; `fsync_class` stays until M9 |
| the untracked half | ordinary files; the fork's one-instant copy | members served the same way; the copy per group, by written ranges | medium |
| the actor and history's builder (`git fast-import`) | one file per save, one blob per file | a point of several files; each member a folder of pieces and a marker, in one pack | medium |
| the tree's checkout, sync and landing | a file is one blob | a member reassembled from its pieces | small |
| `agentfs-referee` | lines and lock keys per file | a group as one key and one version | medium; the model leads |
| the recording engine | copies a group under a mount-wide hold | not reused; deleted at M9 | none |

*History: 2026-11-30, first draft; revised after review, then after the expert panel.*
