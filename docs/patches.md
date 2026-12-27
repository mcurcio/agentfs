# Patches

Change a volume's files from outside it: queue a patch, and the volume's
next start lands it before any view serves the tree. Producers are iac, an
operator or CI. A patch is landed like a fork's change: the workload's
edits to the same files are kept unless they touch the same lines. A
[live patch](#live-patches), which its producer asks to land now, lands
while the volume serves, only into the root it was written against. This
page is what the patch queue does and what it promises. The procedures for
when it holds or stops are in the runbook
[the patch queue](runbooks/patch-queue.md); every key is in the
[configuration reference](configuration.md).

```sh
# In the producer's git repository (its remote and credentials are used):
agentfs patch submit --volume demo --put config/app.yaml=./app.yaml -m "Raise the limit"
agentfs patch submit --volume demo HEAD          # a commit in the volume's layout

# On the volume (STATE its state area):
agentfs --state "$STATE" patch status            # the queue as the last run left it
agentfs --state "$STATE" patch apply             # with the volume stopped
```

## What a patch is

A patch is one commit in the volume's layout (`files/<aa>/<bb>/<path>`, as
history keeps a file; [trees](trees.md)) whose one parent is a commit of
the root's line: the head it was written against. The producer pushes it
to `refs/agentfs/<volume>/v0/inbox/<n>` on the volume's patch remote. `<n>`
is ten zero-padded digits from `0000000001`. Any other name under `inbox/`
is left out. A patch may change at most 131,072 paths, only files and
symbolic links under `files/` and directories under `dirs/`; modes and
owners come from the parent. A file in a directory the tree lacks needs no
`dirs/` entry (a git tree holds none, and `patch submit` writes none): the
patch makes each missing directory when it lands, mode `0755`, owned as
the directory above it. A file under a path the tree, or the patch, holds
as a file is held `unsupported`, naming that path.

