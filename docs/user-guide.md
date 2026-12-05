# User guide: terms and actions

Start here. This page names the parts of agentfs and the actions people
take with it. For each term it gives a plain meaning and an example, and
says whether it is built on the volumes agentfs runs today. Each term links
to its home page, which has the details. Read
[guarantees](guarantees.md) and [tree views](trees.md) after this page.

## What agentfs is

agentfs is a FUSE filesystem: a workload (an AI agent, or any program) uses
a directory with ordinary file calls. Every change it makes goes into a
journal before the call returns, and then becomes a commit in a git history
that the workload cannot see or reach. A volume has one root tree. It can
also have forks, copies of the root whose saved changes land back in the
root automatically, while the root's changes flow out to them. A mirror per
remote pushes the history to any git remote in the background. iac and
other producers queue patches that a volume lands when it starts, before
any view serves it, keeping the workload's own edits.

```text
  operator: agentfs init, agentfs mount              iac or CI (a patch producer)
       |                                                |  agentfs patch submit
       v                                                v  inbox/<n>, landed at the next start
  workload ---file calls---> /data   a view of the root          [ patch remote ]
  (agent)  ---file calls---> /fork   a view of fork/1
                               |   a fork's saves land in the root;
                               |   the root's saves sync into the fork
                               v
  +-- state area: outside every mount, never visible to the workload ---+
  |  journal/      every call, recorded before it returns               |
  |  history.git   git: branches root and fork/<n>, refs/collisions/... |
  |  config        operator settings: remotes, includes                 |
  |  untracked/    names the operator's rules leave out, per tree       |
  +---------------------------------------------------------------------+
                               |  one mirror per remote, in the background
                               v
  remote: refs/agentfs/<volume>/v0/root, collision refs, rows,
          and optionally a branch such as main
```

## Two engines, and which one you run

agentfs has two engines. **The tree engine** (the tree views) is what every
launcher runs: the CLI's `agentfs init` and `agentfs mount`, the sidecar,
the Docker examples and the CSI driver's `agentfs host`. **The recording
engine** is older. Its commands (`serve-history`, `front`, `record`,
`push`, `status` and the rest) still ship.
They run only on recording state areas, and no launcher starts them. On a
tree volume they exit 1 with `... is a tree volume, where it is not built
yet`. The plan to delete the recording engine is
[one engine](target-architecture/future/one-engine.md).

So when this page says **built**, it means built on tree volumes. Several
features (push alarms, forked volumes that publish a change) exist only in the recording
engine today. Pages that describe the recording engine
say so in their first paragraph: [recording](recording.md),
[operator guide](operator-guide.md) and [forked volumes](forks.md).

## Terms

