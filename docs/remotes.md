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
  a path, `file://`, `http://`, `https://` or SSH URL. Every tree remote, a
  home, a mirror or a patch remote, is reached through the `git` program,
  each call a child process in its own process group, with no system or
  global git configuration ([transport](library/transport.md)). Credentials,
  SSH keys, known_hosts, CA files and proxies are the recording engine's
  keys ([Credentials and transports](#credentials-and-transports)): a
  credential reaches git only through a credential helper scoped to the
  remote's URL, a redirect is never followed, a login over plain `http://`
  is refused, and a file is re-read when it changes. SSH is OpenSSH with
  `-F /dev/null`: `agentfsKnownHosts` the only known hosts, with strict
  host key checking, so the host is checked before any key is offered
  (host certificates by the file's own `@cert-authority` lines);
  `agentfsSshKey` the only identity or `agentfsSshAgent` the only agent;
  a key's passphrase only through `SSH_ASKPASS`; no password or
  keyboard prompt.
- **A section that cannot be pushed to is left out**, never stopping the
  volume. The boot warns `warning: remote <name> is left out: <key> =
  "<value>": <why>` for a bad remote name, a relative credential path, a bad
  `agentfsRootBranch`, `agentfsForkRemote = true` (forks' remotes are not
  built on tree volumes), an `agentfsPush` other than `branch` (a tree
  volume pushes every commit, so a remote limited to checkpoints is not
  pushed to), a URL with a password or an `http(s)` URL with a user (a
  token belongs in `agentfsCredentials`), a proxy with a user or password,
  an `https://` or SOCKS proxy (a bad `http.proxy` leaves out every
  remote), or a URL or credential the transport refuses, a protocol the
  `git` program is not let serve (`git://`) among them. The URL and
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
| `P rows/volume`, `P rows/trees/fork/<n>`, `P rows/clients/<tree>`, `P rows/patches`, `P rows/branch` | the volume's rows, each a chain of event commits; `rows/patches` is the patch queue's verdicts, one `PatchJudged`, `QueueStopped` or `QueueCleared` commit each, which a producer fetches to learn them ([patches](patches.md#refs-status-and-the-patch-remote)); `rows/branch` is the [files branch](branches.md)'s record | create or fast-forward |
| `N verify`, `N verify-evidence` | the notes on saves history could not check ([trees](trees.md#when-history-cannot-check-a-save)) | create or fast-forward |
| `P diverged/root/<found>`, `P diverged/rows/<row>/<found>`, `N diverged/verify/<found>`, `N diverged/verify-evidence/<found>` | this volume's value of a ref another writer moved to `<found>` ([A diverged ref](#a-diverged-ref)) | create or fast-forward |
| `refs/heads/<agentfsRootBranch>` | the root again, where the key is set ([The published branch](#the-published-branch)) | create or fast-forward |
| `P line` | a home's line: the one ref every write to the home moves, naming its hold and tips ([Homes](#homes)) | leased |
| `P fenced/<hold>/<ref>`, `P fenced/<hold>/collisions/<tree>/<loser>` | on a home, the values a writer that no longer held the line had and the line lacked ([Homes](#homes)) | create or fast-forward |
| `P steps/<writer>/history`, `P steps/<writer>/files` | parts of a push sent ahead of it, where the remote has a largest push ([A remote's largest push](#a-remotes-largest-push)); `<writer>` is a home's hold, or `mirror`. No history: nothing reads them | moved anywhere, leased |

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
so a checkout of the branch shows that layout, not the files (a branch of
plain files is a [files branch](branches.md)); read a file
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

- **A stale ref lock** on a remote, which only a receive-pack killed inside
  its ref update leaves, refuses every write of that ref (`File exists`):
  the attempt fails labelled `ref_locked`
  ([runbooks/stuck-pushes.md](runbooks/stuck-pushes.md#a-tree-volumes-remotes)).
  At a stop agentfs leaves none on a path remote, whose push runs to its
  end; a host or mount killed inside a push to a path remote can, because
  the remote's receive-pack runs beside it and dies with it. agentfs removes
  none: an operator does, or the chart's git server at its start.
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
- **Attempts start an interval apart**, one connection at a time
  ([below](#how-often-a-remote-is-synced)); a retry is never sooner than
  the interval either, so with one over the schedule's wait it is the
  interval that counts.
- Network timeouts are the recording engine's: 30 s to connect, 5 min for a
  stalled transfer.

An attempt lists the prefix and the published branch, then judges each
carried ref: an absent one is created (a collision ref) or sent; one equal
to the volume's value is left; one the volume's history reaches is moved
forward. Any other commit found under the prefix is read for its owner
(next section): another volume's ends the attempt with nothing sent;
otherwise each such ref is saved under `diverged/` instead. The rest go in
one push, each ref a plain fast-forward (a collision ref expected absent),
and each ref's result is read by listing the remote again, never from
git's text: a ref that holds
its value landed; one another writer moved meanwhile fails the attempt
(`non_fast_forward`), retried on the schedule; any other was refused, with
what the push said.

### How often a remote is synced

Saving and syncing are separate: a save is recorded on the volume whatever
its remotes do, and each remote is synced on its own interval,
`remote.<name>.agentfsPushInterval`, the least time between the starts of
two syncs. After a quiet interval the next change goes at once; changes that
come sooner wait for the interval's end and go together.

| | A mirrored remote | A [home](#homes) |
|---|---|---|
| Not set | one minute | after every change |
| `0` | after every change | after every change |
| At a stop or a move | sent at once, one attempt within the push grace | sent at once; the volume leaves only once the home has everything |
| Changes since the last sync are | on the volume alone | on this node alone, lost with it |

```
[remote "origin"]
	url = https://git.example.com/acme/history.git
	agentfsPushInterval = 5m
```

- **A changed interval applies at the volume's next start**, as every key of
  a remote does. Each start syncs at once: the last sync's time is not kept.
- **A [files branch](branches.md) follows its remote's interval**, counted
  apart from the history's: a publish of saves waits for it, and one that
  answers a merge goes at once. A stop publishes nothing there: saves that
  wait for the interval are in the history, and reach the branch at the next
  start.
- **A home that cannot be reached**, or answers that it is not open yet, is
  asked again 15 s after each try ends, however long it stays away: until it
  answers, what the node recorded since is lost with the node. A try the home
  never answers ends at the network timeouts above. One that answers and
  refuses is asked again on the retry schedule, and so is a write that failed
  just before the home came back (60 s). Neither waits for the remote's
  interval, and both are asked at once each time the kubelet asks for a pod's
  volume to start or to leave; one that lost writes is sent them again at
  once. A pod that leaves waits for its home's answers.
- **A mirror of a remote-backed volume** is sent only what the home holds, so
  it trails by the home's interval too.
- **On a forge that limits pushes**, set one that every volume of the
  repository fits in together. GitHub asks for at most 6 pushes a minute per
  repository ([its limits](https://docs.github.com/en/repositories/creating-and-managing-repositories/repository-limits)):
  one volume with a files branch makes two a minute at `1m`.
  A home sends every change unless it is given an interval, so a busy volume
  goes over that. In a run by hand GitHub took at least 36 pushes in a minute
  from one volume without refusing any, which is no promise that it always
  will.
- **An interval on a home makes [live patches](patches.md#live-patches) miss
  more often**: a producer builds one on the root the home shows, which
  trails the files by up to the interval, and one built on an older root is
  held `moved`.

### A remote's largest file

`remote.<name>.agentfsMaxBlobSize` is the largest file a remote takes, such
as `100m` for GitHub, which refuses a push that holds a larger one
([its limits](https://docs.github.com/en/repositories/working-with-files/managing-large-files/about-large-files-on-github)).
What it does depends on what the remote is to the volume:

- **On a volume's [home](#homes) no larger file is recorded.** A file once
  recorded is in history for good, and the home would refuse every later
  push, so the volume could never move or stop. The call that would make a
  recorded file larger answers `EFBIG` ("File too large") and changes
  nothing: a write, an append, a `truncate`, and a `rename` or `mv` of an
  untracked file onto a recorded name. Programs that hold one file open are
  counted together, as the longest file their closes could leave in any
  order, so a write can be refused that one order would have let fit. A [patch](patches.md) that writes such a file
  is held `too_large`.
- **On a mirrored remote it does nothing**, and saves go on. A larger file
  has the remote refuse every push from then on, each logged as `tree
  PushFailed` or `tree PushRefused`, until its history no longer holds the
  file.
- **A database group is not counted**, whatever its size: history keeps it in
  pieces of 4 KiB ([trees](trees.md#members-and-points)). An untracked file
  is not either.
- **A file already larger when the key is set** can be read, cut to the limit
  or less, and removed. It takes no other change.
- **`agentfs patch apply` does not judge it**: run by hand on a stopped
  volume, it does not know the volume's home. Let the next start of a
  remote-backed volume run its queue instead.
- **What two forks add to one file is not counted together**: a landing that
  joins both sides' lines can pass the limit. Set it a little under what the
  remote takes where forks add to files near it.

Unset, no size is refused. The chart `agentfs-remote` sets it to 100 MB for a
repository on github.com, unless its values give one ([helm](helm.md#remotes)).

### A remote's largest push

`remote.<name>.agentfsMaxPushSize` is the most a remote takes in one push,
such as `1500m` for GitHub, whose limit is 2 GB
([its limits](https://docs.github.com/en/get-started/using-git/troubleshooting-the-2-gb-push-limit))
and which refuses a larger push only once it has arrived, with an HTTP 500
that reads like an outage. It works the same on a home and on a mirror.

With it set, each push is measured before it is sent, as the git pack it
would be. One over the limit goes in steps, each a push of its own within the
limit:

- **The oldest commits first**, as many as fit, under `P steps/<writer>/history`.
- **A commit too large by itself, by its files**: the first of them, as many
  as fit, under `P steps/<writer>/files`, then the next. A file too large to go
  alone is passed over; it goes with its commit, as its difference from a
  version the remote holds where there is one.
- **Then the push itself**, now small, since the remote holds the rest. Only
  it moves the volume's own refs, all together, so a reader of the remote
  never sees half a push, and a home's `line` moves once.

A push cut short goes on from the steps that landed. What the steps' refs hold
is the volume's history, so they cost the remote no space once the push has
landed. The commits and trees that gather those parts are not saves: they
carry no trailers, and nothing reads them. A mirror's two refs are used again
by its next large push; on a home each pod has its own two, which stay until
an operator removes them
([runbook](runbooks/home-server.md#resolving-saves)). A prefix that holds only
steps counts as free, so a create cut short goes on.

- **What cannot be cut**: a commit still over the limit once every file that
  fits is on the remote: a new file larger than the limit, or directories
  alone. The push fails as `too_large`, naming the largest file left, and is
  tried again on the retry schedule. A home that sets the
  [largest file](#a-remotes-largest-file) below this one never meets it by a
  file.
- **Not in steps**: a patch a producer submits, a take of the line by a host
  that has not fetched the home's history yet, which sends that one commit,
  and what goes to a [files branch](branches.md). The contents of a files
  branch are mostly on the remote already, with the root; a publish still over
  the host's own limit is refused by the host.
- **What it costs**: a few short `git` calls before each push. A push whose
  files add up to over half the limit is packed once more, to measure it, and
  each step up to a few times.

Unset, nothing is measured. The chart `agentfs-remote` sets it to 1.5 GB for a
repository on github.com, unless its values give one ([helm](helm.md#remotes)).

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
store or the remote's kept repository, `<state>/replication/<remote>.git`,
when either holds the commit, else fetched alone, at depth 1, into the kept
repository, never into the volume's store. Each commit's owner is read once
per run.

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
every attempt is cancelled: one not started sends nothing, a network call is
killed with its process group, and a push to a local path or `file://`
remote runs to its end, waited for up to 10 s more, because a push killed
inside its ref update leaves a ref lock
([runbooks/stuck-pushes.md](runbooks/stuck-pushes.md#a-tree-volumes-remotes)).
Each remote's result is printed:

```text
final push: origin: pushed
final push: backup: failed: unreachable: ...
```

The outcomes are `pushed`, `pushed, with refs diverged or refused`, `held by
volume <uuid>`, `failed: <kind>: <message>`, `nothing to push: the remote
holds what is built`, `not attempted within the push grace`, `cancelled at
the push grace's end; no ref was moved`, `still running at the push grace's
end; abandoned`, `still updating the local remote 10s after the push
grace's end; left to run to its end` and
`skipped (stopped without a last push)`. The last is every remote's line
at a stop with no grace, whatever its mirror was doing: `--push-grace 0`,
or a start refused after the volume was staged (a fork key already ended,
a fork taken, for two); a library caller that drops its `Domains` without
`stop_mirrors` gets it too. No last attempt is made, but a mirror runs
from the stage, so an attempt may have begun before the stop. The stop
cancels it as at any stop: one not started sends nothing, a local
update runs to its end, waited for at most 10 s, and a network call is
killed with its process group. A view refused for a credential under its mount point is
refused before the volume is staged: `mount` starts no mirror, attempts no
push and prints no `final push:` line. A stop takes at most the last build, plus
`--push-grace`, plus 10 s; a pod's `terminationGracePeriodSeconds` should
exceed it.

### Homes

A remote-backed volume ([csi](csi.md#15-remote-backed-volumes)) has one
remote that is its **home**: `agentfs init --home <remote>` makes the volume
there, and `agentfs host --home <remote>` hosts a node's cache of it
([configuration](configuration.md#commands)). Its history lives on the
home; a node holds only a cache, under the CSI node plugin's node state.

**Rule L.** One ref under the prefix, **`line`**, coordinates every node: a
commit of agentfs with the empty tree that names the volume's id, its kind
(`create`, `take`, `stage` or `release`), its state (`held` or
`released`), the pod uid holding it (its **hold**), the value it replaced
and each carried tip (root, `rows/*`, `collisions/*`, the verify notes),
each an `Agentfs-Line-*` trailer. Every write to the home moves `line`,
leased at the value the writer last landed: the home's compare-and-swap is
the lock. A take's one parent is the value it replaced, so a take is built
from a line read at depth 1; a stage's and a release's parents are its tips.
A cache is laid out from a landed take's tips, never from the refs a
listing shows, so a push in flight cannot tear what a node reads.

- **One atomic push per write**, run by the `git` program: `git push
  --atomic --porcelain` with explicit refspecs: `line` leased with
  `--force-with-lease=<its ref>:<value>` (absent at the create), each tip sent
  plain, as a fast-forward, and each ref it creates expected absent. The
  home applies all of them or none, and its compare-and-swap of `line` is
  the lock. Each line value is recorded in the cache's
  phase record before it is sent, and at most one is pending: a write whose
  result is unknown (a lost reply, a refusal) is judged by reading `line`
  back (`tree HomeWriteUnresolved`), never sent again blindly, so one write
  is one line value. Whether it landed is never read from git's text.
  Where the home has a [largest push](#a-remotes-largest-push), parts of a
  larger write go ahead of it under `steps/<hold>/`. They are not a write to
  the home: no line names them, and what only they hold is not on it.
- **A take needs a grant.** Only the CSI node plugin's NodePublish of a pod
  makes one: the plugin sends the host `publish`, and the host takes the
  line for that pod's uid, leased at the value it read. A take of a line
  another pod still holds (a forced move, after a node's death) saves that
  value under `fenced/<its hold>/line`, so it is never lost.
- **A home that lost writes is brought forward.** One whose `line` is an
  older value of this very hold went back on what it had confirmed: a power
  cut, a restored disk. Only this host writes as its hold, so it is not a
  takeover. The host goes on from that value and sends again every tip its
  cache holds (`tree HomeBehind`), never the write it had pending, which was
  leased at a value the home no longer holds. A tip the home holds at an
  older commit moves forward; only one with commits of its own keeps them, and
  this volume's value goes to `diverged/<ref>/<found>`, or, where a save this
  value does not follow is there already, to one named by that save. What the home lost of a volume whose pod is gone is not found
  this way ([runbook](runbooks/stuck-pushes.md#a-home-that-lost-writes)).
- **A writer that no longer holds the line is fenced.** A write that finds
  `line` written by another hold lands nothing (`tree HomeOvertaken`). The
  cache is fenced: what it recorded that the line lacks is saved under
  `fenced/<hold>/<ref>` (a collision under
  `fenced/<hold>/collisions/<tree>/<loser>`), named by its own hold, so two
  old writers never meet (`tree PushFenced`). It goes on recording, each
  new record saved the same way, until its pod's view is closed
  ([runbooks/divergence.md](runbooks/divergence.md#a-dead-nodes-tail)).
- **The other mirrors trail the home.** A remote-backed volume's other
  remotes are sent only values at or before the last stage or release that
  landed on the line, and nothing once the cache is fenced (`tree
  MirrorHeldBack: <remote>: held back: ...`). The home is never one of the
  mirrors. The cost: while the home is unreachable the mirrors wait with it.
  A [files branch](branches.md#on-a-remote-backed-volume) waits the same way,
  on the home's repository too.
- **The create** pushes the volume's tips and a released `line` naming
  them, every ref expected absent. A prefix whose line names the create's
  own volume id is adopted (`home adopted <id>`): `init --volume-id` fixes
  the id, and the CSI driver derives it from the CreateVolume request, so a
  retry on any node adopts what its first try made. A prefix of another id
  is refused with nothing sent. Give each volume a name of its own on a
  home (the class's `{pvName}`).
- **A home must advertise `atomic`** and accept leased updates of `line`
  that are not fast-forwards. `git receive-pack` does unless
  `receive.advertiseAtomic` is false or `receive.denyNonFastForwards` is
  set; a home that does not advertise `atomic` is refused at create. A
  home is reached as any tree remote is ([Which remotes a tree volume
  mirrors](#which-remotes-a-tree-volume-mirrors)): over HTTP(S) its
  credentials file is handed to git only through a credential helper
  scoped to the home's URL, a home that redirects is refused
  (`redirected`), and a login over plain `http://` is refused; over SSH by
  OpenSSH with the remote's own key and known hosts.
- **Publish lays the cache out.** The host reads `line`, takes it for the
  pod, fetches the take's tips with their full history, lays the cache out,
  stages the volume for the pod (`VolumeStaged`), runs the patch queue, and
  serves once its stage lands on the line. Until then it answers
  `unavailable` and the kubelet asks again. The history is whole: a
  restore, a revert or a patch reaches commits made before the move.
  Counters the journal hands out continue past the highest the line's
  history carries.
- **Unpublish settles.** The host closes the views, waits until every
  record is built, and writes a release: the line `released` with every
  recorded change, in one push. It answers `aborted` until the release
  lands, with no deadline, retrying a failing home as a serving host does. Then
  the followers get their last push within `--push-grace`, the cache is
  kept on the node, settled (`tree CacheKept`), and the host exits 0; a
  cache settled before its lay-out finished has nothing to reopen and is
  removed. A
  later publish on that node reopens it with nothing fetched while the
  line is still the one it released, else lays it out over its kept
  history, fetching only the difference; it is removed once no PV names
  the volume (`agentfs evict`, [csi](csi.md#15-remote-backed-volumes)). Only `unpublish` releases the line: a
  host's end of input or a signal leaves the record and the line for the
  next host, which resumes from the record.
- **Forks do not move.** A leaving cache with a fork that is not dropped
  does not release the line (`tree HomeForksLive`), so the cache, which
  alone holds the fork's unlanded changes, is kept
  ([runbook](runbooks/stuck-pushes.md#a-fork-that-keeps-a-stop-from-settling)).
  A lay-out from a line that carries a fork row not dropped (left by a pod
  moved off without its stop) leaves that row out, and the volume starts.
- **The figures.** `agentfs.home.unsettled_age{remote}` is the seconds since
  the home stopped holding every change the cache recorded, 0 once a stage
  or release lands ([telemetry](telemetry.md#metrics)); alert
  `AgentfsHomeUnsettled` and
  [runbooks/stuck-pushes.md](runbooks/stuck-pushes.md#homes). Beside it,
  `agentfs.home.fenced_saves` counts fenced saves, `agentfs.home.stops_refused{reason}`
  a leaving cache's waits, `agentfs.home.forks_left` the forks the lay-out
  left on the home, `agentfs.home.ref_locked` writes a stale ref lock
  refused, and `agentfs.home.writes_lost` how often the home was found to
  have lost writes. `agentfs.host.phase_age` and `agentfs.host.step_age` say where the
  host stands and what it waits for
  ([telemetry](telemetry.md#a-hosts-phase-and-step)).

**What the protocol holds.** Six invariants, each checked after every step
of the home protocol's model on the real `git` program
(`crates/agentfs-model/src/home/check.rs`, with planted mutants that each
must break one; the rules are H1 to H4 of the
[rules ledger](target-architecture/rules-ledger.md#14-homes)):

| | Invariant | Held by |
|---|---|---|
| I1 | One writer on the line: each `line` value names the one before it, and only a take changes the hold | the home's compare-and-swap of `line` in one atomic push; no write omits `line` (parts sent ahead under `steps/` are none); one pending at a time, each built from a landed value; on the chart's git server, its `pre-receive` hook too |
| I2 | Nothing reaches a follower (a mirror, the published branch) that the home did not take | followers are sent only landed values, and never hold a stop |
| I3 | A planned stop never frees the node before the home holds everything (the owner, 2026-12-07, an absolute requirement) | `settled` only from a landed release whose tips are the cache's, or an overtaken, built cache the line reaches; the NodeUnpublish table ([csi](csi.md#15-remote-backed-volumes)) |
| I4 | Recording is never lost silently: every recorded commit is reached from `line`, `fenced/` or `diverged/`, or is in a cache not being removed | a cache is removed only once settled, or fenced with its view closed and saved; saves alarm until an operator resolves them. A dead node's unpushed tail is the one loss |
| I5 | A cache writes only to its identity's home, as its volume | one parser of the identity; a login names its volume, checked at NodePublish; a take refuses a line of another id |
| I6 | Only a granted pod takes | a take grant is minted only from a Publish or an operator's command; Kubernetes attaches a handle to one node at a time |

### Ref watch

A served volume hears that its patch remote's inbox moved from the
remote's **ref watch** ([live patches](patches.md#live-patches)). Git's
smart HTTP has no way to wait for a ref change, so the watch is two HTTP
standards on a URL of its own: a remote at `https://host/<path>` serves
it at `https://host/watch/<path>`.

- `GET` answers the remote's ref list, one `<oid> <ref>` line each, with
  an `ETag`. A request whose `If-None-Match` is the current tag
  (RFC 9110), with `Prefer: wait=<s>` (RFC 7240), is held until the refs
  change or the wait ends, then answered `304`. A host asks for 240 s, the
  most the CSI chart's git server holds a request.
- The host holds one request at a time per served volume, with the
  remote's own login (`agentfsCredentials`, only over `https://`), its CA
  file (`agentfsCAInfo`, else the system's roots) and its proxy. Each
  request carries the last list's tag, so the watch is level-triggered: a
  change the server missed is answered by the next request. A change of
  the inbox refs is one live run, which fetches the inbox first; the first
  answer is one too, for patches pushed before the watch began.
- A busy answer (`503` or `429`) logs `tree PatchWatchFailed: remote=<r>:
  the remote's watch is busy (<status>)[, retry after <n>s]; asked again
  in <n>s` and is asked again after its `Retry-After` in seconds, at most
  60 s; with none (or an HTTP date), after the backoff below.
- A failed request (unreachable, the login refused, any other server
  error) logs `tree PatchWatchFailed: remote=<r>: <why>; asked again in
  <n>s` and is asked again after a backoff, 1 s doubled to 60 s; the next
  request binds the watch again, so a rotated `agentfsCAInfo` is read
  anew. A `404` (no repository there yet, or a forge with no watch, which
  the host cannot tell apart) logs `tree PatchWatch: remote=<r>: the
  remote's watch answered 404 ...` once and is asked again on the same
  backoff. A remote that answers `405` or `501`, or one that is not
  `http(s)://`, offers no watch: `tree PatchWatch: remote=<r>: the remote
  offers no ref watch: its live patches land at the next start`, once.
- A redirect is never followed (it is a failed request), so the login
  never goes to another URL, and an `https://` watch never leaves `https`.
  Like every remote's traffic, the watch reads its proxy from git's keys
  only, never from proxy environment variables
  ([proxies](#proxies)).
- An `https://` watch needs the binary's `https` feature (OpenSSL), which
  the image builds; without it, the line says `this build has no TLS for
  the ref watch`.

The CSI chart's git server serves the watch from its admin service behind
nginx: `/watch/git/<install>/<id>.git` for the volume's writers and
`/watch/inbox/<install>/<id>.git` for its producers, each checked against
the same login file as `/git/` and `/inbox/`. Its `post-receive` hook
wakes every request held on the repository once git has moved the refs;
a held request takes no git process, and the requests one notice wakes
share one read of the refs, answered once the disk is synced ([helm](helm.md#the-git-server)). It holds at
most 1,024 requests at once, and nginx at most 4 per login and 16 per
repository; a request over either is answered `503` (with `Retry-After`
from the admin service), which the host retries after that wait, else
after its backoff.

### The log lines

Until alarms are built for tree volumes, each mirror prints a stderr line
when an attempt's result differs from the last one's in what an operator
sees (another outcome, a new divergence or refusal), never at every
attempt:

| Line | Means |
|---|---|
| `tree PushFailed: <remote>: <label>: <message>; retry in <delay>` | No result; `label` says what the remote's answer said went wrong, for an alarm, never a verdict: `unreachable`, `auth`, `untrusted_host`, `redirected`, `non_fast_forward`, `hook_refused`, `ref_locked`, `too_large` or `local` (`no_atomic`, `swap_lost` and `atomic_failed` are a home's) |
| `tree PushDiverged: <remote>: <ref> holds <found>; saved as <save>` | Another writer moved `<ref>` ([A diverged ref](#a-diverged-ref)); `; left as it is` for one only reported |
| `tree PushFenced: <home>: another start holds the volume's line; <n> value(s) it lacks are saved under fenced/` | A home's writer [no longer holds the line](#homes) |
| `tree HomeLanded: <volume>: the home <home>'s line is <kind> at <value>` | A home's take, stage or release landed on its `line` ([Homes](#homes)) |
| `tree HomeUnreachable`, `tree HomeWriteUnresolved`, `tree HomeRetry`, `tree HomeRefLocked`, `tree HomeBehind`, `tree HomeOvertaken`, `tree HomeForksLive` | A home's write did not land, or was lost, and why ([runbooks/stuck-pushes.md](runbooks/stuck-pushes.md#homes)) |
| `tree PushRefused: <remote>: <ref>: <message>` | The remote refused that ref: a hook, a protected branch. Only a smart HTTP or SSH server refuses: a path or `file://` remote runs no hooks ([how a push is made](#the-layout-on-a-remote)). A home's published branch refused or not reached reads `<ref>: <kind>: <message>; the line holds every value; ...` |
| `tree MirrorHeldBack: <remote>: held back: <why>` | A remote-backed volume's other mirror is sent nothing more: its home found this hold fenced ([Homes](#homes)) |
| `tree PushHeldBy: <remote>: <ref> holds volume <uuid>'s history; nothing is pushed there` | [Held by another volume](#held-by-another-volume) |
| `tree PushSettled: <remote>: held through <point>` | The remote holds the root again, after any of the others |

### What tree volumes' pushes do not do

- **Not built**, each logged at boot as `not built: <key> (push)` or
  `(lfs)` where a key asks for it: `agentfsPush = changeLine` and fork remotes (`agentfsForkRemote`), both
  left out, `agentfs.pushInterval` (a tree volume's interval is each remote's
  own, [above](#how-often-a-remote-is-synced)), `agentfs.forkRefs`, LFS. `agentfs push` and
  `agentfs status` refuse a tree volume, and there is no operator lease push
  that replaces a diverged ref: an operator repairs one with the host's own
  tools ([runbooks/divergence.md](runbooks/divergence.md#tree-volumes)).
- **No push state on disk.** Every attempt judges from what the remote
  answers. While a ref is diverged, every due attempt costs one more
  connection; while a remote is held, each boot reads the holder once.
- **A shared remote's refs grow.** Each connection lists every ref the
  remote holds, and collision refs are never deleted, so a remote shared by
  many volumes costs more per attempt over time, and so do the two step refs
  each pod leaves on a home with a
  [largest push](#a-remotes-largest-push). A forge's rate limit is
  met as `PushFailed` and the retry schedule.
- **One pack per push**, or per step of one. agentfs never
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
- The recording engine's HTTPS needs the `https` cargo feature (OpenSSL);
  tree volumes' remotes need none.

`remote.<name>.agentfsCAInfo` is an absolute path to a PEM file of the CAs a
tree remote's server certificate is checked against, in place of the
system's: a home's, a mirror's or the patch remote's. Its `git` gets it as
`http.<url>.sslCAInfo` through its environment, read at each call, so a
rotated file is used at the next push or fetch. It travels with
`agentfsCredentials` and is refused under the tree as they are.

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