The volume fetches its inbox into `<state>/inbox.git`, a bare repository
that shares `history.git`'s objects and never writes it. A producer can
also push there directly, through
[`agentfs serve-git`](#serving-the-queue-over-git).

## Submitting

`agentfs patch submit` runs in the producer's own git repository and
drives the producer's `git`, so its remote, credential helpers and SSH
setup apply. Plain git works too: push a commit in the layout to the next
inbox number. The command:

1. fetches the root's head as the remote holds it,
   `refs/agentfs/<volume>/v0/root` (or takes `--on REV`);
2. lists `inbox/*` on the remote;
3. builds one commit on that head from `--put PATH=FILE` and
   `--delete PATH` (`-m` the message, the producer's git identity the
   author), or takes a given commit `TIP` and squashes it onto its merge
   base with the head, keeping its author and message. `--barrier` adds
   the trailer `Agentfs-Barrier: yes`, and `--live` the trailer
   `Agentfs-Land: live` ([live patches](#live-patches)). A path history
   keys (a database group's member) is refused;
4. pushes to the number one past the highest listed with
   `git push --force-with-lease=<ref>:`, which creates the ref only if it
   does not exist. A submitter that loses a race tries the next number, up
   to 10 times, whether git or the remote refused the lost lease;
5. prints `queued <n>`, the number in ten digits (`queued 0000000003`).

Every message it prints drops the user and token of each URL in it
(`http://iac:<token>@host/` reads `http://host/`).

To fix a queued patch, `--replace N` pushes the new commit over `inbox/N`
and `--skip N` replaces it with an empty commit, so the queue moves on.
Both are leased on the commit the remote listed, and both also fill a
**gap**, a number below the highest listed that the remote does not have,
leased on its absence. A number at or above the next free one is refused
(`patch <n> is not queued on <remote> and is no gap`).

## A patch from a directory

`patch submit --dir DIR` builds one patch that makes the tree's files
match a directory: how a volume is seeded from data that already exists,
and how a later copy of that data sends only what changed.

```sh
agentfs patch submit --volume demo --dir /data/home \
  --exclude ./exclude --attributes ./attributes -m "Seed from /data/home"
```

- Every file and link under DIR the volume's rules record is written,
  executable or not as the owner's execute bit says. Every file and link
  of the base that DIR lacks is removed. A file the base already holds is
  written even where the rules would leave a new one out, as git keeps a
  tracked file it now ignores.
- The rules are the volume's own: give `--exclude` and `--attributes` the
  same text as its `info/exclude` and `info/attributes` (on a CSI volume,
  the claim's `exclude` and `attributes`, with the `sqlite` default). They
  are read as the volume reads them, and no `.gitignore` in DIR is.
- Left out, each named on stderr as `left out <path>: <why>` (a
  directory once, with a trailing `/`): a path the rules keep untracked,
  a database group's member, a git directory and everything in it, a
  special file, a name that is not UTF-8 or holds a newline. A patch
  writes none of these. Copy them through a view once the patch has
  landed, if the workload needs them.
- An empty directory is not written: a patch makes the directories its
  files need.
- Bytes go into the producer's repository through `git hash-object`, one
  file at a time; the patch is one commit on the head, so a second run
  against the new head changes only what differs.

A seed is one patch, so it is bound by the path limit above. Its landing
reads one blob at a time ([landing a patch](#landing-a-patch)), so its
size in bytes does not bound it.

## When it runs

Patches land at a start with nothing attached. Only a
[live patch](#live-patches) lands while a view serves the volume (see
[guarantees](guarantees.md)).

- **At boot**: `agentfs mount` and `agentfs host` (which the CSI driver
  starts) run the queue after any integration a crash left open is
  finished and before any view is bound. The run never fails the boot: a
  run that cannot record is one line, and the queue counts as blocked.
- **`agentfs patch apply`** runs it on a volume nothing serves; it exits 75
  while another process holds the volume. `--no-fetch` runs with what the
  inbox holds. It exits 1 when this run held a patch or stopped.

A run goes in this order:

1. finish each integration a crash left open;
2. fetch `inbox/*` from the patch remote. The remote must list its inbox
   within `agentfs.patchFetchTimeout` (default 30s; `0` or `off` skips the
   fetch). A listing that has not answered by a third of it is asked again
   beside it on a connection of its own, at most three at once, and the
   first answer wins, so one lost connection does not spend the timeout;
   the patches it lists are then fetched with no time limit, only
   the stall limits of every remote call (nothing moving for 5 minutes),
   so a large patch, a seed from a directory above all, is fetched whole
   however long it takes. `agentfs patch apply` and the start of a
   remote-backed volume wait for it. Any other volume's start waits at most
   30 s in all, the transfer included, since no remote may keep it from
   serving; it then serves and fetches beside its programs, and what comes
   lands at the next start, or at once if it is a live patch. A stop
   cancels a running fetch. A failure logs `tree PatchFetchFailed` and the
   run goes on with what the inbox already holds. A volume that serves then
   fetches again, 5 s after a failure and up to 10 minutes apart, until the
   remote answers; until then the queue counts as blocked
   (`agentfs.patch.blocked`), as patches may wait there unseen;
3. land what is queued in the volume, so the root is the tree's state;
4. finish each patch fork a crash left open (below);
5. judge the inbox in number order from 1, recording each verdict on
   `refs/agentfs/patches` before the next patch is judged.

## Landing a patch

Each patch is taken as a keyed fork of the root, `patch/<n>/<tip>`, made
at its parent ([forks made at a commit](trees.md#forks-made-at-a-commit)).
Its change is written there as one Apply step (`Apply by <writer>`,
trailer `Agentfs-Source: patch <n> <tip>`;
[the Apply step](trees.md#the-apply-step)), the writer being the
integrator's client `patches`. The step reads the patch's files one blob
at a time into its journal records, so the memory a landing takes does
not grow with the patch's bytes. A fork made at the root's head with
nothing in it the crossing rules take out lands as a fast-forward, its
commit the root's next, with no line judged: the take walks the two
commits and reads only what differs ([takes](trees.md#takes)). What a
landing holds beyond the tree's own state grows with the patch's files,
about 1.7 KiB for each file it adds or edits while its commit is built,
and with the tree in one place: the build of the patch's new fork, whose
first entry moves every object of the tree and whose checkout lays out
every file, about 105 bytes a file of the tree. Those figures count the
process's Rust heap; libgit2's own allocations and the `git` children a
build starts are counted only by the container figures. A patch still
reads as one only with at most 131,072 paths ([serving the
queue](#serving-the-queue-over-git)), and each of its records fits the
journal's 96 MiB frame ([the journal](trees.md#the-journal)). The figures,
the whole landing's among them, are in
[performance](performance.md#landing-a-patch). History does not copy the patch's author:
it is the tip commit's, in `<state>/inbox.git` and on the patch remote. The fork then lands in the root by the fork rules: lines the
workload changed since the parent are kept beside the patch's, and the
same lines changed on both sides are a collision.

There is no merge driver: a `merge=<driver>` in the operator's
`info/attributes` is logged at boot as not built.

## Verdicts

A patch that cannot land whole is held, nothing of it written to the
root, and the queue goes on. A held patch is never judged again for its
tip: the producer fixes it with `--replace N` or `--skip N`.

| Verdict | When | Effect |
|---|---|---|
| landed | the fork landed; the row names the root's commit that brought it | done |
| held `conflict` | the fork's change collided; the paths are listed, and its change is kept under `refs/collisions/root/<loser>`, named by the losing commit (the `tree Collision` line). Also a fork a crash left before its change was written that then took the root's later lines: nothing is written over them, no paths | held, the queue goes on |
| held `parent_not_in_history` | the parent is not on the root's line | held |
| held `merge_commit` | more than one parent | held |
| held `too_large` | more than 131,072 paths, or a file larger than the volume's home takes, which is named ([a remote's largest file](remotes.md#a-remotes-largest-file)) | held |
| held `unsupported` | no parent, a path outside the layout or keyed, a mode no file has, an untracked path or a database group's member | held |
| held `moved` | a [live patch](#live-patches) whose parent was not the root's head when it was taken; the row names the head it found | held, nothing written, the queue goes on |
| held `not_fast_forward` | a live patch whose parent was the root's head, but whose change is not a fast-forward of it: its fork took a sync at its start (the root held a nested repository's lock, such as `r/.git/index.lock`); the paths that stand between are listed | held, nothing written, the queue goes on |
| held `not_live` | a live patch on a volume that takes none (`agentfs.livePatches` unset or `false`) | held, nothing written, the queue goes on |
| held `not_judged` | `agentfs.patchAccept` is `approval` or `command`, which are not built | judged again at every run |
| waiting | an earlier barrier patch is held | judged again at every run |
| duplicate | an earlier number holds the same commit | done, nothing written |
| skipped | it changes nothing | done |

A run **stops** at a **gap** (a number missing below a higher queued one)
or a **failure** (the queue could not land what the volume held, or a
patch's take failed). The stop is recorded, the later patches stay
queued, and the volume serves anyway. The next run starts over from 1 and
passes each patch with a final verdict; one that reaches the end with no
stop clears the recorded stop (`QueueCleared`), even with no patch left to
judge.

## One change per patch, after any crash

A patch's fork is keyed by its number and tip, and every record of the
run is one journal step. A run killed part way leaves the fork open; the
next run finishes it from its key, reading the patch by its tip whether or
not `inbox/<n>` still names it, before anything else is judged; a fork
killed before its change was written is ended instead when the producer
has since replaced or skipped the patch, and waits while
`agentfs.patchAccept` holds patches. A run
killed after the fork landed and before its verdict was recorded leaves
it ended; the next run records it landed from history first, so a moved
ref meets a landed patch. So each patch lands once, whatever the crash.

## Live patches

A live patch is one whose tip carries the trailer `Agentfs-Land: live`
(`patch submit --live`). Its producer checked it against one root commit,
its parent, and asks for exactly that tree to reach the files while the
workload runs: it lands whole, only into a root whose head is its parent,
as a fast-forward. If the head is anything else, it is held `moved` and
nothing is written: a compare-and-swap on the root, like
`git push --force-with-lease`. It is never merged onto a newer head; the
producer checks again and sends a new one with `--replace N`.

```sh
agentfs patch submit --volume demo --live --put config/app.yaml=./app.yaml
```

- **When.** A served volume runs its queue live each time its inbox
  changes: a volume with no patch remote, which `serve-git` feeds, watches
  `<state>/inbox.git` with inotify; any other watches its patch remote's
  [ref watch](remotes.md#ref-watch), which the CSI chart's git server
  offers, and fetches its inbox when it moves, off the serving loop. A
  stop cancels a running fetch and waits for its end, at most 10 s (a path
  remote's copy runs to its end), so no fetch writes the state area once
  the host has stopped; one still running then logs `tree PatchFetchLeft`. A remote that offers no
  watch (a forge, `ssh://`) leaves its live patches for the next start,
  and says so once (`tree PatchWatch`). A remote-backed volume's host runs
  the queue live only while its cache serves; while it is leaving or
  fenced the patches wait for the next start.
- **How it lands.** When the root's head is not the patch's parent
  before anything is made, it is held `moved` at once, no fork made. Else
  the patch's fork `patch/<n>/<tip>` is made at its parent and its Apply
  step writes it, as for every patch
  ([landing a patch](#landing-a-patch)). The root's take then reads the
  head under the actor's lock and compares it with the parent the Apply
  commit was written on: the same, a fast-forward; anything else,
  `moved`. A fork whose start took a sync (the root held a nested
  repository's lock, such as `r/.git/index.lock`) is held
  `not_fast_forward`, naming the paths of that sync: landing it would
  bring more than the producer checked, and `moved` would be false, as
  the head did not move. The hold is final for that tip; the integrator
  resubmits (`--replace N`) once the lock is gone. A
  fast-forward whose head moved after that read is refused at its land
  (`HeadMoved`) and decided again, which then finds `moved`.
- **Open files.** A write-open of a file the patch writes, or a pending
  save of one, holds the landing as for any fork
  ([takes](trees.md#takes)). A live patch already waiting on one stays
  waiting when the root moves meanwhile, and is judged once the file
  closes: its close wakes the take, which then holds it `moved` if the
  head is no longer its parent, or lands it.
- **One step.** The landing or the hold is one journal step with its
  verdict: the queue entry gone, the fork ended, the Patches row's
  `PatchJudged`. A crash finds a live patch queued, in flight or judged,
  never part way; one in flight is judged again on the same terms, read
  from its Apply commit's trailers. The one exception is a fork a crash
  left before its change was written that then took the root's later
  lines: it is ended, then held `conflict` in a step of its own, as for
  every patch.
- **Replaced in flight.** A patch replaced (`--replace N`) while its
  earlier tip's fork is in flight waits until that fork is judged; each
  number is judged once per tip, and a number already landed keeps its
  landing: a later take of another tip logs `tree LivePatchSuperseded`,
  and its verdict is neither recorded, nor logged as a verdict, nor
  counted in `agentfs.patch.live_verdicts`.
- **Order.** The live run judges patches in number order and passes each
  with a final verdict. It stops at the first patch that is not live and
  not yet judged: the live patches behind it wait for the next start,
  where every patch is judged in order and a live one by the same rule.
  The stop logs `tree PatchWaiting: patch=<n> behind=<m> reason=at_start`
  and sets `agentfs.patch.live_waiting` to 1, which the example alert
  `AgentfsLivePatchWaiting` watches.
- **Rights.** A pusher needs the `live` right to offer one, and its parent
  must be on the root's line; otherwise the push is refused whole
  (`agentfs: push refused: patch <n>: live: this login may not ask for live
  landing`, or `... its parent <p> is not on the root's line`).
  `serve-git` gives it to `[agentfsPusher "<name>"]` with `right = live`;
  the CSI chart's git server to a volume's producer logins when its claim
  carries `agentfs.mcurcio.github.io/live-patches: "true"`
  ([csi](csi.md)). The volume itself takes them only when its operator
  setting `agentfs.livePatches` is `true`
  ([configuration](configuration.md)), which the CSI driver writes from
  the same annotation, frozen at the claim's creation; anywhere else a
  live patch is held `not_live`, whatever the remote let through. Every
  other volume takes no live patch.

What the workload sees: at one instant between two calls, every file of
the patch changes at once, each under its own name; no file is ever
partly written, and a read after the landing returns the new bytes.
agentfs sends no inotify notice for it, so a workload that reloads by
itself compares content on its own schedule. A program that reads one
file in several calls can see a landing between them. An editor that
writes a temporary file and renames it over the target holds no
write-open on the target, so a landing can come between its last read
and its rename; the rename is a later save over the patch's lines and
wins, and history keeps both, so the producer checks after the landing
that the root still holds its bytes.

What it gives up:

- **A root that moves often livelocks a live patch.** Each `moved` hold
  costs the producer a new check; a root that moves faster than that
  cycle never lands one. `agentfs.patch.live_verdicts` counts the `moved`
  holds; agentfs does not solve it.
- **No live landing from a plain remote:** only `serve-git` and the CSI
  chart's git server wake a served volume.
- **No merge after the check, by design.**

## Refs, status and the patch remote

- **Inbox.** `refs/agentfs/<volume>/v0/inbox/<n>` on the patch remote and
  in `<state>/inbox.git`. Nothing deletes an inbox ref.
- **The queue's row.** `refs/agentfs/patches` in `history.git` holds each
  number's tip and verdict and the run's stop, one row step per verdict.
  Each step applies its verdict to the row as it stands, so a run's
  verdict and a live take's, recorded at once, both stay.
  `agentfs patch status [--json]` reads it with no lock and no network,
  with the counts the gauges show (queued, held, blocked). Each mirror
  carries it to its remote as `refs/agentfs/<volume>/v0/rows/patches`, so
  a producer learns its verdicts there:
  `git fetch <remote> refs/agentfs/<volume>/v0/rows/patches` and
  `git log FETCH_HEAD`, one `PatchJudged`, `QueueStopped` or
  `QueueCleared` commit each.
- **The patch remote** is `agentfs.patchRemote`: a remote's name, or
  `none`. By default it is the only remote when exactly one is configured,
  else none: no fetch, while patches already in the inbox still land.

## Serving the queue over git

`agentfs --state STATE serve-git --listen HOST:PORT` makes the volume its
own patch source: a git server over smart HTTP (`git http-backend`) for
any producer that speaks git. It runs beside the served volume, takes no
lock and never writes `history.git`.

- **Fetches** list what a plain git remote carrying the volume and holding
  its inbox lists, so a producer has one contract against any remote: the
  root's head, `refs/agentfs/<volume>/v0/root`, the queue's row,
  `refs/agentfs/<volume>/v0/rows/patches`, and every patch in the inbox,
  landed or queued, `refs/agentfs/<volume>/v0/inbox/<n>`. Each request
  reads them from `history.git` and `inbox.git` as they are then, into a
  scratch repository under `<state>/serve-git/` made new for that request
  and removed when it ends; a fetch writes nothing the volume reads, and a
  start removes what a killed process left there. A fetch that cannot read
  the refs answers HTTP 500 (`the volume's refs could not be read`). Every
  pusher sees them, with or without `offer`. The
  list names refs; it does not limit objects: a pusher can fetch any
  object of either repository whose id it knows (gitnamespaces(7)
  "SECURITY").
- **Pushes** go into `<state>/inbox.git`. Its `pre-receive` hook judges
  the whole push before git keeps any of it: every update must be a create
  of `refs/agentfs/<volume>/v0/inbox/<n>`, or a move of one whose patch has
  not landed, by a pusher with the `offer` right (and `barrier` to offer a
  barrier or replace one, and `live` to offer a live patch), whose tip
  reads as a patch: one parent, at most
  131,072 paths, only `files/` and `dirs/` entries. Otherwise nothing is kept
  and git shows the pusher why (`agentfs: push refused: patch 0000000001:
  merge_commit: a patch has one parent`). A delete or any other ref is
  refused.
- **Nothing lands on a push** but a [live patch](#live-patches), which
  the served volume, watching its `inbox.git`, runs at once. Every other
  admitted patch waits in the inbox for the next run: `agentfs patch
  apply`, or the next boot.
- **Pushers** are the operator settings' `[agentfsPusher "<name>"]`
  sections, read at every request ([configuration](configuration.md)):
  HTTP Basic with the pusher's name and token, or a bearer token.
- It refuses to start (exit 1) while `agentfs.patchRemote` names a
  remote, as it does by default when exactly one remote is configured: set
  it to `none`. A recording state area is refused too.

```sh
agentfs patch submit --volume demo --remote http://iac:$TOKEN@host:8080/ \
  --put config/app.yaml=./app.yaml
agentfs patch submit --volume demo --remote http://iac:$TOKEN@host:8080/ --skip 1
git push http://iac:$TOKEN@host:8080/ HEAD:refs/agentfs/demo/v0/inbox/0000000002
```

`patch submit` works against `serve-git` as against any remote: it builds
on the root's head the fetch lists, takes the next number after the queued
ones, and finds patch `N` for `--replace N` and `--skip N`.

## Telemetry

On a tree volume the gauges `agentfs.patch.queue_depth`,
`agentfs.patch.held` and `agentfs.patch.blocked` (0 or 1) read the last
run's counts, the boot's or a live run's, and `agentfs.patch.blocked` is
also 1 while the served volume's last fetch from its patch remote failed;
`agentfs.patch.live_waiting`
(0 or 1) is 1 while a live patch waits behind an at-start patch, and the
counter `agentfs.patch.live_verdicts` counts live verdicts by `verdict`
(`landed`, `moved`, `not_fast_forward`). Each held patch logs `tree PatchHeld: patch=<n>
tip=<t> reason=<r>[ paths=<p,...>]`, a stop `tree PatchBlocked:
patch=<n> reason=gap|failed[: <why>]`, a failed fetch `tree
PatchFetchFailed: remote=<r>: <why>`, a live patch's take `tree
LivePatch: patch=<n> tip=<t> landed at=<c>` or `... held moved
head=<h>`, a live run's stop `tree PatchWaiting: patch=<n> behind=<m>
reason=at_start`, a remote with no watch `tree PatchWatch: remote=<r>:
<why>: its live patches land at the next start`, and a failed watch
`tree PatchWatchFailed: remote=<r>: <why>`, on stderr. See
[telemetry](telemetry.md).

## Limits

- Only a live patch lands while a view serves the volume: any other
  patch queued then waits for the next start, and so does a live patch
  behind it.
- `agentfs.patchAccept` builds only `cleanMerge`. Approvals and the
  `patch-accept` command are not built: under them every patch is held
  `not_judged`, and the key is logged as not built at boot.
- No merge driver runs; `agentfs.patchIntegrate` and notices
  (`agentfs.patchNotify*`) are not built on tree volumes.
- `serve-git` is plain HTTP, one volume per process, and the CSI driver
  runs none.

## Recording state areas

The recording engine's state areas, which no launcher runs, keep their own
queue, on the volume's branch with `applied/<n>` refs and a status ref:
`agentfs serve-history` lands it at its start with nothing attached. The
`patch` commands and `serve-git` work on tree volumes only.

### Checkpoints

`agentfs checkpoint` cuts one commit per intent on
`refs/agentfs/<volume>/change-line`: the head's tree, with the previous
checkpoint and the tips of the patches landed since as parents. A marker
commit merges it back into the branch, so the branch's first-parent history
and the queue's trailer scan are unchanged. A remote with
`agentfsPush = changeLine` receives the change line instead of the branch.

### Forks of forks

A recording fork's patch remote is its fork remote, so it can itself be
forked. Its finisher queues its change create-only as the parent's next
inbox number, and the parent's queue lands it at its next start. A parent
that has finished cannot take it, so the child publishes as a top-level
fork and raises `ForkParentFinished`; a fork published with inbox entries
its history never landed raises `ForkInboxNotCarried`. See
[forks](forks.md) and the runbook section on
[forks of forks](runbooks/patch-queue.md#9-forks-of-forks).
