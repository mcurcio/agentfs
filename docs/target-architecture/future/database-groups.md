# Database groups on tree volumes

**Proposed, not built.** A database and its journal files on a tree volume are recorded as one **group**, at each of
its commits as one point in time, as a crash would leave them, and landed and synced whole. The last slice's commit
deletes this page and moves the behaviour into [trees](../../trees.md) and the [library pages](../../library/agentfs.md).

**Layer: Module** (Domain · System · Service · **Module** · Interfaces · Implementation): the Rules domain, the tree
engine, the views and the landing rules.

**What you are asked:** three choices, each general guidance.

| # | Question | Recommended |
|---|---|---|
| Q1 | May the database rules below enter the ledger as approved: a database's files stay ordinary Linux files, recorded at each commit? | A: yes, as listed |
| Q2 | Is the size of the pieces history keeps a database in a setting? | A: no, always 4 KiB |
| Q3 | Are the app's secret files beside its databases recorded? | A: no, they stay `-agentfs` |

**What changed since your last look:** the pieces' place in a commit (`pieces/`, `envelope-3`); exact restores after
truncates and holes; a one-command reader. The questions are unchanged.

## Today

```text
 state.db          open ─ write ─ fsync ─ write ─ fsync ─ ··· held open for the program's life ··· ─ close ─▶ save
 state.db-journal  made ─ write ─ fsync ─ close ─▶ save ─ unlink ─▶ save              (once per transaction)
                   ✗ history holds every journal, and state.db only at exit: no commit is one point of the database
 app.log           open ─ append ─ append ─ ··· never closed ···                       ✗ never saved
 info/attributes   *.db* agentfs.commit=fsync agentfs.group=sqlite                    ✗ volume refused at open
```

