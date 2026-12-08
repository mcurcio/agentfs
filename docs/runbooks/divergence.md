# Runbook: a diverged remote

Someone else moved the volume's branch on a remote, so agentfs can no
longer push to it without overwriting their commits, which it never
does. How pushes and shared branches work is in [remotes](../remotes.md).

Tree volumes (the sidecar, the Docker examples, `agentfs mount` and the
CSI driver) have their own section: [Tree volumes](#tree-volumes), at the
end. Every other section is for the recording engine, on recording state
areas, which no launcher runs any more ([moving.md](moving.md) moves the
CSI volumes an older driver made); its "Under CSI" steps apply to no
volume today.

## Symptoms

- The `Diverged` alarm (log event `agentfs.diverged`), once, naming the
  saved ref; then `PushFailed` with kind `non_fast_forward` at every
  attempt, with the usual backoff.
- The gauge `agentfs.push.diverged{remote}` is 1, and
  `agentfs.push.oldest_unpushed_age` keeps growing.
- `agentfs status`:
  `remote: origin ...: last pushed ..., diverged: head saved as refs/agentfs/<volume>/diverged/20261012T110302Z`.

When it happened, agentfs pushed its own head to
`refs/agentfs/<volume>/diverged/<UTC timestamp>` on that remote, and it
moves that ref forward with every commit it records afterwards, so both
lines of history stay on the remote, the volume's newest work included.
If someone else moves the saved ref too, agentfs leaves it and the
`PushFailed` message says so. Recording, committing and the other remotes
carry on; only this remote's branch is stuck, and the patch queue's refs
on it wait too (the queue push writes nothing while the branch is not
this volume's).

Throughout:

```sh
STATE=/var/lib/agentfs-csi/volumes/<pv>/state     # the state area
VOL=demo                                           # the volume
NAME=origin                                        # the diverged remote's name
URL=https://github.com/acme/agent-history.git      # its push URL
BRANCH=refs/heads/agentfs/$VOL
```

Git needs its own credentials for `$URL` here (agentfs's credential file
is not used by the `git` command): a credential helper, or a token in
the URL for this session only. `agentfs push` uses the volume's own.

For an SSH remote, point `git` at a key with write access and at the
remote's own known_hosts file, so this session trusts exactly the host
agentfs trusts:

```sh
URL=ssh://git@git.example.com/acme/agent-history.git
export GIT_SSH_COMMAND="ssh -i /path/to/operator-key -o IdentitiesOnly=yes \
  -o UserKnownHostsFile=/run/secrets/agentfs/origin-ssh/known_hosts \
  -o StrictHostKeyChecking=yes"
```

## 1. Inspect

Fetch both lines into a scratch repository; nothing here changes the
state area or the remote.

<!-- ci: divergence-inspect -->
```sh
SCRATCH=$(mktemp -d)
git init -q --bare "$SCRATCH"
git --git-dir "$SCRATCH" fetch -q "$URL" "+$BRANCH:refs/theirs/branch" "+refs/agentfs/$VOL/diverged/*:refs/diverged/*"
git --git-dir "$SCRATCH" fetch -q "$STATE/git" "+$BRANCH:refs/ours/branch"
REMOTE_TIP=$(git --git-dir "$SCRATCH" rev-parse refs/theirs/branch)
git --git-dir "$SCRATCH" for-each-ref refs/diverged
# What the other writer added, with authors and committers:
git --git-dir "$SCRATCH" log --format='%h %an <%ae> / %cn: %s' refs/ours/branch..refs/theirs/branch
# Their newest commit in full: agentfs commits carry Agentfs-* trailers.
git --git-dir "$SCRATCH" log -1 --format=%B refs/theirs/branch
```

## 2. Decide who wrote it

Every worktree writes one branch, its own, for good
(one branch per
worktree): a branch another worktree writes is never taken over.

| What the remote's new commits look like | What happened | Resolve with |
|---|---|---|
| No `Agentfs-*` trailers, a person or another tool as committer | A foreign or mistaken writer pushed to the volume's branch | Case A |
| `Agentfs-*` trailers, but another `Agentfs-Pod` or committer replica, and `Agentfs-Seq` unrelated to ours | Another worktree writes this branch: two recorders use the same volume name in this repository (names must be unique, see [remotes](../remotes.md)) | Rename this volume: it continues under a new name (a new claim: its PV name is the volume name). The other worktree keeps the branch. This volume's head stays saved under its `diverged/*` ref: take what you need from there with a restore ([recovery-and-undo.md](recovery-and-undo.md), section 5) |
| `Agentfs-*` trailers from this volume, with `Agentfs-Seq` beyond ours | This state area is older than the remote: it was restored from a backup, or replaced | Case B |

If the foreign commits hold work you want, keep them (case A saves them)
and bring their content into the volume afterwards with a restore from
that ref using plain git ([recovery-and-undo.md](recovery-and-undo.md),
section 5).

## 3. Case A: keep the volume's history, set the foreign tip aside

First save the foreign tip under `refs/agentfs/<volume>/overwritten/`, so
nothing is lost. Then put the branch back at the volume's head with
`agentfs push --force-with-lease`, leased on the tip you inspected: it
replaces only this volume's own branch, on one remote, and only if that
remote still holds the lease (it fetches it aside if the state area lacks
it), the lease shares a commit with the head, and none of the commits it
drops was made by an agentfs recorder (an `Agentfs-Seq` trailer) unless
the head holds it rewritten. This is the one case where the branch is
replaced, by an operator.

<!-- ci: divergence-case-a -->
```sh
TS=$(date -u +%Y%m%dT%H%M%SZ)
git --git-dir "$SCRATCH" push -q "$URL" "refs/theirs/branch:refs/agentfs/$VOL/overwritten/$TS"
agentfs --state "$STATE" push --remote "$NAME" --force-with-lease "$REMOTE_TIP"
```

It prints `<remote>: replaced <lease> with <head>` and exits 0. Exit 1
with `lease broken` means the branch moved again since you inspected it
(inspect again); `shares no commit` means the remote's branch is another
history, which this command never replaces (see the table: rename this
volume); `which carries agentfs trailers` names a commit with an
`Agentfs-Seq` trailer that this state area lacks, which is never
replaced. It is one of:

- case B or another worktree's branch (see the table): continue under a
  new name;
- this volume's own commits that a person amended, rebased,
  cherry-picked or squashed onto the branch (a squash-merge whose message
  keeps the trailers counts too): they carry the trailers but are new
  commits. Either continue under a new name, or have whoever wrote them
  take those commits off the branch from their own clone (leaving the
  volume's commits and their own foreign ones), then inspect again
  (step 1) and repeat case A with the new tip.

This works while the volume is mounted: it never goes through
the daemon and takes only that remote's push lock (exit 75 while a push
to it runs: retry).

## 4. Case B: the state area is stale

The remote holds this volume's newer history; this state area, restored
from a backup or replaced, must not write the branch again
(`agentfs push --force-with-lease` refuses it: `which carries agentfs
trailers`). Continue under
a new name, started from the branch, so nothing on either side is lost:

1. Stop the workload and the stale volume, and keep its state area as it
   is: its head is saved on the remote under `diverged/*` already.
2. Follow [moving.md](moving.md) from its step 2: a start class
   with `startFrom: <remote>:agentfs/<volume>@<the branch's tip>` (a
   branch, never a `diverged/*` ref: that is refused), a new claim on it,
   and readers pointed at the new branch.

What the stale state area held beyond the remote is on its `diverged/*`
ref: restore what you need from there in the new volume
([recovery-and-undo.md](recovery-and-undo.md),
section 5). Case B is not
exercised in CI; rehearse it on a copy first.

## 5. Verify

The next push of that remote is a fast-forward (or up to date), and the
divergence clears. Push now: `agentfs push` pushes directly with no history service running,
and asks the running service (or `run`) to push at once otherwise.

<!-- ci: divergence-verify -->
```sh
agentfs --state "$STATE" push
agentfs --state "$STATE" status
```

`status` must no longer say `diverged` for that remote, and the gauge
`agentfs.push.diverged` returns to 0.

## 6. Clean up

The diverged refs were only a safety copy of the local head, which the
branch now holds again. Delete them from the remote (keep the
`overwritten/` ref as long as you need the foreign commits):

<!-- ci: divergence-cleanup -->
```sh
for ref in $(git --git-dir "$SCRATCH" for-each-ref --format='%(refname:lstrip=2)' refs/diverged); do
  git --git-dir "$SCRATCH" push -q "$URL" --delete "refs/agentfs/$VOL/diverged/$ref"
done
rm -rf "$SCRATCH"
```

To keep it from happening again: restrict who can push the
`agentfs/*` branches on the remote where the host allows it ([remotes](../remotes.md)), and
keep volume names unique per repository. Runbooks never `git push` a
branch: a test (`runbooks_push_only_the_namespace`) holds every `git push`
in them to refs under `refs/agentfs/`, without a force.

## Tree volumes

A tree volume pushes its refs under its own prefix,
`refs/agentfs/<volume>/v0/`, and where `agentfsRootBranch` is set its root
as a plain branch too ([remotes](../remotes.md#tree-volumes)). It never
forces and never deletes, and keeps no push state: every attempt judges
from what the remote answers, so a repair is seen at the next attempt.

### Symptoms

| Line on the volume's stderr | What happened |
|---|---|
| `tree PushDiverged: <remote>: refs/agentfs/<volume>/v0/<ref> holds <found>; saved as refs/agentfs/<volume>/v0/diverged/<ref>/<found>` | Another writer moved one of the prefix's refs (`root`, a `rows/...` chain) or notes refs to `<found>`, a commit of no other volume. This volume's value is saved under `diverged/`, and later attempts move the save forward with it |
| `tree PushDiverged: <remote>: refs/heads/<name> holds <found>; left as it is` | The published branch holds other history: someone pushed to it, a pull request was merged into it on a forge, or the name was another history's already. The prefix's root is unaffected |
| `tree PushHeldBy: <remote>: refs/agentfs/<volume>/v0/root holds volume <uuid>'s history; nothing is pushed there` | The prefix holds another volume's commits: two volumes with one name on this remote, or this volume was re-created after its state was lost |
| `tree PushFenced: <home>: refs/agentfs/<volume>/v0/rows/volume holds <line>: another start holds the volume's line; every ref is saved as refs/agentfs/<volume>/v0/diverged/<ref>/<line>` | A remote-backed volume's cache pushes after another node started the volume ([A dead node's tail](#a-dead-nodes-tail)) |
| `tree CacheTailSaved: <volume>: the home <home> holds the cache's tail through <point> (<n> ref(s) saved under diverged/); ...` | A cache started for a new pod whose own `VolumeStaged` was not the home's line (a node back from its death, a host that stopped short) saved its tail, then laid its cache out again at what the home held after the save. `0 ref(s)` means the tail landed on the line itself |
| `tree StartFenced: <volume>: the home <home>'s volume row moved to <line> after this start read it; ...` | Two starts raced (a planned move's new pod before the old one's last push): this one lost, removed its cache, never served, and waits for the kubelet's retry (`tree StartWaits: Fenced`). Nothing needs doing |
| `tree StartWaits: Diverged: nothing was served or written` | A remote-backed volume's start found the home's root saved over by its line: a late push of a dead node moved it ([A home's root a late push moved](#a-homes-root-a-late-push-moved)) |

Recording, saves and the other remotes carry on. Each line is printed
once, when it starts, and `tree PushSettled` follows once the remote holds
the root again.

Throughout:

```sh
STATE=/data/state                                  # the state area
VOL=demo                                           # the volume
URL=https://github.com/acme/agent-history.git      # the remote's push URL
P=refs/agentfs/$VOL/v0
```

Git needs its own credentials for `$URL`, as above.

### Inspect

```sh
SCRATCH=$(mktemp -d)
git init -q --bare "$SCRATCH"
git --git-dir "$SCRATCH" fetch -q "$URL" "+$P/*:refs/theirs/*"
git --git-dir "$SCRATCH" fetch -q "$STATE/history.git" "+refs/heads/root:refs/ours/root"
git --git-dir "$SCRATCH" for-each-ref refs/theirs
FOUND=<found>                                      # from the line
# Whose it is: a tree volume's commits carry Agentfs-Volume and Agentfs-Volume-Id.
git --git-dir "$SCRATCH" log -1 --format=%B "$FOUND"
git --git-dir "$SCRATCH" log --format='%h %an <%ae> / %cn: %s' refs/ours/root.."$FOUND"
```

This volume's id is the second word `agentfs init` prints, and every one of
its commits carries it (`git --git-dir "$STATE/history.git" log -1
--format=%B root`).

### A diverged prefix ref

The commit at `<found>` is not this volume's: a person or a tool pushed to
the prefix. To give the ref back to the volume, set `<found>` aside, then
delete the ref while it still holds `<found>`; the volume's next attempt,
at its next save or start, creates it again from its own value:

```sh
git --git-dir "$SCRATCH" push -q "$URL" "$FOUND:refs/agentfs/$VOL/v0/overwritten/$FOUND"
git --git-dir "$SCRATCH" push -q --force-with-lease="refs/agentfs/$VOL/v0/root:$FOUND" \
  "$URL" ":refs/agentfs/$VOL/v0/root"
```

For a row chain, name that ref (`rows/...`) in both places instead of
`root`. A diverged notes ref, under `refs/notes/agentfs/`, is left as it
is: runbooks write only under `refs/agentfs/`, and its save holds the
volume's notes.

A broken lease means the ref moved again: inspect again. Once
`tree PushSettled` is printed, the save
`refs/agentfs/<volume>/v0/diverged/<ref>/<found>` is only a safety copy of
values the ref now holds; delete it the same way, leased on what it holds
(`git ls-remote "$URL" "$P/diverged/*"`). Keep `overwritten/` as long as
the foreign commits are wanted. Leave the ref diverged instead, and the
volume keeps its newer history under the save, moved forward at every
attempt.

### A diverged published branch

agentfs never saves or forces a plain branch, and no runbook writes one.
Either keep it as the other writer left it, and point readers at the
prefix's `root`; set another `agentfsRootBranch` (the next start publishes
there, and the old branch stays); or have the branch's owner, with the
host's own tools, put it back on the root's line, after which the next
attempt fast-forwards it.

### A dead node's tail

A remote-backed volume's home holds one line: the volume row
(`rows/volume`) names the start that holds it. A planned move never loses
it while its node stays Ready: Kubernetes attaches the volume to the new
node only once the old node's leaving has settled on the home. A node
declared dead (`node.kubernetes.io/out-of-service`, or the pod
force-deleted, whose volume Kubernetes then detaches by force once the node
is not Ready and six minutes have passed since the pod left), or a planned
move held past those six minutes whose node then turns unready,
loses the line to the node the pod moved to, whose lay-out records the `VolumeStaged`
`<line>` ([csi](../csi.md#15-remote-backed-volumes)). Whatever the dead node
recorded after its last settled push is its tail. When it pushes again (its
host never stopped, or its next start or its leaving), the home has moved
its volume row, so the whole attempt is fenced: every ref it carries is
created or fast-forwarded only as a save named after `<line>`, and the root,
the rows and the published branch stay the line's.

| The dead node's ref | Its save |
|---|---|
| `root`, a `rows/<row>` chain, a notes ref | `diverged/<ref>/<line>` |
| a collision ref `collisions/<tree>/<loser>` | `diverged/collisions/<tree>/<loser>/<line>`, created only |
| the published branch | not pushed |

The tail's last `rows/volume` value is a `VolumeReleased` (the leaving's)
or the dead pod's `VolumeStaged`; its root save holds every change the dead
pod made. Nothing needs doing for the volume to keep working: the line goes
on, and the node's cache is removed once the save holds the tail. To take
the dead pod's changes, read them and copy what is wanted through the live
pod's mount:

```sh
LINE=<line>                                        # from the PushFenced line
git --git-dir "$SCRATCH" fetch -q "$URL" "+$P/*:refs/theirs/*"
# The dead pod's changes, after the last commit the line shares:
git --git-dir "$SCRATCH" log --format='%h %ad %s' \
  "refs/theirs/root..refs/theirs/diverged/root/$LINE"
git --git-dir "$SCRATCH" diff \
  "$(git --git-dir "$SCRATCH" merge-base refs/theirs/root "refs/theirs/diverged/root/$LINE")" \
  "refs/theirs/diverged/root/$LINE"
```

Keep the saves as the record of what the dead pod did; delete them, leased
on what they hold, only when that record is not wanted. Several saves with
one `<line>` are one tail; a later death adds saves named after its own
line. A cache that never pushed its tail and whose node does not come back
is lost from history, as [csi](../csi.md#15-remote-backed-volumes) says.

A pod whose pushes are fenced raises `AgentfsHomeUnsettled` while it
runs. Its saves still settle its stop, so its leaving ends, and the next
start lays out at the line without its changes: recover them from the
saves as above.

The fence of a host that keeps running is covered by the service's tests
(`a_dead_nodes_pushes_land_only_as_saves` in
`crates/agentfs-service/tests/mirrors.rs`) and by CI on kind
(`ci/e2e-csi-node-death.sh`, a job of f8, whose node keeps its plugin and
host running and only loses its kubelet). The start's decisions after a
host or plugin restart (`CacheTailSaved`, `CacheTailPushed`,
`StartFenced`, `CacheNeverStaged`) and the plugin's settling of orphan
caches are covered by the service's and the supervisor's tests only.

### A home's root a late push moved

A push the dead node negotiated before the new line's `VolumeStaged` landed
can still land after it, root included (the node was declared dead while it
still ran, against Kubernetes' rule). The line's next attempt then finds the
home's root off its history and saves its own root as
`diverged/root/<found>` (`tree PushDiverged`); the pod keeps recording and
serving. The next start of the volume, on any node, waits with nothing
written (`tree StartWaits: Diverged`, NodePublish `Unavailable`) until an
operator puts the root back on one line.

To keep the live line, set the late root aside under `overwritten/` and
delete the root while it still holds it, in one atomic push; then create
the root again at the line's save, expected absent:

```sh
FOUND=<found>                                      # from the PushDiverged line
# After Inspect's fetch: the line's own root, as it saved it.
OURS=$(git --git-dir "$SCRATCH" rev-parse "refs/theirs/diverged/root/$FOUND")
git --git-dir "$SCRATCH" push -q --atomic "$URL" \
  "$FOUND:refs/agentfs/$VOL/v0/overwritten/$FOUND" \
  --force-with-lease="refs/agentfs/$VOL/v0/root:$FOUND" ":refs/agentfs/$VOL/v0/root"
git --git-dir "$SCRATCH" push -q "$URL" \
  --force-with-lease="refs/agentfs/$VOL/v0/root:" "$OURS:refs/agentfs/$VOL/v0/root"
```

A start between the two pushes finds no root and waits. The line's next
attempt fast-forwards the root from there, and the next start lays out at
it. Once `tree PushSettled` is printed, delete the save
`diverged/root/<found>`, leased on what it holds, as above. The late root's
own changes are in `overwritten/<found>`: read them as
[A dead node's tail](#a-dead-nodes-tail) does, with
`refs/theirs/overwritten/$FOUND` after a fetch in place of the save.

### Held by another volume

The other volume's refs are its history, maybe its only copy off its disk:
never delete them. Compare `<uuid>` with this volume's id:

- **Another live volume with the same name** (two sidecars or Docker
  volumes given one `--volume`, sharing a repository): one of them needs a
  new name. A volume's name is fixed when it is created, so that is a new
  volume: `agentfs init --volume <new name>` in a new state area, and the
  files copied in through its mount, as
  [upgrading-the-sidecar.md](upgrading-the-sidecar.md#moving-a-recording-volume-to-the-tree-engine)
  does. Or point one volume's remote at another repository.
- **This volume re-created after its state was lost** (an `emptyDir`, a
  deleted Docker volume): the remote holds the lost volume's history under
  the name. Give the new volume another name, as above, or another
  repository, and keep the old refs as the lost volume's record.

Nothing in this case is exercised by CI; the service's tests cover the
lines and that the other volume's refs are never written
(`crates/agentfs-service/tests/mirrors.rs`).
