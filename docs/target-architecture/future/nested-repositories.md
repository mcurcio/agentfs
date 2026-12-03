# Nested git repositories on trees

**Proposed, not built.** A tree volume keeps nested git repositories out of history. This page proposes recording
them as written, working files and `.git` alike, under names git accepts. The commit that lands this slice deletes
this page and moves the behaviour into the library and operator docs.

**Layer: System** (Domain · **System** · Service · Module · Interfaces · Implementation).

| # | Question (each general guidance) | Section |
|---|---|---|
| Q1 | Record each file of a `.git` as it is written, or the whole `.git` as one group at chosen instants? | [The shape](#the-shape) |
| Q2 | Keep `agentfs.nested = exclude` as the one opt-out, or drop the key? | [Rules and the knob](#rules-and-the-knob) |
| Q3 | Bring existing clones (today in the untracked area) into history at the first open? | [Existing volumes](#existing-volumes) |

## Today

```mermaid
flowchart LR
  W["git clone skills/web"] --> R{"tree's rules"}
  R -->|"skills/web/**"| U["untracked area: node disk only"]
  R -->|"other names"| H["history, pushed to remotes"]
  U -.->|"node dies"| X["lost"]
```

Already recorded, line-merged: bare repositories such as Hermes' checkpoints
([deployment](../../deployment.md#10-hermes)) and a root repository's working files.

## Guidance

Guidance, not requirements; 2026-12-03, [OWNER-GUIDANCE.md](../../../OWNER-GUIDANCE.md).

| # | His words |
|---|---|
| G1 | "for the love of god, i want to record everything. [...] anything not captured will be thrown away when the pod moves or the node dies or the power fails" |
| G2 | "anything that the user configures should be included. agentfs doesnt do any implicit exclusion" |
| G3 | Choosing (a) store `.git` under another name in history: "(a) should be the default option [...]" |
| — | 2026-11-22: "The client should be free to read and write its files, blissfully unaware of other processes [...]": nothing below makes a call wait |

| New term | Meaning | Closest existing term |
|---|---|---|
| kept whole | one blob, never aligned by lines; lands or loses whole | [large and binary files](large-and-binary-files.md)' opaque file: built here, reused there |
| keyed entry | a file whose path git refuses, stored under its path's hash, the path in JSON | a `dirs/` record ([what a commit holds](../../trees.md#what-a-commit-holds)) |

## The shape

1. **Every file under a `.git` is an ordinary tracked file**: each call journaled before it returns, each close a
   save.
2. **History builds a rename after its file's earlier saves.** A rename still returns at once and the save follows
   the file live ([pending saves](../../trees.md#pending-saves)). The builder builds each save of the file begun before
   the rename just ahead of the rename's step, waiting for it if undecided; a directory's rename does so for every
   file beneath it. Sound: the close record and write frames precede the rename in the journal, so any prefix holding
   it can make those saves. Today history can show `index.lock` renamed onto `index` before its content.
3. **Files under a `.git` are kept whole**, and under its `objects/` a delete never lands or syncs: objects are
   immutable and union-safe, so each tree prunes its own. `*.lock` and `objects/**/tmp_*` never land or sync.

**Invariants.**

| Holds | Because |
|---|---|
| A renamed file's content is in history before the rename | item 2, in any view |
| Saves of different files land in close order | one save worker per view ([trees](../../trees.md#pending-saves)); not across views |
| In every history commit, refs, `HEAD`, `packed-refs` and the index name objects the commit holds | git reaches each through a rename (item 2), and writes objects first; a reflog may trail its ref by one entry (git appends it in place before the rename) |

Two clients in different views committing in one repository stay consistent (git's locks order them); in-place
files such as reflogs may land out of order between them.

**Design it twice.**

| | **Files, kept whole (recommended)** | Group, recorded at points |
|---|---|---|
| Principle 1 | kept | relaxed: between points `.git` is on the node only |
| When it records | every call | git marks no "done": `commit` renames `refs/heads/main.lock` while `HEAD.lock` is held; a lock-gated point can wait forever on a killed `git pull`'s lock |
| Crash, power cut | a journal prefix: refs never name a missing object | git 2.47 fsyncs no loose object; the recovery point can record empty objects |
| Fork landings | new objects and packs union; no object delete crosses; refs per file, the upstream winning a contested one; the index usually the upstream's | the whole `.git` loses whenever the upstream's `git status` rewrote its index |
| Costs | ~3 history commits per loose object or lock (~20 per small `git commit`); history lags a rename by its save | a subtree group kind; a full scan after a kill |

<details>
<summary><b>Q1 (general guidance): record each file of a <code>.git</code> as it is written (recommended), or the whole <code>.git</code> as one group at chosen instants?</b></summary>

Files records each of git's calls as it happens; Group copies the whole `.git` at instants, as a database at its
commits, but git marks no reliable "done" moment. The answer picks the shape.

| | What you get | What it costs |
|---|---|---|
| **Files (recommended)** | nothing waits on git's locks; a power cut never tears a repository; forks keep their objects | more history commits |
| Group | fewer history commits | a `.git` unrecorded while a dead lock remains; fork landings mostly lose |
</details>

## The stored name: keyed entries

A path with a component git refuses (`.git`, `.GIT`, `git~1`, `a\.git\b`: `agentfs_contracts::paths::is_dotgit`,
as fsck's `hasDotgit` and libgit2) has its `files/` and `lines/` entries keyed as `dirs/` keys a directory: a leaf
named by the hash of its tree path, in top folders of its own, the path in its JSON. `names/` and `dirs/` already
hold paths in JSON. Every history reader decodes them (replay, takes, checkouts, `agentfs verify`); a commit holding one
says so in its format trailer, as `envelope-3` does.

| | **Keyed (chosen)** | Suffix codec (`.git` becomes `.git.agentfs`) |
|---|---|---|
| Existing history | unchanged: git refused such paths | `*.agentfs` names change meaning: a per-volume switch and a migration |
| Decoding | from JSON; cannot fail | fallible |
| Spellings | all, `a\.git\b` included | not `a\.git\b` |
| By eye | hashes for `.git` files | readable |

```rust
pub struct TreeName(/* private */); // RepoPath's rules, but a `.git` spelling is allowed
pub enum StoredAt {
    Named(RepoPath),                  // git accepts every component
    Keyed { key: ObjectHash, path: TreeName }, // path kept in the entry's JSON
}
pub fn stored_at(path: &TreeName) -> StoredAt; // total: never fails
```

## Rules and the knob

Placement order: untracked parent; FIFO or socket (git's fsmonitor socket stays untracked); `-agentfs`;
`info/exclude`; database groups; tracked. A tracked file is kept whole under a `.git`, or where `info/attributes`
unsets `merge` (`-merge`, `binary`), which marks a bare repository; files already tracked stay line-merged. The fifth
rule goes; `.git/` in `info/exclude` drops `.git` but keeps working files.

<details>
<summary><b>Q2 (general guidance): recording is the default; keep <code>nested = exclude</code> as the one opt-out, or drop the key?</b></summary>

Tree volumes build only `nested = exclude` today ([configuration](../../configuration.md#agentfs)); the Hermes
example sets it.

| | What it gives | What it costs |
|---|---|---|
| **Drop it (recommended)** | one way to record less: git's rule files | a config setting it is refused until the line goes; a repository is left out by its path |
| Keep `exclude` | every repository out without naming each | a second way, which git's files cannot express |
</details>

## Where it shows

| Place | Change |
|---|---|
| History, pushes | keyed entries, which pass a remote's fsck |
| Forks, landings, syncs | item 3; working files merge by lines |
| `restore`, `revert`, patches | not built on trees ([integrator patches](integrator-patches.md)); a runbook until then |
| Model | new ledger rows for the owner's approval, each with a scenario per VERIFYING.md: a whole file lands or loses whole; deletes under `objects/` and transient names never cross (convergence excepts them). Git-model.md §4's commit tree gets keyed entries |

## Existing volumes

<details>
<summary><b>Q3 (general guidance): bring existing clones into history at the first open?</b></summary>

| | What it gives | What it costs |
|---|---|---|
| **Yes (recommended)** | every clone recorded, as `agentfs`, before views serve | that open copies each clone into the journal under the volume's lock: estimated a few seconds per thousand files plus the bytes at disk speed, so a large clone delays the pod's start by minutes |
| No | nothing waits | old clones stay node-only until moved out and back in |
</details>

## Costs and gaps

| Cost or gap | Size |
|---|---|
| History commits | ~3 per loose object or lock; ~3 per `git status` that refreshes the index |
| History size | every version of every `.git` file; each repack adds the repository again; nothing prunes |
| Fifth rule gone | build outputs in clones (`node_modules/`, `.venv/`, `target/`) are recorded (the clone's `.gitignore` is not read): at 100,000 creates in 230–384 s on CI ([performance](../../performance.md)), a large install can reach the 120 s lag gate and stall the tree's creates ([trees](../../trees.md#history-trails-the-files)); `info/exclude` names them |
| Power cut | loses a suffix since the last `fsync`, FSYNCDIR or builder batch; git rarely fsyncs, so recent commits can go, never torn |
| Fork landings | `git gc --prune=now` in one tree can prune an object a later landed ref names (the default two-week expiry keeps it) |
| `git clone --local` | dies when `--local` is written out (a hard link answers `EPERM`); otherwise git copies |
| `RepoPath` split | 459 uses in 45 files (the overlay 10, `names.rs` 4, the CLI's recovery 11) each pick a side |
| A node dies or a pod moves | the repository is in history and on the remotes; putting it on a new node is not built ([moving](../../runbooks/moving.md); the start point in [Volume](../domains/volume.md)) |

**Later: magic** (not proposed): push a nested repository to its own `origin`; show it as a submodule; store its
objects natively.

## What happens next

**Tracer bullet.** Loop `git commit` in a clone on a tree volume, pushing; `kill -9` the host; with no reopen, lay out
the remote's last pushed commit and several from mid-loop: `git fsck --full` is clean on each.

**Units:** (1) keyed entries and the format trailer; (2) the builder's rename ordering, with an atomic-save release
figure (write a temporary file, close, rename); (3) the rules, the kept-whole form, the crossing rules; (4) the model
and the ledger; (5) adoption at first open, marking Hermes' `checkpoints/` `binary`, the runbook, the tracer in CI.

## Reconcile with existing code

`agentfs-rules` loses two placements and `Nested`; `Keep` gains a whole kind; the builder orders renames and records
saves built early; the referee gains the crossing rules. `agentfs-core`'s `nested.rs` is not reused.

---
*History: 2026-12-03 first draft; revised after two reviews: files kept whole, keyed entries, renames ordered in
history.*
