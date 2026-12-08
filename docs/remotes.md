# Remotes and pushing

agentfs pushes a volume's history to git remotes, over HTTPS or SSH, or to
local paths. Tree volumes, which the sidecar, the Docker examples, the CLI's
`agentfs init` and `agentfs mount`, and the CSI driver ([csi.md](csi.md))
run, mirror their history to every remote their operator settings name
([Tree volumes](#tree-volumes), next). The recording engine pushes its own
way: it serves recording state areas, which no launcher runs any more, and
every section from [Which remotes](#which-remotes) on is its. Every key is
in [configuration.md](configuration.md); the operator's view of failures is
in [runbooks/stuck-pushes.md](runbooks/stuck-pushes.md) and
[runbooks/divergence.md](runbooks/divergence.md).

## Tree volumes

A tree volume's remotes are the `[remote "<name>"]` sections of its
operator settings, `<state>/config` and its includes
([configuration](configuration.md#tree-volumes-the-operator-settings-file)).
Each remote gets the volume's history under a prefix of its own, so several
volumes share one repository without meeting, and, where the operator names
one, the root's history on a branch such as `main`. A ref is only ever created
or fast-forwarded: agentfs judges that itself before it sends, never deletes
a ref on a remote, and pushes a mirror without force. A home's push is
leased instead ([Homes](#homes)).

### Which remotes a tree volume mirrors

- **Every section with a `url`** is mirrored, `pushurl` winning as in git:
  a path, `file://`, `http://`, `https://` or SSH URL (the last two need the
  binary's `https` and `ssh` features). Credentials, SSH keys, known_hosts
  and proxies are the recording engine's keys with the same rules
  ([Credentials and transports](#credentials-and-transports)): a credential
  is given only to the push URL's host, a host key is checked before any
  key is offered, and a file is re-read when it changes.
- **A section that cannot be pushed to is left out**, never stopping the
  volume. The boot warns `warning: remote <name> is left out: <key> =
  "<value>": <why>` for a bad remote name, a relative credential path, a bad
  `agentfsRootBranch`, `agentfsForkRemote = true` (forks' remotes are not
  built on tree volumes), an `agentfsPush` other than `branch` (a tree
  volume pushes every commit, so a remote limited to checkpoints is not
  pushed to), a URL with a password or an `http(s)` URL with a user (a
  token belongs in `agentfsCredentials`), a proxy with a user or password,
  an `https://` or SOCKS proxy (a bad `http.proxy` leaves out every
  remote), or a URL or credential the transport refuses, an `https://` or
  SSH URL in a binary built without its feature among them. The URL and
  proxy are shown without their password. A section missing a key it needs
  prints `<key>: <why>`, with no value: an SSH remote with neither identity
  names `remote.<name>.agentfsSshKey`, its why naming
  `remote.<name>.agentfsSshAgent`. Each line names its key once.
- **Zero remotes is a volume like any other.** No mirror runs, nothing
  waits and nothing alarms.
- **Read at boot.** A remote added, changed or removed takes effect at the
  next `mount` or host start.
- **No credential in a view.** A view whose mount point is, or holds, a
  mirrored remote's credential file is refused: `mount` exits 1 before
  serving, `host` refuses the open as `mount_failed`. A library caller that
  mounts its own views asks the service first
  ([service](library/service.md#mirrors)).

Each mirrored remote's `url` is logged at every boot as `not built:
remote.<name>.url (alarms)` and counted by the `agentfs.not_built` gauge:
its pushes run, but a failure is a stderr line, not yet an alarm
([The log lines](#the-log-lines)).

### The layout on a remote

`<volume>` is the volume's name, fixed when it is created, and `v0` the
release major (the first number of agentfs's version: history stays
compatible within a major, so another major's refs are never read, moved or
deleted). With `P` = `refs/agentfs/<volume>/v0/` and `N` =
`refs/notes/agentfs/<volume>/v0/`:

| Remote ref | Holds | Rule |
|---|---|---|
| `P root` | the root's line, `refs/heads/root` in the volume | create or fast-forward |
| `P collisions/<tree>/<loser>` | one losing change, named by its tree and losing commit ([trees](trees.md#what-a-tree-does)) | create only |
| `P rows/volume`, `P rows/trees/fork/<n>`, `P rows/clients/<tree>`, `P rows/patches` | the volume's rows, each a chain of event commits; `rows/patches` is the patch queue's verdicts, one `PatchJudged`, `QueueStopped` or `QueueCleared` commit each, which a producer fetches to learn them ([patches](patches.md#refs-status-and-the-patch-remote)) | create or fast-forward |
| `N verify`, `N verify-evidence` | the notes on saves history could not check ([trees](trees.md#when-history-cannot-check-a-save)) | create or fast-forward |
| `P diverged/root/<found>`, `P diverged/rows/<row>/<found>`, `N diverged/verify/<found>`, `N diverged/verify-evidence/<found>` | this volume's value of a ref another writer moved to `<found>` ([A diverged ref](#a-diverged-ref)) | create or fast-forward |
| `refs/heads/<agentfsRootBranch>` | the root again, where the key is set ([The published branch](#the-published-branch)) | create or fast-forward |
| `P holder`, `P line` | a home's coordination: which pod holds the volume's line, and the line itself ([Homes](#homes)) | leased |
| `P fenced/<hold>/<ref>`, `P fenced/<hold>/collisions/<tree>/<loser>` | on a home, the values a writer that no longer held the line had and the line lacked ([Homes](#homes)) | create or fast-forward |

A fork's own line is not pushed; its losing commits reach the remote as
collision refs. The commits are pushed as recorded: a reader of the remote
reads the same commits, with their files under `files/` and their line maps
under `lines/` ([trees](trees.md#what-a-commit-holds)), and every commit
carries the volume's `Agentfs-Volume` and `Agentfs-Volume-Id` trailers
([trees](trees.md#volume-identity-and-trailers)).

The recording engine's refs on the same remote never meet these: its branch
is `refs/heads/agentfs/<volume>` and its namespace
`refs/agentfs/<volume>/{inbox,status,diverged,...}`, none of whose leaves is
`v0` ([Shared repositories](#shared-repositories)).

**How a push is made.** Each push opens the volume's `history.git`
read-only with a fresh handle, and sends explicit `<commit>:<ref>` refspecs
on an anonymous remote, so no configured `push`, `fetch` or `mirror` refspec
applies (those keys are logged as not built, `other`). The values are the
built history's, read with the built point, never the store's refs; the
notes tips are read from the store. In the push negotiation, from the value
the remote reports for each ref in that connection, each is judged by its
rule: absent is a create; this volume's value is up to date; a commit on this
volume's history below the value is a fast-forward; anything else stops the
push before any ref or object is sent. Smart HTTP and SSH servers compare
and swap; libgit2's local and `file://` transports do not, so a writer
racing between the negotiation and the update there can be overwritten.
They also run no server side: libgit2 writes the remote's objects and refs
itself, so its hooks (`pre-receive`, `update`) and `receive.*` settings never
apply, and a branch they protect is moved anyway. Put a remote whose policy
must hold behind smart HTTP or SSH.

### The published branch

`remote.<name>.agentfsRootBranch = main` also pushes the root to
`refs/heads/main` on that remote, created or fast-forwarded like the
prefix's root. Its commits are the volume's own: each holds agentfs's
layout (`files/`, `lines/`, `names/`, `dirs/`, [trees](trees.md#what-a-commit-holds)),
so a checkout of the branch shows that layout, not the files; read a file
out as [recovery](runbooks/recovery-and-undo.md#9-restoring-a-file-on-a-tree-volume)
does. It is a short branch name by git's rules; `HEAD`, a leading
`-`, `refs/...`, `agentfs` and `agentfs/...` (which would meet a recording
volume's `refs/heads/agentfs/<volume>`) leave the remote out. With none set,
that remote gets the prefix only, and a forge lists no branch for the
volume.

The name lives only in the operator settings, never in history, so it may
change at any boot:

- **A new name never deletes or moves the branch under the old one**, on
  any remote. The old branch stays where the last push left it; remove it
  with the host's own tools once nobody reads it.
- **Renaming back** publishes to the old branch again: it fast-forwards from
  where it was left to the root, because that is on the volume's history.
- **A name already present with other history** (a branch someone else
  wrote, or a recording volume's old branch) is a divergence of the plain
  branch: it is reported, left as it is, and never saved, because the prefix
  holds the root anyway. A branch a pull request was merged into on a forge
  stops being updated for good, while the record goes on under the prefix.

### When a tree volume pushes

Each mirrored remote has one thread (`tree-mirror-<remote>`), which waits
on the volume's built events: it reads only what history has built, so a
remote never delays a save, a landing or another remote.

- **At its start**, before its first attempt, a mirror on a path or
  `file://` remote removes every ref lock (`*.lock`) under the volume's own
  prefix, `refs/agentfs/<volume>/v0/` and `refs/notes/agentfs/<volume>/v0/`.
  Only a push killed inside its ref update leaves one there
  ([At a tree volume's stop](#at-a-tree-volumes-stop)), because only this
  volume writes its prefix and its state lock admits one process. Each
  removal is a `tree RefLockRemoved` line. Locks on the published branch,
  under another volume's prefix and `packed-refs.lock` are other writers'
  too, and stay for an operator
  ([runbooks/stuck-pushes.md](runbooks/stuck-pushes.md#a-tree-volumes-remotes)).
  A network remote's server updates its refs whole and leaves none.
- **An attempt is due** as soon as the volume starts, with whatever is
  built, and then whenever the root, the collision refs or the volume row
  changed since the last attempt. The other rows and the notes go with the
  next attempt, and with the stop's last one. A home's attempt is due
  whenever any carried value changed, since its line must hold every one
  ([Homes](#homes)). Built events that come during an attempt are read
  together after it.
- **After a failure** (no result: unreachable, refused credentials, an
  untrusted host, a local error) the next attempt waits on the retry
  schedule: 60 s, doubled for each failure in a row, up to 15 min. Built
  events that come meanwhile are read after the wait. Any result resets it.
- **A divergence, a refused ref or another volume's prefix** do not back
  off: the next due attempt tries again.
- There is no spacing between attempts (`agentfs.pushInterval` is not built
  on tree volumes): on a busy volume one attempt follows another on each
  remote, one connection at a time.
- Network timeouts are the recording engine's: 30 s to connect, 5 min for a
  stalled transfer.

An attempt is one push, two or three. The first sends every ref. If each
claim holds, it is the whole attempt. If any claim fails, nothing was sent,
and the commit each stopped ref of the prefix holds is checked for whose it
is (next section): another volume's ends the attempt with nothing sent;
otherwise a second push sends the rest, each stopped ref saved under
`diverged/` instead. A second push stopped only on saves (a save that
itself diverged) reports them left as they are, and a third push sends the
rest. A later push stopped on any other ref, because the remote moved
between the pushes, is a failure (`non_fast_forward`), retried on the
schedule.

### Held by another volume

A prefix belongs to the volume whose UUID its commits carry
(`Agentfs-Volume-Id`). When a stopped ref of the prefix holds a commit of
another volume, the remote is **held by** that volume: nothing is pushed
there, and the line `tree PushHeldBy: <remote>: refs/agentfs/<volume>/v0/root
holds volume <uuid>'s history; nothing is pushed there` names the holder.
Two causes:

- **A reused name**: two volumes with one name on one remote (two sidecars
  or Docker volumes given the same `--volume`). Volume names must be unique
  within a repository; the CSI driver's names contain the claim's unique PV
  name.
- **A re-created volume**: its state was lost (an `emptyDir`, a deleted
  Docker volume), so `init` made a new volume, with a new UUID, under the old
  name.

The other volume's refs are never overwritten. Resolve it with
[runbooks/divergence.md](runbooks/divergence.md#tree-volumes).

The check reads the commit's trailer where it is cheapest: from the volume's
own store when it holds the commit, in place from a local or `file://`
remote (opened read-only), else fetched alone, at depth 1, into
`<state>/replication/<remote>.git`, which is removed after, never into the
volume's store. Each commit's owner is read once per run.

### A diverged ref

A stopped ref whose commit carries this volume's UUID, or none, was moved by
another writer: a divergence. What the remote holds there is left as it is.

- A ref of the prefix (`root`, a row chain, a notes ref) is **saved**: this
  volume's value is pushed to `diverged/<root, or rows/<row>, or verify, or
  verify-evidence>/<found>` under the same prefix, `<found>` the commit the
  remote held. The name comes from the ref and the remote's answer, so a
  retry or a restart finds the same name, and nothing about it is kept
  locally. Later attempts fast-forward the save with the volume's newer
  value.
- The published branch, a collision ref and a save that itself diverged are
  only **reported**, left as they are.
- Every attempt tries the original ref first, so once an operator moves it
  back onto the volume's history, the next due attempt pushes there again.

Each is a line `tree PushDiverged: <remote>: <ref> holds <found>; saved as
<save>` (or `; left as it is`). Resolve it with
[runbooks/divergence.md](runbooks/divergence.md#tree-volumes).

### Settled

A remote is **settled** through a built point when its prefix's root holds
the root built there; a home, when its `line` holds every carried value
built there ([Homes](#homes)). The published branch never counts, so a branch a
forge protects or a pull request moved never holds a remote back. A home's
planned stop **may end** when the home is settled through the stop's point
with the line released, or, for a writer another start fenced, once every
value the line lacks is saved under `fenced/` (`Replica::stop_may_end`). A
fenced writer is never settled: `agentfs.home.unsettled_age` counts it
(`agentfs_replication::settles`), while its leaving ends and exits 0. A
volume's release does not wait for its remotes: the stop gives them one last
push (next), and records that miss it reach a remote at a later start.

### At a tree volume's stop

`agentfs mount` and `agentfs host` stop their mirrors the way the recording
engine's [shutdown](#when-pushes-run) does: every record appended is built,
then each remote not settled through it gets one last attempt, all within
`--push-grace` (default 5 s; `0s` skips it), never retried. At the deadline
every attempt is cancelled: one still negotiating sends nothing, and a push
to a local path or `file://` remote already updating it is waited for up to
10 s more, because exiting inside it leaves a ref lock: one under the
volume's prefix is removed at the next start, any other stays for an operator
([runbooks/stuck-pushes.md](runbooks/stuck-pushes.md#a-tree-volumes-remotes)).
A network attempt still sending is left on its thread, which touches nothing
of the volume. Each remote's result is printed:

```text
final push: origin: pushed
final push: backup: failed: unreachable: ...
```

The outcomes are `pushed`, `pushed, with refs diverged or refused`, `held by
volume <uuid>`, `failed: <kind>: <message>`, `nothing to push: the remote
holds what is built`, `not attempted within the push grace`, `cancelled at
the push grace's end; nothing was sent`, `still running at the push grace's
end; abandoned`, `still updating the local remote 10s after the push
grace's end; abandoned, and a ref lock may remain in the remote` and
`skipped (stopped without a last push)`. The last is every remote's line
at a stop with no grace, whatever its mirror was doing: `--push-grace 0`,
or a start refused after the volume was staged (a fork key already ended,
a fork taken, for two); a library caller that drops its `Domains` without
`stop_mirrors` gets it too. No last attempt is made, but a mirror runs
from the stage, so an attempt may have begun before the stop. The stop
cancels it as at any stop: one still negotiating sends nothing, a local
update is waited for at most 10 s, and a network attempt already sending
is left on its thread and may still reach the remote before the process
exits. A view refused for a credential under its mount point is
refused before the volume is staged: `mount` starts no mirror, attempts no
push and prints no `final push:` line. A stop takes at most the last build, plus
`--push-grace`, plus 10 s; a pod's `terminationGracePeriodSeconds` should
exceed it.

### Homes

A remote-backed volume ([csi](csi.md#15-remote-backed-volumes)) has one
remote that is its **home**: `agentfs init --home <remote>` makes the volume
there, and `agentfs host --home <remote>` starts from it and settles on it
([configuration](configuration.md#commands)). Two refs under the prefix
coordinate the nodes that serve it:

- **`holder`** names the pod whose cache holds the volume's line: a commit
  of agentfs with the volume's id, the pod's uid (its **hold**), `held` or
  `released`, the holder before it and the node. It is written only when a
  start takes the line and when a planned stop releases it, each push leased
  at the value read before it. Every other push of the line leases it too,
  unchanged: a holder's push lands only while it still holds the line, so
  an attempt that read the home before another start's take never lands
  after it.
- **`line`** is the line itself: a commit whose parents are every carried
  ref's tip (root, `rows/*`, `collisions/*`, the verify notes), each named
  by an `Agentfs-Line-Ref` trailer. Every push of the holder moves it,
  leased at the line the holder last landed or fetched. A cache is laid out
  from `line`, never from the refs a listing shows: a push in flight cannot
  tear what a start reads.

The home is pushed to unlike a mirror:

- **One atomic push per attempt.** The home runs the `git` program, `git push
  --atomic --porcelain`, with explicit refspecs. An attempt reads `holder`
  first. When it names this cache's hold, held, every carried value that
  changed and a new `line` go in one push, each leased with
  `--force-with-lease=<ref>:<value>` at the line's value (absent: expected
  absent), with `holder` leased at the value read. A lease lets git move a
  ref only from that value, but it is a force for git; the fast-forward
  rule is agentfs's own: before the push, each value must be on the line's
  history from the line's tip (a collision ref created only), else the
  attempt sends nothing (`tree LineMoved`, retried on the schedule). A line
  that moved past the one this cache last landed or laid out from is
  fetched and compared with it: a ref this cache does not carry that it
  names anew or at another value (an old holder's new client row) is a
  moved line too, never taken in, since the cache never read it. The home applies all of them or
  none: a lease another writer broke lands nothing, and the attempt reads
  the home again, at most three times, then fails and is retried. libgit2,
  which the mirrors use, never asks for `atomic`
  ([architecture](architecture.md#technology-choices)). The published
  branch, where the remote sets `agentfsRootBranch`, goes after the line in
  a push of its own, never leased with it: someone else's commit there, a
  refusal or a push that reached no result is reported (`tree
  PushDiverged`, `tree PushRefused`) and left, and the attempt is still
  held (a published branch belongs to one volume: the CSI driver refuses a
  remote-backed class whose home sets it).
- **A writer that no longer holds the line is fenced.** When `holder` names
  another pod, or this pod released, nothing of the attempt lands on the
  line: the attempt fetches `line` and saves only the values it lacks,
  each under `fenced/<hold>/<ref>` (a collision under
  `fenced/<hold>/collisions/<tree>/<loser>`), named by the writer's own
  hold, so two old writers never meet. A stage not yet on the line (a take
  another start overtook) saves nothing: its cache was never served. The
  writer's mirrors are sent nothing more (next). It goes on serving its pod
  until its kubelet stops it.
- **The other mirrors trail the home.** A remote-backed volume's other
  remotes are sent only values the home's line held as this start's: each
  attempt waits until an attempt of the home's mirror was `Held` at or past
  its built point with the start's stage on the line (an attempt at a
  lay-out's own values, before its stage is built, holds nothing of the
  start's), and once one finds the hold fenced the mirrors are sent nothing
  more (`tree MirrorHeldBack: <remote>: held back: ...`). A stage the home
  never took, or a tail another start fenced, so reaches no mirror. The
  cost: while the home is unreachable the mirrors wait with it, and at a
  stop a mirror gets its last push only if the home's line holds the stop's
  values within `--push-grace` (`final push: <remote>: held back: ...`).
  `tree PushFenced` stands for the attempt
  ([runbooks/divergence.md](runbooks/divergence.md#a-dead-nodes-tail)).
- **The create** pushes the Root commit, the rows and the first `line`, with
  every ref expected absent. A prefix whose root names the create's own
  volume id is adopted (`home adopted <id>`) and nothing is sent: `init
  --volume-id` fixes the id, and the CSI driver derives it from the
  CreateVolume request, so a retry on any node adopts what its first try
  made. A prefix whose root names another id is another volume's, and the
  create is refused with nothing sent; so is a prefix whose root no volume
  wrote. Give each volume a name of its own on a home (the class's
  `{pvName}`). An adopting create still asks the home whether it advertises
  `atomic`, with a dry run that writes nothing, and refuses one that does
  not.
- **A home must advertise `atomic`** and accept leased updates of `holder`
  and `line` that are not fast-forwards. `git receive-pack` does unless
  `receive.advertiseAtomic` is false or `receive.denyNonFastForwards` is
  set; a home that does not advertise `atomic` is refused at create, and one
  that stops fails every push. SSH homes are refused. HTTP(S) and local
  homes take the remote's credentials file (sent as basic auth to the push
  URL only: a home that redirects is refused, as `redirected`, because the
  redirect would carry the header to the host it names) and `http.proxy` as
  the mirrors do. Each call to a home is bounded as a mirror's is: an HTTP
  transfer that moves no byte for five minutes fails, and a call that
  reports nothing for ten (pushes and fetches report their progress while
  data moves) is killed; either is a failed attempt, retried on the
  mirror's schedule. A transfer that keeps moving is never cut short,
  however long it takes.
- **The start takes, fetches and stages.** A start with no cache reads the
  home, takes the line for its pod (leased at the `holder` it read; a lost
  lease reads again), fetches `line` by name with its full history, lays the
  cache out from it, and records `VolumeStaged` for its pod. It serves only
  once that stage's push lands on the line, leased at the line it fetched
  (the owner, 2026-12-08: "Q1. Wait"). A stage that does not land removes
  the cache, never served, and the start waits; asked again, it finds
  `holder` still its own and lays out without taking again. The history is
  whole (the owner, 2026-12-08: "Q2. Full history"): a restore, a revert or
  a patch reaches commits made before the move. Counters the journal hands
  out continue past the highest the line's history carries.
- **The stop settles.** A host stopped with no view pushes to its home,
  with no deadline, until its last attempt released the line with every
  recorded change: `holder` written `{hold, released}` with the line in one
  push. It prints `tree PushNotSettled: <home>: ...` before each retry, then
  `final push: <home>: settled: ...`. A failure or a hook's refusal is
  retried alike. A fenced stop ends once every value the line lacks is
  saved (`final push: <home>: fenced: ...`). A stop that ends without the
  home settled prints `final push: <home>: not settled: ...` and exits
  non-zero, so the cache is kept and the CSI driver stops it again. A stop
  started again after its release had landed finds its own release and
  writes nothing. `--push-grace` bounds only the mirrors.
- **Forks do not move.** A stop with a fork that is not dropped pushes what
  it has without releasing the line, prints `tree ForksLive: ...` and exits
  non-zero, so the cache, which alone holds the fork's unlanded changes, is
  kept ([runbook](runbooks/stuck-pushes.md#a-fork-that-keeps-a-stop-from-settling)).
  A lay-out from a line that carries a fork row not dropped (left by a
  holder moved off without its stop) leaves that row out, `tree
  ForkLeftOnHome`, and the volume starts.
- **The unsettled age.** `agentfs.home.unsettled_age{remote}` is the
  seconds since the home's line stopped holding every change the volume
  recorded, 0 while it holds them, through the stop's push too; a fenced
  writer is never settled ([telemetry](telemetry.md#metrics)); alert
  `AgentfsHomeUnsettled` and
  [runbooks/stuck-pushes.md](runbooks/stuck-pushes.md#homes). Beside it,
  `agentfs.home.fenced_saves` counts attempts saved only under `fenced/`,
  `agentfs.home.stops_refused{reason}` planned stops refused, and
  `agentfs.home.forks_left` the forks the lay-out left on the home; a host
  flushes them at its exit.

### The log lines

Until alarms are built for tree volumes, each mirror prints a stderr line
when an attempt's result differs from the last one's in what an operator
sees (another outcome, a new divergence, refusal or holder), never at every
attempt, and one for each stale lock it handles at its start:

| Line | Means |
|---|---|
| `tree PushFailed: <remote>: <kind>: <message>; retry in <delay>` | No result; `kind` is `unreachable`, `auth`, `untrusted_host`, `refused`, `local` or `non_fast_forward` (as for the [recording engine](#when-a-push-is-rejected)) |
| `tree PushDiverged: <remote>: <ref> holds <found>; saved as <save>` | Another writer moved `<ref>` ([A diverged ref](#a-diverged-ref)); `; left as it is` for one only reported |
| `tree PushFenced: <remote>: <prefix>holder names pod <uid>: another start holds the volume's line; nothing lands on it, and <n> value(s) it lacks are saved under <prefix>fenced/` | A home's writer [no longer holds the line](#homes) |
| `tree LineMoved: <remote>: <refs> not on this hold's line (written under the holder); nothing is sent, retried on the schedule` | A home's carried ref is off the line this hold leased ([Homes](#homes)) |
| `tree PushRefused: <remote>: <ref>: <message>` | The remote refused that ref: a hook, a protected branch. Only a smart HTTP or SSH server refuses: a path or `file://` remote runs no hooks ([how a push is made](#the-layout-on-a-remote)). A home's published branch refused or not reached reads `<ref>: <kind>: <message>; the line holds every value; ...` |
| `tree MirrorHeldBack: <remote>: held back: <why>` | A remote-backed volume's other mirror is sent nothing more: its home found this hold fenced ([Homes](#homes)) |
| `tree PushHeldBy: <remote>: <ref> holds volume <uuid>'s history; nothing is pushed there` | [Held by another volume](#held-by-another-volume) |
| `tree PushSettled: <remote>: held through <point>` | The remote holds the root again, after any of the others |
| `tree PushSettled: <remote>: the line holds <prefix>line through <point>` | A home's line holds the attempt's values, after any of the others; `; released at <line>` for a stop's release |
| `tree RefLockRemoved: <remote>: <lock>: left by a push that was killed; removed` | At the mirror's start, a ref lock under the volume's prefix on a path or `file://` remote was removed (`<lock>` under the remote's git directory, such as `refs/agentfs/<volume>/v0/root.lock`) |
| `tree RefLockNotRemoved: <remote>: <path>: <error>` | That removal, or listing the prefix's directories, failed; the ref's pushes stay refused ([runbooks/stuck-pushes.md](runbooks/stuck-pushes.md#a-tree-volumes-remotes)) |

### What tree volumes' pushes do not do

- **Not built**, each logged at boot as `not built: <key> (push)` or
  `(lfs)` where a key asks for it: `agentfsMaxBlobSize` and
  `agentfsMaxPushSize` (a mirrored remote is pushed to without them),
  `agentfsPush = changeLine` and fork remotes (`agentfsForkRemote`), both
  left out, `agentfs.pushInterval`, `agentfs.forkRefs`, LFS. `agentfs push` and
  `agentfs status` refuse a tree volume, and there is no operator lease push
  that replaces a diverged ref: an operator repairs one with the host's own
  tools ([runbooks/divergence.md](runbooks/divergence.md#tree-volumes)).
- **No push state on disk.** Every attempt judges from what the remote
  answers. While a ref is diverged, every due attempt costs one more
  connection; while a remote is held, each boot reads the holder once.
- **A shared remote's refs grow.** Each connection lists every ref the
  remote holds, and collision refs are never deleted, so a remote shared by
  many volumes costs more per attempt over time. A forge's rate limit is
  met as `PushFailed` and the retry schedule.
- **One pack per push**, built in the serving process: a first push of a
  large history holds its pack in memory while it is built. agentfs never
  repacks a remote. A forge maintains its own repositories; a path or
  `file://` remote, or a self-hosted git server, collects one pack per push
  (hundreds after a few busy mounts) until its owner runs
  `git --git-dir <remote> gc` there, which is safe beside pushes.
- **A host that refuses refs outside `refs/heads/`** refuses every prefix
  ref (`PushRefused`), so the remote is never settled, while the published
  branch still updates. No forge is tested
  ([runbooks/stuck-pushes.md](runbooks/stuck-pushes.md#a-tree-volumes-remotes)).
- **A pack the repack expired** under a push whose pack build spans a whole
  built batch fails it as `local`; the next attempt opens a fresh handle.

## Which remotes

- **Any git remote.** GitHub, Gitea or a bare repository on a server all work the
  same way. Local paths and `file://` URLs work too.
- **Several push remotes.** Each has its own push state and alarms, and each is
  pushed from its own thread, so a slow or hung remote cannot delay another.
- **Zero remotes is never an error.** A volume with no push section is
  **local-only**: it raises no alarm and pushes nothing (`agentfs push` prints
  `local-only: nothing to push` and exits 0). A remote added later gets all the
  history with nothing else changed, and one removed again leaves the volume
  local-only. A local-only volume dies with its disk unless a remote is added.
  `agentfs status` shows the mode (`remotes:`), and so does the gauge
  `agentfs.remotes.mode`. The three modes are **pushed** (one or more valid
  push sections), **none valid** (push sections, all invalid: each alarms) and
  **local-only**.
- A section with `agentfsForkRemote = true` is never a push section
  ([forks.md](forks.md)).

## Configuration

Remotes are the standard `[remote "<name>"]` sections (`url`, and `pushurl`,
which wins as in git) plus agentfs's own keys, read only from the history
repository's own config file (and its operator includes). libgit2's system, XDG,
global and ProgramData config and its home directory are never read. Pushes use
anonymous remotes with explicit `<oid>:<ref>` refspecs, so `remote.<name>.push`
and `fetch`, any global `url.<base>.insteadOf` or `http.*` setting, and
`~/.ssh/known_hosts` are never consulted.

**An invalid remote section never stops the volume.** The section is left out
(never pushed, and its limit does not apply), `RemoteMisconfigured` is raised
when the volume opens, `agentfs status` lists it and `agentfs push` reports it
and exits 1. Recording, committing and the other remotes carry on. A section is
invalid when:

- its name is not a valid agentfs name (see [Names](#names));
- a credential, key, passphrase, agent or known_hosts path is not absolute, or a
  size limit is not a positive size;
- its push URL is SSH and `agentfsKnownHosts` is missing, not exactly one of
  `agentfsSshKey` and `agentfsSshAgent` is set, `agentfsSshKeyPassphrase` is set
  without a key, `agentfsCredentials` is set, the URL carries a password, or the
  URL has no host or a bad port;
- its push URL is not SSH and an SSH key, passphrase, agent or known_hosts key
  is set;
- its push URL is SSH and the binary was built without the `ssh` feature;
- an LFS endpoint is not `http(s)`, `file://` or a path, or is `https` in a
  build without the `https` feature (a bad global `lfs.url` invalidates every
  remote);
- `lfs.concurrenttransfers` is not 1 to 64 (every remote);
- a proxy is not one agentfs can use (below).

Credentials or keys that are missing or unreadable **at push time** are push
failures instead (`auth` for a credential or key, `untrusted_host` for
known_hosts), so a Secret mounted late or being rotated works once it appears.

## When pushes run

- **Every `pushInterval`** (default 60 s), independent of the workload's
  lifecycle. Nothing waits for a pod to stop. The first push of each remote
  happens as soon as the daemon starts.
- **Fast-forward only.** Unpushed commits stay safe in the state area and go out
  on the next successful push.
- **Backoff.** After a failure the next attempt waits `pushInterval` doubled for
  each consecutive failure after the first, up to `max(pushInterval, 15m)`. A
  success resets it.
- **Push now.** `agentfs push` against a running daemon commits what is recorded
  and wakes each chosen remote's loop at once, past its interval and backoff. It
  waits up to `--timeout` (default 120 s, 1 s to 10 m), prints the same lines as a
  direct push, and exits 1 unless every chosen remote succeeded in time; a push
  still running then carries on. With no daemon it takes the state lock and
  pushes directly.
- **Network timeouts.** A connection gives up after 30 s and a stalled read or
  write after 5 min, for libgit2 transports and agentfs's SSH transport alike. A
  remote that accepts the connection and stops responding ends as an
  `unreachable` failure with the usual alarm and backoff. `agentfs push` pushes
  remotes in turn and moves on to the next.
- **Push state** is kept per remote in `meta/push/<remote>.json`: the last pushed
  commit, the last attempt and success times, consecutive failures, the last
  error and any divergence. It is bookkeeping only; a missing or unreadable file
  is treated as empty. A per-remote lock keeps two attempts on one remote from
  overlapping.

**At shutdown**, after the final commit, `run` and `serve-history` give
each remote that lacks commits one more attempt, all within `--push-grace`
(default 5 s), never retrying. At the deadline every attempt is cancelled: one
that has not finished negotiating sends nothing and is reported as cancelled,
not as a failure. A transfer may be dropped, but a ref update completes or never
starts. A push to a local path or `file://` remote that is past negotiation at
the deadline is waited for, up to 10 s more, because exiting inside it leaves a
ref lock ([runbooks/stuck-pushes.md](runbooks/stuck-pushes.md#at-shutdown)).
Pushes take at most `--push-grace` plus 10 s from the stop signal, not counting
the final commit. A pod needs a `terminationGracePeriodSeconds` above that sum
plus the commit. `--push-grace 0s` skips the final push. Each remote's
result is printed (`final push: <remote>: ...`).

## Limits

- **Blob size.** `remote.<name>.agentfsMaxBlobSize`: commits are checked against
  it before they are made, and one history goes to every remote, so the smallest
  limit applies. LFS content is exempt.
- **LFS object size.** `remote.<name>.agentfsMaxLfsObjectSize`: the smallest
  limit applies when a file is recorded, and each remote also checks it on the
  objects it would upload (failure kind `too_large`, stage `lfs`) before any
  request.
- **Maximum push size.** `remote.<name>.agentfsMaxPushSize` keeps each push under
  a host's limit. Before pushing, the attempt lists the remote's branch, packs
  the commits since it and counts the bytes. Only the git pack counts; LFS
  uploads go to their own servers. A backlog that fits is pushed as usual. A
  backlog that does not fit is pushed in **steps**: the longest prefix of the
  first-parent chain that fits, found by bisection. A step pushes the branch
  alone, uploads only its commits' LFS objects, holds back `diverged` and
  `applied/<n>` refs for the full push, raises `PushLimited` (a warning), and
  makes the next attempt follow at once. `agentfs push` keeps stepping until the
  remote is up to date. A single commit over the limit, or a backlog whose last
  pushed commit is not on the head's first-parent chain, fails as `too_large`
  with nothing sent; the operator raises the limit, or sends large files to LFS
  from then on. A commit already made can go out only by rewriting history.
  Measuring costs one more connection and a second pack computation per
  attempt, and the pack libgit2 sends can differ slightly from the measured one.
  Remotes without a limit measure nothing.
- **git's fsck rules** are always enforced, not per remote: history may later
  go to a stricter remote, and a commit no remote accepts can never be pushed.

## When a push is rejected

A rejected push (refused, non-fast-forward, authentication failure, untrusted
host, unreachable remote, or any of these while uploading LFS objects) **never
affects the filesystem**. Recording, committing and other remotes carry on. The
recorder raises `PushFailed` with the reason and the commit, retries with backoff,
and keeps the remote's last successful commit so the backlog is visible.

Failure kinds: `unreachable` (connections, timeouts, HTTP 429 and 5xx), `auth`
(401, 403, a missing or rejected credential), `untrusted_host` (an SSH host key
or TLS certificate that fails verification), `non_fast_forward`, `too_large`,
`refused` (any other status or error) and `local` (a missing cache object, no
endpoint, no `https` feature).

**One branch per worktree.** A worktree creates or fast-forwards its own branch,
as the remote shows it. In the push negotiation, from the old value the remote
reports for the branch, agentfs decides: no such branch is a create; the head
itself is up to date; a commit known here and an ancestor of the head is a
fast-forward, leased on that value; anything else is someone else's, and the
push stops before any ref or object is sent. The push record is never an input.
Smart HTTP and SSH servers compare and swap; libgit2's local and `file://`
transports do not, so a writer racing between the negotiation and the update
there can be overwritten.

### Divergence

A non-fast-forward on the branch means someone else wrote it.

- The recorder pushes its head to
  `refs/agentfs/<volume>/diverged/<UTC timestamp>` (`YYYYMMDDTHHMMSSZ`), created
  once per divergence, raises `Diverged`, then keeps raising `PushFailed`
  (`non_fast_forward`) at every attempt, with the usual backoff.
- The save follows the head. At each attempt whose head moved past the one saved,
  the head is pushed to the same ref again: a fast-forward moves it, a ref the
  remote lacks is re-created, and one another writer moved is kept, never
  overwritten. A diverged worktree's later commits thus reach the remote under
  its own name.
- The name is chosen and saved as pending before the push and confirmed after,
  so a crash in between reuses it.
- It never force-pushes.
- The branch push carries only the branch and the `diverged/*` and `accepted/*`
  refs, created where the remote lacks them and otherwise left.
- The divergence clears when a branch push next succeeds. Resolve it with
  [runbooks/divergence.md](runbooks/divergence.md).

### The operator's lease push

`agentfs push --remote <name> --force-with-lease <oid>` replaces this worktree's
own branch, and nothing else, on one remote, with the local head. It runs
directly, never through a daemon, under that remote's push lock and not the state
lock, so it works while the volume is mounted. It lists the remote's branch: at
the head is up to date; not at `<oid>` is a broken lease, and nothing is
written. A lease commit not in the state area is fetched, with the remote's
branch, into a scratch repository beside the push lock, so the state area never
takes in the remote's objects. Exit status is 0 for pushed and up to date, 1 for
a broken lease, an unrelated history, recorded history or a failure, and 75 while
another push to that remote runs.

It refuses to replace history agentfs wrote:

- A branch that **shares no commit** with the head is never replaced; the volume
  continues under a new name.
- A branch whose commits beyond the head hold history an agentfs recorder wrote
  is refused. The push may drop only commits no recorder made (no `Agentfs-Seq`
  trailer: a foreign writer), and recorded commits the head holds rewritten (the
  same `Agentfs-Seq`, author and committer, names, emails and times, under
  another id, as a history rewrite keeps). A recorded commit the head lacks is
  this volume's newer history from another copy of its state area, or another
  worktree's under the same name, so the branch is not this state area's to
  replace.

Limits: a branch a person built on this volume's pushed commits, under the name
`agentfs.branch` gives, is replaced, because every commit dropped lacks a trailer
and git cannot tell it from a foreign writer. The operator checks whose commits
the branch holds first (the divergence runbook's inspect step). This volume's
commits rewritten by a person (amended, rebased, cherry-picked, squashed with
trailers kept) carry `Agentfs-Seq` but are new records, so the branch is refused;
the operator continues under a new name. Forged trailers fool the check.

### The start-branch alarm

A recording volume started from another worktree's branch (`fork::start`)
keeps its start point in its identity
(`agentfs.start.remote`, `.branch`, `.commit`). At every push attempt to the
start remote it lists the start branch first. If the branch holds commits this
volume does not have (the tip unknown here, or not an ancestor of the head or of
one of its `refs/agentfs/<volume>/accepted/*` refs), it raises `StartBranchMoved`
at every such attempt, naming the branch, the pinned commit and the tip. The
alarm is kept in the remote's push state for `agentfs status` and the gauge
`agentfs.start.moved`. It never stops a push.

This is how an old node's late commits, pushed to the old branch after a volume
moved, are saved and alarmed, never overwritten. The operator takes the commits
in (a patch, or by hand) or decides against them, then runs
`agentfs start accept --tip <tip>`, which fetches the start branch, checks the tip
is on it and creates `refs/agentfs/<volume>/accepted/<tip>` (never moved), pushed
create-only with the branch ([runbooks/start-branch-moved.md](runbooks/start-branch-moved.md)).
The alarm waits for the new volume's next push and watches only the start remote;
nothing is fetched to raise it.

### The patch queue's push

The patch queue ([patches.md](patches.md)) has its own push, to the patch remote
only, after every branch push attempt, failed ones included, so the status reaches
the remote even while the branch cannot be pushed. It writes only by the branch
rule: it lists the branch and the volume's refs, and writes nothing if the branch
is not this worktree's (reported as `queue: nothing written: ...`, not counted as
a queue failure, and retried at the next attempt). Otherwise it pushes:

1. the status ref, forced (the only ref agentfs ever force-pushes: it is a
   snapshot), and, only when the branch push succeeded, every `applied/<n>` the
   remote lacks, never forced;
2. then, only when the branch push succeeded, the deletion of each remote
   `inbox/<n>` whose number is applied, leased on the value listed, so a ref a
   producer wrote meanwhile stays.

Each push also carries the branch as a no-op update leased on the value listed, so
the push stops if the branch moved. A queue push failure raises `PushFailed` with
stage `queue`, is kept as the remote's `queue_error` and makes `agentfs push` exit
1, but never counts toward the branch's failures, backoff or divergence.

## Shared repositories

Several volumes may share one repository. Each volume has a name (`{volume}`, set
by the operator) and owns a branch and a ref namespace in it:

| Ref | Purpose |
|---|---|
| `refs/heads/agentfs/<volume>` | The volume's history (configurable: `[agentfs] branch`) |
| `refs/agentfs/<volume>/inbox/<n>` | A queued patch: `<n>` is ten zero-padded digits from `0000000001`; written by producers, never pushed by the recorder |
| `refs/agentfs/<volume>/applied/<n>` | The patch commit applied as `<n>`; pushed before `inbox/<n>` is deleted on the remote |
| `refs/agentfs/<volume>/status` | The queue's status for iac: a parentless commit with `status.json`, force-pushed |
| `refs/agentfs/<volume>/held/<n>` | Local only, never pushed: marks a set-aside patch number so its inbox entry is not treated as stale |
| `refs/agentfs/<volume>/approved/<n>` | Written by an approver's push to the remote: names the tip of patch `n`, for the `approval` acceptance rule |
| `refs/agentfs/<volume>/change-line` | The checkpoints `agentfs checkpoint` cuts and the patches they merged; pushed in place of the branch to a remote with `agentfsPush = changeLine` |
| `refs/agentfs/<volume>/diverged/<timestamp>` | A saved divergence |
| `refs/agentfs/<volume>/accepted/<tip>` | A start-branch tip the operator accepted; created once, never moved |
| `refs/heads/agentfs/<fork>` | A fork's history, on its fork remote, fixed at create |
| `refs/agentfs/<fork>/history` | A fork's history when the fork's push target is `hidden`: never under `refs/heads/` |
| `refs/agentfs/<fork>/change` | A fork's change, one commit on its base; pushed create-only, never moved |
| `refs/agentfs/<fork>/finish` | A fork's finish commit; pushed create-only, never moved |

**Pushing.** A recorder pushes only its own volume's refs, with explicit
refspecs, so pushes from different volumes never contend: the branch, `diverged/*`
and `accepted/*`, and to the patch remote the status and `applied/*`, then
deletions of `inbox/*`. It never pushes an inbox ref. The one exception is a
source that received forks while local-only: those forks' refs are its history,
and it pushes them create-only ([forks.md](forks.md)).

**Fetching.** At mount a recorder fetches only its own volume's `inbox/*` from the
patch remote, and deletes local inbox refs the remote no longer has.

**Single writer.** Each recorder is the only intended writer of its volume's refs.
Remotes cannot always enforce that: GitHub can restrict pushers only on
organisation-owned repositories, and tokens are scoped to repositories, not
branches. Every volume sharing a repository can therefore write every other
volume's refs. agentfs **detects** other writers (divergence) rather than relying
on enforcement.

**Listing.** A fetch or push lists every ref of the repository, every other
volume's included: on a repository many volumes share, each call costs in
proportion to all of them. The chart's git server gives each volume a
repository of its own, `<install>/<volume>.git`, with its own login and a
hook that takes only that volume's prefix ([csi](csi.md#15-remote-backed-volumes)),
so there each volume lists and writes only its own refs. Other remotes carry
the cost.

### Names

Volume and remote names must match `[A-Za-z0-9][A-Za-z0-9._-]*`, without `..` and
not ending in `.` or `.lock`. They become ref components and state file names; a
`/` in a volume name would let one volume's `refs/agentfs/<volume>/` namespace
contain another's. Volume names must be unique within a repository: two recorders
with the same name see each other as divergence.

## Credentials and transports

### HTTP and HTTPS

`remote.<name>.agentfsCredentials` is an absolute path to a file holding either
git-credential `key=value` lines (`username=`, `password=`; other keys are
ignored) or a bare token, used as the password with the username from the URL,
else `x-access-token`.

- Every credential file is re-read when its stat stamp (device, inode, size,
  mtime, ctime) changes. The stamp follows symlinks, so kubelet's atomic `..data`
  swap for Secret volumes and a rename over the file are both seen. An in-place
  rewrite of the same size within the filesystem's timestamp granularity is
  missed.
- A credential or key is bound to the host and port of the remote's push URL and
  is never given to any other host.
- It gets one attempt per connection: a rejected credential is an authentication
  failure, not a retry loop.
- `front` refuses a credential file under the backing tree or the mount point.
- HTTPS needs the `https` cargo feature (OpenSSL).

`remote.<name>.agentfsCAInfo` is an absolute path to a PEM file of the CAs a
home's server certificate is checked against, in place of the system's. A
home's `git` gets it as `http.<url>.sslCAInfo` through its environment,
read at each call, so a rotated file is used at the next push. Only homes
read it: a mirror (libgit2) ignores it and logs `tree CAInfoIgnored`. It
travels with `agentfsCredentials` and is refused under the tree as they are.

### Proxies

Proxies come from git's own keys in the state area's config only: `http.proxy` for
every remote, and `remote.<name>.proxy`, which overrides it for one remote (an
empty value: no proxy for that remote). Proxy environment variables
(`HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, `NO_PROXY`) are never read. A proxy is
a plain HTTP proxy, `http://host[:port]` (a bare `host[:port]` too; port 1080 by
default). It carries libgit2 `https` traffic and all LFS requests, through
`CONNECT`, so TLS is still verified end to end.

- SSH git traffic never goes through a proxy, and neither does a plain `http://`
  git remote's: `agentfs status` says `LFS only` for such a remote.
- Refused, so no proxy secret ever sits in config: a user or password (proxy
  authentication is not supported), `https://` and SOCKS proxies, a path.
- A bad `http.proxy` invalidates every remote; a bad `remote.<name>.proxy`, that
  remote. A proxy that cannot be reached fails the push as `unreachable`.

### SSH

`ssh://`, `ssh+git://`, `git+ssh://` and scp-like `[user@]host:path` remotes need
the `ssh` cargo feature. agentfs runs `git-upload-pack` or `git-receive-pack`
over its own SSH session (pure Rust, no OpenSSL or libssh2). A connection to a
host or port other than the push URL's fails closed. A local path containing a
`:` after a `/` is treated as local, as git does, and with the `ssh` feature its
push fails closed.

- **Authentication** uses exactly one of a key file and an ssh-agent. The user is
  the URL's, else `git`.
- `remote.<name>.agentfsSshKey` is an absolute path to a private key, OpenSSH or
  PEM (`RSA`, `EC`, PKCS#8; not DSA). No public key file is needed; a `.pub` file
  is refused with an `auth` failure that says why. A key that cannot be decoded
  is an `auth` failure with nothing sent. A refusal is an `auth` failure naming
  the key's SHA256 fingerprint and the user.
- An encrypted key (OpenSSH, PKCS#8 encrypted, or legacy RSA PEM with AES-128-CBC)
  needs `remote.<name>.agentfsSshKeyPassphrase`, an absolute path to a file
  holding the passphrase (one trailing newline dropped; 64 KiB at most; re-read
  when it changes). A missing or wrong passphrase is an `auth` failure and the
  key is never offered. Other legacy PEM encryption is refused with a hint to
  rewrite the key in OpenSSH format.
- `remote.<name>.agentfsSshAgent` is an absolute path to an ssh-agent's Unix
  socket. `SSH_AUTH_SOCK` is never read: an agent is per remote and explicit.
  Each identity is offered once, in the agent's order, until the server accepts
  one, so sshd's `MaxAuthTries` bounds how many are useful. An unreachable
  socket, an empty agent or every identity refused is an `auth` failure.
- **Host keys** are verified before any authentication against
  `remote.<name>.agentfsKnownHosts`, an absolute path to an OpenSSH known_hosts
  file, required for every SSH remote. The host is looked up as the push URL's
  host, or `[host]:port` on a port other than 22. Plain and hashed names, comma
  lists, `*` and `?` wildcards, `!` negation and `@revoked` are honoured. An
  unknown host, a changed key, a key type the file does not list for the host and
  a revoked key are all refused, the key is never offered, and the push fails as
  `untrusted_host` with the file, the name looked up, the key's SHA256 fingerprint
  and the `ssh-keyscan` command that lists the server's keys. Nothing is ever
  accepted on first use or written back.
- **Host certificates.** An `@cert-authority` line trusts host certificates its
  CA signed for the hosts the line matches. A presented certificate is trusted
  only if it is a host certificate, its CA is on a matching `@cert-authority`
  line and not revoked, the certified key is not revoked, the signature verifies,
  it is within its validity, its principals include the push URL's host (an empty
  list is refused), and it has no critical options. A plain key line never trusts
  a certificate, and an `@cert-authority` line never trusts a plain key. A
  refusal is `untrusted_host` naming the CA's fingerprint.
- Host key types known_hosts lists for the host are asked for first, then every
  other type supported, so known_hosts needs only one of a server's keys.
- Connecting times out after 30 s, and the handshake and every read or write of
  the git command after 5 min without progress. A command that fails is reported
  with its exit status and stderr.

RSA keys depend on a pure-Rust RSA crate with a known timing side-channel advisory
on private-key operations (RUSTSEC-2023-0071); Ed25519 keys are recommended.

## Git LFS transfers

What is stored as LFS, the pointer format and the cache are in
[recording.md](recording.md#large-files-and-lfs). This section covers moving the
objects.

### Endpoints

Endpoints come only from operator config (a tracked `.lfsconfig` is never read),
with git-lfs's precedence:

| Uploads (push) | Downloads (restore) |
|---|---|
| `lfs.pushurl` | |
| `lfs.url` | `lfs.url` |
| `remote.<name>.lfspushurl` | |
| `remote.<name>.lfsurl` | `remote.<name>.lfsurl` |
| derived from `pushurl`, else `url` | derived from `url` |

- An explicit `http(s)` URL is the endpoint as written. A remote URL derives
  `<url>/info/lfs` when it ends in `.git`, else `<url>.git/info/lfs`, as git-lfs
  does (GitHub, GitLab and Gitea serve LFS there).
- A local path or `file://` URL uses git-lfs's standalone-file layout:
  `<git dir>/lfs/objects/aa/bb/<oid>`, which `git lfs pull` in a clone of it
  reads.
- An SSH remote with no explicit endpoint uses the one `git-lfs-authenticate`
  names: agentfs runs it on the git server over its own SSH transport, bound to
  the push URL's host and port, with the remote's known_hosts, key or agent and
  user. Uploads use the push URL's path, downloads `url`'s, which must be on the
  same host and port (else set `lfsurl`). The answer's `href` is the endpoint and
  its `header` goes to batch requests; it is reused until shortly before it
  expires. A refused host is `untrusted_host`, a refused key `auth`, no connection
  `unreachable`, and a non-zero exit or JSON agentfs cannot read `refused`, with a
  hint to set `lfsurl`. There is no fallback to a guessed https URL.
- `git://` remotes derive nothing and need an explicit `lfsurl`.

### Credentials

Credentials are bound to the endpoint's origin (scheme, host and port) and never
sent anywhere else:

1. `remote.<name>.agentfsLfsCredentials` (an absolute path, same format as
   `agentfsCredentials`), if set;
2. else, when the endpoint has the push URL's origin (as GitHub's derived
   endpoint does), `remote.<name>.agentfsCredentials`;
3. else a password in the endpoint URL;
4. else none.

A separate LFS host never sees the git host's credentials, and an `http` endpoint
never gets those of an `https` push URL. For an endpoint `git-lfs-authenticate`
names, its `Authorization` header is the credential. agentfs's `Authorization`
goes to batch requests, and to an action's `href` only when it has the endpoint's
origin and the server gave the action none of its own. Redirects are never
followed. Files are re-read when they change.

### Client

agentfs has its own LFS client (pure Rust HTTP, TLS through OpenSSL and the system
trust store with the `https` feature). It speaks the batch API with the `basic`
transfer only: batches of 100 objects, in sequence, a `PUT` of each object the
server lacks, then `verify` when the server asks; a `GET` for downloads, hashed
while it is written and kept only if it matches. Within a batch up to
`lfs.concurrenttransfers` objects (default 8) move at once. An upload starts no
new object after its first failure and reports that failure; a download keeps
going past an object one server lacks (404) and stops at a failure of the server
itself. Timeouts: 30 s to connect, 5 minutes for a batch or verify request, and
for an object 5 minutes plus its size at 256 KiB/s.

### Resuming

Downloads resume by byte. An object is written into
`<state>/lfs/incomplete/<oid>` under an exclusive lock, so one download of an
object runs at a time. The partial survives failures, commands and restarts; the
next download hashes what it holds and sends `Range: bytes=<n>-`. A `200` starts
again from the first byte; a `416` or a `206` starting elsewhere drops the partial
and asks once for the whole object. A finished object is checked (size and
SHA-256), fsynced and renamed into the cache; a mismatch deletes it (`refused`).
An object is tried up to 3 times when the server cannot be reached, 1 s then 2 s
apart.

Uploads resume by object: an attempt that fails keeps what it finished on the
server, and the batch API skips those objects at the next attempt. Byte-level
upload resume is not supported.

### Upload before push

Before every push attempt, each remote uploads the LFS objects the commits it
lacks reference: blobs a commit adds or modifies at paths in that commit's managed
block that are canonical pointers. Pointer text a workload wrote at an unmanaged
path is ordinary content. Every object must be in the local cache. Only when every
upload succeeds does the git push run; any failure fails the attempt with stage
`lfs` and pushes no ref, with the usual alarm and backoff. A remote whose backlog
references no LFS object never contacts an endpoint, so a `git://` remote without
`lfsurl` keeps pushing until LFS content appears.

There is no per-push budget for LFS bytes: objects are uploaded one by one,
outside the git pack, and an interrupted upload resumes per object.

## Where the tests are

The remote transports and LFS are tested end to end in CI; see
[development.md](development.md).