A tree saves a file at its last close ([trees](../../trees.md#what-a-tree-does)), so the Hermes example marks its
databases and logs `-agentfs` ([Hermes rules](../../../deploy/examples/hermes/README.md)). On FUSE, Hermes uses a
rollback journal (`journal_mode: delete`, [its CI config](../../../ci/hermes/hermes/config.yaml)).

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
| point | every member's bytes and names at one instant: one step, one commit, one writer | the unit history restores | a save of several files |
| piece | 4 KiB of a member at a fixed offset, one blob in history | history saves only what changed | a chunk |

## The proposed shape, designed twice

| | **B. Ordinary files, copied at each point (current choice)** | A. Journaled shared files (the last draft) |
|---|---|---|
| a member's bytes | an ordinary Linux file, served as an [untracked file](../../trees.md#rules-and-the-untracked-area) is | the journal and a file map shared by every open |
| a point | the pieces written since the last (all at the first and after a recovery), copied while the group's calls wait | a journal record number |
| gives up | journaling each member write (rule 12): writes between points are in the file only ([guarantees](../../guarantees.md#files-changed-in-place)) | close-to-open for members (R1.1) |

B is chosen: SQLite needs one instant of every file, as the fork's copy takes. A piece written in part is copied
whole while the calls wait, so it is of one instant; the builder reads only the copy.

| Module | Takes | Gives | Never |
|---|---|---|---|
| Rules (`agentfs-rules`) | the operator's `info/attributes` | a name's group and role; the group kinds; a line recording part of a group refused | reads a file |
| Views (`agentfs-fuse`) | calls on members | each write's range and writer; fsync, close, unlink, rename, truncate | decides a point |
| Tree engine (`agentfs-engine`) | those events | the point (the actor's), the copy, the step before the call returns; one commit, laid out below | holds other files' calls; aligns or line-maps a member; reads a whole member at a routine point |
| Landing rules (`agentfs-referee`) | a group's point | one lock key; one version that lands, syncs and loses whole, the upstream winning | merges inside a member |
| Volume, Clients, Replication | — | nothing new: a point's commit is pushed as any commit | — |

```text
 A TRACKED FILE (unchanged)   open ── private writes ── close ──▶ save, lines aligned and merged
 A MEMBER                     open ── writes, at once to every open ── a trigger below ──▶ THE POINT: the
                              group's written pieces at one instant, one commit, before the call returns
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
transaction, so R5.5 never stages part of a group.

| Prior art | What it proves | Used here as |
|---|---|---|
| [SQLite's atomic commit](https://www.sqlite.org/atomiccommit.html), [WAL](https://www.sqlite.org/wal.html) | files taken at one instant recover; a commit is the journal's deletion or the log's fsync; `-shm` is rebuilt | the triggers; `-shm` skipped |
| The recording engine's [fsync class](../../recording.md#files-changed-in-place-the-fsync-class) | groups copied at one instant, in CI against SQLite | its lines and kinds; not its timer or mount-wide hold |
| [LiteFS](https://fly.io/docs/litefs/how-it-works/) | a FUSE filesystem sees a rollback commit at the journal's deletion; keeping changed pages is cheap | that trigger; git's blobs as its LTX files |

## Where each storage form lives

A member is a second implementation of the recording layer's interfaces: a trigger that makes points and a store
that keeps pieces. Lines is moved behind the same interfaces first. The interfaces, and how they change slices 2 and 3
below, are in [storage forms](storage-forms.md).

## Design rules (design choices)

1. **A member is an ordinary Linux file of its tree, and only a point records it.** Its own close saves nothing.
2. **A point is one instant of the whole group**, recorded before its call returns, durable before an fsync returns,
   complete in its one commit, and costing the pieces written, never the member's size.
3. **After its point, a group is one unit**: one lock key, one version that lands, syncs and loses whole.

## When a point is made

| Trigger | The commit it catches |
|---|---|
| the `-journal` leaves use: its unlink, its cut to nothing, or a write that leaves its first byte zero, after the call | a rollback-journal commit (`delete`, `truncate`, `persist`, EXCLUSIVE locking), at once |
| an `fsync`, `fdatasync` or `O_SYNC` write of a member; none while the group's `-journal` is in use | a WAL commit at `FULL`; a checkpoint; a database fsynced with no transaction open |
| the group's last close (or a member's unlink or rename that leaves none open); a stop | the last state |
| a recovery after a kill, named by the volume (`Point by agentfs`) | everything the kill left: member writes are not journaled, so no one knows who wrote them |
| a change by another writer than the writer of the group's change since its last point, before it, even while in use | none: a commit names one writer |
| a fork made of the tree; none while in use (the fork starts from the last point) | the fork's base |
| 64 MiB written since the last point (a placeholder constant), before the write; none while in use | commits that never sync (`synchronous=OFF`; WAL at `NORMAL`) |
| a rename into or out of a group's names; across two groups one commit holding both, even while in use; within one none while in use | the new membership |

**In use** (design rule D, from SQLite's own rules; MODEL.md rule 16). A rollback transaction is in flight while the
`-journal` is in use, as SQLite judges it. agentfs sees opens, not locks: with no member of the group open in the
tree the journal is not in use. At the group's first open with none open it is in use when the journal is not empty
and its first byte is not zero (`hasHotJournal`'s byte test; a restart, after a take or a fork's start). Then it
enters use at a write to it (at `synchronous=FULL` SQLite writes a new header with its magic zeroed: that write
enters use, it is no commit) and leaves use at its unlink, its cut to nothing, or a write that leaves its first byte
zero while in use (atomiccommit §3.11, §7.6; `pager_end_transaction` under EXCLUSIVE locking). That leaving is the
commit, one point after the call (the owner, 2026-12-01: "A makes sense"; R16.1). While in use no point of any kind
is made, with two exceptions, each a call SQLite's locks never make inside a transaction: another writer's change
points first (R16.1, "one commit naming one writer"), and a rename across two groups points both in one commit (rule
3e, "Whole seems best"). So a transaction is one point in `delete`, `truncate`, `persist` and EXCLUSIVE locking, at
every `synchronous` level, and a hot rollback at open is one point. A recovery commits a point of a group only if its
members differ from the head's (R8.2's save of nothing).

`agentfs.commit=fsync` alone makes a group of one: a held-open log is recorded at each fsync, 64 MiB and its
close. `agentfs.group` alone refuses the volume. When points outrun the builder, the group's own calls wait, never
other files' ("drop squashing"; the 2026-11-20 budget).

## How history stores a point

A point is a tree commit, subject `Point by <writer>`. A member has no `files/` entry: its bytes are pieces in a new
top folder beside the four of [what a commit holds](../../trees.md#what-a-commit-holds):

```text
 files/<aa>/<bb>/<path>        tracked files and links only; dirs/ unchanged
 lines/<aa>/<bb>/<path>        a member's: [identity, {"piece": 4096, "length": n}, meta]; no line map
 names/<cc>/<dd>/<id>          a member's name history, as any file's
 pieces/<aa>/<bb>/<path>/<i>   NEW. <i> is the piece's index (offset/4096) as 8 hex digits in four folders;
                               state.db of 100 MiB: pieces/73/3f/state.db/00/00/00/00 … /00/00/63/ff
```

- **Placed by the layout's one hash** of the path. The `lines/` entry, not a name in the tree, says it is a member.
- **Exact bytes.** A member holds exactly ceil(length/4096) pieces, every index present, the last holding what
  remains. A truncate deletes pieces past the new length and rewrites the last; an extension or hole stores each
  new index (a zero piece is one shared blob). An empty member has no folder.
- **Fixed names.** Eight digits cover 16 TiB, ext4's largest file; names never change as a file grows, so an
  unchanged piece keeps its id. A rename moves the folder whole.
- **Format `envelope-3`**, as an `envelope-2` reader would misread a member. The engine writes only `envelope-3` and
  reads both: a commit with no member is laid out the same.

**The reader** until `agentfs restore` on trees (M6, [one engine](one-engine.md)), in slice 3's
[runbook](../../runbooks/recovery-and-undo.md). Git archives in name order, here index order (tried locally):

```sh
p=$(printf %s state.db | git hash-object --stdin)
git archive <commit> "pieces/${p:0:2}/${p:2:2}/state.db" | tar -xO > state.db   # its size: lines/'s length
```

**Why pieces.** Three experts measured synthetic workloads (60–85 MiB, small transactions, rollback mode) on a flat
layout, not this envelope or Hermes.

| Measured | Whole file per point (today's settings) | Whole file with git's deltas on | **4 KiB pieces (current choice)** |
|---|---|---|---|
| history per routine point | 35–41 MiB | 0.6–0.9 MB amortised | **17–43 KiB** (52 KiB pushed); 40–84 KiB in WAL |
| a day at one point a minute | 53–61 GiB | 1.2–1.8 GiB | **25–90 MiB** |
| full repack: time, peak memory | 25–166 s, 315–676 MiB | 30–73 s, **3.9–9.8 GiB** | **7–17 s, 196–423 MiB** |
| push of the last 100 points | 3.5–4.3 GB | 45 MB | **2.5–5.1 MiB** |
| time to make a point | 1.3–2.4 s | the same | **about 32 ms**, grows with bytes written |

All restored byte-identical and passed `integrity_check`. `git fast-import` stores a blob over 8 MiB whole; the
repack's 64m window leaves one over about 32 MiB whole. 64 KiB pieces cost 2–11x more; LiteFS's page sets need replay.

### Q2 (general guidance): is the piece size a setting?

A SQLite page is 4 KiB by default, so one changed page is one piece. Changing the size later rewrites every piece
once, and the panel measured only 4 KiB pages. Each member's `lines/` entry records its size either way.

| Option | What it gives | What it costs | What you would see |
|---|---|---|---|
| **A. Always 4 KiB (recommended)** | no key; every volume and mirror alike | a database with 512-byte pages saves up to 8x its changed bytes | nothing to set |
| B. An attribute per path in `info/attributes` | matches an unusual page size | a new [configuration](../../configuration.md) key; volumes may differ | a line per database |
| C. Read from the database's header | matches every page size | reads SQLite's format, which this page does not plan | nothing to set; SQLite only |

The answer decides whether a key is added.

## Forks, landing and syncs

| Case | What happens |
|---|---|
| a fork's point, the upstream's group unchanged | lands whole |
| both changed the group without seeing each other | the upstream's version wins whole; the fork's stays in history |
| a landing or sync writing a member | waits until no member is open (one lock key); writes it from its pieces |
| a new fork | starts from a point at its step; its untracked copy as today |

**The landing stall.** Hermes holds its database open for life, so a fork's point lands only once the upstream
program exits, and the fork's later saves wait behind it (P1).

### Q3 (general guidance): are secret files beside the databases recorded?

Hermes keeps an `.env` and a token store (`auth.json`) beside its databases, both `-agentfs` in the example.
"All the files" would record them too.

| Option | What it gives | What it costs | What you would see |
|---|---|---|---|
| **A. Kept out, as today (recommended)** | no credential in history or on a remote | a restored point brings back the databases, not that moment's tokens | the app keeps its live tokens |
| B. Recorded like any file | a restored point carries its tokens | every token on every remote for good ([rewrite](../../runbooks/history-rewrite.md) to remove) | tokens on the git server |
| C. Recorded encrypted | tokens restorable, unreadable without a key | new machinery and a key | deferred |

The answer sets the example's `attributes`. **Adopting a database:** stop the program; move it out and back in.

## The model, the ledger and git-model.md

This changes save semantics, so it follows [VERIFYING.md](../../../crates/agentfs-model/VERIFYING.md): model first.

| Where | What it gains |
|---|---|
| Rules ledger | R16 to R16.4 (Q1); R1.1 and the model's rule 12 scoped to the tracked half |
| `MODEL.md` | rule 16; group kinds, `fsync`, the triggers; **G1** a point equals the byte oracle's members at one call; **G2** no commit holds part of a group or a `-shm`; **G3** each trigger row due (an fsync while the `-journal` is not in use, its leaving use, a last close, a recovery, another writer, a fork, 64 MiB, a rename) is covered by a point at its moment; **G4** a point names one writer, a recovery point the volume; **G5** to **G8** (MODEL.md, "What must always hold") |
| `git-model.md` | §3 the point step; §6 members and pieces; §7 a group as one version; §8 its sync; §12 recovery's point; §15 G1–G4; §16 costs |

Once at the end: `r16_*` scenarios, a second random generator, the sweep and digests green, group bugs in the
planted corpus. Power loss is the tracer's.

## Costs and deferrals

- **History grows by the pieces written**: 0.4–0.6x the changed bytes, compressed; about 2x in WAL mode. A whole
  copy at the first point and each VACUUM; more with `auto_vacuum=FULL`, pages under 4 KiB, or a `-wal` tail without
  `journal_size_limit`. Nothing prunes ([space limits](space-limits.md)).
- **A member is a folder of pieces**, 16–100 objects a point; a mirror needs the reader. A plain `git merge` of
  branches that both changed one corrupts it; no git attribute makes git take a folder whole.
- **A full state area stops recording for the volume**; an uncopied point fails its fsync loudly. Two attached
  databases are two groups: a transaction across them is two points, and a kill in the middle of its commit may leave
  a point that restores torn, because SQLite commits it by deleting a super-journal (`<db>-mj…`) that each
  database's journal names by full path; a fork or a restore at another path can never find it. Stated in
  guarantees.md and trees.md; nothing detects or refuses it.
- Not measured: this layout's trees, over 100 MiB, `auto_vacuum`, other page sizes, 64-way folders, libgit2's push,
  a smart-HTTP server, the engine's point time. Not planned: reading SQLite's format.

## What happens next

**The tracer.** A tree volume with `*.db* agentfs.commit=fsync agentfs.group=sqlite` runs three SQLite writers
committing numbered rows: `delete` at `FULL` (Hermes' mode), WAL at `FULL` (`wal_autocheckpoint=10`), WAL at `OFF`.
The view host is killed at a seeded moment, reopened and pushed to a bare remote. Every point read back passes
`integrity_check` with rows 1..k; every returned commit is held by a point (`OFF` excepted); a power-cut leg
(`ci/power-loss-trees.sh`) covers each replayed fsync. Non-goals: forks, landing, restore.

**Its bars**: 100 MiB of 4 KiB pages, 1,000 points, both journal modes, `envelope-3` and the engine's settings
(and tries 64-way folders).

| # | Bar |
|---|---|
| 1 | a point's history at most 1.0x its changed pieces' bytes plus 8 KiB after a repack, 2x as built |
| 2 | WAL mode at most 2x bar 1 |
| 3 | a 20-piece point under 50 ms, time and memory growing with bytes written; no whole member read |
| 4 | a full repack under the engine's 64m limits: under 512 MiB and 60 s |
| 5 | pushing the last 100 points (`agentfs-transport`) at most 1.5x the history they added |
| 6 | every sampled point byte-identical through the reader; a VACUUM point at most 1.2x the compressed database, 2.5x in WAL mode |

**Mutation probes**, each must fail it: no point at the `-journal`'s unlink or at fsync; the `-wal` late or left
out; no recovery point; `-shm` recorded; the point after the fsync returns; every piece hashed; stale pieces after a
truncate; a hole's pieces missing; a partly written piece read after the hold.

| Slice | Delivers | Goal served |
|---|---|---|
| 1. Model and ledger | R16 (per Q1), rule 16 and G1–G4, git-model.md | the model is touched first |
| 2. Groups on one tree (the tracer) | Rules accepts the lines; points, the copy; `envelope-3` and readers; recovery; tracer, bars, probes; other files within their [release bars](../../performance.md) | restorable at every point; principle 1 |
| 3. Forks, landing, Hermes | landing rules for groups; a fork's point; the Hermes example (Q3), CSI run and runbook; the full model run; docs moved, this page deleted | groups whole in forks and landing; the first consumer |

## Reconcile with existing code

| Code | Today | Change | Cost |
|---|---|---|---|
| `agentfs-rules` `RuleSet::build` | refuses every `agentfs.*` attribute | accepts `agentfs.commit=fsync` and `agentfs.group` | small; `fsync_class` stays until M9 |
| the untracked half | ordinary files; the fork's copy | members served alike; the copy per group, by pieces | medium |
| the actor and builder (`git fast-import`) | one file per save, one blob per file | a point of several files; pieces edited in the parent's tree | medium |
| `history/format.rs`, `verify.rs` | four folders; `read_snapshot`, `file_of` read line maps; saves replayed | `pieces/`; members' `lines/` entries; a point has nothing to replay | medium |
| `history/message.rs` | `envelope-2` | writes `envelope-3`, reads both; `Point by` | small |
| conformance `git_history.rs` | reads `files/`, `lines/`, `names/` | reads `pieces/`, checks every index and the length | small |
| the tree's checkout, sync and landing | a file is one blob | a member written from its pieces; the checkout unchanged | small |
| `agentfs-referee` | lines and lock keys per file | a group as one key and version; a member without a line map | medium; the model leads |
| `docs/trees.md` | "What a commit holds", `envelope-2` | `pieces/`, members' entries, `envelope-3` (slice 2) | small |
| the recording engine | copies a group under a mount-wide hold | not reused; deleted at M9 | none |

*History: 2026-11-30, first draft; revised after review, the expert panel and the layout check.*
