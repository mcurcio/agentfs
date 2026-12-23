# Guarantees and limits

agentfs records every change a workload makes to a directory, in git history
the workload cannot see. This page says what that promises, what it does not,
and which test backs each claim. A claim with no test named says so.

agentfs has two engines. Every launcher runs tree views: the sidecar, the
Docker examples, the CLI's `agentfs init` and `agentfs mount`, and the CSI
driver. Their promises are under [tree views](#tree-views) below; they push
to their remotes, never forcing or deleting a ref ([remotes](remotes.md#tree-volumes)),
and land queued patches at a start, before any view, and a live patch while they serve, only as a fast-forward of the root ([patches](patches.md#live-patches)). Most of this page is about the recording engine,
which serves recording state areas and which no launcher runs any more.

Other pages hold the detail: [recording.md](recording.md) (what is recorded and
when), [remotes.md](remotes.md) (pushing), [trees.md](trees.md) (the tree
views), [operator-guide.md](operator-guide.md) (running the recording engine).

## What agentfs does

- **Ordinary files.** Any process, root or not, uses the directory with
  ordinary file calls and never sees git. The files live in a real directory on
  a backing volume.
- **Recording.** agentfs sits in front of that directory as a FUSE filesystem.
  When a file is closed after a change, or renamed, deleted, linked or marked
  executable, agentfs durably records the new state before the call returns. It
  turns recorded states into commits a moment later.
- **Pushing.** It pushes the commits at regular intervals to any number of git
  remotes, or to none. GitHub is one possible remote, not an assumption.
- **Rules.** Path rules use git's own files and syntax: `.gitignore`,
  `.gitattributes`, `.lfsconfig`, `$GIT_DIR/info/*` and git config.

## Threat model

agentfs protects against an agent's **mistakes**, not a malicious agent. It
exists to:

- show every change an agent made, so mistakes can be found and recovered from;
- sync that history to remotes;
- let infrastructure as code (iac) change files with versioned patches instead
  of overwriting whole files.

"Invisible" means no history, journal, state or credential is reachable through
the mount, and nothing in the tree can turn recording off. agentfs does not try
to resist a workload that is actively trying to defeat it.

Two places treat the workload as less trusted: [forks](#forks) and the
[sandbox overlay](#the-sandbox-overlay).

## What "every change" means

A change is recorded at each **change boundary**, before the call that ends it
returns. [recording.md](recording.md#change-boundaries) lists them. Between
boundaries, such as the bytes of a file between two writes, nothing is recorded
separately. A few boundaries can only be recorded after the fact (a write
through a shared memory mapping, a file never closed); they are recorded by a
backstop that runs a short time later.

On the recording engine, empty directories are not recorded, because git
cannot represent them, and ownership, permission bits other than the
executable bit, timestamps and extended attributes are not recorded either.
Tree views record every directory, empty or not, and each entry's owner and
mode ([what a commit holds](trees.md#what-a-commit-holds)); they record no
timestamps and support no extended attributes ([limits](trees.md#limits)).

## Recording comes first

- **Before the call returns.** A change at a boundary is in the journal, with
  its content frozen, and the journal is `fsync`ed, before the call that made it
  returns. Killing the daemon right after `close` returns, then remounting,
  shows the change in history.
- **Or it fails loudly.** On the recording engine, if recording fails (for
  example the state area is full), the call returns `EIO` and agentfs raises
  an alarm (`RecordFailed`). A tree view's failure is
  [below](#tree-views).
  The inode stays marked as changed, or the path goes on a repair queue that
  survives restarts, so a later boundary or the next mount records it. Many
  programs ignore errors from `close`: the alarm is what people see.
- **Nothing is traded for speed.** The synchronous step does not depend on the
  size of the file (it uses a reflink where the filesystem has one). See
  [performance.md](performance.md) for costs.
- **Rule files cannot turn recording off.** Ignore rules decide only whether
  new paths are recorded. A path already tracked stays recorded until deleted.
  A tracked `.gitignore` or `.gitattributes` is content, not a rule, unless the
  operator sets `respectTreeRules = true`, and even then it cannot set `agentfs.*`
  attributes or LFS endpoints.

Tests: the engine killed or failed at every point a workload reaches
(`crates/agentfs-core/tests/crash_points.rs`) and the processes
(`crash_daemon.rs`) are checked by one oracle (a recording FUSE front killed
mid-write is not tested by it): every promised record committed exactly once, first-parent
`Agentfs-Seq` strictly increasing, no empty commits, `git fsck` clean, nothing
left in `pending/`.

## Crash and power loss

- Journal entries hold absolute state, so replaying one twice gives the same
  result. A torn last entry (its call never returned) is discarded.
- A commit writes objects, then `objects/`, then the branch ref, then the
  directories above the ref, and only then truncates the journal and removes
  the frozen copies. A power cut at any point leaves either the old head with
  its records still journaled, or the new head with everything it names.
- Crash safety is tested by killing at every step of record, commit, ref
  update and push.
- Power loss is tested for tree views on ext4 and XFS: `dm-log-writes` records
  every write and flush of a workload through a mount, and the log is replayed
  to every flush point, where the same promises are checked
  ([`ci/power-loss-trees.sh`](../ci/power-loss-trees.sh), the `phase-1`
  workflow).

**Not tested:** writes reordered between two flushes (replay is in write order
only), and a power cut under the recording engine. The commit order does not rely on the order of
writes inside an epoch, but only review says so.

## Files changed in place

For paths in the `fsync` class (databases), "before return" weakens to "at
most one interval late": a change to a member is in a journaled record no
later than one `agentfs.coalesce` after it was made, or at the group's last
close or unmount, whichever comes first. An `fsync` returning does not mean its
data is recorded.

If the daemon or node dies, the changes made since a group's last capture are
in the files, which SQLite recovers as usual, but not in history. They are
recorded when the database next changes, or by `agentfs record <path>` on a
stopped workload. See [recording.md](recording.md#files-changed-in-place-the-fsync-class).

## History is the product

- **No automatic rewrite, no force-push.** A divergence (someone else wrote the
  volume's branch) is saved under `refs/agentfs/<volume>/diverged/<timestamp>`
  and alarmed, never overwritten. Pushes are fast-forward only. The one exception
  is an operator's explicit `agentfs push --force-with-lease`, and it refuses
  history an agentfs recorder wrote that the head lacks
  ([remotes.md](remotes.md#the-operators-lease-push)).
- **First-parent history is a line.** One recorder writes the branch, and
  every commit is made by agentfs. A checkpoint adds a marker commit with a
  second parent; the first-parent chain stays linear
  ([patches.md](patches.md)).
- **A rejected push never touches the filesystem.** A failed push, an
  unreachable remote or a divergence raises an alarm and is retried with
  backoff. The workload keeps running and recording continues. Only recording
  failures reach the workload.
- **History rewrites are manual.**
  [runbooks/history-rewrite.md](runbooks/history-rewrite.md).

## Recovery is safe by default

`agentfs restore` and `agentfs revert` run only on a stopped tree volume: while
anything holds it they exit 75 and record nothing, so no workload write can
race them. Every check runs before anything is recorded, and a refusal records
nothing. Each adds commits and removes none. A revert never overwrites a line
written after the commit it undoes: it lands by the fork rules, or loses whole
and is kept under `refs/collisions/root/`. A kill at any point loses nothing,
and the next run or the next mount finishes it, writing it at most once. See
[runbooks/recovery-and-undo.md](runbooks/recovery-and-undo.md).

## Secrets

agentfs does not scan content for secrets and does not hold pushes. Keep
secrets out with operator rules (`info/exclude`, `-agentfs` in
`info/attributes`). A secret that gets recorded anyway is permanent in history,
locally and on every remote it reaches. Removing it is a documented operator
procedure, run with the workload stopped:
[runbooks/history-rewrite.md](runbooks/history-rewrite.md).

## Several pods on one volume

This section is the recording engine's. A tree volume under the CSI driver
serves one pod per claim; a second pod gets a fork claim ([csi.md](csi.md)).

- Pods share one directory with the backing filesystem's semantics. Two pods
  writing the same file is last-writer-wins, as without agentfs. History
  records each pod's change boundaries in the order the history service
  received them, and a commit never holds two pods' changes.
- POSIX and BSD locks stay in each mount's kernel and are **not shared**
  between pods. A SQLite or other lock-coordinated database must be written
  from one pod.
- A volume is used from one node at a time. Several nodes writing one volume
  are not supported: attach is not a fence on most storage backends, and a lock
  on shared storage cannot fence a paused or cut-off holder.

Accepted residuals of several pods on one volume:

- **Same-tick writes.** Two pods' same-size writes within one `ctime` tick are
  resynced, so `HEAD` ends on the tree's state; the commits in between may hold
  the other pod's state for a moment, and the resync commit carries the history
  service's committer, not the pod's that wrote last.
- **Callers' groups at pid 0.** A FUSE daemon in another pid namespace than its
  callers cannot read their supplementary groups. Creations that only a
  supplementary group (a pod's `fsGroup`) allows fall back to the daemon, a
  racing open from another pod can fail with `EACCES`, and `create`'s check of an
  existing file counts the primary group only. The fallbacks are counted
  (`agentfs.fuse.create_as_caller_fallbacks`).
- **Clock steps.** A late record frozen before a backward step of the wall
  clock, and racing writes after it, are ordered by `ctime`, which the step
  makes arbitrary for up to its length.
- **Attribution.** A pod's late record (a close, or a sweep while it holds the
  file open) of a path another pod is writing may capture that pod's
  intermediate state, such as an empty file between its `O_TRUNC` and its write,
  under the first pod's committer. The other pod's close then records the final
  state; only the intermediate commit's attribution is wrong.

## The sandbox overlay

The sandbox overlay is a second mount point of a volume that shows only
recordable names. It is **a boundary for names**, not a security sandbox.

- **What it covers.** Through the overlay a sandbox can name, create, replace
  or move only recordable files, plus its own tmp files. It cannot make a
  symlink, hard link or special file, move a directory, change ownership, or
  change a rule. Tests: `a8_refusals`,
  `a5_hidden_names_answer_the_same_whether_or_not_they_exist`,
  `recorded_files_never_move_out`,
  `the_overlay_is_refused_on_a_front_and_with_tree_rules`.
- **What it does not cover.**
  - A file a sandbox already holds open stays writable after the main
    container moves it out of view, and those writes go unrecorded. Not tested:
    `a6_a_node_moved_out_of_view_is_gone_from_the_overlay` checks only that
    later lookups and opens of the node fail.
  - A planted repository layout hides that directory, from the overlay and
    from recording (`judge_answers`, `a11_directories`).
  - Volume-wide facts leak: free space (`statfs` is passed on; not tested),
    link counts (not tested), and "directory not empty" for a directory whose
    remaining entries are hidden (not tested).
  - Inode numbers of shown entries skip one per hidden entry in a listing,
    so a sandbox can count a directory's hidden entries, never name them (not
    tested). Lookups, removes and renames take no id for an entry hidden for its
    kind (`a5_hidden_entries_take_no_node_ids`).
  - Existence leaks at names a sandbox may place. Where a name is hidden only
    for what is there, `mkdir`, `create` and `rename` onto it answer `EACCES`,
    while the same call at an absent name succeeds. A sandbox can confirm that
    something unrecorded exists at a name it guesses, never its content or kind
    (`a5_hidden_entries_at_placeable_names_are_refused_under_the_names_ordering`).
  - Locks are not shared between the two mounts: each kernel keeps its own
    POSIX and BSD locks (not tested).
  - Mode-bit permission checks run outside the names lock, so a `chmod` through
    the main mount between the check and the operation is not seen by that one
    operation (not tested). The name checks run under the lock.
- **Where it runs.** Only in a program that links `agentfs-fuse` and turns it
  on ([library/filesystem](library/filesystem.md#the-sandbox-overlay)). No
  launcher offers it: tree volumes do not build it.
- **Capability assumptions.** Sandboxes lack `CAP_SYS_ADMIN` and
  `CAP_DAC_READ_SEARCH`. Stopping a privileged container from reaching the disk
  by other means is not supported.

## Forks

What a workload writes into a [fork](forks.md) is treated as potentially
hostile in everything agentfs itself does with it: names, paths, sizes,
symlinks and gitlinks are checked, and nothing is run. agentfs limits nothing
that users' own CI may do with what a fork publishes.

Accepted, with no hardening: a CSI fork claim's file calls are served by its
source volume's host in the privileged node plugin, which holds every
remote's credentials, so a bug in that host would expose node root and those
credentials. Volume size is not enforced on the node's base path, so a fork's
pod can fill it for every volume on that node.

## Not goals

- **Enforcing content rules.** agentfs records; it does not reject writes.
- **Detecting secrets.** See above.
- **Merging remote changes into a running workload.** Remote changes enter at
  mount time, with nothing attached. An apply while a workload is attached
  only judges. A live patch lands while a workload runs only when the root has
  not moved since its parent; agentfs never merges it with the workload's
  changes ([live patches](patches.md#live-patches)).
- **Showing history to the workload.**
- **Undo tooling beyond `restore`, `revert` and the runbooks.** There is no
  read-only history view for operators and no undo through the patch queue.

## Tree views

**Remote-backed volumes.** A change is durable on the node as below, and
durable beyond the node once the volume's home holds it. A planned move (a
plain drain, a deleted pod) ends only once the home holds every recorded
change, and the new pod starts only after that: Kubernetes attaches the
volume to the new node only once the old node has unpublished it, so the
move loses none of them. A Ready node is never detached by force, so the
move waits for the home however long it takes; but a move held more than six
minutes after the old pod left becomes a forced move if its node then turns
unready, and the old node's tail then lands only as saves under
`fenced/<its pod uid>/`, recovered by hand
([divergence](runbooks/divergence.md#a-dead-nodes-tail)).
kube-controller-manager's `--disable-force-detach-on-timeout` keeps the
order then too. Only the pod that holds the volume's `line` moves its
history on the home: every write moves `line`, leased at the value its
writer last landed, so a pod whose line another took lands nothing there
but saves under `fenced/` ([remotes](remotes.md#homes)). A move loses what history never holds: the
untracked area, file times and inode numbers. A node's death loses what the
home did not hold yet ([csi](csi.md#15-remote-backed-volumes)).

The [tree views](trees.md) have their own limits, which that page lists. A tree
view records every call in its journal before the call returns, so a returned call
survives a crash of agentfs. A `close(2)` promises that and no more: it returns
once the file's calls are in the journal and does not wait for the disk. A call
survives a power cut once an `fsync(2)` of the file or of the view's directory, or
a write on an `O_SYNC` or `O_DSYNC` descriptor, has returned after it
([trees.md](trees.md#recording-and-durability)). A file's save, the step its last
close makes of those calls, may land after the close is answered; until then its
own client reads it and nothing can delete it, and a restart makes it from the
journal, a file's saves in the order their closes began
([pending saves](trees.md#pending-saves)).

What a power cut can lose in a tree view:

- **Every change since the last such call.** That is every change since the
  last `fsync`, FSYNCDIR or `O_SYNC` write that returned, or since history's
  builder last ran. It can be many saves, not one. Of the recorded changes,
  what survives is always everything up to some point: never a later change
  without the earlier ones.
- **An untracked file's `fsync` covers that file alone.** Untracked files are
  written straight to their area, outside the journal, so they are not in that
  order: one can survive a power cut that loses an earlier recorded save. To
  make recorded saves durable, call `fsync` on a recorded file or on a
  directory of the view.
- **`sync(1)` and `syncfs(2)` do not help.** The kernel sends a FUSE mount no
  request for them, so they make no closed save durable. A program that needs a
  save to survive a power cut calls `fsync`.
- **A failed disk shows late.** A journal fsync that fails is not a close's
  error. It stops the tree's recording, and the next call answers `EIO`.
- **A full state area fails the call with `ENOSPC`.** A journal append that
  fails answers the call that made it with the disk's own error, so a full
  state area gives the workload `ENOSPC`, not `EIO`. stderr says
  `tree SaveFailed`, `tree HistoryBuildFailed` and `tree HistoryStalled`;
  tree views raise no alarm for it yet (their telemetry is the metrics
  [telemetry](telemetry.md) lists, with no alert rules yet). What the journal holds is built into history
  at the next start with space ([recording failures](runbooks/recording-failures.md)).
- **One program's `fsync` pays for every view's unsynced writes.** An fsync
  makes the whole journal durable, so it waits for bytes other programs wrote
  and did not sync.
- **A database is recorded at its commits.** The files of a database group
  (`agentfs.commit=fsync agentfs.group=sqlite`) are recorded at points, not
  at their closes ([members and points](trees.md#members-and-points)). The
  call that commits a transaction (a `-journal`'s unlink, a `-wal`'s
  `fsync`) returns only once its point is in the journal, and an `fsync` of
  a member is answered once that point is durable. After a kill the next open
  records a recovery point of the files as the database left them, so a hot
  `-journal` is kept beside its database; a database whose files are its
  last point's makes none. A database's calls wait for its
  group alone, but its creates, renames and unlinks hold their directory's
  lock while they do. Tests: `crates/agentfs-engine/tests/it/tree_groups.rs`
  (points, recovery after a kill, adoption, the groups' workers), the
  member tests in `crates/agentfs-fuse/src/tree_view.rs`, and
  `ci/e2e-trees-groups.sh` (the `image` workflow, ext4): SQLite writers
  through a mount (`delete` at `FULL` by two processes taking turns, WAL at
  `FULL` and at `OFF`), the view killed at a seeded moment and inside a
  point's copy, then every point restored from what a git server received
  passes `integrity_check`, every commit a `FULL` writer saw return is a
  point's last row, and each recovery point holds every commit that returned
  before its kill. A rollback-journal commit at `synchronous=FULL` is not an
  fsync: a power cut right after it may lose it with its point, as SQLite
  allows; `EXTRA` keeps it. Power loss: the `groups` leg of
  `ci/power-loss-trees.sh` (the `phase-1` workflow, ext4 and XFS) replays
  each returned `COMMIT` of three databases (`delete` at `FULL` and `EXTRA`,
  WAL at `FULL`) and every flush in the log. Every writer's point restores;
  a recovery point holds the files as the database left them, and restores
  once a commit of that database had returned; the reopened volume's head
  and a writer's point hold every row committed before the cut (at `delete`
  and `FULL`, every one before the last).
- **One database per transaction is safe after a kill; a transaction across
  attached databases is not.** SQLite commits a transaction that writes two
  or more attached databases (`ATTACH`) by deleting a super-journal
  (`<db>-mj…`) whose full path each database's `-journal` names, and agentfs
  makes a point of one database (group) at a time. A kill in the middle of
  that commit may leave a point that restores torn: one database half
  written beside a `-journal` whose super-journal the point lacks, which
  SQLite then does not roll back. A fork, or a restore at another path, can
  never find the named super-journal at all. Nothing detects such a
  transaction or prevents it: keep a transaction to one database where it
  must be whole after a kill ([trees.md](trees.md#members-and-points)).

Its git history is built
behind the calls: a save is visible to its own client at its release, to the views once
it lands, and in Git's refs
and commits once the builder reaches it; nothing in Git names an object that is not
durable ([trees.md](trees.md#history-trails-the-files)).
