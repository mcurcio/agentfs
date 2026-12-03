# Nested git repositories on trees

**Proposed, not built.** A tree volume keeps every git repository nested in it out of history. This page proposes
recording it whole: its working files as ordinary files, and its `.git` stored under another name in history, so a
restore gives back exactly what was there. The commit that lands this slice deletes this page and moves the behaviour
into the library and operator docs.

**Layer: System** (Domain · **System** · Service · Module · Interfaces · Implementation). Domains touched: Rules,
Forms and Trees gain one group kind; the landing rules do not change.

**What the owner is asked:** two questions, each under the section it concerns.

| # | Question | Kind | Section |
|---|---|---|---|
| Q1 | Record a repository's `.git` at git's own commit moments, as a database is recorded at its commits? | general guidance | [When a `.git` is recorded](#when-a-git-is-recorded) |
| Q2 | Retire `agentfs.nested`, leaving git's own rule files as the way to record less? | general guidance | [The knob](#the-knob) |

## Today

A skill Hermes clones with git is lost with the node. The tree's rules place every name with a `.git` component, and
every new name below a directory that holds a `.git`, in the tree's untracked area
([trees](../../trees.md#rules-and-the-untracked-area)); the untracked area is never in history.

```mermaid
flowchart LR
  W["workload: git clone skills/web"] --> R{"tree's rules"}
  R -->|"skills/web/.git/**"| U["untracked area<br/>(node's disk only)"]
  R -->|"skills/web/README.md<br/>(new name under a .git)"| U
  R -->|"every other name"| H["history, pushed to remotes"]
  U -.->|"pod moves, node dies, power fails"| X["lost"]
```

Two things are already recorded: a bare repository (no `.git` entry, such as Hermes' checkpoint store), as ordinary
files ([deployment](../../deployment.md#10-hermes)); and the working files of a repository at the tree's root.

## Requirements

None of the owner's words below is a requirement (none was asked as an absolute requirement or called a rule). They
are guidance, quoted from [OWNER-GUIDANCE.md](../../../OWNER-GUIDANCE.md), 2026-12-03:

| # | Guidance |
|---|---|
| G1 | "for the love of god, i want to record everything. we have already established that agentfs will be the only filesystem used by my hermes install, so anything not captured will be thrown away when the pod moves or the node dies or the power fails, or any other failure mode." |
| G2 | "anything that the user configures should be included. agentfs doesnt do any implicit exclusion" |
| G3 | Choosing among (a) store `.git` under another name in history, restoring exactly what was there, (b) record only the checked-out files, (c) leave it as it is: "(a) should be the default option, but we can always brainstorm additional features/magic to make the nested-git experience feel more magical" |

Background: AGENTS.md principles 1 (recording is the baseline), 3 (git idioms) and 7 (history is the product).

**New terms**

| Term | Meaning | Why needed | Existing term it could be |
|---|---|---|---|
| stored name | the name a path has in history; differs from the tree name only where a component git refuses as `.git` | git refuses `.git` in a commit's tree | `TreeName` and `RelPath` in [the system](../system.md) name the two sides; no codec between them exists |
| git directory group | a directory named `.git` and everything under it, recorded together at points | a repository is consistent only as a whole | a [database group](../../trees.md#members-and-points), with one more kind |
| git's commit moment | git renaming `<file>.lock` onto `<file>` in a git directory: a ref, `HEAD`, `packed-refs`, `index`, `config` | the instant git has finished a change | the `-journal` leaving use, a database's commit |

## The proposed shape

Three moves; everything else stays.

```mermaid
flowchart LR
  W["workload: git clone, git commit"] --> R{"tree's rules"}
  R -->|"skills/web/README.md"| F["ordinary file<br/>saved at each close, lines"]
  R -->|"skills/web/.git/**"| G["git directory group<br/>points at git's commit moments, pieces"]
  F --> C["one codec<br/>tree name to stored name"]
  G --> C
  C --> H["history: skills/web/.git.agentfs/...<br/>pushed to remotes"]
```

1. **A `.git` is a name like any other.** The rules stop placing `.git` components and names inside a repository in
   the untracked area. Working files are ordinary files.
2. **A git directory is a group.** Its files live where they live today, in the untracked area, written in place; a
   point copies the whole directory at one instant, as for a database.
3. **History stores names through one codec.** The engine's history format is the only place a tree name becomes a
   stored name and back.

**Design it twice.** The other shape records every file of `.git` as an ordinary file, at its own close.

| | **B: the `.git` is a group (recommended)** | A: every file at its own close |
|---|---|---|
| New machinery | a group kind whose members are a directory's subtree, with directories in its points | the codec only |
| What a restore can give | a repository at an instant git passed through: refs name objects present | a ref renamed into place before its object's bytes landed (a save lands after a rename of its file, [pending saves](../../trees.md#pending-saves)), so some commits hold a broken repository |
| Landings and syncs | the `.git` lands or loses whole (R16.2) | the binary `index` and packs merged line by line: a corrupt repository |
| Commits per `git commit` | one or two | one per object, lock file and rename: dozens |
| Gives up | per-object history; a loose object written outside a lock costs a point each | consistency and safe landings |

## Canonical shape

**Domain changes.** Rules: a `.git` component places a name in a git directory group, not the untracked area; "inside
a nested repository" (today's fifth rule) goes. Forms: `GroupKind` gains `GitDir`. Trees: a point of a git directory
holds its directories and links too. The history format: stored names, and a format marker on commits that hold one.
Referee: unchanged; a git directory is one lock key and one version, as any group.

**Patterns.**

- *Store-name encoding with a stuffed suffix*: Mercurial's store (`encodedir` in
  [`mercurial/store.py`](https://repo.mercurial-scm.org/hg/file/tip/mercurial/store.py)) appends `.hg` to a
  directory name ending in `.i` or `.d`, so it never looks like its own revlogs, and to one already ending in `.hg`,
  so decoding strips exactly one. libgit2's test fixtures keep repositories as `.gitted` and rename them at setup;
  that is not injective, so it is not reused.
- *Git's lock-and-rename commit*: git writes objects before refs and commits each ref, the index and the config by
  renaming a `.lock` file over it ([gitrepository-layout](https://git-scm.com/docs/gitrepository-layout)). A point
  at that rename is a crash-consistent snapshot by git's own protocol.
- *Content addressing*: identical 4 KiB pieces are one git object, so an unchanged piece of a rewritten file costs
  nothing.

## Design rules

These are design choices, revisable.

1. **One codec.** Only the history format turns a tree name into a stored name. Views, the journal, the rules and
   the referee see tree names.
2. **A point is an instant git passed through.** A git directory is recorded only by points; no point mixes two
   instants.
3. **Nothing is dropped.** Lock files, temporary objects and every other file under `.git` are recorded as they are.

## The stored name

A component git refuses as `.git`, or one already ending in `.agentfs`, gains `.agentfs`; a stored component ending in
`.agentfs` loses one. Every other component is unchanged, so existing history keeps its names.

| Tree name | Stored name | Note |
|---|---|---|
| `skills/web/.git/HEAD` | `skills/web/.git.agentfs/HEAD` | a repository's own files |
| `wt/.git` (a file: `gitdir: ...`) | `wt/.git.agentfs` | a worktree's or submodule's pointer, an ordinary file |
| `.GIT`, `git~1`, `.git.`, `.g\u{200c}it` | the same plus `.agentfs` | today these answer `EINVAL` |
| `notes.agentfs` | `notes.agentfs.agentfs` | a workload's own name with the suffix: stuffed, so the codec is injective |
| `a\.git\b` | refused (`EINVAL`), as today | a backslash part other than the last that git reads as `.git`; a suffix cannot clear it |

Checked against git's refusals: fsck's `hasDotgit` (which `receive.fsckObjects` remotes and GitHub apply to a push)
rejects `.git` in any case, with trailing dots or spaces, `git~1`, with HFS+ ignorable code points, and in any
backslash-separated part (git's `is_ntfs_dotgit` and `is_hfs_dotgit`; agentfs's copy, used for every path history
holds, is `agentfs_contracts::paths::is_dotgit`), and libgit2's path validation rejects the same spellings. Each
stored name passes: after `.git` or `git~1` comes `.agentfs`, which is not only dots and spaces. A commit that holds
a stored name says so in its format trailer, as `envelope-3` does for a member, and an older agentfs refuses it.

The surface, in the shared kernel (a sketch; `TreeName` is [the system](../system.md)'s, `RepoPath` today's):

```rust
/// A path as a tree names it: `RepoPath`'s rules, except that a component
/// git reads as `.git` is allowed when its last backslash part is the one.
pub struct TreeName(/* private */);

impl TreeName {
    /// Its name in history. Injective: a component git reads as `.git`, or
    /// one ending in `STORED_SUFFIX`, gains `STORED_SUFFIX`; others are kept.
    pub fn stored(&self) -> RepoPath;
    /// The inverse: each component ending in `STORED_SUFFIX` loses one.
    pub fn from_stored(path: &RepoPath) -> TreeName;
}

pub const STORED_SUFFIX: &str = ".agentfs";

pub enum GroupKind {
    Sqlite,
    One,
    /// A directory named `.git` and everything under it, a worktree's or a
    /// submodule's admin directory in `.git/worktrees/` or `.git/modules/` too.
    GitDir,
}
```

## When a `.git` is recorded

A git directory is recorded by points. A point is made after these calls, before they return:

| Trigger | What it catches |
|---|---|
| a `<file>.lock` renamed onto `<file>` | git's commit moment: a ref, `HEAD`, `packed-refs`, `index` or `config` changed |
| the group's last write-open closed while no `*.lock` is in the directory | a tool that writes without git's locks; a loose object written outside a command that holds one |
| as every group: another writer's change, 64 MiB written, a fork, the stop, the open after a kill | the same as a database's ([members and points](../../trees.md#members-and-points)) |

While a `*.lock` is in the directory no point is made but before another writer's change and at the stop, as a
database's `-journal` in use holds its points back; a fork made meanwhile starts from the last point.

| A restore at a point gives | Why |
|---|---|
| refs and an index that name objects the directory holds | a point is an instant git passed through, and git writes objects before the refs that name them |
| a stale `*.lock` when the point came from another writer, the stop or the open after a kill | the lock was there; git says `Unable to create '.../index.lock': File exists`, as after a kill, and it is removed by hand |
| temporary objects (`tmp_obj_*`, `tmp_pack_*`, `incoming-*`) | they were there; git ignores them and `git gc` prunes them |
| working files ahead of or behind the index | they are saved at their closes; `git status` shows it, as after a kill during a checkout |
| after a power cut, what git on a plain disk leaves | the directory is on the backing disk between points; git's `core.fsync` decides |

<details>
<summary><b>Q1 (general guidance): record a <code>.git</code> at git's commit moments, not at every file's close?</b></summary>

Between two of git's commit moments, a loose object git has written is on the volume's disk only, as a database's
writes are between its commits. Git refers to nothing it has not committed, so nothing that history lacks is
reachable. Principle 1 records every save before its close returns; database groups already relax it this way.

| | What it gives | What it costs | What you would see |
|---|---|---|---|
| **B, a group at git's commits (recommended)** | every restore point opens as a working repository, at worst with a stale lock as after a kill; landings take it whole | between commits, new objects are on the disk only; a new group kind | one history commit per git commit or fetch |
| A, every file at its close | every object in history the moment its file closes | some history commits hold a broken repository; landings merge binary files line by line | dozens of history commits per git command |

The answer picks the shape; B also adds the triggers above to the model's rule 16 and the ledger, for your approval.
</details>

## How it is stored, and what it costs

A member's bytes are 4 KiB pieces, as a database's ([what a commit holds](../../trees.md#what-a-commit-holds)), and
directories (git needs `refs/` and `objects/` even empty) and links are in each point. Tree volumes have no LFS. The
figures below are estimates, not measured.

| Part of `.git` | How it changes | What history pays |
|---|---|---|
| packs, `.idx`, loose objects | written once, never changed | their size once (packs are already compressed); about one blob per 4 KiB |
| `index` | rewritten whole by most commands | each point copies it whole through the journal; history keeps only its changed pieces |
| refs, `HEAD`, logs, `config` | small; logs appended | a few pieces per point |
| a repack (`git gc`, auto gc) | a new pack holding every object | the repository's size again, every time; nothing prunes history |

## Where it shows

| Place | Change |
|---|---|
| The mount | none: `.git` shows and works as today |
| History, pushes | the stored names; remotes that fsck every push accept them |
| Forks, landings, syncs | a git directory is one lock key and lands or loses whole (R16.2, R16.3); a fork starts from a point (R16.4). Working files merge by lines as any file |
| `restore`, `revert`, the patch queue | not built on tree volumes ([integrator patches](integrator-patches.md)); they read and write stored names through the codec, and a git directory whole, as a database. Until then a runbook restores one by hand |
| The model | the landing rules, the queue, syncs and collisions are unchanged. Rule 16's trigger table and [git-model.md](../git-model.md) §3 and §4 gain the git directory's triggers and the stored names; the [ledger](../rules-ledger.md#11-database-groups) gains rows for the owner's approval |

## The knob

Recording a repository whole becomes what a tree volume does. `agentfs.nested` goes from tree volumes: a mount that
sets it is refused, naming the key, so no operator's `exclude` silently starts recording. Git's own files record less,
as everywhere else:

| Want | Operator writes |
|---|---|
| the working files but no `.git` (the recording engine's `working-tree`) | `.git/` in `info/exclude` |
| one repository left out | its path in `info/exclude`, or `-agentfs` in `info/attributes` |

<details>
<summary><b>Q2 (general guidance): retire <code>agentfs.nested</code> on tree volumes?</b></summary>

Today tree volumes accept only `nested = exclude` ([configuration](../../configuration.md#agentfs)), which the Hermes
example sets. Its other value, `working-tree`, is the recording engine's.

| | What it gives | What it costs | What you would see |
|---|---|---|---|
| **Retire it (recommended)** | one way to record less: git's rule files | a config setting it must drop the line | a mount refusing `agentfs.nested` until removed |
| Keep `exclude` as a value | an operator can still keep every repository out without naming each | a knob agentfs invents, which git's files cannot express | `nested = record` the default, `exclude` the opt-out |

The answer decides whether the key stays.
</details>

## Costs, gaps and deferrals

**Costs.**

- History grows by each repository's size at its clone, and again at every repack.
- A point copies through the journal what changed since the last point; the `index` is copied whole each time.
- A loose object written outside a lock is a point and a history commit (a small fetch: up to about 100).
- A `.git` gains the database groups' waits: its calls queue on its group, and a point holds its directory.
- `git` falls back from `link` to `rename` for every object (a link to a member answers `EXDEV`).

**Left uncovered.**

- Bare repositories and `--separate-git-dir` directories in the tree stay ordinary files (recorded, line-merged at
  landings); detection by their files is [Rules](../domains/rules.md)' unbuilt part.
- A `gitdir:` path outside the mount names nothing on the volume; a restore at another path needs
  `git worktree repair`.
- A transaction across a repository and its submodule's `.git/modules/` is one group; across two repositories it is
  two, pointed one at a time.

**Deferred.** Existing volumes: a `.git` already in the untracked area is adopted at the first open (a point named
`agentfs`); its working files stay untracked until moved out and back in, or the open moves them in (decided in that
unit).

**Later: magic.** Not proposed; ideas the owner invited:

- Push each nested repository's own branches to its own `origin`.
- Show a nested repository in history as a submodule commit, so GitHub links it.
- Keep a nested repository's objects as git objects in history, so a repack costs nothing.
- `agentfs restore` of one repository to its last commit moment.

## What happens next

**Tracer bullet.** On a tree volume: `git clone` a small repository into the mount, `git commit` in it, stop, delete
the untracked area, lay the repository out from history by the runbook, then `git fsck --full` is clean and `git log`
shows the commit. Not in it: forks, the knob, existing volumes.

**Units** (epic: nested repositories recorded):

1. The codec and the format marker, in the shared kernel and the history format.
2. The rules: `.git` places a name in its group; the fifth rule and `agentfs.nested` go.
3. The `GitDir` group: subtree membership, its triggers, directories and links in points.
4. The model's rule 16, git-model.md and the ledger, through VERIFYING.md.
5. Adoption of existing `.git` directories at open; the runbook; the tracer in CI.

## Reconcile with existing code

| Today | Change | Cost |
|---|---|---|
| `agentfs-rules` places `.git` components and names under a `.git` untracked | they place in the group; `Nested` goes | small |
| the engine builds the rules with `Nested::Exclude` always; operator settings accept only `exclude` | both go; the key refuses | small |
| `RepoPath` serves as both tree name and stored name | a tree-name type admits `.git` spellings; the codec maps it to `RepoPath` | every history read and write crosses it |
| groups know flat member names from a main file | a group whose members are a subtree, with directories | the largest unit |
| `agentfs-core` detects nested repositories (`nested.rs`) | not reused: its detection serves exclusion, and it goes with the recording engine | none |

---
*History: 2026-12-03, first draft.*
