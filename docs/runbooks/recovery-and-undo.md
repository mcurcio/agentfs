# Runbook: recovery and undo

Bring files back to an earlier state after an agent (or anyone) changed
them by mistake. Safety promise: [guarantees](../guarantees.md).

`restore` and `revert` are the recording engine's, on recording state areas, which no launcher runs any more
([moving.md](moving.md) moves the CSI volumes an older driver made). Its "Under CSI" steps apply to no volume today: the CSI driver runs tree volumes. On a tree volume (the sidecar, the Docker examples, `agentfs mount` and the CSI driver)
they are not built yet and refuse, and so does `record`. Its history is
plain git in `<state>/history.git`, but each file sits under hashed folders
([trees](../trees.md#what-a-commit-holds)), so sections 1 to 7 do not apply
to it: section 9 finds a file's versions and puts one back, section 8 does
the same for a database, and [nested-repositories.md](nested-repositories.md)
lays out a repository inside a tree.

Use it when a file or directory in a volume holds the wrong content, or
a whole change (one commit) must be undone. For content that must leave
history altogether (a recorded secret) use
[history-rewrite.md](history-rewrite.md) instead: a restore adds a new
commit, it never removes old ones.

Throughout:

```sh
STATE=/var/lib/agentfs-csi/volumes/<pv>/state     # the state area
BACKING=/var/lib/agentfs-csi/volumes/<pv>/backing # the backing tree
VOL=demo                # the volume (agentfs.volume)
BRANCH=refs/heads/agentfs/$VOL
```

## 1. Find the change

History is ordinary git, in the state area and on every remote it was
pushed to. Reading it needs no lock and is safe while the volume is
mounted.

```sh
# Every version of a file, newest first, with what changed it.
git --git-dir "$STATE/git" log --follow --format='%H %ad %s' --date=iso "$BRANCH" -- notes/plan.md
# One version's content, and a whole change.
git --git-dir "$STATE/git" show <commit>:notes/plan.md
git --git-dir "$STATE/git" show --stat <commit>
```

- **Trailers** ([recording](../recording.md)) say who made each
  change: `Agentfs-Uid` and `Agentfs-Pid` (the writing process),
  `Agentfs-Trigger` (`close`, `rename`, `unlink`, ...), `Agentfs-Pod` and
  `Agentfs-Node`, and `Agentfs-Seq`, the journal position.
- `agentfs --state "$STATE" status` shows the head and the backlog (records
  not yet committed; a restore waits for them).
- The remote's web view (GitHub, Gitea) shows the same branch,
  `agentfs/<volume>`, once pushed.
- In commands below, `<commit>` is any git revision: a full or short id,
  or `HEAD~3`. `HEAD` means the volume's branch head.

## 2. Pause the workload

A restore can run with the workload live, but a workload writing the same
files at the same moment can overwrite the restore again (nothing is
lost: its writes are recorded too). Pause it first when you can:

- **Keep the mount, pause the agent.** Stop the agent inside its pod
  (its own pause control, or `kubectl exec` a `kill -STOP <pid>` into its
  container) while its volume stays published, and run `agentfs restore`
  in the node plugin pod of the volume's node
  ([csi.md](../csi.md#9-operations)). Resume the agent afterwards
  (`kill -CONT`).
- **Stop everything.** Scale the workload to zero, so the volume is
  unstaged, then run `agentfs` in the node plugin pod: with no history
  service running it writes the backing tree directly (`--root`). Scale
  back up afterwards.

## 3. Restore or revert

Two commands, both recorded as **one commit** with
`Agentfs-Trigger: restore`, authored by you:

```sh
# A file, a symlink, a directory, or `.` for the whole tree, as it was in <commit>.
agentfs --state "$STATE" restore notes/plan.md <commit>
# Undo one commit's changes (against its first parent).
agentfs --state "$STATE" revert <commit>
```

| Flag | Meaning |
|---|---|
| `--dry-run` | Print the plan, write nothing (and download no LFS object: those missing from the cache are counted) |
| `--force` | `revert`: also revert paths changed again since `<commit>` (those later changes stay in history). Both: write files a workload holds open for writing through the mount |
| `--root DIR` | The backing tree; needed only when no mount is running |
| `--wait-lock D` | With no mount running: wait for the state-area lock |

**Restore** follows `git restore --source=<commit> -- <path>`: every file
`<commit>` has under the path is written back, and every file history has
there now that `<commit>` did not is removed. Files that were never
recorded (untracked) are never touched. **Revert** applies the inverse of
the commit's diff: files it added are removed, files it changed or
removed come back. Merge commits are refused. The commit must be on the
volume's branch; for anything else (another branch, a diverged ref) use
plain git (section 5).

### Which mode runs

- **Nothing runs**: the command takes the state-area lock itself, commits
  anything journaled, writes `--root` directly and records what it wrote.
- **`agentfs serve-history` runs** (fronts mount the volume):
  the command asks the service over its control socket
  (`$STATE/meta/control/agentfs.sock`, root or the service's user only). Every live
  front must be listening for the service's calls (otherwise exit status
  75: a front from an older release, or one reconnecting; retry, or
  restart it; also 75 when a front cannot record what is dirty in it).
  The service has each front record what is dirty in it (a `--dry-run`
  too), waits until history has caught up, refuses a path any front holds
  open for writing (unless `--force`), writes the backing tree itself,
  asking the fronts again just before each path, records it, and has
  every front drop its kernel's caches of the paths written: every pod
  sees the restored files at once. `--root` is not needed. Stopping the
  service during a restore stops it before its next path, with what it
  wrote recorded: run it again.
- **`agentfs run` (or `record`, `flush`, `push`) holds the state area**:
  exit status 75. `run` serves no restores: stop it first.

### Output and exit status

```
  write notes/plan.md
  remove notes/junk.md
restored 1 path(s), removed 1: commit 4f0c2e1d...
```

`already matches: nothing to do` when the tree and history both already
are as asked. When the tree already holds what you asked for but history
does not (an earlier restore stopped before recording, or you put the
file back by hand without `agentfs record`), the path is still listed:
with no mount running it is recorded, with nothing rewritten; through a
mount it is refused as not recorded yet (pause the workload so the mount
records it, then retry).
Exit status: `0` done, `1` refused or failed (a reason and a hint on
stderr), `75` the state area is busy or the mount is running another
restore.

### Refusals

Every check runs before anything is written, so a refusal changes
nothing.

| Refusal | Why | What to do |
|---|---|---|
| `... is not a commit in the history repository` | Unknown revision | Find it with `git log` (section 1) |
| `commit ... is not on the volume's branch` | Another branch, a diverged ref, a foreign commit | Plain git (section 5) |
| `nothing at <path> in commit ... or in the branch head` | Wrong path | `git show --stat <commit>` |
| `commit ... changes nothing` / `is a merge` | Revert of an empty or merge commit | Restore the paths instead |
| `<path> would not be recorded: ...` | The rules (`info/exclude`, `-agentfs`, an ignore for an untracked path) or the checks (blob size limit, git fsck rules) keep it out of history; a restore never writes what history would not show | Change the rules, or restore it with plain git |
| `<path> differs from history: it holds changes that are not recorded yet` | The tree has content history does not, so writing would lose it. Never overridden, even by `--force` | Let it be recorded (pause the workload; with no mount, `agentfs --root ... record <path>`), then retry |
| `<path> is in the way: a file / a symlink / a directory with files that is not in history` | An untracked file where a restored one goes, or a symlink as a parent directory (never followed) | Move it away or record it, then retry |
| `changed again since the reverted commit: ...` | `revert` of a path a later commit changed too | `--force` reverts it anyway; the later version stays in history |
| `open for writing through the mount: ...` | The workload holds the file open | Pause it, or `--force` |
| `history is behind the tree` | Records are not being committed (see `CommitFailed` alarms) | Fix that first (`agentfs status`) |

Each path is re-checked just before it is written. If the workload
changed it, or opened it for writing through the mount (any pod's front,
under the history service), since the checks, it is left alone and the command stops with `... since the
check, so it was left alone`: run it again to check anew. A workload
that opens and writes a file in the moment between that re-check and
the write, without closing it, loses those unrecorded writes: pause the
workload for anything it may be writing.

A failure part way records what was written, reports the error and exits
1, with `no commit` if nothing was recorded. A file is rewritten only
after the space its new content needs is allocated, so a full disk
(`ENOSPC`) or a file size limit leaves it as it was; an I/O error while
writing can leave it part written, and with no mount running the command
then records it as it is, so the tree and history agree. Either way,
once the cause is fixed, running the same command again finishes the
job: what the tree already holds is recorded, the rest written.

## 4. Undo a restore

A restore is a commit like any other. Revert it:

```sh
agentfs --state "$STATE" revert <restore commit>
```

## 5. Plain-git alternatives

For anything the commands refuse, plain git always works. With the
workload stopped (section 2), write the files into the backing tree, then
record them so history follows:

```sh
# One file from any commit, even one off the branch.
git --git-dir "$STATE/git" show <commit>:notes/plan.md > "$BACKING/notes/plan.md"
agentfs --state "$STATE" --root "$BACKING" record notes/plan.md
```

For many files, export them from the commit (this only reads the state
area):

```sh
git --git-dir "$STATE/git" archive <commit> notes | tar -x -C "$BACKING"
agentfs --state "$STATE" --root "$BACKING" record notes/plan.md notes/todo.md
```

`record` takes the state-area lock, so with the volume mounted, write
through the mount instead (`cp` into the mount point): the mount records
it.

## 6. What history does and does not restore

History holds file content, the executable bit and symlinks
([recording](../recording.md)). A restore writes those.

- A file rewritten in place keeps its inode, owner, other mode bits and
  extended attributes; only its exec bits follow history.
- A file created anew (it was missing, hard-linked, or another type)
  gets mode `0644` or `0755` and the owner of its directory (when the
  restoring process may chown: root).
- Ownership, other permission bits, timestamps and extended attributes
  were never recorded, so they are not restored.
- Empty directories are not recorded: directories a restore empties are
  removed (up to the restored path's parent), and directories it needs
  are created.

## 7. Restoring a database

A database in the `fsync` class
([recording](../recording.md),
[operator guide](../operator-guide.md#14-databases-the-fsync-class)) is
recorded as a group: `app.db` with its `-wal` or `-journal`, captured at
one point in time. Every commit holds a consistent group, which SQLite
opens as it would after a crash. `-shm` is never recorded. `restore` and
`revert` of any member bring back the whole group from one commit: the
members the commit has are written, the ones it lacks are removed, and
the result is one restore commit.

1. **Find the version.** List the commits that changed the database, then
   check one before restoring it (optional):

   ```sh
   DB=data/app.db
   git --git-dir "$STATE/git" log --format='%H %ad %s' --date=iso "$BRANCH" -- "$DB" "$DB-wal" "$DB-journal"
   mkdir -p /tmp/v && rm -f /tmp/v/*
   for s in "" -wal -journal; do
     git --git-dir "$STATE/git" show "<commit>:$DB$s" > "/tmp/v/app.db$s" 2>/dev/null || rm -f "/tmp/v/app.db$s"
   done
   sqlite3 /tmp/v/app.db 'PRAGMA integrity_check'
   ```

2. **Stop the database's writer.** SQLite does not expect its files to
   change under an open connection, and the restore refuses a member open
   for writing. The mount may keep running: through it, the group is
   captured once, whole, when the restore ends. Without a mount, stop
   everything (section 2, "Stop everything").

3. **Restore the database** (any member names the group):

   ```sh
   agentfs --state "$STATE" restore "$DB" <commit>                    # through the running mount
   agentfs --state "$STATE" --root "$BACKING" restore "$DB" <commit>  # directly, no mount
   ```

   A file in the tree that history does not have at a member's name (an
   untracked `app.db-journal` left by a crash, say) refuses the restore:
   look at it, move it aside, and run the restore again.

4. **Remove the stale `-shm`**, which belongs to the old state, then start
   the workload again:

   ```sh
   rm -f "$BACKING/$DB-shm"     # or "$MOUNT/$DB-shm" through the mount
   ```

The next open replays the restored `-wal` (or rolls back the `-journal`)
as after a crash.

## 8. Restoring a database on a tree volume

On a tree volume a database recorded as a group
([members and points](../trees.md#members-and-points)) is in history at
each of its points: every member of the group (the database and its
`-wal`, `-journal` and `-mj*` files) at one instant, in one commit. Section
7's `restore` is not built on tree volumes: read a point out with git and
put it back through the mount.

1. **Find the point.** Every point writes each member of its group, so the
   database's own entry changes at each one (`Point by <writer>`; a point
   after a kill is `Point by agentfs`):

   ```sh
   H="$STATE/history.git"
   DB=state.db                 # the database's path in the tree
   p=$(printf %s "$DB" | git hash-object --stdin | sed 's#^\(..\)\(..\).*#\1/\2#')
   git --git-dir "$H" log --format='%H %ad %s' --date=iso root -- "lines/$p/$DB"
   ```

2. **Read every member of the group at that point**, in one command, into
   an empty directory, then check it on a copy:

   ```sh
   C=<commit>; OUT=$(mktemp -d)
   git --git-dir "$H" ls-tree -r --name-only "$C" pieces/ |
     sed -nE 's#^pieces/[0-9a-f]{2}/[0-9a-f]{2}/(.*)/00/00/00/00$#\1#p' |
     while read -r m; do
       case "$m" in "$DB" | "$DB-wal" | "$DB-journal" | "$DB-mj"*) ;; *) continue ;; esac
       q=$(printf %s "$m" | git hash-object --stdin | sed 's#^\(..\)\(..\).*#\1/\2#')
       git --git-dir "$H" archive "$C" "pieces/$q/$m" | tar -xO > "$OUT/${m##*/}"
     done
   ls -l "$OUT"; sqlite3 "$OUT/${DB##*/}" 'PRAGMA integrity_check'
   ```

   Each member's pieces come out in index order, the last holding what
   remains, so each file is the member's bytes exactly. A member with no
   bytes has no pieces and is not written; SQLite reads a missing `-wal` or
   `-journal` as an empty one. The first open replays a `-wal` or rolls
   back a hot `-journal`, as after a crash: open a copy, never the only
   one. The Hermes checks run this reader on every run
   (`tree_git_restore_group` in `ci/tree-git-test-lib.sh`).

3. **Put it back.** Stop the program that uses the database. Through the
   mount, remove the database's files, then copy the point's in, its
   journals before the database, so no point between the copies holds the
   database without its journal:

   ```sh
   D="$MOUNT/$(dirname "$DB")"; B=${DB##*/}
   rm -f "$D/$B" "$D/$B-wal" "$D/$B-journal" "$D/$B-shm"
   for f in "$OUT/$B"-*; do [ -e "$f" ] && cp "$f" "$D/"; done
   cp "$OUT/$B" "$D/"
   ```

   Each copy's close makes the group's point, so the last records the
   restored database whole. Start the program again. This step is not run
   by a test.

**Adopting a database.** A database the volume holds but never recorded
(a rule such as `*.db -agentfs` once left it untracked) stays unrecorded
after its rules change: each open says `tree Unadopted`. Stop the program,
move every file of the group out of the mount and back in, and start it
again ([recording failures](recording-failures.md#11-a-database-groups-point-or-adoption)).

**Two attached databases are two groups.** Each database is its own group,
pointed on its own. A transaction across databases attached to one
connection (`ATTACH`) is two points, and a kill in the middle of its commit
may leave a point that restores torn: SQLite commits it by deleting a
super-journal (`<db>-mj…`) that each database's `-journal` names by full
path, and a point holds one database's files, never the other's. Restored
at another path, the named super-journal is never found
([guarantees](../guarantees.md#tree-views)). Restore each database from
its own point, and check each with `integrity_check`.

## 9. Restoring a file on a tree volume

A tree volume's commit keeps each file's bytes at
`files/<aa>/<bb>/<path>`, where `aa` and `bb` are the first four hex
digits of `git hash-object --stdin` of the path
([trees](../trees.md#what-a-commit-holds)). Reading history needs no lock
and is safe while the volume is mounted.

1. **Find the versions** of one file on the root's branch, newest first:

   ```sh
   H="$STATE/history.git"
   F=notes/plan.md                      # the file's path in the tree
   p=$(printf %s "$F" | git hash-object --stdin | sed 's#^\(..\)\(..\).*#\1/\2#')
   E="files/$p/$F"                      # files/<aa>/<bb>/<path>
   git --git-dir "$H" log --format='%H %ad %s' --date=iso root -- "$E"
   ```

   A fork's line is `fork/<n>`. The entry follows the path, not the file:
   a rename starts a new entry, and the file's earlier names are in its
   `names/` record.

2. **Read one version** out:

   ```sh
   git --git-dir "$H" show "<commit>:$E" > /tmp/plan.md
   ```

3. **Put it back through the mount**, with the program that uses the file
   stopped if it would race the copy: `cp /tmp/plan.md "$MOUNT/$F"`. The
   copy's close records it as a new save, by the writer that made the copy;
   nothing in history is removed. With no mount up, start one around the
   copy: `agentfs --state "$STATE" mount "$MOUNT" -- cp /tmp/plan.md
   "$MOUNT/$F"`.

A whole change is undone the same way, file by file: `git --git-dir "$H"
show --stat <commit>` names its entries.