| Term | Plain meaning | Example | Built on tree volumes? | Home |
|---|---|---|---|---|
| volume | One recorded directory and everything kept about it. It has a name (a label, fixed at creation) and a random id | `agentfs --state /var/lib/agentfs init --volume workspace` prints `workspace <id> created` | Built | [volume identity](trees.md#volume-identity-and-trailers) |
| state area | The directory, outside every mount, that holds a volume's journal, history, operator settings and untracked areas. The workload must never reach it | `--state /var/lib/agentfs` | Built | [tree views](trees.md#run-it), [threat model](guarantees.md#threat-model) |
| tree | One line of the volume's files: a branch in `history.git` | `refs/heads/root`, `refs/heads/fork/7` | Built | [terms](trees.md#terms) |
| root | The volume's main tree, the one with no upstream | `mount /data` serves the root at `/data` | Built | [terms](trees.md#terms) |
| view | One tree served at one mount point, through one client | `/data` shows the root; `/fork` shows `fork/7` | Built | [the view](trees.md#the-view) |
| mount | The `agentfs mount` command, and the mount points its views appear at. One mount serves the root and at most one fork | `agentfs --state S mount /data --fork-mount /fork` | Built | [run it](trees.md#run-it) |
| client | The writer behind one view. Every save names it, so a commit says who wrote it with no lookup | `root-client#5@cli/root`: label, number, launcher, tree | Built | [clients](trees.md#clients) |
| fork | A tree made from the root. Its saves land in the root as they happen, and the root's saves flow into it. A fork of a fork is refused | `fork/7`, made when a mount with `--fork-mount` starts | Built | [forks](trees.md#forks-keys-end-and-the-drop) |
| unkeyed fork | A fork made without `--fork-key`. It ends when its view is unmounted | each plain `--fork-mount /fork` makes a new one | Built | [forks](trees.md#forks-keys-end-and-the-drop) |
| keyed fork | A fork made under a key. Every mount with that key finds the same fork, until `fork end` ends it | `--fork-mount /fork --fork-key review-1` | Built | [forks](trees.md#forks-keys-end-and-the-drop) |
| read-only fork | A view of a keyed fork that cannot write (`EROFS`). A fork has one writer for life, so a later mount after a clean stop may only read it | `--fork-key review-1 --fork-read-only` | Built | [run it](trees.md#run-it), [clients](trees.md#clients) |
| fork claim | Under the CSI driver, a claim that is a keyed fork of another claim's volume | a PVC whose `dataSource` is the source claim, on a fork class | Built | [CSI forks](csi.md#14-forks) |
| take | One step of a volume's take worker: it lands one queued fork save in the root, or syncs a fork. Takes run one at a time per volume | `tree TakeFailed: ...` on stderr when one keeps failing | Built | [takes](trees.md#takes) |
| landing | A fork's save arriving in its upstream (the root) | a fork's edit of `notes.md` appears in `/data` | Built | [terms](trees.md#terms), [takes](trees.md#takes) |
| sync | The upstream's saves arriving in a fork | the root's edit appears in `/fork` once the file is closed there | Built | [terms](trees.md#terms), [what a tree does](trees.md#what-a-tree-does) |
| collision | A fork's save and the root's save changed the same thing, and neither saw the other. The root wins (below) | both edit line 2 of `notes.md` | Built | [collisions](trees.md#collisions) |
| collision ref | Where a losing save is kept: in `history.git`, and on each remote under the volume's prefix. Never deleted | `refs/collisions/root/<losing commit>` | Built | [collisions](trees.md#collisions), [layout on a remote](remotes.md#the-layout-on-a-remote) |
| save | What a close records: the file's new content as one step and, once built, one commit. A close that leaves the bytes as they were records nothing | commit `Direct by root-client#5@cli/root` | Built | [what a tree does](trees.md#what-a-tree-does) |
| pending save ("pending file") | A save whose close has been answered but which has not landed in its tree yet. Its own client already reads the new content; others read the last landed content. Nothing is lost: a restart makes it from the journal. The recording engine's `pending/` directory (frozen copies) is a different thing | an editor closes `notes.md`; for a moment another view still shows the old bytes | Built | [pending saves](trees.md#pending-saves); recording engine: [the synchronous step](recording.md#the-synchronous-step) |
| journal | The log in the state area (`journal/`) that every call is written to before it returns. It survives a crash of agentfs at once, and a power cut after an `fsync` | `<state>/journal/<first record>.seg` | Built | [recording and durability](trees.md#recording-and-durability), [the journal](trees.md#the-journal) |
| history | The git repository `<state>/history.git`. A builder thread turns journal records into commits behind the calls | `git --git-dir S/history.git log root` | Built | [history trails the files](trees.md#history-trails-the-files) |
| published branch | An optional plain branch on a remote that also gets the root's history | `remote.origin.agentfsRootBranch = main` | Built | [the published branch](remotes.md#the-published-branch) |
| history layout | How a commit stores files: not at their own paths but under two hashed folders, with line maps beside them | `files/7f/3c/skills/web/SKILL.md`, `lines/7f/3c/...`, `dirs/...` | Built | [what a commit holds](trees.md#what-a-commit-holds) |
| recorded | A path whose changes go into the journal and history | `skills/web/SKILL.md` | Built | [rules](trees.md#rules-and-the-untracked-area) |
| untracked | A path the operator's rules leave out. It lives in the tree's untracked area, shows in the view, and never reaches the journal, history or a remote | `*.log` excluded; `sessions/` excluded | Built | [rules](trees.md#rules-and-the-untracked-area) |
| rules | The operator's `history.git/info/exclude` and `history.git/info/attributes`, in git's syntax. Read when the volume opens; they decide only for new names. `.gitignore` in the tree decides nothing | `*.log` in `info/exclude`; `.env -agentfs` in `info/attributes` | Built | [rules](trees.md#rules-and-the-untracked-area) |
| lines vs kept whole | Most files are recorded as lines, so a fork and the root can change different lines of one file. A file marked `binary` or `-merge`, or a new file under a `.git`, is kept whole: one side's bytes win, never a merge | `*.png binary` in `info/attributes` | Built | [nested repositories](trees.md#nested-repositories) ("Kept whole") |
| database group | A SQLite database and its journal files, recorded together at its commits (points), not at each close | `*.db agentfs.commit=fsync agentfs.group=sqlite` | Built | [members and points](trees.md#members-and-points) |
| nested repository | A git repository inside the volume (a `git clone`). It is recorded as written, its `.git` included | `/data/repos/app/.git/` | Built | [nested repositories](trees.md#nested-repositories) |
| remote | A git repository the volume's history is pushed to, named in the operator settings. Any git host, a path, or none | `[remote "origin"] url = https://git.example/agents.git` in `<state>/config` | Built | [tree volumes' remotes](remotes.md#tree-volumes) |
| push | Sending built history to a remote. Automatic, in the background, never forced, never deleting a ref | under `refs/agentfs/workspace/v0/` on the remote | Built | [when a tree volume pushes](remotes.md#when-a-tree-volume-pushes) |
| divergence | Someone else moved a ref agentfs pushes to. agentfs leaves it and saves its own value under `diverged/` beside it | `tree PushDiverged: origin: ... saved as ...` | Built | [a diverged ref](remotes.md#a-diverged-ref), [runbook](runbooks/divergence.md#tree-volumes) |
| alarm | An alert an operator sees. On tree volumes a failed push is a stderr line, not an alarm, until M5. A setting that does nothing yet is counted by the `agentfs.not_built` gauge | `not built: agentfs.patchaccept (patches)` at every boot while it is `approval` | In part | [the log lines](remotes.md#the-log-lines), [telemetry](telemetry.md) |
| patch | A change from outside the volume: one commit in the volume's layout on a commit of the root's line, queued on a patch remote | `refs/agentfs/<volume>/v0/inbox/0000000003` | Built | [what a patch is](patches.md#what-a-patch-is) |
| producer | Whoever queues patches: iac, an operator or CI | iac changing an agent's prompt file | Built | [patches](patches.md) |
| patch queue | A volume's queued patches, landed in order at its next start, holding one that cannot land whole | patch 3 held, patch 4 landed | Built; approvals are not | [patches](patches.md), [runbook](runbooks/patch-queue.md) |
| `patch submit` | The command a producer runs in its own git repository to queue a patch: it pushes one numbered `inbox/<n>` ref | `agentfs patch submit --volume demo --put config/app.yaml=./app.yaml -m "Raise the limit"` | Built | [submitting](patches.md#submitting) |
| restore | Put a file, or the whole tree, back as it was in a commit, as a new recorded change on a stopped tree volume | `agentfs --state S restore notes.md <commit>` | Built | [recovery and undo](runbooks/recovery-and-undo.md) |
| revert | Undo one commit's changes on a stopped tree volume: a fork made at the commit, landed by the fork rules, or lost whole and kept | `agentfs --state S revert <commit>` | Built | [recovery and undo](runbooks/recovery-and-undo.md) |
| milestones (M1 to M9) | The steps of the plan from two engines to one. M1 to M4 and M6 to M8 are built; M5 (alarms, telemetry) and M9 (deleting the recording engine) are not | "patches are M6" | Plan | [milestones](target-architecture/future/one-engine.md#milestones) |

## When a collision happens

Collisions happen only between a fork and its upstream, the root. Inside one
tree there are none: each close applies its own writes to the file as last
saved ([what a tree does](trees.md#what-a-tree-does)). A collision needs
both sides to change the same thing without either seeing the other. A
fork's save made after the root's version reached the fork (the file was
closed in the fork when the sync arrived) is written on top of it, and wins.
The rules are in the [rules ledger](target-architecture/rules-ledger.md#2-collisions-the-upstream-rule).

Each scenario starts from `notes.md` holding three lines, `a`, `b`, `c`, in
the root and in `fork/3`.

**1. Different lines: both land.** The fork changes line 1 to `A`; the root
changes line 3 to `C`. The fork's save lands in the root, and the root's save
syncs into the fork. Both now read `A`, `b`, `C`. No collision is recorded.
Neighbouring lines are judged per line too
([lines, files and names](target-architecture/rules-ledger.md#8-lines-files-and-names)).

**2. The same line: the root wins.** The fork changes line 2 to `B-fork`
and line 1 to `A`, in one save; the root changes line 2 to `B-root`. When
the take judges the fork's save, the root's version wins. A save lands
whole or loses whole, so the fork's `A` does not land either. After:

- The root and, after the sync, the fork read `a`, `B-root`, `c`.
- The fork's commit is kept at `refs/collisions/root/<loser>`, and the
  landing commit's `Agentfs-Collisions` trailer names each decision.
- stderr gets one line:
  `tree Collision: tree=root from=fork/3 kept=refs/collisions/root/<loser> kinds=Line: the fork's save lost to the upstream's`.
- The counter `agentfs.takes.collided` goes up by one for that volume and
  tree ([telemetry](telemetry.md)).
- Read what was lost with
  `git --git-dir <state>/history.git log -p -1 refs/collisions/root/<loser>`.

To get the fork's version back, copy it in again through a view: the new
save is written on top of the root's line, so it is no collision.

**3. A delete against an edit.** The fork deletes `notes.md`; the root,
meanwhile, edits it. The delete loses: the file stays, with the root's
edit, in both trees, and the fork's save is kept under a collision ref. The
other way round, a fork's edit of a file the root deleted loses too. A
rename in one tree and an edit in the other both apply
([lines, files and names](target-architecture/rules-ledger.md#8-lines-files-and-names)).

**4. A database group.** `state.db` is in a database group. The fork and
the root each commit a transaction to it, neither seeing the other's. A
database cannot be merged by lines, so the fork's whole point loses (kind
`Opaque`): the root's database stands in both trees, and the fork's version
is kept under a collision ref, as in scenario 2
([members and points](trees.md#members-and-points),
[database groups](target-architecture/rules-ledger.md#11-database-groups)).
A file kept whole (`binary`, `-merge`, a file under a `.git`) collides the
same way: one side's bytes, never a mix.

## Who does what

| Who | Action | Command or API | What happens | Built? |
|---|---|---|---|---|
| Operator | Create a volume | `agentfs --state S init --volume NAME [--owner UID:GID] [--include FILE]` | Creates the state area's volume, or finds it under the same name. Another name exits 1 with nothing written | Built ([run it](trees.md#run-it)) |
| Operator | Set the rules | write `S/history.git/info/exclude` and `info/attributes`, then `sync` them | Decides which new names are recorded; read when the volume opens | Built ([rules](trees.md#rules-and-the-untracked-area)) |
| Operator | Name remotes | `[remote "origin"] url = ...` in `S/config` or a file it includes | Read at every boot; a bad remote is left out with a warning | Built ([operator settings](trees.md#operator-settings)) |
| Operator | Serve the root | `agentfs --state S mount /data` | Recovers the volume and mounts the root. Stop it with SIGTERM, SIGINT or `fusermount3 -u /data`: it drains and exits 0 | Built ([lifecycle](trees.md#volume-lifecycle)) |
| Operator | Run one command in the mount | `agentfs --state S mount /data -- COMMAND ARGS` | Starts COMMAND once the views are up and drains when it exits; exits with the command's status | Built ([running a command](trees.md#running-a-command-in-the-mount)) |
| Operator | Mount a fork alongside | `--fork-mount /fork [--fork-key KEY] [--fork-read-only]` | Serves a fork of the root beside it: a new one, or the open one under the key | Built ([run it](trees.md#run-it)) |
| Operator | End a keyed fork | `agentfs --state S fork end --fork-key KEY` | Ends the fork; it drops once nothing holds it. Exits 75 while a mount holds the volume | Built ([forks](trees.md#forks-keys-end-and-the-drop)) |
| Operator (Kubernetes) | Give a pod a volume, or a fork of one | a claim on the CSI driver's class; a fork claim | One `agentfs host` per volume on the node serves each pod's view | Built ([CSI driver](csi.md)) |
| Workload | Read and write files | ordinary file calls in the view | Each call is journaled before it returns; each close is a save; an `fsync` makes everything so far survive a power cut | Built ([recording and durability](trees.md#recording-and-durability)) |
| agentfs (automatic) | Land and sync forks | the take worker | Lands each fork save in the root and syncs the root into forks; decides collisions | Built ([takes](trees.md#takes)) |
| agentfs (automatic) | Push | one mirror per remote | Pushes what is built, in the background. A failed push is a `tree PushFailed` stderr line and is retried after 60 s, doubling up to 15 min; the volume keeps serving. Not yet an alarm (M5) | Built ([when a tree volume pushes](remotes.md#when-a-tree-volume-pushes)) |
| Anyone with the state area or the remote | Read history | `git --git-dir S/history.git log root`, or the remote's `refs/agentfs/<volume>/v0/root` | Commits name their writer, tree, volume and pod in trailers. Files sit under hashed paths, so `git log -- files/<aa>/<bb>/<path>` | Built ([what a commit holds](trees.md#what-a-commit-holds), [trailers](trees.md#volume-identity-and-trailers)) |
| Operator | Restore | `agentfs --state S restore PATH COMMIT` on a stopped volume | Records PATH as COMMIT holds it, as one new commit at the root's head; a database group with a member there is written whole, every member as COMMIT holds it. Exits 75 while anything holds the volume | Built ([recovery runbook](runbooks/recovery-and-undo.md)) |
| Operator | Revert | `agentfs --state S revert COMMIT` on a stopped volume | Undoes one commit's changes on a fork made at it, landed by the fork rules: it lands, or loses whole when a later commit wrote a line it writes, kept under `refs/collisions/root/` | Built ([recovery runbook](runbooks/recovery-and-undo.md)) |
| Operator | Get a database back | `agentfs --state S restore DB COMMIT` on a stopped volume, or by hand: `git show` of each member of a point, then copy them in through a view | The database's group is written whole as COMMIT holds it, one new commit; nothing in history is removed | Built ([recovery runbook](runbooks/recovery-and-undo.md#8-restoring-a-database-on-a-tree-volume), [nested repositories](runbooks/nested-repositories.md)) |
| iac or another producer | Queue a patch | `agentfs patch submit --volume V ...` in the producer's repository | Pushes one commit in the volume's layout to the next `inbox/<n>`; the volume's next start lands it as a fork made at its parent, keeping the agent's own edits, or holds it whole | Built ([patches](patches.md)) |
| Operator | Run or read the patch queue | `agentfs --state S patch apply` on a stopped volume; `agentfs --state S patch status` | Runs the queue as a start does (exit 1 when a patch is held or the run stopped, 75 while held); reads the verdicts with no lock | Built ([runbook](runbooks/patch-queue.md)) |
| Operator | Serve the volume as its own patch source | `agentfs --state S serve-git --listen HOST:PORT` beside the served volume | Producers run `patch submit` against it as against any remote, or push with plain git, as `[agentfsPusher]` pushers; a fetch lists the root, the queue's row and the inbox; each push is admitted whole into the inbox or refused, and lands at the next run | Built ([serving the queue over git](patches.md#serving-the-queue-over-git)) |
| Library integrator | Run a volume in your own program | the crate `agentfs`: `agentfs::service` (`init`, `Domains::stage`, `bind`, `fork`, `end_keyed`, `observe_takes`) | The same volume the binary runs, with its domains, take worker and mirrors | Built ([library](library/agentfs.md), [service](library/service.md)) |

## What is not built yet

On tree volumes, these are not built. Each configured setting for one is
logged at every boot and counted by `agentfs.not_built`.

- Landing approvals and the `patch-accept` command (`agentfs.patchAccept` other than `cleanMerge`), merge drivers
  and patch notices.
- Alarms for pushes, liveness and wider telemetry (M5).
- Git LFS, forked volumes that publish a change for review, unlinked forks,
  forks of forks, landing approvals and the sandbox overlay
  ([deferred extras](target-architecture/future/one-engine.md#deferred-extras)).
- Deleting the recording engine (M9).

The full list is in [tree views' limits](trees.md#limits) and
[supported configurations](supported-configurations.md); the plan is
[one engine](target-architecture/future/one-engine.md).
