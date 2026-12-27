# Runbook: the patch queue

Producers outside a volume (iac, an operator, CI) change its tree through
history: they queue patches on the volume's remote, and agentfs lands
them, in order, the next time the volume starts, before any view serves
the tree; a live patch lands while it serves (section 10). A patch that
cannot land whole is held while the rest go on; a gap or a failure stops
the run. How it works: [patches](../patches.md),
[remotes](../remotes.md).

Throughout:

```sh
STATE=/var/lib/agentfs-csi/volumes/<pv>/state     # the state area (under CSI)
VOL=demo                                           # the volume
REMOTE=origin   # the volume's patch remote, or serve-git's URL (section 8)
```

## What a patch is

- **One commit in the volume's layout**: `files/<aa>/<bb>/<path>` for a
  file, as history keeps it, whose one parent is a commit of the root's
  line (`refs/agentfs/$VOL/v0/root` on the remote is its head).
- **Queued** at `refs/agentfs/$VOL/v0/inbox/<n>` on the patch remote,
  `<n>` ten zero-padded digits from `0000000001`.
- **Landed** as a keyed fork of the root made at its parent: the
  workload's edits since are kept unless they change the same lines.

## 1. Submit a patch

### With `agentfs patch submit`

Run it in a git repository whose remote reaches the volume's (its
credentials are used):

```sh
# Build a patch on the root's head from files.
agentfs patch submit --volume $VOL --remote $REMOTE \
  --put config/app.yaml=./app.yaml --delete old.conf -m "Raise the limit"
# queued 0000000003

# Or queue a commit you made in the layout: its tree, squashed onto its
# merge base with the head, is the patch.
agentfs patch submit --volume $VOL TIP

# A barrier: while it is held, every later patch waits.
agentfs patch submit --volume $VOL --barrier --put ...
```

