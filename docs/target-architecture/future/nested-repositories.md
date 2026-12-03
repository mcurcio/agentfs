# Nested git repositories on trees

**Proposed, not built.** A tree volume keeps nested git repositories out of history. This page proposes recording
them as written, working files and `.git` alike, under names git accepts. The commit that lands this slice deletes
this page and moves the behaviour into the library and operator docs.

**Layer: System** (Domain · **System** · Service · Module · Interfaces · Implementation). Touches Rules, Forms, Trees and the
history format.

| # | Question (each general guidance) | Section |
|---|---|---|
| Q1 | Record each file of a `.git` as it is written, or the whole `.git` as one group at chosen instants? | [The shape](#the-shape) |
| Q2 | Keep `agentfs.nested = exclude` as the one opt-out, or drop the key? | [Rules and the knob](#rules-and-the-knob) |
| Q3 | Bring existing clones into history at the first open? | [Existing volumes](#existing-volumes) |

## Today

```mermaid
flowchart LR
  W["git clone skills/web"] --> R{"tree's rules"}
  R -->|"skills/web/.git/** and every new name under skills/web"| U["untracked area: node disk only"]
  R -->|"other names"| H["history, pushed to remotes"]
  U -.->|"node dies"| X["lost"]
```

Already recorded, as ordinary line-merged files: bare repositories such as Hermes' checkpoint store
([deployment](../../deployment.md#10-hermes)), and the working files of a repository at the tree's root.

## Guidance

Guidance, not requirements; 2026-12-03, [OWNER-GUIDANCE.md](../../../OWNER-GUIDANCE.md).

| # | His words |
|---|---|
| G1 | "for the love of god, i want to record everything. [...] anything not captured will be thrown away when the pod moves or the node dies or the power fails, or any other failure mode." |
| G2 | "anything that the user configures should be included. agentfs doesnt do any implicit exclusion" |
| G3 | Choosing (a) store `.git` under another name in history, restoring exactly what was there: "(a) should be the default option, but we can always brainstorm additional features/magic [...]" |

| New term | Meaning | Closest existing term |
|---|---|---|
| kept whole | stored as one blob, never aligned by lines; lands or loses whole | the opaque file of [large and binary files](large-and-binary-files.md) |
| keyed entry | a file whose path git refuses, stored under its path's hash, the path in JSON | a `dirs/` record ([what a commit holds](../../trees.md#what-a-commit-holds)) |

## The shape

1. **Every file under a `.git` is an ordinary tracked file**: each call journaled before it returns, each close a
   save. No git-specific trigger.
2. **A rename waits for its file's pending save, as a delete does.** Today history can show `index.lock` renamed onto
   `index` before its content lands ([pending saves](../../trees.md#pending-saves)); so can `config.yaml.tmp`
   renamed to `config.yaml`. This fixes the class.
3. **Files under a `.git` are kept whole.** Objects and packs never change under their names; a ref, the index or
   `packed-refs` lands as the upstream's or the fork's version, never a line merge.

**Design it twice.**

| | **Files, kept whole (recommended)** | Group, recorded at points |
|---|---|---|
| Principle 1 | kept: every call is journaled before it returns | relaxed: between points, `.git` exists only on the node's disk |
| When it records | every call | git does not mark "done": `commit` renames `refs/heads/main.lock` while `HEAD.lock` is still held, then unlinks it. A point gated on locks can wait forever on a killed `git pull`'s lock |
| After a crash or power cut | a prefix of the journal, so git's calls stop at one call boundary and refs never name a missing object | git 2.47 fsyncs no loose object, so the recovery point records what the disk left, including empty objects |
| Fork landings | per file: new objects and refs land; the index and contested refs go to the upstream | the whole `.git` loses whenever the upstream's `git status` has rewritten its index |
| Depends on git's file protocol | no: reftable, libgit2 and other git implementations work unchanged | yes |
| Costs | about three history commits per loose object or lock (around 20 for a small `git commit`); each rename waits for a save | a new group kind with subtree members; a byte-for-byte scan at the open after a kill |

<details>
<summary><b>Q1 (general guidance): record each file of a <code>.git</code> as it is written (recommended), or the whole <code>.git</code> as one group at chosen instants?</b></summary>

Git writes objects, then renames a `.lock` file over each ref and the index. Files records each call as it happens;
Group copies the whole `.git` at instants, as a database at its commits, but git marks no reliable "done" moment.
Files needs item 2, which revisits your 2026-11-22 "Agreed" (a rename goes first, its pending save follows): the new
evidence is that history then holds the renamed file with its old content.

| | What you get | What it costs |
|---|---|---|
| **Files (recommended)** | nothing waits on git's locks; a power cut never tears a repository | more history commits; a rename waits up to about a second behind a large save |
| Group | fewer history commits | a `.git` can go unrecorded for as long as a dead lock remains; fork landings mostly lose |

The answer picks the shape, and whether a rename may wait for its file's save.
</details>

## The stored name: keyed entries, not a renaming codec

A path with a component git refuses (`.git`, `.GIT`, `git~1`, `a\.git\b`: `agentfs_contracts::paths::is_dotgit`,
as fsck's `hasDotgit` and libgit2) is stored as `dirs/` stores a directory: a leaf named by the hash of its tree path,
in top folders of its own, the path in its JSON leaf.

| | **Keyed (chosen)** | Suffix codec (`.git` becomes `.git.agentfs`) |
|---|---|---|
| Existing history | unchanged: it holds no such path, because git refused them | names already ending in `.agentfs` change meaning: needs a per-volume switch and a migration |
| Decoding | read the path from JSON; nothing can fail | fallible (a bare `.agentfs`) |
| Every spelling | all, the backslash case included | not `a\.git\b` |
| Reading history by eye | hashes, not names, for `.git` files | readable names |

A commit holding one says so in its format trailer, as `envelope-3` does; older agentfs refuses it.

```rust
pub struct TreeName(/* private */); // RepoPath's rules, but a `.git` spelling is allowed
pub enum StoredAt {
    Named(RepoPath),                  // git accepts every component
    Keyed { key: ObjectHash, path: TreeName }, // path kept in the entry's JSON
}
pub fn stored_at(path: &TreeName) -> StoredAt; // total: never fails
```

## Rules and the knob

New names are placed in this order: an untracked parent; a FIFO or socket (git's fsmonitor socket stays untracked);
`-agentfs`; `info/exclude`; database groups; then tracked. A tracked file is kept whole when it has a `.git`
component, or when `info/attributes` unsets `merge` on it (`-merge`, or git's `binary` macro), which is how an
operator marks a bare repository or a `--separate-git-dir`. Today's fifth rule ("inside a nested repository") goes.
`.git/` in `info/exclude` keeps working files and drops `.git`.

<details>
<summary><b>Q2 (general guidance): recording is the default; keep <code>nested = exclude</code> as the one opt-out, or drop the key?</b></summary>

Tree volumes build only `nested = exclude` today ([configuration](../../configuration.md#agentfs)); the Hermes
example sets it.

| | What it gives | What it costs |
|---|---|---|
| **Drop it (recommended)** | one way to record less: git's `info/exclude` and `info/attributes` | a config setting it is refused until the line goes; leaving a repository out means naming its path |
| Keep `exclude` | every repository out without naming each | a second way to record less, which git's files cannot express |

The answer decides whether the key stays.
</details>

## Where it shows

| Place | Change |
|---|---|
| Mount | none |
| History, pushes | keyed entries; every name passes the remote's fsck |
| Forks, landings, syncs | a whole file lands or loses whole, R16.2's rule for one file; working files merge by lines |
| `restore`, `revert`, patches | not built on trees ([integrator patches](integrator-patches.md)); a runbook until then |
| Model | landing, queue and sync rules unchanged; the whole-file landing gets a ledger row (owner's approval) and a scenario per VERIFYING.md; git-model.md §4 gets keyed entries |

## Existing volumes

Existing clones sit in the untracked area, and rules decide only for new names.

<details>
<summary><b>Q3 (general guidance): bring existing clones into history at the first open?</b></summary>

| | What it gives | What it costs |
|---|---|---|
| **Yes (recommended)** | every clone recorded, as `agentfs`, before views serve | that open copies each clone into the journal under the volume's lock |
| No | nothing waits | old clones stay node-only until moved out and back in |

The answer decides whether the first open adopts them.
</details>

## Costs and gaps

| Cost or gap | Size |
|---|---|
| History commits | about 3 per loose object or lock; about 3 for a `git status` that refreshes the index |
| History size | every version of every `.git` file; a repack adds the repository's size again; nothing prunes |
| Fifth rule gone | build outputs in clones (`node_modules/`, `.venv/`, `target/`) are recorded: the repository's own `.gitignore` is not read (`respectTreeRules`); `info/exclude` names them |
| Power cut | loses everything since the last `fsync`, FSYNCDIR or builder batch, as a prefix; git rarely fsyncs, so recent git commits can go, never torn |
| Fork landings | the index and contested refs go to the upstream; a fork's ref may name an object the upstream's `git gc --prune` removed (`git fsck` names it) |
| `git clone --local` | with `--local` written out, git dies: a hard link answers `EPERM`. Without it, git copies |
| A node dies or a pod moves | the repository is in history and on the remotes; putting it on a new node is not built ([moving](../../runbooks/moving.md); the start point in [Volume](../domains/volume.md)) |

**Later: magic** (not proposed): push each nested repository to its own `origin`; show it as a submodule; store its
objects natively so a repack costs nothing; restore one repository.

## What happens next

**Tracer bullet.**
1. Loop `git commit` in a cloned repository on a tree volume, and `kill -9` the host with no stop.
2. Reopen it, and let it push.
3. Lay the repository out from the pushed remote's history.
4. `git fsck --full` is clean, and `git log` ends at a commit the workload made.

Not in it: forks, Q2 and Q3.

**Units:** (1) keyed entries and the format trailer; (2) a rename waits for its file's save; (3) the rules and the
keep-whole form; (4) the model's rule and the ledger; (5) adoption at first open, the runbook, and the tracer in CI.

## Reconcile with existing code

`agentfs-rules` loses two placements and `Nested`; `Keep` gains a whole kind; `RepoPath` stops doubling as the tree
name; a rename joins the pending-save waits. `agentfs-core`'s `nested.rs` is not reused (it detects for exclusion).

---
*History: 2026-12-03 first draft; revised after review: files kept whole instead of a group, keyed entries instead of
a suffix codec.*
