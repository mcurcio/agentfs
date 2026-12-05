# Runbook: recovery and undo

Bring files back to an earlier state after an agent (or anyone) changed
them by mistake, on a tree volume (the sidecar, the Docker examples,
`agentfs mount` and the CSI driver). Safety promise:
[guarantees](../guarantees.md).

Use it when a file or directory holds the wrong content, or a whole change
(one commit) must be undone. For content that must leave history
altogether (a recorded secret) use [history-rewrite.md](history-rewrite.md)
instead: a restore or a revert adds commits, it never removes old ones.

The steps: stop the volume, run `agentfs restore` or `agentfs revert`,
start it again. A recording state area (an older release's) is refused:
move it first with [upgrading-the-sidecar.md](upgrading-the-sidecar.md).

Throughout:

```sh
STATE=/path/to/state      # the volume's state area (`--state`)
H="$STATE/history.git"    # its history
```

## 1. Find the change

History is git, in `$H` and on every remote it was pushed to; reading it
needs no lock and is safe while the volume is mounted. The root's line is
the branch `root`; each commit's subject names its step and writer
(`Direct by agent#2@cli/root`), and its trailers say the rest
([trees](../trees.md#volume-identity-and-trailers)).

```sh
git --git-dir "$H" log --format='%H %ad %s' --date=iso root
git --git-dir "$H" show --stat <commit>
```

Each file sits under hashed folders ([trees](../trees.md#what-a-commit-holds)):
section 9 finds one file's versions. In the commands below `<commit>` is
any git revision on the root's line: a full or short id, or `root~3`.

## 2. Stop the volume

`restore` and `revert` run only on a stopped volume: while anything holds
it (`agentfs mount`, `agentfs host` under the CSI driver, another command)
they exit 75 and record nothing. Stop what mounts it:

- **The sidecar** ([deployment](../deployment.md)): scale the Deployment
  to zero and wait for its pod to go, then run the command in a one-off
  Job on the same claim, shaped like the migration Job of
  [deployment](../deployment.md#10-hermes): the agentfs image, the claim
  (`agentfs-data` in `deploy/sidecar`) mounted at `/data`, and
  `args: ["--state", "/data/state", "restore", "<path>", "<commit>"]`.
  Scale back up once it exits 0.
- **Docker** ([docker](../docker.md)): stop the agentfs container and wait
  for it to exit, then run the command in a one-off container on the same
  state volume:

  ```sh
  docker run --rm -v agentfs-<volume>:/data ghcr.io/mcurcio/agentfs \
    --state /data/state restore <path> <commit>
  ```

- **The CSI driver**: scale to zero every pod of every claim of the
  volume, its fork claims included: the source's host serves its fork
  claims' views too, and stops only once the volume is idle
  ([csi.md](../csi.md#9-operations)). Then run the command in the node
  plugin pod of the volume's node:

  ```sh
  kubectl -n agentfs-csi exec "$NODE_POD" -c agentfs-csi -- \
    agentfs --state /var/lib/agentfs-csi/volumes/<pv>/state restore <path> <commit>
  ```

  An exit 75 means a host still holds it: a pod of some claim of the
  volume is still running.

Right after a `restore` or `revert` is killed, a rerun can also exit 75 for a moment: the killed command's git
children still hold the volume until they exit, which they do once they see their parent gone. Run it again once
they have exited; it finishes the interrupted change and records nothing twice.

## 3. Restore or revert

```sh
# A file, a symlink, a directory, or `.` for the whole tree, as <commit> holds it.
agentfs --state "$STATE" restore notes/plan.md <commit>
# Undo one commit's changes (against its first parent).
agentfs --state "$STATE" revert <commit>
```

| Flag | Meaning |
|---|---|
| `--dry-run` | Print the plan, record nothing. A revert's cannot say whether it would land |
| `--writer LABEL` | The client label the change is written by (default `operator`): its commit's writer is `<label>#<n>@integrator/...` |

The writer is a client of the launcher `integrator`, agentfs's own: no
launcher may take that name (`agentfs host --launcher integrator` exits 2).

**Restore** writes the scope as `<commit>` holds it at the root's head, as
one commit: every entry `<commit>` has under the path is written with its
recorded bytes and metadata, and every entry the head has there that
`<commit>` did not is removed. Nothing is judged: it is a plain write, as
if an agent had made it.

**Revert** is a fork made at `<commit>` (its key is `revert/<commit>`),
holding one commit that puts back `<commit>`'s first parent's version of
every entry `<commit>` changed, landed by the ordinary fork rules
([forks](../forks.md)). Lines the agent wrote after `<commit>` elsewhere in
a file stay. When a later commit wrote a line the revert writes, the revert
is lost whole: nothing of it lands, it is kept under
`refs/collisions/root/<kept>` (the command prints it), and the paths are
named. A lost revert is
undone anyway by restoring those paths from `<commit>^`.

### Output and exit status

```
  write notes/plan.md
  remove notes/junk.md
restored 1 path(s), removed 1: commit 4f0c2e1d...
```

| Output | Exit |
|---|---|
| `restored N path(s), removed M: commit <oid>` | 0 |
| `reverted <C>: commit <oid>` | 0 |
| `already matches: nothing to do` (nothing recorded) | 0 |
| `already reverted at <oid>`: a second revert of one commit answers the first one's outcome and records nothing | 0 |
| `revert lost: <path> changed again since <C>; restore it from <C>^ to undo it anyway` | 1 |
| `recorded; it is decided at the next start`: the root's queue failed after the revert was recorded; the next start's takes land it or keep it | 1 |
| `restore refused: ...`, `revert refused: ...`, `... failed: ...` | 1 |
| A busy volume: something holds it | 75 |
| A usage error (an unknown flag, such as the old `--force`) | 2 |

### Refusals

Every check runs before anything is recorded, so a refusal changes nothing.

| Refusal | What to do |
|---|---|
| `unknown commit "<rev>"` | Find it with `git log` (section 1) |
| `commit <C> is not on the root's line` | A fork's own commit: restore its paths from a commit of the root, or read it out by hand (section 9) |
| `the Root commit has no parent to revert to` | Restore the paths instead |
| `the commit changes nothing to revert` | An event commit, or a landing that took nothing |
| `nothing at <path> in the commit or at the head` | `git show --stat <commit>` |
| `<path> is kept untracked by the operator's rules` | History holds no version of it |
| `<path> is a file history keeps in pieces: a patch never writes one, and one outside any database group is never restored` | A file history keeps in pieces outside any database group: read it out by hand (section 8's reader) |
| `the commit changes a nested repository's objects or locks at <path>: restore its directory instead` | Restore the repository's directory ([nested repositories](nested-repositories.md)) |
| `revert refused: the take of <entry> into root keeps failing: ...` | The root's queue is failing ([recording failures](recording-failures.md)); a restore goes on and logs `tree TakeFailing` |

## 4. Start the volume

Start the mount or the workload again. A view shows the restored or
reverted files at once.

## 5. When a command is killed

A kill at any point loses nothing and records nothing twice. Run the same
command again: a revert finds its fork by its key and finishes it, writing
its commit at most once; a restore plans against the head as it then is.
The next `mount` or `host` finishes what a kill left before it binds any
view (a failure there is the line `tree IntegrationFailed: <error>`, and
the boot goes on).

## 6. Undo a restore or a revert

Each is a commit like any other. Revert it, or restore the paths from the
commit before it:

```sh
agentfs --state "$STATE" revert <restore commit>
agentfs --state "$STATE" restore notes/plan.md <restore commit>^
```

## 7. Plain-git alternatives

For anything the commands refuse, read the version out of history with git
and copy it in through a view: section 9 for a file, section 8 for a
database.

## 8. Restoring a database on a tree volume

On a tree volume a database recorded as a group
([members and points](../trees.md#members-and-points)) is in history at
each of its points: every member of the group (the database and its
`-wal`, `-journal` and `-mj*` files) at one instant, in one commit.

`restore` and `revert` write a group whole
([the Apply step](../trees.md#the-apply-step)). A restore whose path is a
member, or a directory holding one, writes every member of its group as
`<commit>` holds them and removes each member `<commit>` lacks; a revert of
a point puts back the group as the point's first parent held it, and lands
or loses whole. The plan prints the group's database path once (`write
state.db`). Stop the program that uses the database first (section 2), as
for any restore:

```sh
agentfs --state "$STATE" restore state.db <commit>   # the group whole, as <commit> holds it
```

A step that finds a member still open for writing is refused (`tree volume
is busy`): stop what holds it. The by-hand way below reads a point out of
history with git alone, for a copy elsewhere or when the commands are not
at hand.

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

3. **Put it back by hand** (or run `restore`, above). Stop the program
   that uses the database. Through the mount, remove the database's files, then copy the point's in, its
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

`agentfs restore` puts a file back (section 3). By hand: a tree volume's
commit keeps each file's bytes at `files/<aa>/<bb>/<path>`, where `aa` and
`bb` are the first four hex digits of `git hash-object --stdin` of the path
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