`--on REV` builds on another commit of the root's line. A refusal names
its cause: `TIP` and `--put` together, a `--put` that is not
`PATH=FILE` or names no file, a `--delete` of a path the base lacks, a
path history keys (a database group's member).

### With plain git

```sh
git fetch $REMOTE refs/agentfs/$VOL/v0/root
# ... a commit on FETCH_HEAD writing files/<aa>/<bb>/<path> ...
# (<aa>/<bb>: the first four hex digits of `printf %s <path> | git hash-object --stdin`)
N=$(printf %010d 3)   # one past the highest inbox number listed
git push --force-with-lease=refs/agentfs/$VOL/v0/inbox/$N: \
  $REMOTE HEAD:refs/agentfs/$VOL/v0/inbox/$N
```

The empty lease creates the ref only if nobody has it. `<aa>` and `<bb>`
are computed as [trees](../trees.md#what-a-commit-holds) says
([recovery and undo](recovery-and-undo.md#9-restoring-a-file-on-a-tree-volume)
reads them the same way). A git tree holds no directory records: a file at
a new path's directories are made when the patch lands.

## 2. When patches land

At the volume's next start (`agentfs mount`, or the `agentfs host` the CSI
driver starts at NodePublish), before any view is bound, and by hand with
the volume stopped; a live patch also while the volume serves (section
10):

```sh
agentfs --state "$STATE" patch apply             # exit 0, 1 (held or stopped) or 75 (held by another process)
agentfs --state "$STATE" patch apply --no-fetch  # with what the inbox holds
```

A boot never fails over the queue: a held patch, a stop or a run that
cannot record is a line on stderr and the volume serves anyway. Under
CSI the host stops only once the volume is idle: scale every claim of the
volume to zero, its fork claims included ([CSI](../csi.md)); the next
pod's NodePublish starts a host, which runs the queue. With the host
stopped, `patch apply` and `patch status` run in the node plugin, as
[recovery](recovery-and-undo.md) shows for `restore`. On a remote-backed
volume let its next start run the queue: `patch apply` does not know the
home's largest file ([remotes](../remotes.md#a-remotes-largest-file)).

## 3. Check the queue

```sh
agentfs --state "$STATE" patch status
# patches:   0 queued, 1 held
# patch 0000000001 landed at 6f1c... (5d2f...)
# patch 0000000002 held (conflict): config/app.yaml (8e77...)
agentfs --state "$STATE" patch status --json     # {"row": ..., "counts": {"queued","held","blocked"}}
```

It reads `refs/agentfs/patches` as `history.git` holds it, with no lock
and no network, so it may trail a running volume's journal. `queued`
counts inbox patches with no final verdict; `blocked` is a recorded stop.
The gauges `agentfs.patch.queue_depth`, `agentfs.patch.held` and
`agentfs.patch.blocked` read the same counts from the last run, the
boot's or a live run's.

## 4. A patch held

`tree PatchHeld: patch=<n> tip=<t> reason=<r>[ paths=...]` at boot, or
`patch <n> held (<r>)` from `patch apply`. Nothing of the patch is in the
root, the later patches went on, and it is never judged again for that
tip. Fix it from the producer:

| Reason | Cause | Fix |
|---|---|---|
| `conflict` | The workload changed the same lines since the patch's parent; the paths are listed. The patch's change is kept in history under `refs/collisions/root/<loser>`, named by the losing commit (the `tree Collision` line, or `git for-each-ref refs/collisions/root/` in `history.git`). A fork a kill left before the patch's change was written, which then took the root's later lines, is held `conflict` with no paths | Rebuild it on the current head and `--replace N`, or `--skip N` |
| `parent_not_in_history` | Its parent is not on the root's line (another volume's head, a rewritten history) | Rebuild it on `refs/agentfs/$VOL/v0/root` and `--replace N` |
| `merge_commit` | More than one parent | Squash it and `--replace N` |
| `too_large` | More than 131,072 changed paths; or, with a path named, that file is larger than the volume's home takes (`agentfsMaxBlobSize`, [remotes](../remotes.md#a-remotes-largest-file)) | Split it: `--replace N` with part, then submit the rest. For a named file: `--replace N` without it |
| `unsupported` | No parent; a path outside `files/` and `dirs/`, keyed, or misplaced; a mode no file has; a path the operator's rules keep untracked; a database group's member; a file under a path the tree (or the patch) holds as a file, the path named | Fix the paths and `--replace N`, or `--skip N` |
| `not_judged` | `agentfs.patchAccept` is `approval` or `command`, not built on tree volumes | Set it to `cleanMerge` (or remove it); the next run judges the patch |

```sh
agentfs patch submit --volume $VOL --replace 2 --put config/app.yaml=./app.yaml
agentfs patch submit --volume $VOL --skip 2
```

Both are leased on the commit the remote lists for `N`. The next start, or
`patch apply`, lands the replacement. A patch **waiting** behind a held
barrier is judged again at every run, so fixing the barrier frees it.

## 5. A queue stopped

`tree PatchBlocked: patch=<n> reason=<r>` at boot, or `patches: stopped
at <n>: ...` from `patch apply`. The patches from `<n>` on stay queued,
unjudged.

| Reason | Cause | Fix |
|---|---|---|
| `gap` | No `inbox/<n>`, while a higher number is queued | Fill it: `agentfs patch submit --volume $VOL --skip <n>` (or `--replace <n>` with the patch meant for it) |
| `failed: <why>` | The run could not land what the volume held, or a patch's take failed (the reason follows) | Fix the cause the line names (a full disk, a broken store), then `patch apply`: a run that reaches its end clears the stop, and `agentfs.patch.blocked` reads 0; a kill part way is finished by the next run |
| No `PatchBlocked` line, only `tree PatchFetchFailed` | The served volume cannot fetch from its patch remote | [Section 6](#6-configuration): it clears by itself once the remote answers |
| `the queue did not run: <why>` | The operator settings could not be read, or the row could not be recorded | Fix `$STATE/config` or the state area, then restart the volume |

A take that failed after its fork's writer was attached leaves that writer
for the next run, which rebinds it and writes the patch once: a fork's one
writer claim outlives its client. Until then the stop's drain waits for it,
`tree DrainBlocked: ... patches#<n>@integrator/fork/<f>`. Fix the cause
and start the volume again, or `--replace N` / `--skip N`: the next run
ends the stale fork with its writer, as `agentfs fork end --fork-key
patch/<N>/<tip>` does on the stopped volume. A `mount` whose drain waits ends at
once (exit 130) at its second SIGTERM or SIGINT, as a kill does; the
first only stops it, or, when the command's exit began the drain, leaves
the drain going on. The next start recovers the volume.

## 6. Configuration

In the volume's operator settings, `$STATE/config`
([configuration](../configuration.md)):

| Key | Default | Meaning |
|---|---|---|
| `agentfs.patchRemote` | the only remote, if exactly one | The remote whose `inbox/*` is fetched; `none` turns the fetch off (patches already fetched still land) |
| `agentfs.patchFetchTimeout` | `30s` | How long a start waits for the remote to list its inbox (the patches are then fetched with no time limit, only the stall limits; a volume with no home remote starts after 30 s without them and fetches again while it serves); `0` or `off` skips the fetch |
| `agentfs.patchAccept` | `cleanMerge` | `cleanMerge` lands each patch the fork rules land. `approval` and `command` are not built: every patch is held `not_judged` |

Any other `agentfs.patch*` key is logged at boot as not built (`patches`)
and counted by `agentfs.not_built`. `[agentfsPusher]` sections are read
by `serve-git` alone (section 8), and quiet at boot. A
`merge=<driver>` line in `$STATE/history.git/info/attributes` is logged
too: a patch lands by the fork rules, and no merge driver runs.

A fetch that fails or times out logs `tree PatchFetchFailed:
remote=<r>: <why>`; the run goes on with what the inbox holds. While the
volume serves it fetches again, at most 10 minutes apart, and
`agentfs.patch.blocked` reads 1 until a fetch succeeds. Check the
remote's URL and credentials as for a push ([remotes](../remotes.md)); a
changed setting is read at the next start. What a later fetch brings lands
at the next start, or at once if it is a live patch.

## 7. Crashes

A run killed part way leaves the patch's fork, `patch/<n>/<tip>`, open.
The next run (a start or `patch apply`) finishes it first, from its key,
reading the patch by its tip even if the producer has since replaced it,
so the patch lands once. Its verdict is then recorded, and the
replacement, a new tip, is judged after. A run killed after the fork
landed and before its verdict was recorded leaves the fork ended: the
next run records it landed from history before anything else, so a
`--replace N` or `--skip N` pushed meanwhile is ignored, never landed
twice.

## 8. Serving the queue over git (`serve-git`)

`agentfs serve-git` serves a tree volume's queue to producers over git's
smart HTTP: fetches list the root, the queue's row and the inbox under the
volume's prefix, as any remote does, and pushes go into
`<state>/inbox.git` ([patches](../patches.md#serving-the-queue-over-git)).
Pushers are `[agentfsPusher "<name>"]` sections of the operator settings,
`$STATE/config` ([configuration](../configuration.md#agentfspusher-name)),
read at every request. It refuses to start (exit 1) while
`agentfs.patchRemote` names a remote, whose fetch would prune what
pushers write, and on a recording state area:

```sh
git config --file "$STATE/config" agentfs.patchRemote none
git config --file "$STATE/config" agentfsPusher.iac.tokenFile /run/secrets/agentfs/iac-token
git config --file "$STATE/config" --add agentfsPusher.iac.right offer
agentfs --state "$STATE" serve-git --listen 0.0.0.0:8418
```

A producer then uses `http://iac:<token>@<host>:8418/` as its remote: `patch
submit --remote <url>`, with `--replace N` and `--skip N`, as against any
remote, or plain git pushing to `refs/agentfs/$VOL/v0/inbox/<n>`. It is plain HTTP: put TLS in
front, and keep the token files outside the mount. A push is judged whole
before git keeps any of it; a refused push keeps nothing, and git prints
the reason as `remote: agentfs: push refused: <why>`:

| Refusal | Cause | Fix |
|---|---|---|
| HTTP 401 | No pusher's name and token, or bearer token, matched (a token file that cannot be read or is empty authenticates no one) | Check the URL's user and token against `tokenFile` |
| `<pusher> may not offer patch <n> (the `offer` right is needed)` | Pushing `inbox/<n>` without `offer`; likewise `offer barrier patch <n>` for a tip carrying `Agentfs-Barrier: yes`, and `replace barrier patch <n>` for any push over a barrier patch, without `barrier` | Add the `right` to the pusher, or push as another pusher |
| `patch <n> has landed: its number is not used again` | A push over a landed patch's number | Push to the next number |
| `patch <n>: <reason>: <message>` | The tip does not read as a patch (`merge_commit`, `unsupported`, `too_large`) | Squash, fix or split it and push again |
| `<ref> is not a ref pushers write: only refs/agentfs/<volume>/v0/inbox/<n>, ...` | Any other ref | Push only inbox refs |
| `deleting <ref> is not allowed` | A push that deletes a ref | `--skip N`: push an empty commit over it |
| HTTP 500 `the volume's refs could not be read` (a fetch, `git ls-remote`, `patch submit`) | `serve-git` could not read `history.git` or `inbox.git` for the request; its stderr says why (`serve-git: reading the volume's refs: ...`), or could not make the request's scratch repository under `$STATE/serve-git/` (`a scratch repository: ...`, a full disk) | Fix the state area the line names; nothing is kept between requests, so the next fetch reads afresh |

An admitted push lands nothing: the patch waits in the inbox for the next
run, `patch apply` or the next start. A fetch lists
`refs/agentfs/$VOL/v0/root`, `refs/agentfs/$VOL/v0/rows/patches` and every
`refs/agentfs/$VOL/v0/inbox/<n>`, to any pusher: `git ls-remote <url>` shows
what is queued
([patches](../patches.md#serving-the-queue-over-git)).

The recording engine's state areas, which no launcher runs, keep their
own queue, which `agentfs serve-history` judges and lands at its start.
The `patch` commands and `serve-git` work on tree volumes only.

## 9. Forks of forks

This section is the recording engine's forks, which no launcher makes: a
fork claim of a fork claim is refused under CSI ([forks](../forks.md)). A linked fork's patch remote is its fork remote, so a fork can be forked
([forks](../forks.md), [patches](../patches.md)). When the child finishes, it queues
its change as its parent's next inbox number on the fork remote, using
that remote's credentials; the parent's queue lands it at its history
service's next start with nothing attached, and the parent's own change, when it finishes,
carries it up a level. Finishing the parent does not run its queue:
see `ForkInboxNotCarried` below for the order that carries everything. `agentfs fork status` shows the child
`published`, and its `meta/fork.json` mark names the inbox number. The
parent's status, `refs/agentfs/<parent>/status`, lists the change like any patch.

`fork create` refuses to fork an unlinked fork, a fork whose history is
hidden (`agentfs.fork.pushTarget = hidden`) and a fork of a local-only
source: none has a queue its forks could roll up into.

**`ForkParentFinished`**: the child finished after its parent had (the
parent's `refs/agentfs/<parent>/finish` was on the fork remote), so its
change could not go into the parent's queue. It was published as a
top-level fork's instead, at `refs/agentfs/<fork>/change` and
`refs/agentfs/<fork>/finish` on the fork remote. Nothing is lost, but
nothing lands it either: it is a published change like any top-level
fork's, which `agentfs fork list` shows and `agentfs fork deliver` hands
to a receiver ([forks](../forks.md)). Its base is a commit of the
parent's history, not of the source's branch: deliver it where that
history is reviewed, or leave it. The child also lists its parent again
after queueing its change, so a parent that finished in that moment
raises this the same way. The alarm is raised before the child's
published mark is written, and a crash in between leaves the child
finished, so its next publish (`agentfs fork finish`, or the CSI release
scan) raises it again: it may be raised twice, never not at all. After it
has scrolled away `agentfs fork status` of the child still reads
`published at N ms as a top-level fork: its parent P had finished, ...`;
its `--json` carries `parent_finished`.

**`ForkInboxNotCarried`**: a fork was published while its inbox on the
fork remote held entries its history never landed, listed by number. A
finish never runs the queue: only a start with nothing attached does.
So a child that finished after its parent's last start is in the
parent's inbox but not in the parent's change. The entries stay at
`refs/agentfs/<fork>/inbox/<n>` on the fork remote, and nothing lands
them. Each is a commit on a commit of the parent's history: fetch it
(`git fetch <fork remote> refs/agentfs/<fork>/inbox/<n>`) and apply it
where the parent's change went, for example as a patch to the source
once the parent's change has landed there, or leave it.

To avoid both alarms, retire a tree of forks from the leaves up, and let
each parent start once after its children finished:

1. Finish the children (delete their claims). Each queues its change in
   its parent's inbox.
2. Stop the parent's history service and start it again with nothing
   attached. Its queue lands the children's changes.
3. Finish the parent (delete its claim). Its change carries its
   children's.


## 10. Live patches

A live patch (`patch submit --live`, the trailer `Agentfs-Land: live`)
lands while the volume serves, only as a fast-forward of the root from its
parent ([patches](../patches.md#live-patches)). A served volume runs its
queue live each time its inbox changes: it watches `$STATE/inbox.git` when
`serve-git` feeds it, else its patch remote's ref watch
([remotes](../remotes.md#ref-watch)). The pusher needs the `live` right:
`right = live` for a `serve-git` pusher; on the CSI chart's git server,
the claim's `agentfs.mcurcio.github.io/live-patches: "true"`.

### A live patch held moved

`patch <n> held (moved): the root's head was <h>`, or `tree LivePatch:
patch=<n> tip=<t> held moved head=<h>`. The root's head was not the
patch's parent when it was taken: a save of the workload, an earlier
patch or a fork's landing moved it. Nothing of the patch was written, and
it is never judged again for that tip. Check the change against the
current head, then replace it:

```sh
agentfs patch submit --volume $VOL --live --replace <n> --put config/app.yaml=./app.yaml
```

`--live` builds on the root's head the remote holds, so wait until a
remote-backed volume's host has staged its last save there. A root that
moves faster than this cycle never lands a live patch: send it as an
at-start patch instead (no `--live`), which lands at the next start by the
fork rules, or quiet the workload's writes to the paths it tracks.
`agentfs.patch.live_verdicts{verdict="moved"}` counts these holds.

### A live patch waiting

`tree PatchWaiting: patch=<n> behind=<m> reason=at_start`, and
`agentfs.patch.live_waiting` reads 1 (alert `AgentfsLivePatchWaiting`).
Patch `<m>` is not live and lands only at a start, and patches are judged
in number order, so live patch `<n>` and every patch after it wait. Either
restart the volume, whose start judges the whole queue in order (a live
patch then by the same fast-forward rule), or `--skip <m>` if patch `<m>`
should not land. The next live run, at the next change of the inbox, goes
past it.

### A push refused

| Line | Cause | Fix |
|---|---|---|
| `patch <n>: live: this login may not ask for live landing` | The pusher has no `live` right | Give it (`right = live`, or the claim's annotation at its creation: it cannot be added later), or submit without `--live` |
| `patch <n>: live: its parent <p> is not on the root's line` | The patch was written on a commit the root never had | Build it on `refs/agentfs/$VOL/v0/root` |

### No live run

`tree PatchWatch: remote=<r>: the remote offers no ref watch: its live
patches land at the next start`: the patch remote is not `serve-git` or
the CSI chart's git server (a forge, `ssh://`), so a live patch waits for
the next start like any other. `this build has no TLS for the ref watch`
says the binary lacks its `https` feature (the image has it). `tree
PatchWatchFailed: remote=<r>: <why>` repeats with a backoff while the
remote cannot be reached or refuses the volume's login: fix it as for a
push ([remotes](../remotes.md)); the next answer runs the queue.
