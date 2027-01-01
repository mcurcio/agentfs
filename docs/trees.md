# Tree views

A tree view is a mount of a git-backed tree. Each close saves the file into its
own tree, and queues carry changes between an **upstream** and its **forks**. The
tree views are what every launcher runs: `agentfs init` and `agentfs mount`, the
sidecar, the Docker examples and the CSI driver's `agentfs host`
([csi.md](csi.md)), each a tree volume on its own state area. The recording
engine ([recording.md](recording.md)) serves recording state areas, which no
launcher runs; its commands refuse a tree volume, and `init` and `mount`
refuse its state areas.

Use them to try the model of upstreams and forks: a fork edits like an ordinary
directory, its saves flow to its upstream, and the upstream's saves flow back,
without anyone asking. What the model decides on every collision is written down
in the [rules ledger](target-architecture/rules-ledger.md) and the
[git model](target-architecture/git-model.md). This page says how to run the views,
what they do today, and where they stop.

## Terms

- A **tree** is a branch of one bare git repository.
- A **fork** is a tree made from another tree, its **upstream**. A tree with no
  upstream is the root. Tree views make forks of the root only: a fork of a fork
  is refused.
- A tree's **identity** is `root` or `fork/<n>`, where `n` is the journal event that
  made the fork; it is never reused. The tree's branch (`refs/heads/root`,
  `refs/heads/fork/<n>`), its queue, its checkout and the `Agentfs-Tree` trailer of
  every commit made in it name it by its identity, never by a branch name it is
  published under. Forks are taken in order of `n`, after the root.
- A **sync** brings the upstream's version into a fork. A **landing** brings a
  fork's save into its upstream. Two lines **collide** when each was written
  without seeing the other; the upstream's version wins, and the fork's whole save
  loses but stays in history under a collision ref ([collisions](#collisions)).
- A tree's entries are files, **links** (symbolic links: a file whose bytes are
  its target) and **directories**. A directory is its path, as in git: it has no
  identity of its own, so two trees that make the same directory make the same
  one.
- An entry's **metadata** is one value: its kind (file, link or directory), its
  permission bits (`mode & 07777`), its uid and its gid. History records it, and
  compares it whole.
- A **directory record** is a directory's metadata in a commit (`dirs/`). Git
  keeps no empty directory; a directory record keeps one.
- An entry's **node number** says which file or directory a view's inode is: a
  file's or link's object number, a directory's number (the record that made
  it). A directory or file a take adds gets a new number from the take's step,
  never the source tree's: a file new to the tree, or back after the tree ended
  it, is on such a number, and a file the tree holds keeps its object. A take
  may add at most 1,048,576 (2^20) directories and as many files. Like object
  numbers, node numbers are the journal's, never history's.
- **Tree-local times** are an entry's access, modification and change times.
  Each tree keeps its own, in its journal and checkpoints; history never holds
  them, as git records no file times.

## Run it

You need Linux with `/dev/fuse`, `fusermount3` and the `git` release pinned in
`ci/git-release` (`ci/check-tree-git.sh` checks it). Line identity depends on the
`git` release, so the library looks `git` up in a fixed `PATH` and fails on another
release in CI.

```sh
cargo build --locked -p agentfs-cli
target/debug/agentfs --state /tmp/agentfs-trees/state init --volume trial
target/debug/agentfs --state /tmp/agentfs-trees/state mount \
  /tmp/agentfs-trees/root --fork-mount /tmp/agentfs-trees/fork --fork-key trial
```

Before any view is bound, the mount runs the volume's patch queue: it fetches
the patches queued on the patch remote and lands them
([patches](patches.md)). While it serves, it lands live patches as they
arrive, each only as a fast-forward of the root
([live patches](patches.md#live-patches)). Use ordinary file calls in either view. Once every view is up the command prints
`mounted volume trial at /tmp/agentfs-trees/root, fork fork/N at
/tmp/agentfs-trees/fork; stop with SIGINT or SIGTERM` on stderr, after `fork tree:
fork/N`. Without `--fork-key` every mount makes a new fork, which ends when its view
is unmounted; under a key, every mount finds the same fork until `fork end
--fork-key` ends it ([forks](#forks-keys-end-and-the-drop)). A fork has one
writer for life ([clients](#clients)): a later mount after a clean stop,
which ends that writer, serves the keyed fork read-only only
(`--fork-read-only`); a mount without it exits 1 with `this fork has had its
writer`. Only a killed mount's writer comes back at the next mount. End the
fork with `fork end` once no mount holds the volume (it exits 75 while one
does), then mount a new key to write again. Stop the mount with
SIGTERM or SIGINT, or unmount every view with `fusermount3 -u PATH`: either drains
the volume, and the process exits 0 once it is released
([lifecycle](#volume-lifecycle)).

| Command or flag | Meaning |
|---|---|
| `init --volume NAME` | Create the volume, or find it under the same name, then recover it; prints `<name> <id> created` or `found`. Another name or another format (a recording state area among them) exits 1 with nothing written |
| `--owner UID:GID` (`init`) | The owner a new volume's root directory is recorded with; a found volume is never changed |
| `--include FILE` (`init`) | The operator settings' includes ([operator settings](#operator-settings)) |
| `mount ROOT` | Recover and mount the root on an empty directory, created when missing. It never creates a volume: run `init` first |
| `mount ROOT -- COMMAND [ARG]...` | Run COMMAND once every view is up, and drain when it exits ([running a command](#running-a-command-in-the-mount)) |
| `--volume NAME` (`mount`) | Refuse, before anything is written, a volume with another name |
| `--no-allow-other` | Only the mounting user reaches the views. By default other users do (FUSE `allow_other`, which needs `user_allow_other` in `/etc/fuse.conf` when the mounting user is not root) |
| `--namespace`, `--pod`, `--pod-uid`, `--node` | Where the views run: the pod context of their commits (below) |
| `--fork-mount DIR` | Also mount a fork of the root in DIR: a new one, or with `--fork-key` the open one under that key (made the first time) |
| `--fork-key KEY` | The fork's key (needs `--fork-mount`): 1 to 128 bytes of printable ASCII with no whitespace. A key whose fork has ended exits 1 |
| `--writer LABEL`, `--fork-writer LABEL` | The root's and the fork's client label (default `root-client`, `fork-client`): a safe name of at most 64 bytes. A label is the launcher's word, not an authenticated identity |
| `--read-only`, `--fork-read-only` | Mount the root, or the fork, read-only: its client cannot write, and every write answers `EROFS`. `--fork-read-only` takes the default fork label |
| `--on-stale-mount refuse\|hold\|recover`, `--seal-mountpoint` | What a restart does with a stale mount its crashed predecessor left, and the fence on a bare mount point ([restarting](#restarting-after-a-crash)) |
| `fork end --fork-key KEY` | End the fork under the key; it drops once nothing holds it. Exits 75 while a mount holds the volume, 1 for an unknown key |
| `--metrics-output FILE` | Write counters, the journal's length, each stage's runs, time and git children, and the objects stored, at each built or failed event, at least every 100 ms, and at unmount; each file carries `seq`, one more each time |

Mount points must be empty, separate and outside the state area: a mount point
holding files exits 1, since the mount would hide them and nothing would record
them. `init`, `mount` and `fork end` take `--state` only: `--root`
(`AGENTFS_ROOT`) or a nonzero `--wait-lock` exits 1, so an old manifest fails
loudly. Metrics never take part in ordering. Every flag is in
[configuration](configuration.md#flags-and-environment).

### Operator settings

The operator's settings of a tree volume are `<state>/config`, in git-config
syntax, kept apart from `history.git/config`, which the engine rewrites and its git
children read. `init --include FILE` (repeatable, absolute, existing) makes the
file exactly those `include.path` lines, as git's own includes; without `--include`
a re-run keeps them. Every `mount` reads the file with libgit2, which follows the
includes, before the volume is staged and before a mount point is created or
sealed (a boot that holds over a stale mount reads and logs it too). An include
at any depth (one named by an included file too, a relative one resolved against
the directory of the file naming it, as git does) is checked:

- an include under a view's mount point exits 1, since the workload could change
  the operator's settings;
- a missing include is warned of (`warning: operator settings: include <path> is
  missing`), as git skips it;
- an `includeIf.<condition>.path` line is logged as not built (`other`): libgit2
  evaluates no condition for a file outside a repository, so its target is never
  read;
- each key whose capability tree volumes do not build in full is logged at
  every boot, one line per key, and the mount serves anyway:

  ```text
  not built: remote.origin.url (alarms): pushes run; a failed, diverged or refused push is logged on stderr (tree Push... lines), never alarmed
  not built: agentfs.patchaccept (patches): tree volumes do not build this patch setting: the queue runs without it, and a patch an approval or a command would accept is held not_judged
  ```

  The capabilities are `alarms` (a mirrored remote's `url`), `push` (a
  left-out remote's `url`, the push size limit, `agentfsPush`,
  `agentfsForkRemote`, `agentfs.pushInterval`, `agentfs.forkRefs`),
  `patches` (`agentfs.patch*` but `patchRemote`, `patchFetchTimeout` and
  `patchAccept = cleanMerge`, and `agentfsPusher.*`), `lfs` and `other` (a
  remote's `fetch`, `push` and `mirror` among them). The `agentfs.not_built`
  gauge counts them by `capability` ([telemetry](telemetry.md)), the
  standing alarm for a setting that does nothing yet. `agentfs.overlayLimit`
  (the lag gate's overlay limit, below: a value that is not a positive size
  exits 1 before the volume is staged) and the remote keys tree volumes push
  with are built and not listed;
- `agentfs.nested`, at any value, exits 1 before the volume is staged,
  naming the key: it is deleted, since tree volumes record nested
  repositories as written ([nested repositories](#nested-repositories)), and
  an operator keeps paths out with `info/exclude` or `-agentfs`;
- each `[remote "<name>"]` with a `url` is mirrored: the volume's history is
  pushed there in the background, never delaying a save
  ([remotes](remotes.md#tree-volumes)). A remote that cannot be pushed to is
  warned of (`warning: remote <name> is left out: <key> = "<value>": <why>`)
  and the volume serves anyway, and a view at a mount point that is, or
  holds, a mirrored remote's credential file is refused. Remotes are read at
  boot: a change takes effect at the next start.

Every key is in
[configuration](configuration.md#tree-volumes-the-operator-settings-file).

### Running a command in the mount

`mount ROOT [FLAGS] -- COMMAND [ARG]...` starts COMMAND once every view is up,
with the mount's stdio, environment and working directory, as
`dbus-run-session` and `ssh-agent COMMAND` do. The working directory is the
caller's, not the view: a relative path names a file outside the mount, which
nothing records. Name files under ROOT, or `cd` into it first
(`mount ROOT -- sh -c 'cd ROOT && ...'`). Its exit is a trigger like a stop: the volume drains, and the mount
exits with the command's status when that is not 0 (128 plus the signal's number
for a command a signal ended), else with the drain's. A SIGTERM or SIGINT while
it runs is sent on to it as SIGTERM, and the drain starts. A command that cannot
start (not found) drains the volume and exits 127. A migration copies files in
this way, through the view, with no wait for the mount to appear.

A process the command leaves behind (one it started in the background) is
left alone: the mount neither kills it nor times it out. While it keeps a
file, or its working directory, in a view, that view stays busy, and `mount`
waits for it to let go before the drain ends and `mount` exits. To find it:
while the views are mounted, `fuser -vm ROOT` or `lsof ROOT` lists every
process using one. Once the drain has begun, each view is lazily unmounted
and ROOT no longer names it, so look for its device instead: note it while
it is mounted with `findmnt -no MAJ:MIN ROOT` (for example `0:41`), then
`lsof -n | awk '$6 == "0,41"'` lists the processes still holding files
there. Ending that process ends the wait.

Once the drain has begun, such a process records nothing more. Its view's
client is detached, so a file it creates or writes through the view, by a
path relative to a working directory in it included, answers `EROFS`. Its
view is lazily unmounted, so ROOT names the bare mount point again: a file
it writes by ROOT's path lands in that directory, outside every view, and
is never recorded. The next `mount` at ROOT then refuses to start, `the
mount point ROOT is not empty: files in it would be hidden by the mount and
never recorded ...; move them out first`, and exits 1. With
`--seal-mountpoint` ([restarting](#restarting-after-a-crash)) the bare
mount point is root's with mode 0000, so a non-root process's write there
answers `EACCES` instead. An operator who meets the refusal moves the files
out of ROOT, and writes any that should be recorded through a view of the
next mount. To keep it from happening, have COMMAND end or wait for what it
starts in the background before it exits.

### Restarting after a crash

A killed mount leaves each view's mount point a stale agentfs mount: every call on
it answers `ENOTCONN`, and `agentfs probe` reports `stale` (exit 1, or 0 with
`--allow-stale`). The views mount as `agentfs:<volume>`, and a fork view as
`agentfs:<volume>:<tree>`, so `probe` and the restart tell them from other mounts.
The next `mount` judges each mount point before it stages anything, by
`--on-stale-mount` (`AGENTFS_ON_STALE_MOUNT`):

- `refuse` (the default): exit 1, naming the fix (`--on-stale-mount recover` or
  `hold`, or `umount -l PATH`).
- `hold`: mount nothing and take no lock; wait for SIGTERM or SIGINT, then detach
  every stale layer and exit 1. A pod held this way recovers at its next start.
- `recover`: stack each view over its stale mount: FUSE mounts at a private
  directory under `<state>/stack/`, is bind-mounted over the stale mount, so every
  copy of the mount point (a container's propagated mount, a `subPath` bind of the
  mount point itself) reaches the new view, and the private mount is detached. A
  bind of a directory inside the dead view is not reached: it answers `ENOTCONN`
  until its container restarts. The mount prints `stacked over a stale mount at
  PATH left by a crashed daemon`; the stale layers below are detached when the view
  ends, and a dead layer a crash left under `<state>/stack/` is detached at the
  next start. It needs `CAP_SYS_ADMIN`. A view stacks only over its own stale
  mount, the exact source it would mount with: a stale mount of another volume or
  of another tree (a fork's at the root's mount point) exits 1, and so does a fork
  mount without `--fork-key`, which makes a new fork that never stacks over a
  crashed fork's mount (give that fork's key to resume it, or `umount -l PATH`).

A mount point inside the state area exits 1 before anything is created there. A
live mount there exits 1 (`already mounted`), and so does another filesystem.
With `--seal-mountpoint` (`AGENTFS_SEAL_MOUNTPOINT`, root only) each bare mount
point is made root's with mode 0000 before mounting, so a non-root workload that
reaches it while no view is mounted (a `subPath` bound while a sidecar restarts)
gets `EACCES` instead of writing where nothing records it.

### Serving views on request

`agentfs host` runs one volume's view host for a parent process, which opens
and closes views on it and creates and ends keyed forks over the host's
standard input, a Unix socket only the parent holds:

```sh
agentfs --state STATE host --launcher ID --volume NAME   # stdin: the parent's socket
```

It boots as `mount` does, under the launcher `ID`: the volume checked against
`--volume`, the operator settings read and each key not built logged, the
volume staged and its domains restored, the patch queue run
([patches](patches.md)), the view host started. It then writes
a hello line and answers each request by its id, at once unless a pending
`close` holds the mount point, client or fork it names: `open` a view of the root or
of the open fork under a key at a mount point, with a client label, an access
and the pod context of its saves; `close` it; `reconcile` (end the launcher's
clients no open view uses); `fork_create` and `fork_end` under
a key. A view at a stale mount of its own source is stacked over it
([restarting](#restarting-after-a-crash)), and its client rebound when one of
the launcher, tree, label and access is left from a crashed host, so a fork's
one writer survives the crash. The parent closing its end (EOF), SIGTERM or
SIGINT stops the host: with no view open it drains the volume and exits 0 once
it is released ([lifecycle](#volume-lifecycle)); with views open it exits 3
and leaves them stale, as a crash does, for the next host to rebind and stack
over. Before that exit it ends its git children, as a crash ends them, and
waits for each to exit, so the volume is free for the next host once the exit
is reaped ([exit status](library/filesystem.md#the-view-host-command)); what the
journal holds and history lacks is built at the next open. The last view
ending does not stop it. The
messages and refusals are in
[library/filesystem](library/filesystem.md#the-view-host-command).

### CSI volumes

The CSI driver ([csi](csi.md)) makes each claim's volume with `agentfs init
--include volume.config` under `<base>/<pv>/state` (each host start adds
the node's copies of the class's remote objects before it), installs the rule files its claim's annotations make
into `state/history.git/info/`, and runs one `agentfs host
--launcher csi` per volume in use on its node. Each pod's view is opened at the
kubelet's target with that pod's context; a fork claim is a keyed fork of its
source's root on the same host, under the claim's PV name. Deleting a root
claim drains its volume and keeps the directory.

A remote-backed claim's volume lives on its home, a git remote
([remotes](remotes.md#homes)). Its node holds a **cache**: a state area that
`agentfs host --home` lays out from the home's `line` with its whole
history, whose counters (events, opens, forks, clients) continue past the
highest that history carries, with a database group's members laid out
whole at their last point. It serves only once its own `VolumeStaged` is on
the line. The cache is served again while it is staged for the same pod,
and removed once its stop released the line with every change it recorded
([csi](csi.md#15-remote-backed-volumes)).

## Volume identity and trailers

`init --volume NAME` gives a new volume a random id (RFC 9562 version 4) and
writes it with the name to the state area's `volume` file, before the repository and
`format`. Every start reads `format` and `volume` before it writes anything. The id
never changes; the name is a label and a guard. On a remote the name is the
address, `refs/agentfs/<name>/v0/`, and the id in the commits there says whose
refs they are: a volume that meets another's id under its name pushes nothing
there ([remotes](remotes.md#held-by-another-volume)).

Every commit names its volume, its writer and where the writer ran, in this order:

```text
<subject>

Agentfs-Writer: <writer>
Agentfs-Cause: <Root | Direct | Point | Landing | Sync>
Agentfs-Tree: <root | fork/<n>>
Agentfs-Event: <step number, 0 for the Root>
Agentfs-Volume: <volume name>
Agentfs-Volume-Id: <id>
Agentfs-Namespace: <namespace>     each pod field only when given
Agentfs-Pod: <pod>
Agentfs-Pod-Uid: <pod uid>
Agentfs-Node: <node>
Agentfs-Format: envelope-<n>       every commit but the Root: 2, 3 or 4 (below)
Agentfs-Open: <n>                  a save that closed an open
Agentfs-Collisions: <json>         a landing that decided any
```

A save's writer is its client (below), `<label>#<n>@<launcher>/<tree>`, for example
`root-client#5@cli/root`. A save carries its writer and the pod context of the
mount it came through. The
journal keeps both with each write-open, so a save recovery makes after a crash
names the writer that opened the file and where it ran, not the restarted process.
A save's subject names its step and its writer: `Create by <writer>` for a
new file or a hard link (a new file's commit holds it empty), `Direct by
<writer>` for a write-open's close, `Rename by <writer>`, `Unlink by
<writer>`, and the directory steps below ([what a commit
holds](#what-a-commit-holds)). A landing merge's subject is `Landing by <writer>`, and its writer and pod trailers
are those of the save it lands. A sync, the Root commit and every event `agentfs`
causes (a drop, a claim's release, an end or a release the domains judge) are
`agentfs`'s, with the pod context of the process that serves the volume; an event a
launcher's call causes (a fork's create or end, an attach, a detach) carries the
launcher's.

## Clients

Each view is one **client** of its tree, attached by its launcher (the trial CLI,
`cli`) before the view mounts. A client is named by its label, its number, its
launcher and its tree: `<label>#<n>@<launcher>/<tree>`. Its number is the journal
step of its attach, unique in the volume and never reused. The name is every save's
writer, so a commit needs no lookup to say who made it; the label and launcher hold
no `#`, `@` or `/`, so the name parses back.

- **Sessions.** A view reaches its tree only through its client's session. A
  read-write client's session writes as the client; a read-only client's writes
  nothing (`EROFS`), and its view is mounted read-only. A session reaches only its
  own client's open files.
- **One writer per fork, for life.** A fork's first read-write client claims it. The
  claim stays after the client ends, so a second read-write client is refused, while
  the first is attached and after it ends. `mount` then exits 1: "this fork
  has had its writer; mount it with --fork-read-only or use a new fork". The
  root has no claim. The claim is released when the fork is dropped
  (`ClaimReleased`).
- **Ends.** When a view is unmounted, its client is detached. Its open files close
  as saves first, in handle order, with no wait for the disk (as a close; see
  [Recording and durability](#recording-and-durability)); a write after
  that answers `EROFS`. The end is one step with `AttachmentEnded`, then
  `LastDetached` when its tree has no client left.
- **Restart.** A killed `mount` leaves its clients attached. The next mount
  rebinds the one of the same launcher, tree, label and access (the latest when
  several are): the same client and writer, with the new mount's pod context
  (`Rebound`), so a fork's writer comes back after a kill. Then it ends every other
  client of its launcher (`AttachmentEnded`, reason `Reconciled`). A clean unmount
  ends the client, so a fork's writer does not come back after one.
- **Never waits for history.** Attach, rebind and end are durable before they
  return, never wait at the lag gate or for history, and answer while the builder
  fails.

A failed end changes nothing: no room is reserved for it, and the next mount's
reconcile ends what it left.

## Rows and event commits

The volume's own events (a fork created, ended and dropped, clients attached,
rebound and ended, the volume staged, draining and released) are on record
like file changes: each is a commit in the volume's repository, on a chain of commits beside
the tree it concerns.

| Chain | Holds |
|---|---|
| `refs/agentfs/trees/fork/<n>` | fork `n`'s row (`ForkCreated`, `ForkEnded`, `ForkDropped`); kept after the fork is dropped |
| `refs/agentfs/clients/<tree>` | the clients attached to a tree and a fork's writer claim (`Attached`, `Rebound`, `AttachmentEnded`, `LastDetached`, `ClaimReleased`) |
| `refs/agentfs/branch` | the [files branch](branches.md)'s last settled commit, the publish being sent and the verdicts to tell (`BranchPlaced`, `BranchSending`, `BranchConfirmed`, `BranchDropped`, `BranchSettled`, `BranchStartedOver`) |
| `refs/agentfs/volume` | the volume's lifecycle (`VolumeStaged`, `VolumeDraining Stop`, `VolumeReleased Keep`) |

Each event commit's tree is one file, `row.json`: the row's value after the event
with its audit stamps (`created` set at the row's first write and kept, `changed` at
every write, each a time and who). Its parent is the chain's previous event (none
for the first). Its message is the event:

```text
<Kind> <detail>

Agentfs-Kind: <Kind>
Agentfs-By: <client <id> | launcher <id> | agentfs>
Agentfs-Tree: <root | fork/<n>>    on a tree's chain only
Agentfs-Event: <step number>
Agentfs-Volume: <volume name>
Agentfs-Volume-Id: <id>
Agentfs-Namespace: <namespace>     each pod field only when given
Agentfs-Pod: <pod>
Agentfs-Pod-Uid: <pod uid>
Agentfs-Node: <node>
Agentfs-Format: row-1
```

An event commit has no `Agentfs-Writer` or `Agentfs-Cause`, so nothing that reads
file commits takes it for a save. `git log refs/agentfs/trees/fork/3` is fork 3's
life; `git show refs/agentfs/trees/fork/3:row.json` is its row now.

- **One record.** A fork's create is one journal record: its branch and its row,
  committed together or not at all, made durable (one group-commit fsync, outside
  the actor's lock) before a mount's new fork returns. Its event
  commit is built behind, with the step's batch, as a save's commit is.
- **Read from the journal.** Rows are read from the actor's saved state, never Git:
  they answer while the builder lags or fails, and a row step never waits at the lag
  gate. A restart reads each built chain's `row.json`, then replays the later
  records.
- **Pushed with the root.** Each remote gets the row chains under the volume's
  prefix, `refs/agentfs/<volume>/v0/rows/...`, with the next push of the root
  ([remotes](remotes.md#the-layout-on-a-remote)).

## Forks: keys, end and the drop

A fork is open, then ended, then dropped. Its row on `refs/agentfs/trees/fork/<n>`
says which, and every move is one journal step with its event commit, durable
before the call returns.

- **Keys.** A launcher may create a fork under a key (`--fork-key`). A second create
  under the key returns the open fork and writes nothing; once that fork has ended,
  the key answers "ended" and makes no new fork.
- **End.** A fork created without a key ends, by `agentfs`, once no client is
  attached to it (its view is unmounted, or a crash left it with none), or when its
  creating launcher (or the volume's own) ends it. A keyed fork ends only by its key (`fork end --fork-key`), for any
  launcher that presents it: a fork claim outlives the pods that mount it. An ended
  fork is never written again.
- **Drop.** An ended fork drops once its upstream's queue holds nothing it put
  there (every save has reached the referee), no file is open in it and no fork
  names it as upstream. The drop is one step with `ForkDropped`: the fork's branch
  and every entry of its own queue go, and the builder deletes its refs and then
  its checkout. Its row chain and the collision refs of its losing saves stay; its
  landed saves stay reachable from the root's landing merges. Its sync merges carry
  no edits of its own and become unreachable (`git fsck` lists them as dangling).
- **When.** The end of an unattached unkeyed fork and the drop are judged at boot
  (after the clients are reconciled), after each landing a view host takes, at each
  last detach and at each end; each judgement asks the facts now (Clients for who is
  attached, the journal for what holds a fork, never history), so an end or a drop a
  crash or a failed step left undone is judged again, and a failing builder holds no
  drop back. A drop that meets an open file waits for the next judgement. The boot's
  reconcile also releases the writer claim of a fork that dropped before its claim
  was released.
- **Restart.** A drop on record is a drop after a crash: the restart forgets the
  fork, deletes a checkout a crash left, and builds what was not built. A take of a
  dropped fork finds nothing to take; one decided before the drop is refused when
  it would land.

The journal records a drop as `Change::Drop { fork }`: its pointer changes delete
the branch and the queue entries, and the actor, the restart's replay and the
builder each forget the tree.

### Forks made at a commit

A keyed fork of the root can start at a commit of the root's line instead of
the root's head (`create_at`, for the integrator launcher): a revert's or a
patch's fork, keyed `revert/<C>` or `patch/<n>/<tip>`, starts at the commit its
change was written against. The commit must be on the root's first-parent line;
one off it is refused (`NotOnLine`) and nothing is written. A second call under
an open key returns that fork, whatever commit it names. The create is one
journal step, `Change::Fork` with its start: the start's files are read as a
take of that commit reads them, walking only what differs between the
upstream's head and the start commit, so the fork holds the same files, object
numbers and line versions a fork made when the root's head was that commit
would hold. Its landing is judged by the ordinary rules: a fork made at `B` and
saved decides as a fork made when the head was `B` whose sync was not taken
before its save ([R18](target-architecture/rules-ledger.md#13-patches-reverts-and-live-patches)).

Every fork's start, `create` and `create_at` alike, leaves out each path a
nested repository's crossing rules never carry (a lock, a temporary object;
[nested repositories](#nested-repositories)). If the start holds one, the
fork's branch is one `Sync` commit by the volume on the start, without it;
otherwise the branch is the start commit (or the upstream's head).

### The Apply step

A restore, a revert and a patch write their files in one step: an Apply step,
`Change::Apply`, one journal record holding every entry (files, directories,
removes, database groups; its bytes in pieces of at most 16 MiB, as a take's)
and one history commit. The step streams its files' bytes into those pieces
one blob at a time, a blob of up to 8 MiB read whole through a cache of at
most 16 MiB and a larger one streamed by `git cat-file`, so a step of any
size holds at most one piece and the cache in memory. libgit2 caches no
parsed trees, so the trees a large step walks once do not stay behind, and
keeps at most 256 MiB of pack files mapped. The commit's subject is `Restore by <writer>` for a restore and
`Apply by <writer>` for a revert or a patch, its cause `Direct`, and an
`Agentfs-Source` trailer names what it applies (`restore <commit> <path>`,
`revert <commit>`, `patch <n> <tip>`). An entry already as planned is skipped; a
plan that changes nothing records nothing. A plan whose path has a pending save
waits for it. The plans are read from history on a stopped volume: a restore's
plan is the commit's files under the path (removing what the commit lacks), and
a revert's is the commit's change undone over its first parent. A patch's plan
reads its parent commit only at the paths the patch changes and the folders
above them. A revert of a
path the crossing rules never carry whole (a nested repository's objects or
locks) is refused, and so is a restore or a revert into a path the rules keep
untracked.

The step's own memory grows with its files, never with the tree, but one cost
does grow with the tree: the build of the fork it runs on, when that fork is
new. The fork's first built-log entry moves every object of its tree, and its
private checkout lays out every file, both the size of the tree in today's
formats, about 105 bytes a file of the tree
([performance](performance.md#landing-a-patch)).

A database group is written whole ([members and points](#members-and-points)).
A restore whose path holds a member on either side, and a revert of a commit
that changed one, plan the member's group as one entry at a point of the
root's line: the restore's commit, or the reverted commit's first parent. The
step writes every member as that point holds it, read back from its pieces,
and removes each member the point lacks; the record lists them as a point
lists its members, each whole. After the record each member is placed in the
tree's untracked area, written aside and renamed into place, and the group's
next point copies every member. As a take does, the step notes its groups
under `<state>/untracked/.placing/` before its record and drops the note once
they are placed, so the next open lays out a group a stop left unplaced from
history (`tree TakeRelaid`); a failed placement is said (`tree
ApplyAreaFailed`) and keeps the note. A group already as the point holds it
(the same pieces and metadata) is skipped, and a group with a member open for
writing refuses the step (`Busy`). On a revert's fork the group lands or loses
whole, as any change of a group: it lands while the root's group is the one
the reverted commit left, and loses whole, kept under its collision ref, once
a later point changed it. A patch writes no group: a patch that changes a
member is held (`unsupported`).

### A change made outside

A commit someone else made to a volume's files, taken from a [files
branch](branches.md), is a fork's change with no fork to open: one step,
`Change::Outside`, one journal record holding every entry with its bytes (as
an Apply step's) and the commit of history it was made on, its base. It makes
one commit on that base, with the tree a fork made there would have after an
Apply step of the same entries, and queues it for the root. No branch is
made, no untracked area is copied and the root keeps serving. The base may be
a commit of the root's line, or an earlier such change, landed or lost. Its
take is any fork's ([takes](#takes), [R20](target-architecture/rules-ledger.md#13-patches-reverts-and-live-patches)).

Its commit is by `agentfs`, with cause `Direct`, and `Agentfs-Source: branch
<remote> <commit> [<also>...]` naming the branch's commit it is, and those
judged with it as one. When part of the change cannot be recorded, the rest
is, and `Agentfs-Unsupported: <json>` lists the paths (at most twenty): a take
of a commit with that trailer refuses it whole, before any rule could land
it.

A file made a link, or a link a file, replaces the one that was there, as a
rename over it does.

The take's step also moves the files branch's row, `refs/agentfs/branch`: the
branch's last settled commit, the version it stands for (the change's own
commit, so that a later change on top of it is judged against it), and its
verdict, kept there until a publish tells it. The row holds the publish being
sent as well, recorded before its push. A release that does not know this
record cannot open a journal that holds one.

## Volume lifecycle

A volume is staged while a mount serves it, draining once it is told to stop, and
released when nothing promised would be lost if the process stopped now. Its row on
`refs/agentfs/volume` says which; every move is one journal step with its event
commit, durable before the call returns. A volume `init` just created has no
row and counts as released.

- **Stage.** `mount` stages the volume first: it takes the state area's lock,
  recovers the volume and records `VolumeStaged` (by `launcher cli`, with the
  mount's pod context). A mount after a kill finds the volume staged and writes
  nothing; one during a drain cancels it. Then it restores the forks and clients,
  rebinds or attaches each view's client, reconciles the rest, and drops what may
  drop ([clients](#clients), [forks](#forks-keys-end-and-the-drop)).
- **Stop.** SIGTERM or SIGINT, the exit of `-- COMMAND`, or the last view unmounted, unstages the volume:
  `VolumeDraining Stop`. From then no client attaches. The mount detaches each
  client, whose open files close as saves first (a file a process still holds open
  is saved as it stands, and a write after that answers `EROFS`), then unmounts each
  view lazily (`fusermount3 -uz`), and reconciles: every other client of its
  launcher left in the index (one a failed end at boot kept) ends too, so the
  release is judged from Clients alone. A reconcile that cannot record says
  `tree ReconcileFailed` on stderr. Every signal is an event on the mount's one
  channel; nothing polls.
- **Release.** Each client's end, each landing a take makes and each failed
  take re-judge the release. It waits while the volume is staged, while any
  client is attached, and while any tree's queue holds an entry, unless that
  tree's take is failing; with none, `VolumeReleased Keep` (by
  `agentfs`) is recorded, the mount leaves its loop, waits for every view to end,
  and exits 0. A view whose file a process holds open ends when that file closes.
  No remote is asked: the stop gives each remote one last push within
  `--push-grace` ([remotes](remotes.md#at-a-tree-volumes-stop)), and the release
  does not wait for it.
- **A failing take does not hold the release.** A stop does not wait
  indefinitely for a take that keeps failing. A tree whose queue holds an entry
  whose last take failed ([takes](#takes)) holds nothing back: every later entry
  of it waits behind that entry. The release leaves its entries queued and names each on stderr,
  `tree DrainLeft: tree=<t> entry=<e>: <error>; it stays queued and is decided
  again at the next start`. A take waits for history built behind its entry, so
  a failed builder fails it the same way. Nothing recorded is lost: the next
  mount recovers every record, builds it and decides each entry again.
- **A second signal ends a waiting drain.** A drain waits for another
  launcher's attached clients (`tree DrainBlocked`). The first SIGTERM or
  SIGINT stops the mount; when the command's exit or the last view's end
  began the drain already, it goes on and keeps the command's status (`stop
  signal during the drain: the drain goes on`). A second signal ends the
  mount at once with exit 130, as a kill does: views still mounted are left
  stale and every client stays attached, for the next start to recover and
  rebind.
- **A stopped actor ends serving.** After a recording failure stops the actor,
  nothing more can be recorded, so no drain can finish. Once its views have
  ended, the mount exits 1 with the actor's error; a stop closes its views first.

## What a tree does

- **Saves.** A close applies the file's byte calls to the current saved file and
  aligns its lines once (git's histogram diff, the one call in `agentfs-align`,
  shared with the model). A close that leaves the bytes as they were commits
  nothing: no commit and no queue entry. The history does not show that the program
  saved.
- **Close-to-open.** An open file is private until it closes: other readers see
  only saved content. A read-only descriptor keeps the bytes it opened on; a
  writable one reads its own calls and the file's page writes.
- **Flow.** The queues carry changes between the upstream and the fork. The
  upstream's queue decides collisions and keeps the losers. A fork receives what no
  open file holds back: a file open for writing, and its decisions, wait, and the
  rest arrives when the file closes.
- **Syncs.** When a fork has nothing waiting and shows what its upstream shows, a
  sync fast-forwards past the fork's earlier sync merge, which carries no edits. No
  ref reaches that merge any more.
- **Landings.** A landing on the upstream's head is a fast-forward: there is no
  landing commit, so history does not show when it landed or that a queue took it.
  Writer and tree still show. A landing locks names as well as files, so it can wait
  on an open file it does not change.
- **Directories, metadata and links.** A directory is its path, so two trees
  making one directory agree; a chmod or chown lands over the value its writer
  saw; a link lands as a file whose bytes are its target. A change that loses by
  these rules loses whole and names its cause: `metadata`,
  `directory-not-empty` or `directory-gone` ([landing directories, metadata and
  links](library/engine.md#landing-directories-metadata-and-links)).
- **After a truncate**, writes count as a rewrite unless every call is an append.
- **The release of `git` decides alignment.** An upgrade is a known change: later
  saves can align repeated lines differently. Stored bytes and identities do not
  change.

`fsync` makes the file's calls durable; the final release begins the file's save,
which lands on the view's save worker ([pending saves](#pending-saves)).

## Recording and durability

Every file call is in the journal before it returns: one frame, written with one
`write(2)` and no fsync. A call that returned survives a crash or kill of agentfs,
because its frame is in the kernel. It survives a power cut once one of these has
returned after it:

- `fsync(2)` or `fdatasync(2)` of a descriptor that wrote;
- each `write(2)` of a descriptor opened `O_SYNC` or `O_DSYNC`;
- `fsync(2)` of the view's directory (FSYNCDIR), or of a read-only descriptor.

Each of these makes every record so far durable, not only the descriptor's own:
creates, renames, unlinks, `mkdir`, `rmdir`, `symlink`, `chmod`, `chown` and
time sets included, so `fchmod` then `fsync` keeps the mode.
Waits share fsyncs (group commit): one fsync answers every wait whose records were
written before it began. The fsync runs off the view's request thread and outside
the actor's lock, so a waiting fsync holds no other call. A failed fsync stops the
actor: its waiters get its error and every later call `EIO` (see
[Recovery](#recovery)).

**`close(2)` does not wait for the disk.** A close (FUSE `FLUSH`) returns once
the descriptor's calls are in the journal, which they were when each returned.
It makes no fsync and never returns a journal fsync's error; it answers `EIO`
only once a failed fsync has stopped the actor. The release that follows
appends the open's close record (see [the journal](#the-journal)) as a call is
appended: one `write(2)`, no fsync, durable with the next `fsync`, FSYNCDIR,
`O_SYNC` write or builder batch. A client's end closes its open files as saves
the same way, with no wait. At a stop the end comes before the views close, so
a `RELEASE` the kernel sends after it (a command that just exited) finds its
open saved already and is answered with nothing more to do. A clean unmount makes every record durable before
the state area's lease is released.

**What a power cut loses.** It loses a suffix of the journal: no record
survives without every record before it. The volume then opens as an
uninterrupted run would stand had it stopped after some record, and that record
is at or after the last one an `fsync`, FSYNCDIR or `O_SYNC` write that returned
had covered. What this costs:

- A power cut can lose every change since the last `fsync`, FSYNCDIR or `O_SYNC`
  write, or since the builder's last batch (the builder makes every record
  through its batch durable before it writes the batch's objects). That can be
  many saves.
- `sync(1)` and `syncfs(2)` send a FUSE mount no request, so they make no
  closed save durable.
- A failed journal fsync first shows as a later call's `EIO`, once the actor
  has stopped, never as the close's own error.
- One program's fsync pays for every view's unsynced bytes, because group
  commit fsyncs the whole journal.

**A change outside the journal that destroys bytes waits for the record that
carries them.** A file moved from the untracked area into the tree is in the
journal alone once the area's file is unlinked, so the view makes every record
durable before that unlink, on its own thread and outside the actor's lock: bytes
a program fsynced in the area are in the area or in the tree after any power
cut. A file moved out of the tree is fsynced in the area, with its directory
entry, before its unlink from the tree is recorded.

### Pending saves

A view answers a release (FUSE `RELEASE`, sent after the last `close(2)` of an
open) once the close is begun under the actor's lock, not once its save is
recorded. Until the save lands it is a **pending save**: the file's newest
content for its own client, and an open file for everyone else. Each view has
one save worker thread (`tree-saves`) that decides and lands the saves its
releases began, in the order they began. While a save is pending:

| A call on the file | Waits? | What it sees |
|---|---|---|
| a stat, a lookup, a page fill | no | the size the view gives while the file has a write-open; the modification and change times each write, truncate and page write moved at its own call, before it returned. The landing moves no time |
| an open by the file's own client, read-only or for writing | no | the file as that client's pending saves leave it: each save's own calls and the page-write pieces it takes, replayed on the saved bytes in close order. Another open's unsaved calls are not in it. A write-open's own save replays its calls on the saved head. One pending save whose base did not move and with no page write is its open's view, at no cost. Two or more, a moved base or page writes are folded at each such open: the actor's lock is held only to take a snapshot (the saved map, the saves' call counts, the file's page writes, a reader of the journal), and the saves' calls are read back and replayed with the lock released, so other views and the volume's other calls do not wait. The opening view does: it has one request thread, so its other requests wait for the fold, about a second for a million appends. A read-only open reads the file as of its snapshot; a write-open is recorded in the snapshot's hold and gets its view in a second hold, with any page write of the file made meanwhile on it |
| an open by another client of the tree | no | the saved content |
| a second close of the file | no | begun and answered at once; its save lands after the earlier one, so a file's saves land in the order its closes began. A client's end saves its open of the file after every save of it begun before the end |
| a rename of the file | no | the file keeps its object, and the save lands at the new name; history commits the save before the rename, at the old name (below) |
| an unlink of it, a rename onto it, a move from the untracked area onto it, a move of it out of the tree, a path `truncate(2)` of it | **yes** | the call is retried from the save worker once every save of the file begun before the call has landed or failed. History holds those saves, then the delete. For every call but a move out, a save of the file begun after the call does not hold its retry: it lands after the call, so a client that keeps closing the file never keeps the call waiting. A move out of the tree waits for every save of the file, one begun after its refusal too, and copies the landed content into the area: the moved-out file carries every close answered before the move, and no save lands on the tree's file after its name is gone. A client that keeps closing the file keeps a move out of it waiting |

**History builds a rename after its file's earlier saves.** History shows
the calls in the order they were made, though a rename returns before the
save it follows lands. Each save of the file begun before the rename (for a
directory's rename, of every file under it) is committed just ahead of the
rename's commit, at its own event and date and at the file's old name, and
passed over where its own record comes. So git's lock-then-rename
(`index.lock` written, closed and renamed onto `index`) reads in history as
the lock's save, then the rename (`git log --name-status`: `A index.lock`,
then `R index.lock -> index`): no commit shows a file under its new name
without the content it was renamed with. A batch never ends between such a
rename and its save's own record: a restart builds on from the built point
with nothing built ahead, so it would commit that save a second time, one
event twice on the branch. One that reaches the rename before the save's record is
durable ends just before the rename, and the builder goes on at the next
record appended, never on a timer. The `atomic_save` release figure times
the loop ([performance](performance.md#tree-views-release-build)).

Takes, syncs and landings treat a pending save as an open file: one that touches
it waits for the save's built event, and one that does not lands meanwhile.
History and other trees see only landed saves. A view drains its save worker
when it ends. `Recording::settle` waits until no close begun before it is
still deciding or landing its save; a close begun after it, of any file, does
not hold it, and neither does a failed close, which stays pending until its
tree's next step. It then waits
until every record appended by then is built. When the actor
stops (a failed journal fsync, a failed record) a close queued behind a save of
its file and `Recording::settle` wake and answer `Stopped`.

**A restart keeps close order.** Each close's start is a record in the
journal, its close record, and its number is the close's order: the order a
file's saves land in, live and at restart. A release appends it before
anything else it does; a client's end appends one for each open it closes, in
open order, before any save. Recovery saves a crash's abandoned opens in the
order of their close records, then those with none in open order, appending
their records as it goes, which is the order a client's end gives them. Two
pending saves of one file closed in the other order than they were opened
land after a kill as they would have live: where they overlap, the file holds
the later-closed open's bytes, as its client read them. After a power cut the
close records that survive are a prefix of those appended, so the order holds
for every close an `fsync`, FSYNCDIR or `O_SYNC` write that returned covered.

A decision that fails, or a save worker that panics in one, leaves the save
pending as a failed close: `tree SaveFailed` on stderr, the `failed_saves`
counter and the `pending_saves` gauge in the metrics file, and the save made
again at the tree's next step or at restart. A step saves its tree's failed
closes in close order, not in the order they failed. A close whose close record
cannot be appended (a full state area) is a failed close the same way, and it
keeps its client's order: the next close record appended, by its retry or by
any later close, comes after one appended for it, and failed closes get theirs
in the order they failed, the order a step lands them in and its client
reads them in. It lands before every save of its file its client closed later: where two such saves overlap, the file holds the later close's
bytes, live and after a restart. Until a tree's failed closes are saved,
every release of that tree is saved on the view's request thread under the
actor's lock together with them, in close order (a failed close with no record
after every close with one, in the order they failed), so the view and every call of the volume wait for
all of them. No timer
turns a slow save into a failure: `oldest_pending_save_ns` says how long the
oldest has waited.

## File maps

No file's bytes are held in memory, by the views or by the builder. A file is a map: pieces of journal frames
and of the private checkout's file as built, by file offset. A write adds one
piece that points at its frame, so it costs its own bytes at any file size: a
4 KiB write into a 1 GiB file copies 4 KiB, into its frame. A map of a few
pieces is a shared array; a large one is a persistent map ordered by offset,
so a write costs the log of its pieces and the pieces it covers. An open starts
from the saved map, shared until it writes (copy on write). An open handle
keeps no list of its calls: each call is checked against the file's length
with a rule composed per call, and a close reads the open's calls back from
the journal when it needs them.

A close does bounded work under the actor's lock:

- An open that made no call saves nothing. When no other save of the file
  landed during the open (the saved map did not move), the file has no page
  writes, the length changed and the open's map has at most 32 pieces, the
  open's own map is the save: the close takes it and records its step.
- Otherwise the close takes a snapshot of the saved map and the open's map
  under the lock, then decides with the lock released. When the saved map did
  not move and there are no page writes, it compares the open's map with the
  saved map only where their pieces differ. Else it replays the open's calls,
  read back from the journal, and the file's page writes onto the saved map
  with the same function the builder replays, and compares only the bytes the
  calls touched. Either way it makes the save's layout. The decision lands
  under the lock if the saved step it read is still the current one, else the
  close is redone once under the lock. A call on the open while its close is
  decided is refused (`NotFound`, as a second close is), so no write is
  left out of the save.

Releasing the lock lets other views and claims of the volume go on while a
close is decided. A view begins each close under the lock and answers the
release at once; the decision and the landing run on the view's save worker
([pending saves](#pending-saves)), so a slow close holds none of the view's
other requests.

A view reads a map with the actor unlocked: the lock is held only to clone it.

- After a batch is built and checked out, the builder reads each changed file
  from its checkout instead of the frames, through a hard link in the state
  area's `bases/` (cleared at each start), and the actor takes that map at the
  built event, where it saved the same step. A checkout writes each file to a
  temporary name and renames it over the old one, so a reader that opened the
  old version keeps reading it through its link; the link goes when the last
  map lets go of it.
- A map holds no descriptor: reads open the link through a cache of at most
  256 open files per process, so a volume of any number of files opens and
  reads under the default open-files limit.
- A take's merged files are in chunk records of at most 16 MiB just before
  its step, written from the files whose lines it keeps (a version's bytes are
  the same in every file that holds it), and their maps read them there; a
  take of a file of any size records.
- The builder aligns a save reading both versions of the file a line at a
  time, with a sampled index of where lines start. A new file and an append
  run no `git diff`; any other save writes both versions to `align/` in the
  state area for one `git diff` and removes them. `git diff` itself reads both
  files whole, so an edit of a file near the host's memory needs that memory
  in the `git` child. Blobs over 8 MiB stream through `git fast-import` and
  `git cat-file` (`core.bigFileThreshold`), which never hold them whole.
- The save record holds the save's layout: the result's length, then each
  range the close wrote, as zeros or as journal bytes named by their record
  and offset in its tail; every other byte keeps the value it had before the
  save at the same offset. The layout is in the tails of chunk records just
  before the step, 32 bytes a range, so a close of any number of pieces
  records. The view, a restart's replay and the builder each make the saved
  map by laying the recorded layout on the map before the save, so all three
  hold the bytes the workload saved, however each sources the kept bytes
  (journal frames or the checkout's file). The builder also replays the save
  from its own inputs and compares the two layouts
  ([When history cannot check a save](#when-history-cannot-check-a-save)).

## The library

A consumer serves a tree volume through the library crate `agentfs` and its
service ([the consumer API](library/agentfs.md#the-consumer-api)):
`agentfs::service::init` makes the volume, `Domains::stage` recovers and
serves it, and each bound client reaches its tree through its session
(`agentfs::engine::session::TreeSession`), whose guard makes the recorded
calls: `write_open`, `write`, `truncate` and `close` on files; `mkdir`,
`rmdir`, `symlink`, `rename`, `unlink`, `set_meta` (chmod and chown) and
`set_times` on names, metadata and times; `node`, `node_at` and `children`
show each entry as a view presents it. Upstream and fork share one bare
repository. Merge identity is separate from an open object's identity.

History trails the files: `Recording::settle` (through
`Domains::sessions().recording()`) waits until every save begun before it is
built, so call it before reading Git. A staged volume's take worker lands
its forks with nothing else running ([reading history and landing
forks](library/service.md#reading-history-and-landing-forks)).

Under the service, `agentfs_engine::tree_actor::TreeActor` holds the state
area's exclusive lease and `tree_actor::Recording` serves the volume: the
actor behind its one lock, with `durable`, `durable_all` and their deferred
forms waiting for durability outside it. It serves at once from the journal
after recovery, never waiting for history, and dropping the last `Recording`
makes every record durable and builds it. `Recording::history` is the one
owner of the Git store (`History`: the built point, `wait_built`, built
snapshots, lag). The engine's own openers and the calls that name a tree and
a writer are the service's and the tests', not a consumer's ([outside the
consumer API](library/agentfs.md#outside-the-consumer-api), [test
builds](library/engine.md#test-builds)). See
[library/engine.md](library/engine.md).

## What a commit holds

Each commit (`Agentfs-Format: envelope-2`; `envelope-3` where its tree holds a
member, `envelope-4` where it holds a keyed entry, below) keeps three entries
per file or link and one per directory, in two levels of hashed folders:

```text
files/<aa>/<bb>/<path>      the file's bytes, a link's target
lines/<aa>/<bb>/<path>      JSON [identity, line map, meta]: the file's lines as runs, never their bytes
names/<cc>/<dd>/<id>        JSON name history of one file identity, ended files included
dirs/<aa>/<bb>/<key>        JSON path and meta of one directory
dirs/root                   JSON path ("") and meta of the root directory
```

`aa` and `bb` are hex digits 1-2 and 3-4 of `git hash-object --stdin` of the
path's bytes; `cc` and `dd` the same of the identity in decimal. The folders are
fixed (256 by 256), so an entry's place never changes when others come or go,
and a commit that changes one file rewrites only the folders on its three paths:
the builder's cost per save does not grow with the tree (`tree_stages.rs`
counts it exactly at 100 and 1,000 files). `git log -- files/2e/65/a` is the
history of a file named `a` (`printf a | git hash-object --stdin` starts
`2e65`). A file's path nests under its folders
(`files/7f/3c/skills/web/SKILL.md`): a file and a directory never share a path,
so no blob there is ever a folder too. A directory's record is one leaf named by
`key`, the whole `git hash-object --stdin` of its path (40 hex digits, of which
`aa` and `bb` are the first four), so a clone or checkout of history never meets
a name too long however deep the directory; the record holds the path:
`{"path":"a/b","kind":"dir","mode":"0755","uid":0,"gid":0}`.
The Root commit holds `dirs/root` alone, the root directory owned by
`init --owner UID:GID`, else by the process that ran `init`, mode `0755`.

A `files/` entry has git's own mode: `100755` when the owner may execute the
file (`S_IXUSR`), else `100644`, and `120000` for a link, whose blob is its
target. So `git checkout` and GitHub show executable bits and links. Metadata is
JSON with the mode as four octal digits:
`{"kind":"file","mode":"0644","uid":1000,"gid":1000}`. It travels in the
`lines/` entry a save rewrites anyway, so a save costs no more. Each tree's
private checkout (`trees/<tree>/` in the state area) mirrors `files/`:
`trees/root/2e/65/a`. A link is checked out as a regular file (mode `0600`)
holding its target: the state area never holds a symbolic link.

A group's member ([members and points](#members-and-points)) has no `files/`
entry: its bytes are pieces of 4 KiB in a fifth folder, and its `lines/` leaf
holds four elements, its value an opaque version and the fourth its length:

```text
pieces/<aa>/<bb>/<path>/<i>   one piece of a member; <i> is offset/4096 as eight hex digits in four folders
lines/<aa>/<bb>/<path>        JSON [identity, {"version": e, "history": [...]}, meta, {"pieces": {"piece": 4096, "length": n}}]
```

A member holds exactly ceil(length/4096) pieces, every index present, the last
holding what remains; an empty member has no folder. A point writes only the
pieces it copied: a truncate deletes the pieces past the new length and
rewrites the last, a growth stores every index it reaches, a hole's as zeros.
Every commit whose tree holds a member is `Agentfs-Format: envelope-3`, which an
`envelope-2` reader refuses; a volume with no member writes `envelope-2` as
before. A member's bytes at a commit are its pieces in index order, cut to the
leaf's length:

```sh
p=$(printf %s state.db | git hash-object --stdin | sed 's#^\(..\)\(..\).*#\1/\2#')
git archive <commit> "pieces/$p/state.db" | tar -xO | head -c <length> > state.db
```

A file kept whole ([nested repositories](#nested-repositories)) has its
`files/` entry as any file, one blob per version, and a leaf of four
elements: `[identity, {"version": e, "history": [...]}, meta, {"whole": {}}]`.
An `envelope-2` or `envelope-3` reader refuses the fourth element; it never
misreads it.

**Keyed entries.** Git refuses a tree entry named `.git` in any spelling
(`.GIT`, `git~1`, `.git.`, an NTFS stream such as `.git:x` or `git~1:y`:
`agentfs_contracts::paths::is_dotgit`, as git's fsck), so a file whose path has such a component (a nested repository's
own files) keeps its entries under its path's key, as a directory's record
does, in top folders of their own:

```text
keyed-files/<aa>/<bb>/<key>    the file's bytes, a link's target, in git's mode
keyed-lines/<aa>/<bb>/<key>    JSON {"path": <path>, "leaf": [identity, value, meta, ...]}: the leaf, with its path
keyed-pieces/<aa>/<bb>/<key>/<i>   a member's pieces, where a member's path is keyed
```

`key` is the whole `git hash-object --stdin` of the path and `aa`, `bb` its
first four digits. Only the `keyed-lines/` leaf holds the path; its other
entries are found by the same key. A path is held one way only: a keyed
entry for a path git accepts, a named entry for one it refuses, a path in
both `lines/` and `keyed-lines/`, or a key that is not its path's, is a
format error on read: a history that recorded an NTFS stream spelling
(`.git:x`) as a named entry, before those were keyed, reads as one, and
nothing migrates it. So history passes a remote's `git fsck` (but see
[nested repositories](#nested-repositories) for `.gitmodules`), and every
reader (replay, takes, checkouts) reads the path from the JSON. Every commit
whose tree holds a keyed entry is `Agentfs-Format: envelope-4`, which an
`envelope-2` or `envelope-3` reader refuses; it may hold members too. A
private checkout holds the keyed files under `keyed-files/<aa>/<bb>/<key>`.
[runbooks/nested-repositories.md](runbooks/nested-repositories.md) lays a
commit's files out with `git` alone.

A directory step is a commit like a save: `Mkdir by <writer>`, `Rmdir by
<writer>`, `Symlink by <writer>`, and `Meta by <writer>` for a chmod or chown. A
directory's rename is one commit: every file under it gets a new name version,
so its cost grows with the entries under it. An explicit set of times
(`utimensat`) makes no commit.

A line map is `{"lines": [runs], "ancestors": [runs]}`. A line run is
`{"identity": "e:i", "version": "e:j", "count": n}`: `n` lines whose
identities and versions number on (`e:i`, `e:i+1`, ...), with `"dead": true`
for deleted lines and `"open": len` when its last line has no newline (that
line's length in bytes). The live lines divide the file's bytes in order,
each at its newline. An ancestor run `{"version": "e:j", "count": n, "over":
"d:k"}` says each of `n` versions was written over the one numbered alike
from `d:k`; without `over` they are new lines. A new file is one run of each
at any size, so a map costs its saves' edits, not its file's bytes.

Object numbers (which file an open handle writes to), directory numbers and
times are not in history. They are the journal's: a checkpoint holds each tree's
objects as of its built point, and each tree's directory numbers and times and
its files' times (`locals`), and the steps after it move them. Each built-log
entry also records what its batch moved of them, tree by tree: the objects set
or unnamed, the directories set or removed, the files' times set or dropped, a
tree the batch made (all of it) or dropped. A start after a kill, whose built
point is past its checkpoint, carries the checkpoint's objects and locals to the
built point with those records and reads each tree once, at the built point. A
checkout of history shows checkout times, as git's does.

## Members and points

`info/attributes` lines `<pattern> agentfs.commit=fsync agentfs.group=sqlite`
make each matching file a member of a group: a SQLite database (`state.db`) and
its `-wal`, `-journal` and `-mj*` files, known from their names alone. A
`-shm` is never a member: SQLite rebuilds it, so it stays in the untracked
area. `agentfs.commit=fsync` without `agentfs.group` is a group of one file
(a log held open). `agentfs.group` without `agentfs.commit=fsync`, or a kind
other than `sqlite`, refuses the volume
([configuration](configuration.md#operator-attributes)).

A member is an ordinary file of its tree's untracked area, written in place
by every open; only a point records it, never its own close. A point is every
member's bytes at one instant, one step and one commit, `Point by <writer>`
(`Agentfs-Cause: Point`):

| Trigger | The commit it catches |
|---|---|
| the `-journal` leaves use: unlinked, cut to zero, or its first byte zeroed | a rollback-journal transaction (`delete`, `truncate`, `persist`, EXCLUSIVE locking): one point per transaction, after the call |
| an fsync of a member while the `-journal` is not in use | a WAL commit at `FULL`; a checkpoint |
| the group's last write-open closed, or an unlink that leaves none; the volume's stop | the last state |
| a change (a write, an unlink, a rename) by another writer than the writer of the group's change since its last point | none: a point names one writer; made before the change, even inside a transaction |
| 64 MiB written since the last point, the `-journal` not in use | commits that never sync |
| a rename into or out of the group's names | the new membership: within one group not while the `-journal` is in use; across two groups always, one point holding both groups, one commit, the file keeping its identity, so the change lands or loses whole |
| a fork of the tree, the `-journal` not in use | the fork's start; in use, the fork starts from the last point |
| the open after a stop that was not clean | everything a kill left, named by the volume (`Point by agentfs`): member writes are not journaled, so no one knows who wrote them |

**In use.** The `-journal` is in use while a rollback transaction is in
flight, as SQLite judges it: at the group's first write-open (none other
left) when it is not empty and its first byte is not zero (SQLite's hot
journal test, which agentfs reads in the untracked area); then from a write
to it until its unlink, its cut to nothing or a write that leaves its first
byte zero (the commit); never with no write-open of the group left. While it
is in use no point is made but before another writer's change and at a rename
across two groups.

**A group is adopted whole.** Adoption is a group's, never a name's. A tree's
group is adopted while the tree holds a member of it, or while its record
says so: the first file made at a name of a group none of whose names is
taken (no file in the untracked area, no tracked entry) appends the group's
record (`Group`, with its form) and makes it durable before the file exists.
From then on every regular file of the area at the group's names is a member,
whatever made it: no member's create, rename or unlink is recorded on its
own, and the group's next point holds what the area holds. A rename onto a
name of a group not yet adopted adopts that group the same way, before the
rename. A group one of whose names is already taken is not adoptable (an
`x.db` that `*.db -agentfs` once left untracked, or a tracked `x.db` of
another form): its new names stay untracked, as untracked files, and each
open says them as `tree Unadopted`. Moving every file of the group out of
the mount and back in adopts it whole
([runbook](runbooks/recording-failures.md#11-a-database-groups-point-or-adoption)).
The record carries the form, so a later change of the rules does not move
an adopted group, but for `-agentfs` on its main path, which ends it at the
next open ([rules](#rules-and-the-untracked-area)). A point of the group ends its record: from there the
tree's shape says, and a point that finds no member leaves the group
unadopted until its next first file.

A call that makes a point holds its group's gate, outside the actor's lock,
from before it reports to after its point: the group is compared with its last
point, the point begins under the lock (its first record), its members are read from the area in batches of at most
1 MiB, each appended to the journal in its own short hold, then the `Point`
step. Only the group's calls wait meanwhile; other files' calls and other
groups' go on. The copy holds the pieces each member's calls wrote since the
group's last point, those it grew into and the last after a cut, read whole,
so a piece written in part is of one instant; at a group's first point, after
a failed copy and at a recovery it holds every member whole. A point is
appended before its call returns; the report of an fsync does not wait for
the disk, and its caller answers the fsync once every record is durable
(`durable_all_then`). A rollback-journal commit's point is made inside its
`-journal`'s unlink, which is not an fsync: at `synchronous=FULL` SQLite does
not sync that unlink, so a power cut right after a `COMMIT` may lose the
transaction and its point together; the next transaction's journal
fsync makes that point durable. `synchronous=EXTRA` syncs the directory after the
unlink (FSYNCDIR), which makes the point durable before `COMMIT` returns. A copy
that fails fails its call (EIO) and records no step; its batches are never
read, and the group's next point copies every member. A clean stop leaves
`clean-stop` in the state area; without it, the next open makes each group's
recovery point before any call: each group the tree holds a member of, and
each adopted by its record with no point yet, so a kill before a group's
first point leaves it recorded at the next open. A group whose files are
those of its last point, as built in history (the same files at the same names, and each
file's mode, owner, length and bytes), makes no point at any trigger, a
recovery's among them: a save of nothing commits nothing, so opening a
database to read it adds no commit
([forms](library/forms.md#the-triggers)). A member made and unlinked
before the kill is not in it. One group's failed recovery point is said
(`tree PointFailed`) and left to the group's next point; the open goes on.
One database per transaction is safe after a kill. A transaction across
attached databases is not: SQLite commits it by deleting a super-journal
(`<db>-mj…`) whose full path each database's `-journal` names, and each
database is its own group, pointed one at a time, so a kill in the middle of
that commit may leave a point that restores torn (a database half written
beside a `-journal` whose super-journal the point lacks, which SQLite does
not roll back). A fork, or a restore at another path, can never find the
named super-journal. Nothing detects or refuses such a transaction
([guarantees](guarantees.md#tree-views)).
Each member call runs on its group's worker, a thread named `tree-group`, in
arrival order; a worker ends once its queue is empty and its group has no
write-open. A client's end closes its member write-opens there, and the
group's last makes its point. The volume's stop waits for every queued
member call before its own points. The lag gate counts a group's points as the
group's own: no other file waits for them, and a member's call waits only for
its group's.

**Through a view.** A view serves a member from the untracked area: a
lookup, a listing, a read, `getattr`, a read-only open, FLUSH and a setattr
without a size are the area's, on the view's own thread. Every call that
changes a member or may make its point is queued on its group's worker and
answered from there: a create or a regular file's `mknod` (made by the
group's call, after the group's record when it adopts the group), a
write-open (an `O_TRUNC` one reports its cut), a write (an `O_SYNC` or
`O_DSYNC` one synced and reported), a setattr with a size, an `fsync`, a
RELEASE, an unlink and a rename of a member onto a member's name. The view's
thread goes on meanwhile, so a held group holds only its own calls. An
`fsync` is answered once every record is durable. A rename of a member onto
any other name, of any other file onto a member's name, and a hard link of
or onto a member answer `EXDEV` with nothing changed (`mv` then copies, as
across filesystems); a name of a group that is not adoptable is untracked,
so it is across too. A directory, a link, a FIFO or a socket at a member's
name answers `EINVAL`. A view's end waits for every member call it queued.

**The directory wait.** Linux holds a directory's lock through a create,
`mknod`, unlink or rename in it, and shared through a lookup of a name it has
not cached (a view caches none). A member's such call holds it while it is
queued and while it makes a point, and a rollback transaction's point is made
inside its `-journal`'s unlink. Meanwhile other files' creates, renames,
unlinks and first lookups in that directory wait too, for one point's copy
(the pieces written since the group's last point; every member whole at its
first point and after a failed copy). Reads, writes and opens of names
already looked up do not wait. Answering the commit before its point would
remove the wait and break [recording before return](guarantees.md#tree-views),
so it stays. Keep a database in a directory of its own.

`ci/e2e-trees-groups.sh` measures it on ext4 with the release image, with no
bar: while a `delete` database at `FULL` commits sixteen 4 MiB transactions,
a tracked file's create, rename and unlink in the database's directory took
p50 0.06 to 0.20 ms, p99 2.3 to 4.5 ms and at most 15 to 33 ms; in another
directory p50 0.06 to 0.19 ms, p99 2.0 to 3.4 ms and at most 9 to 29 ms. A
4 KiB write to an open tracked file during the copies took p50 0.02 to
0.03 ms, p99 0.4 to 0.6 ms and at most 3 to 19 ms. Those are two runs of about two and three
thousand calls each; sixteen points are fewer than 1% of them, so a wait
shows only in the maximum.

A fork holds the gate of every group of its upstream, the shape's and the
adopted ones, each taken in its main path's order before the actor's lock (a
group adopted meanwhile sends it round again), and makes each group's point
before its step, so it starts from its groups at one instant. A fork with a
member write-open is not dropped.

**Landings and syncs.** After its point a group is one unit
([referee](library/referee.md)): one lock key, its main path; a member's
write-open holds it, so a take that writes a member waits in the queue while
any member of its group is open in the receiving tree (P1), and every step
that changes a member (a point, an unlink, a rename, a take) touches that key,
so a take decided before it is decided again. The last write-open of a group
to close wakes the takes waiting on it. A fork's point
lands whole when the upstream's group is the one it was written over; when
both changed it, the upstream's wins whole and the fork's point stays in
history under its collision ref (`Opaque`). A sync shows a group the fork
holds an undecided point of as the fork holds it. A take that writes a member
waits for its group's queued member calls, holds its gate, then lands under the
actor's lock, refused while a member of the group is open (it waits in the
queue again, never on a thread): it records the
step, then places each member it leaves in the tree's untracked area from the
take's bytes, whole, written aside and renamed into place, and removes each
member it moved or ended; the group's next point copies every member. Before
its record the take notes its groups durably under
`<state>/untracked/.placing/`, and drops the note once they are placed. A
stop in between leaves the note: the next open lays each noted group out in
the area as history holds it (`tree TakeRelaid`) before anything else, so
the area holds the take, or the group as it was when the take's record did
not reach the journal, and no recovery point records an unplaced take as a
revert. A placement that fails while the volume runs is said
(`tree TakeAreaFailed`); the group's next point records what the area holds. The
take's record carries each member's form (`forms`) and its length (`kept`).
A program that holds its database open for life stalls the landings of its
group until it exits.

**Reading a member back.** `git checkout` and a plain clone do not show a
member: its bytes are pieces under `pieces/`, read back in index order
([what a commit holds](#what-a-commit-holds)), and restored with every
member of its group in one command
([runbook](runbooks/recovery-and-undo.md#8-restoring-a-database-on-a-tree-volume)).
A plain `git merge` of two branches that both changed a member corrupts it:
no git attribute makes git take a folder whole, so merge a volume's branches
only through its landings.

**Costs.** A point adds to history about 0.9 times the bytes of the pieces
it changed; a commit in WAL mode changes about 1.8 times the pieces one in
`delete` mode does ([performance](performance.md#database-groups-bars) has
the figures). A group's first point,
a recovery's and each `VACUUM`'s hold the whole database; so does more of
each point with `auto_vacuum=FULL`, pages smaller than 4 KiB, or a `-wal`
that grows without `journal_size_limit`. Nothing prunes history. A point of
a member costs a commit of 16 to 100 objects, and pieces stay 4 KiB whatever
the database's page size (there is no setting). A member's file in a
volume holds every write at once, but history holds only its points: what
the program wrote since the last point is in the file only, as on any
disk until the program commits.

## The journal

Every step (a create, a link, a close that saves, a mkdir, an rmdir, a symlink,
a rename, an unlink, a chmod or chown, a set of times, a fork, a take, rows
alone) is one record in the journal: the change itself, the rows it
writes ([Rows and event commits](#rows-and-event-commits)), and the pointer changes
its build publishes (branch moves, queue entries, collision refs, row chains), each
value an oid or "what step `n`'s build gives" (on a row chain, step `n`'s last
event commit on it). It is appended as a call is and made
durable as a call is. That record is the commit point. The actor decides the step,
appends it and applies it to the saved state the views serve; it runs no git.

- The journal is a directory, `journal/`: segments, `<first record>.seg`, each
  about 64 MiB; the newest checkpoint, in a file of its own, `checkpoint`; and
  carry files, `carry-<built point>`. A frame never spans two segments, and a
  frame over 64 MiB has a segment of its own. A new segment's directory entry is
  fsynced before the durable mark covers any record in it.
- **The close record.** A close's start is a record of its own, `CloseBegun`,
  naming the open: about 100 bytes and one `write(2)` under the actor's lock,
  no fsync, so it is in the kernel when the release is answered and durable
  with the next `fsync`, FSYNCDIR, `O_SYNC` write or builder batch, as a call
  is. Its number is the close's order ([pending saves](#pending-saves)). An open
  has at most one, and every save follows its open's. It is no step: it has
  no writer, builds no commit, adds to no tree's lag and moves no pointer; the
  builder skips it. Recovery folds it onto its open, and refuses (`Format`) a
  close record that names no live open, a second one for an open, and a save
  of an open with none. Compaction folds it into the open's record in the
  checkpoint while the open lives, so it goes into no carry file: it leaves
  with its segment, and a fold from the checkpoint restores it.
- **The group record.** A group's adoption is a record of its own, `Group`,
  naming the tree, the group's main path, its form and its writer, appended
  and made durable (one journal fsync) before the group's first file is made
  ([members and points](#members-and-points)). It is no step: it builds no
  commit, adds to no lag and moves no pointer. The fold keeps one per tree
  and group until a point of the group or the tree's drop, and a checkpoint
  carries those it keeps (`groups`). Recovery refuses (`Format`) one whose
  tree the journal does not have.
- A failed step keeps serving and saves at the next step in its tree. Only a failed
  journal `fsync` (a leader's, or the fsync of the directory a checkpoint is
  renamed in) or rollback stops the actor; a
  failed fsync is never retried, since the page cache then says nothing about the
  disk.
- Recovery reads the journal and serves from it without waiting for history: the
  saved state is the trees as built (read from Git and the private checkouts)
  with every later record replayed on them by the transitions the actor ran at
  the call. It then closes abandoned opens through the ordinary step, in close
  order ([pending saves](#pending-saves)); the builder
  catches up behind, as at any time (see
  [History trails the files](#history-trails-the-files)), and a failed build
  raises its alarm without refusing the open. The recovered records are made
  durable before anything is served (the directory first), and the steps past the
  built point count in the lag gate as they did at their call. Open does not
  compact: a reopened volume compacts at its first built event, once due. It refuses
  a missing journal, a missing checkpoint file, a missing `format` file, a lost object at a pointer's tip, and
  a journal that names a tree by anything but its identity, has no root, gives the
  root an upstream, gives an upstream to a fork with no branch, or gives a fork an
  upstream other than the root (forks are made only of the root). It deletes
  nothing outside a first init's own marker.
- **Compaction runs on history's own thread, the compactor, and no call waits
  for it.** At a built event, once the linked files (segments and carry files)
  pass `max(64 MiB, twice their baseline)`, it compacts at the built point B.
  The baseline is what the last compaction kept of what it covered: the
  linked bytes at or below its built point (the carry files, the covered
  segments it kept, and the segment that point falls in, up to the point),
  less the call frames it kept for opens whose saves are built since. Those
  frames are dead, and what a file appends after a compaction's built point
  is growth, never baseline. So a compaction that ran while a large file was
  open and freed nothing does not hold the next one off: the built event of
  the file's save is due. In this order:
  1. It waits until every record at or below B is durable.
  2. It folds the records from the last checkpoint through B, as recovery does,
     and writes a checkpoint at B to `checkpoint.tmp`: the built pointers,
     object numbers, directory numbers and times at B, and the live opens, held
     page writes and unfinished chunk records the fold gives.
  3. It copies the live frames (a live open's calls, a held page write, a chunk
     no step has taken) out of each covered segment whose dead bytes outweigh
     them into a carry file, marked `carried`, their record numbers kept.
  4. It renames the checkpoint into place and fsyncs the directory.
  5. It tells History the checkpoint is published. Only then may the builder
     trim the built log by it.
  6. It unlinks the covered segments.

  A segment is covered once the next segment starts at or before B + 1: the
  actor has rolled past it, and every record in it is at or below B. The newest
  segment is never covered, so a quiet volume keeps up to one segment of
  records the checkpoint covers until its journal rolls. A held file pins only
  its own frames, so at the built event of a save, once the linked files are
  at least 64 MiB, they are back under about twice the live opens' bytes plus
  a segment. Two things sit outside that count: a frame's head (a few dozen
  bytes a call, which matters only for many tiny writes), and a held page
  write, which is kept by file while any write-open of the file lives and
  leaves the baseline only at the next compaction. The segment in that bound
  is the newest one: the last bytes of a large save stay in it, dead, until
  the journal rolls. What the rule costs: while a file is written faster
  than history is built, the bytes appended after the built point can
  outweigh what the last compaction kept, and a built event then compacts
  again and frees nothing of that file. With the build keeping up, a held
  file is folded again only when the linked files have doubled. A frame is
  named by its record and an offset into it,
  wherever it is carried, so a save's digest does not change when it moves.
  The journal records where each carried frame went. The actor moves its live
  opens, held page writes and saved maps there at its next built event, a walk
  under its lock that runs only when frames were carried, and the builder
  moves its own before its next batch; the unlinked segment's space returns
  when the last holder lets go, a view's open file included. Frames are at
  most 96 MiB; a take's bytes are in records of at most 16 MiB. The constants
  are not settings.
- A compaction that fails before its checkpoint is renamed changes nothing and
  is retried at the next built event (`tree CompactionFailed`): the carry file
  it wrote is removed, so a failure that repeats leaves no files behind. One
  whose unlink fails leaves the checkpoint in place, and the file that was not
  unlinked stays in the journal's list for the next compaction to try again.
  A failed fsync stops the actor, as a leader's fsync does: of the records at
  or below B before the fold, of the directory after the rename, or of the
  directory after the unlinks. A kill or a power cut at any point leaves a
  journal that opens: `checkpoint.tmp` is ignored, a frame present both in a
  segment and in a carry file is read once, and a carry file the checkpoint
  does not name is removed at open, once the checkpoint's own name is durable.
- **The switch record.** A step sets a pointer to "what step `n`'s build
  gives". Once `n` is built, the actor appends a switch record that names the
  pointer, the step and the commit built for it, and from that record on the
  pointer is that commit. It is a record and no step: it has no writer, builds
  no commit and adds to no tree's lag. The actor appends it right behind the
  next step's record, or at the built event when no step follows, and then
  asks the builder to build through it, so a volume at rest is built through
  its last record. It is appended with no fsync of its own: every record that
  names the commit comes after it, and a power cut loses a suffix of the
  journal. A fork's branch, which its fork step sets to its upstream's step,
  is switched once the fork step itself is built. The time a step is applied
  with is its own record's, whatever follows it.
- **Step heads.** A checkpoint at B keeps, for each pointer that is still a
  step at B, that step (at most one per pointer, row chains included), because
  a record after B may still name it: a save as its old value, a fork as its
  branch's value, the switch record as its step. A fold from the checkpoint
  starts such a pointer at its step, so every record after B folds the same on
  the old checkpoint and on the new one. The built log and the builder keep
  what resolves a kept step; a head goes at the first checkpoint at or past
  its pointer's switch record.
- Recovery reads the checkpoint file first: the journal's salt, the built point
  B and the record after it come from there. It reads the carry files the
  checkpoint names, skips records at or below B in the segments that survived,
  but for the live frames the checkpoint names, and folds every frame after B.
  A missing or wholly torn segment after B is judged as the first invalid
  frame, below: the journal opens when nothing after B was durable, and
  refuses when a later frame or the built log proves a lost record durable.
- What compaction off the lock costs:
  - A restart replays from B, so it takes longer while history trails.
  - Nothing but the lag gate bounds the journal past B. Each tree's unbuilt
    steps are held to its lag and overlay limits, so that bound grows with the
    number of trees; a live open's calls are bounded only by the open. Once
    the builder has failed, the gate admits everything, and the journal grows
    until the state area's disk fills and `ENOSPC` stops recording.
  - Each compaction reads again the records from the last checkpoint through
    B, and holds every live open's calls while it folds them.
  - A long-lived open whose frames were carried pins the old segment until the
    actor's next built event.
  - A failed compaction is reported at a built event, not at a call.
  - Each built point at which a pointer is still at a step now built adds one
    switch record: about 100 bytes a pointer and one append under the lock.
    When a mounted volume goes quiet, the builder runs one more batch for the
    last switch record: one journal fsync and one built-log entry, no commit.
  - Record, object, open, fork and event numbers depend on when the actor saw
    a built event. They stay unique and increasing.
- Every frame carries the durable mark: the last record a finished fsync covered
  when the frame was written. At the first invalid frame, a later valid frame with
  this journal's salt whose mark passes the last valid record means a durable record
  was lost: corruption, and the journal refuses to open. Otherwise the hole is a
  torn tail of records no fsync had covered, saved to `journal/torn` and cut off,
  with every later segment. A journal whose valid records end before the built
  log's point is corruption too: the builder made those records durable before it
  built them.
  Bit rot in the very last frame, or in records not yet durable or built, reads as
  a tear and drops those records; the log line and that file are the evidence.
- The state area is `volume`, `history.git`, `journal/`, `built.log`, `align/`,
  `bases/`, `actor.lock`, `format` and rebuilt private checkout caches, which the workload
  never sees. A create writes an `initializing` marker first and removes it last;
  the next `init` starts a cut-short create over. The state format is
  `agentfs-trees-15`. **Earlier state formats (14 included) do not open**, and
  are never converted ([upgrading](runbooks/upgrading-the-sidecar.md)).

## History trails the files

A builder thread makes each step's commits behind the call path, in batches of at
most 256 steps, so a long backlog ends in a built event every batch. For a batch it
makes every record through the last one appended durable (one fsync of the
journal), reads them, replays each step on the trees as built (the same transitions
the actor ran, then the line alignment), and feeds the commits to one
`git fast-import`, each changed file's blob streamed from its map. It installs the batch in this order: the pack, then its index;
the new pack files and `objects/pack` fsynced; the batch's entry in `built.log`
fsynced. That entry moves the built point. Only then are Git's refs, `config` and
the private checkouts copied, the checked-out files' maps rebased onto them
([File maps](#file-maps)), and waiters woken.

- A save is visible to every view once it lands, before it is built, and to its
  own client from its release ([pending saves](#pending-saves)). Git's refs,
  commits and checkouts show only what is built.
- A rename is built after its file's earlier saves, each committed just
  ahead of it ([pending saves](#pending-saves)).
- Takes are decided on built history, off the actor's lock (below, "Takes").
- A commit is dated by its step's record, in `+0000`. A replay after a crash may
  make other objects for steps nothing had seen built.
- A failed batch (`tree HistoryBuildFailed: <e>`) changes nothing reachable and is
  retried at the next step or wait; recording goes on. A save whose replay does
  not match its record is built from the record and flagged
  ([When history cannot check a save](#when-history-cannot-check-a-save)); only
  a recorded layout that cannot be laid (`Disagrees`) fails the batch, the same
  way at every retry: see
  [runbooks/recording-failures.md](runbooks/recording-failures.md). A failed copy
  after the built-log entry is logged (`tree CopyStale`) and redone whole at the next
  batch.
- Dropping the volume builds every record appended, so a clean shutdown leaves
  history built through its last record. After a kill the builder builds what
  was left unbuilt, behind the reopened views.
- **The repack.** Each batch is one pack, and a read's cost grows with the pack
  count, so a task of its own rolls the small packs up at a built event. It
  waits until 50 of them do, the count git's own automatic repack waits for
  (`gc.autoPackLimit`), or until they are 64 MiB together: a roll-up and its
  expiry each write the index over every object of the history again, about 28
  bytes an object, however few packs they take. Until then each version of a
  changed file waits whole; the roll-up keeps versions as deltas of one
  another. One run goes at a time, beside `git fast-import` and never stopping
  the builder; events that come while one runs make one more run after it. Only a built
  event starts a run: a failed batch, or a view's shutdown, does not. A run is
  git's incremental repack, with the deletion deferred to a later run:
  1. `git multi-pack-index expire`, once a built event came after the last
     roll-up ended: git deletes the packs in which the multi-pack index finds
     no object, the ones that roll-up superseded.
  2. The packs `git repack --geometric=2` would pick, by size, go into one new
     pack (`git pack-objects --stdin-packs`, the call geometric repack makes):
     every object, reachable or not. Nothing is deleted. git is also given the
     names of the packs left alone: before it writes, it walks from the
     commits it packs to learn its files' names, and it stops that walk only
     at a pack it was told of, so a roll-up's cost follows what it packs, not
     the history. A pack of 512 MiB or more, or of a
     million objects, is never rolled up again, so a
     large history is not merged whole. That costs disk where one batch alone
     is so large, such as a rewrite of most of a large volume's files: it
     stays a full copy, never stored as deltas of another. The
     roll-up runs only with twice the size of the packs it takes free on the
     store's filesystem; otherwise it is skipped and logged (`tree
     RepackFailed: no room for a roll-up ...`), so it never fills the disk the
     builder and the journal write to.
  3. `git multi-pack-index write --preferred-pack=<the new pack>`, so the
     packs it rolled up hold no object the index finds there. Those packs are
     dated 0 first, so git finds an object that a pack left alone holds too in
     that one, and a shared object does not keep them; `objects/pack`
     is fsynced before any of them can go.
  4. `git commit-graph write --reachable --split` adds the commits built
     since the last roll-up to the store's commit-graph, so a push's
     ancestry check does not read the whole history again
     ([transport](library/transport.md)). The first write reads every commit;
     a later one only the new ones, but for the layers git merges. A failed
     write is logged as a failed run and its graph removed; the next roll-up
     writes it whole, and the multi-pack index is not in doubt. A start
     removes what a killed write left, and a graph whose files do not match
     their checksums or whose list of them (`commit-graph-chain`, which git
     does not sync) a power cut emptied, so a damaged one never fails a read
     or a `git fsck` of whole history.

  A pack is deleted only at a run that starts on a built event after the
  roll-up that superseded it, because git and libgit2 find a pack through the
  index or a listing and open it later, so a pack deleted between the two
  would read as a missing object. Which pack goes is git's judgement from the
  index, so a roll-up that writes a pack the store already holds keeps it.
  While a roll-up waits for its expiry no run rolls up again. Nothing prunes
  and no ref is touched. A start expires what the last roll-up superseded
  before the volume is served, and removes a stale `multi-pack-index.lock`
  and an index that names a pack that is gone (git's expiry deletes packs
  before it writes the index without them, so a power cut between the two
  leaves one; what that expiry had yet to delete is rolled up again once). A
  stop kills a run in progress with every process it started, but waits for
  an expiry to finish. A failed run is
  logged (`tree RepackFailed: <error>`) and tried again at the next built
  event; its git children are not counted with the actor's. A failed step
  leaves the index in doubt (a failed expiry has deleted packs the index still
  names, and git writes a new index over the one it reads), so the task
  removes the index and its lock at once, and its next run only writes the
  index afresh, preferring the last roll-up it wrote; the run after expires
  what that rewrite left unreferenced. A
  git that died mid-write (a roll-up out of space, a killed `fast-import`)
  leaves a temporary file (`tmp_*`), which the task removes at the next batch
  end, built or failed, if it is still the same file. Costs: an idle
  volume keeps the packs its last roll-up superseded until its next save or
  start; the volume's own libgit2 handles keep the packs they opened mapped,
  so a deleted pack's disk space comes back only when they let it go, at the
  latest when the volume stops; loose objects (the verification notes) are
  not rolled up.
- A restart builds from the checkpoint. A record after it that names a step
  the checkpoint covers finds that step's head there
  ([the journal](#the-journal), "Step heads"), so the restart builds every
  later record as an uninterrupted run would.
- `--metrics-output` reports `history`: the built point, the last record appended,
  the oldest unbuilt step's age, the worst tree's lag, the builder's health, how
  many pointers are still at a step (`pointers_at_steps`) and the built point
  the compactor is done with (`compactor_through`).
- **The lag gate.** Each tree's lag is the builder's estimated time for its unbuilt
  steps: the larger of their count at a cost per step and the bytes they write
  (the bytes a save or take leaves, plus a constant for the commit and its three
  hashed folder levels, which do not grow with the tree) at a cost per byte, each
  the last batch's time over its work, or over a full batch's (256 steps, 128 MB)
  when it did less. A batch has a cost of its own whatever its size, over a second
  on a network disk, so one small save's time says nothing of the next ones' each.
  The estimate is therefore too low for a slow builder until a full batch has
  run: at 50 ms a step, the 13 s that batch takes, in which new work is not held.
  Once it has, new work waits until the queued steps are under the limit. Steps that
  are in no tree's lag (times alone) fill a batch too, and lower the estimate by
  their share. Over 120 s, a call
  that starts new work in that tree (a create, a write-open, `O_TMPFILE`, a link,
  a mkdir, an rmdir, a rename, an unlink, a chmod, a path truncate) waits for the built event that brings the
  lag under; other trees, writes, flushes and closes do not wait, and the view
  answers other requests meanwhile. One gate thread per volume answers every
  waiting call at the built or failed event that admits it.
  The kernel holds a directory's lock while a create, link, rename or unlink in it
  waits, so a lookup or listing of that directory waits with it. A failed builder
  holds nothing back. Over 30 s,
  `tree HistoryLagging` is logged once; over the limit, `tree HistoryStalled`.
  Both lines name the worst lag, its tree and steps, and the largest overlay,
  each with its limit; `agentfs.history.*` export the same figures
  ([telemetry](telemetry.md#metrics)).
  The levels are constants, not settings.
- **The overlay limit.** The actor holds, per tree, each name, directory, object
  and file map its steps changed since the built point (its overlay), over the
  builder's shape and maps at the built point, which it shares and never
  copies; a built event drops what that build covers, so after each rebuild a
  tree's overlay is its unbuilt steps' entries. A save's entries are dated by
  the last record when the actor moves onto a built point; when that record is
  no step (a write, an open), which no step asks the builder to build, the
  actor asks the builder to build through it, so the overlay empties without a
  later step. The gate estimates it at 256 bytes an entry and
  counts entries, not a changed map's pieces (the lag's byte term covers a save's
  bytes). So it bounds how many changed entries history trails by, not their
  memory: a save of a million pieces is one entry, and its map's memory is not
  held back by this limit. The actor reports every tree's overlay as it releases its lock, so the
  gate sees it grow at each step and shrink at each rebuild, without a timer.
  A known open item: the actor's rebuild at a built event runs only when a
  volume's take worker calls in (`Recording::progress`) or at the volume's next
  step. While a tree's calls wait here there may be no step, so a take worker
  busy in a long take keeps them waiting after history has caught up: one
  `create` run with a fork view held a call 310 s. The waiting-primitive work
  fixes it.
  Over `agentfs.overlayLimit` (32 MiB unless set,
  [configuration](configuration.md#tree-volumes-the-operator-settings-file)),
  the tree's calls that start new work wait as over the lag limit, until the
  built event whose rebuild brings the overlay under; the health is `Stalled`
  meanwhile and `tree HistoryStalled` is logged each time the health turns to
  `Stalled`: under a sustained burst that is at most once per built event, as
  each rebuild brings the overlay under and the next steps take it over. The
  check is before the
  call, so one step larger than the limit (a rename of a directory of many
  names) is admitted, and the calls after it wait until it is built. A failed
  builder holds nothing back here either: the overlay cannot shrink while it
  has failed.
- **Deferred drops.** Moving onto a built point replaces saved maps and
  shapes, and freeing one costs time in proportion to its size: a map of
  200,000 pieces, or a base file's link to unlink. The actor hands what it
  replaced to History in O(1) under its lock, and one thread per volume,
  `tree-drops`, frees it: no call and no view's request thread waits for a
  drop. Memory a catch-up let go is therefore freed a moment after the built
  event, not at it. A shutdown waits until everything handed over is freed,
  so no base file's link outlives the state area's lease; a drop that
  panicked is logged then (`tree DropsFailed`) and stops nothing.

## When history cannot check a save

The builder checks every save. It replays the save from its own inputs (the
open's calls, the file's page writes, the saved length and the page-write
pieces the record names) and compares the replay's layout with the one the
save recorded. The two are equal for every save the view and the builder
agree on. When they differ, or the replay cannot be made (a piece names no
page write the builder holds):

- History holds the bytes the workload saved: the commit is built from the
  recorded layout, as the view served it, and building goes on. A recorded
  byte the builder does not track is read from the journal by its record.
- The commit is flagged. Its message ends with a trailer that names the two
  layouts' fingerprints (a length and a 64-bit digest, for display) and the
  build of agentfs that flagged it:

  ```text
  Agentfs-Unverified: recorded 12:6a0b99b6163a070e replayed 6:eeea0a7fac4f2c47 by agentfs 0.1.0 build 0123456789abcdef
  ```

  `replayed none` when the replay could not be made. The flag is history: it
  travels with every clone and fork copy, and nothing rewrites it.
- The replay's inputs are kept as evidence, metadata only (records, offsets
  and lengths, no file bytes), in a git note on the commit under
  `refs/notes/agentfs-verify-evidence`, JSON in its own format
  (`agentfs-verify-evidence-1`). The builder is its only writer, and a
  failed write is logged (`tree HistoryEvidenceNotWritten`, with the
  evidence's text) and never fails the batch.
- One line is logged: `tree HistoryUnverified: step=<n> tree=<tree>
  commit=<oid> path=<JSON string>: ...`, and the gauge
  `agentfs.history.unverified{verdict="unresolved"}` counts it
  ([telemetry](telemetry.md)).

The journal keeps nothing for a flag: the save's records compact as any
others do. Each flag costs one evidence note in git, about 60 bytes per call
and page-write run plus 32 bytes per layout range. Evidence is never removed.

**Verdicts.** `refs/notes/agentfs-verify` holds the verdicts, one line each in
the flagged commit's note: `Agentfs-Verdict: verified|mismatch-confirmed|acknowledged
by <who>`. A verdict comes from a check by a release of agentfs (the binary,
named by the first 16 hex digits of its SHA-256):

- a start, before it serves, checks every standing flag that release has not
  flagged or judged, under the volume's lock, and commits its verdicts as the
  service;
- `agentfs verify` does the same on demand, and opens only the store, so a
  release of another state format can run it on a volume it cannot mount.

The check replays the evidence. `verified` means this release's replay equals
the recorded layout; `mismatch-confirmed` means it still differs. The
evidence is the builder's tracked inputs, frozen when it flagged the save, so
a verdict covers the replay code only: if the cause was in what the builder
tracked or on the view's side, every later release reports
`mismatch-confirmed`. The release that flagged a save, or judged it, writes
nothing again (`same-release`), and a commit with no evidence that parses is
reported `no-evidence`. A person clears a flag after looking with `git notes
--ref=agentfs-verify append -m "Agentfs-Verdict: acknowledged by <name>"
<commit>` ([runbook](runbooks/recording-failures.md#a-save-history-could-not-check)).

The counts come from history at every start: unresolved (no verdict, or a
verdict note that does not parse), mismatch-confirmed (the latest verdict);
a latest verdict of `verified` or `acknowledged` counts in neither. Neither
notes ref is a copy and neither is cached: the store's ref rebuild leaves
`refs/notes/` alone, and each writer reads a ref's tip just before it moves
it.

What the check catches: a divergence between the view's and the builder's
inputs (calls, page writes, the saved length, the choice of pieces) or their
replay code. It does not catch a fault in the one function both use to apply
a call to a file map.

## Takes

A tree's queue entries are taken one at a time per volume, by the staged
volume's take worker ([the service](library/service.md#reading-history-and-landing-forks))
or by `take_next`. Each take runs in three parts:

1. Under the actor's lock: pending closes in the tree save first, then the take
   reads its inputs: the keys the tree's write-opens hold, the last step that moved
   the tree's head, and the last record appended.
2. With the lock released: it waits for history built through that record, then
   plans and judges the first entry P1 lets go on that built snapshot. Calls go on
   meanwhile.
3. Under the lock: it lands as a take step, or is refused when a step after the
   decision touched a key it read (`FilesChanged`), a write-open holds a key it
   writes (`Held`), a fast-forward's head moved (`HeadMoved`), or its entry is
   gone (`EntryGone`). A refused take is logged (`tree TakeRefused`) and decided
   again at once, on the history that refused it.

A take judges directories, metadata and links by the model's rules 13 to 15, as
the library describes ([landing directories, metadata and
links](library/engine.md#landing-directories-metadata-and-links)); a landing that
fast-forwards takes the fork's commit, directories and all. A landing made on
the tree's head with nothing the crossing rules take out is that fast-forward
with no line judged: every version in it replaces the tree's, so no judgement
runs. The take walks two commits, the tree's head and the fork's, folder by
folder, and reads only the folders whose ids differ; it holds no whole
snapshot of either side. Its bytes come from the store on the fork's commit,
one blob at a time, as the Apply step reads them ([the Apply
step](#the-apply-step)). Test builds with the engine's `oracle` feature
compare each such take with the judge's reading of the whole trees, and the
commit after it with a whole listing ([test
builds](library/engine.md#test-builds)). A take never leaves an entry without
its directory.

A take's step costs its own change. The actor's tree and the builder apply
the take's own lists (the files it moves, the names it places, its
directories), and the step touches only the keys it changed, so a later
take or save conflicts with it only on those. The builder writes the next
commit as edits of those keys on the tree's last commit.

A take reads other trees' commits with no tree's object numbers: the files it
adds get the receiving tree's own numbers when its step is recorded, and the
record holds them, so its replay, the builder and a checkpoint read the same.

A take that fails (its decision or its land errs; a sync that waits for its
upstream to decide, `Unruled`, is not a failure) leaves its entry queued and is
tried again at each built event. Every later entry of that tree waits behind it,
and a volume's stop does not wait for that tree: its entries stay queued for the
next start ([volume lifecycle](#volume-lifecycle)). The take writes
`tree TakeFailed: tree=<t> entry=<ref>: <error>; its entry stays queued` to
stderr when the entry starts failing or fails otherwise, and counts every
attempt: the metrics file's `failed_takes` and `failing_takes`, and
`agentfs.takes.failed` and `agentfs.takes.failing`
([telemetry](telemetry.md)). An entry stops failing when it is taken or leaves
its queue (a landing, or its fork dropped). One such failure is the tree's own
files': a take that brings a database to a name the tree keeps untracked (a
group it has not adopted, one of whose names is a file of its untracked area)
records and places nothing, since no history holds that file, and lands once
it is moved out of the tree. The runbook is [recording
failures](runbooks/recording-failures.md#10-a-tree-views-take-keeps-failing).

A fork's steps land one entry at a time, each in its own take. A file
created in a fork is two steps, its create and its close, so its upstream
shows it empty from the take that lands the create until the take that
lands its bytes, a state the fork's reader saw only while the file was
open. A landing that fast-forwards takes the fork's commits themselves, so
the upstream's history then holds the fork's `Create by <writer>` and
`Direct by <writer>` commits, its writer named as in the fork
(`fork-client#4@cli/fork/2`); one that does not is a `Landing by <writer>`
merge ([volume identity and trailers](#volume-identity-and-trailers)).

Takes run one at a time per volume: `take_next` called beside the take
worker waits for the take in progress, then decides on what it left. A
fork dropped while its take runs (its upstream's settle drops it on another
thread) leaves an empty take, not a failed one: its queue went with it.

A landed take read nothing of its tree that changed after its decision, so it decides
what a take made in one step at its land would. A sync reads its upstream's head as
of its decision, as a sync taken then would; the upstream's later saves queue later
entries. A fork's entries are planned once per take: each is a sync marker, and P1
takes the first or none. The worker wakes on built and failed events,
never a timer. A take whose files change faster than the builder's lag plus its
decision waits until they stop.

### Collisions

A landing that decides a collision drops the fork's whole save (a change lands
whole or loses whole, [R3e](target-architecture/rules-ledger.md)): it loses when
the upstream changed a line, a name or an entry it changed too, or, for a
database group, when both changed the group (`Opaque`,
[members and points](#members-and-points)). The fork's commit stays under
`refs/collisions/<tree>/<loser>` and the landing commit names each decision
in its `Agentfs-Collisions` trailer ([what a commit
holds](#what-a-commit-holds)). Where the take lands it, the engine also writes
one line to stderr:

```text
tree Collision: tree=root from=fork/3 kept=refs/collisions/root/<loser> kinds=Line: the fork's save lost to the upstream's
```

`kinds` lists the decisions' kinds once each (`Line`, `Name`, `Whole`,
`Opaque`, `Entry`). It also counts the landing in `agentfs.takes.collided`,
by `volume` and the `tree` it landed in ([telemetry](telemetry.md)), once
the binary or the library's consumer has registered it
(`agentfs::engine::telemetry::observe_collisions`, which `mount` and `host`
call; how a consumer registers it: [the engine's
telemetry](library/engine.md#telemetry)). Read the lost version with
`git --git-dir <state>/history.git log -p -1 refs/collisions/<tree>/<loser>`.

## The view

The view host (`agentfs_fuse::tree_view::ViewHost`) mounts each view on its
client's session, never waiting for history: the tree must be among the actor's
saved trees. A view serves the tree's directories: `mkdir`, `rmdir`, creates
anywhere, and renames across directories (`RENAME_NOREPLACE` too;
`RENAME_EXCHANGE` and `RENAME_WHITEOUT` answer `EINVAL`), with POSIX's errors
(`ENOTEMPTY`, `ENOTDIR`, `EISDIR`, `EINVAL` for a directory moved into itself).
Inode 1 is the root directory; every other inode is its entry's node number + 2.
Each entry shows its recorded kind, mode, owner, group, link count, size and
times. A new entry takes the mode the kernel gives (its umask applied) and the
calling process's uid and gid; in a set-group-ID directory it takes that
directory's group, and a new directory keeps the set-group-ID bit. `chmod`,
`chown` and `chgrp` record the new mode, owner and group as one change, the
values not given kept. The kernel judges who may make them and every access by
the recorded mode and owner (`default_permissions`): root may chown, an owner
may chgrp to a group it is in. The mount root starts owned by `init --owner`, else
by the process that ran `init`, mode 0755; a workload that needs it gets it by a chown
through the mount, which history records as any other.

`symlink` makes a link (mode 0777, owned by the caller) whose target, which must
be UTF-8, is its bytes; `readlink` reads it, the kernel follows links, and a
link is renamed and removed like a file. Opening a link itself answers `ELOOP`.
A regular file's `mknod` is a create; a FIFO or a socket is made in the
untracked area (below), and a device answers `EPERM`.

Times are each tree's own and never in history. Each call that changes a
file's bytes (a write, a truncate by handle or path, an `O_TRUNC` open, a page
write) moves its mtime and ctime to its own record's time before it returns; a
save's landing moves neither, so a time set on the open after its last write
(`cp -p`, `tar`) is kept, and a time set while a save is pending does not wait
for it. A create, rename or remove moves its directory's. `touch` and
`utimensat` set atime and mtime as a step that builds no commit, so the head
does not move. The times survive a restart: a replay of the journal moves them
at each call's record, as the call did.
A time before the epoch answers `EINVAL`. atime is the last time set, else the
time the entry was made: as on Linux a write does not move it, and reads do not
either. The FUSE adapter uses zero entry and attribute TTLs and
direct I/O, and negotiates neither passthrough nor the writeback cache. A read with
no lock owner is a page fill and a write with `FUSE_WRITE_CACHE` is a page write.
`max_background` is as high as the kernel allows, to keep a release ahead of a later
open. One thread answers requests in order; a `FLUSH` is answered at once, a `RELEASE` once its close is begun
(its save lands on the view's save worker, [pending saves](#pending-saves)), and an `FSYNC`, FSYNCDIR or `O_SYNC`
write from the journal's waiter thread once its records are durable. An `UNLINK`, a rename onto a file or a path
truncate of a file with a pending save is answered from the save worker once the saves of it begun before the call have landed. The take worker takes one entry at a time, releasing the actor between takes,
and drops the kernel's pages of files a take changed. A file open for writing
holds back that fork's syncs from its upstream until it closes; no alarm is raised
for a waiting open. See [library/filesystem.md](library/filesystem.md).

## Rules and the untracked area

The operator's rules decide which new names a tree records. A name they leave
out lives in the tree's **untracked area**: a plain directory of the state area
that the view merges into the tree. Nothing in it reaches the journal, history,
a queue or a remote.

**The rule files.** `<state>/history.git/info/exclude` and
`<state>/history.git/info/attributes`, in git's syntax. They are read once, when
the volume opens, before anything is written; a missing file is empty, and a
change takes a remount. Files in the tree, `.gitignore` and `.gitattributes`
among them, are ordinary content and decide nothing.

**Make the rule files durable before the mount.** A volume reads them and
never writes them. A file written and not synced can be lost or empty after a
power cut, and the next open then reads other rules: with no `agentfs.group`
line, a database's files are untracked names, said as `tree Unadopted`, and
its `-shm` a name the rules record. Write each file and sync it and its
directory before the first mount (`sync <state>/history.git/info/attributes
<state>/history.git/info`); whatever writes them, an init container or a
script, must do the same. The CSI driver installs a claim's rule files this
way ([csi](csi.md)).

```text
# history.git/info/exclude
*.log
/sessions/

# history.git/info/attributes
*.db     -agentfs
*.db-wal -agentfs
.env     -agentfs
```

**Rules decide only for new names**, as git's ignore rules apply only to
untracked paths. A path the tree already records stays recorded, whatever
`info/exclude` says; one `-agentfs` marks leaves history at the next open
(below). The other way, a file already in the untracked area stays untracked
when a rule is loosened (a pattern removed, an allowlist line such as
`!/skills/` added): its later edits are not recorded. Each open names every
such entry on stderr, `tree Unadopted: tree=<id> path=<path>: ...`; an
untracked directory is named once, not walked. To record such a file, move it
out of the mount and back in. A new name is placed by the first of these that matches:

1. Its directory is untracked: everything under it is too.
2. A FIFO or a socket: `mkfifo`, and a unix socket's `bind`, make it in the
   area (git's fsmonitor socket among them).
3. `-agentfs` in `info/attributes`: never recorded.
4. Excluded by `info/exclude`: the last matching pattern wins, matching is
   case-sensitive, and once a directory is excluded nothing beneath it is
   re-included.
5. A database group's `-shm`: rebuilt, never recorded; the group's other
   files are its members ([members and points](#members-and-points)).

Anything else is recorded: a new file under a `.git`, or one
`info/attributes` marks `-merge` or `binary`, kept whole, and any other as
lines ([nested repositories](#nested-repositories)). A rule tree volumes do not build refuses the
volume when it opens, naming the line, before anything is written: any
`agentfs.<name>` attribute other than the database group's `agentfs.commit`
and `agentfs.group` ([members and points](#members-and-points)),
`filter=lfs`, and `agentfs=<value>`. Other git
attributes are accepted and change nothing.

**A tracked path marked `-agentfs` leaves history when the volume opens**, as
`git rm --cached` takes a file out of the index and leaves it in place. For each
tracked file or link of each tree that `-agentfs` now marks, the open first
places its saved bytes, mode and owner in the tree's untracked area (its
directories as containers with their own mode and owner), then records its
unlink as writer `agentfs`: one `Unlink by agentfs` commit per path, and one
stderr line, `tree Untracked: tree=<id> path=<path>: marked -agentfs in
info/attributes`. The file reads back as before, now untracked. A crash between
the two steps leaves the path tracked with a copy in the area; the next open
places it again and records the unlink. Its earlier commits stay in history:
rewriting them is a manual procedure
([runbooks/history-rewrite.md](runbooks/history-rewrite.md)). Directories stay
tracked. A database group leaves whole, when `-agentfs` marks its main path
(`x.db`; a mark on `x.db-wal` alone changes nothing): one step, a point of
the group with no member, and its files, which already are the untracked
area's, are not touched. A group already recorded stays one group whatever
the rules say of its names later, on a node its volume is laid out on too:
`exclude` lines and a mark on its log judge new names only, and one whose own
`agentfs.commit` line is gone is laid out as a SQLite group.

**What untracked means.** An untracked file is an ordinary Linux file: a write
is seen at once by every reader, shared mappings stay coherent, `fsync` makes it
durable, and record locks work within the view. No call on it is journaled or
waits at the lag gate, takes and syncs never carry it, and history never shows
it. Its mode, owner and times are the file's own; a new one is owned by the
process that made it when the view host may give files away (`CAP_CHOWN` and
`CAP_FOWNER`), else by the view host's user. Reads and writes through an open
untracked file never wait for the volume's lock; calls that make, remove or
rename an untracked name, and listings, take it as tracked calls do, so each
name is in one half at a time.

**One namespace.** `ls` shows both halves. A tracked entry wins its name: an
untracked entry under the same name stays hidden until the tracked one goes. A
tracked directory that holds untracked entries is not empty, so `rmdir`, and a
directory's rename onto it, answer `ENOTEMPTY`; renaming it moves its untracked entries with it. Moves
and links between the halves are under "Moves across the halves" below.

**Nested repositories** are recorded as written, their `.git` included
([nested repositories](#nested-repositories)): `.git/` in `info/exclude`
keeps a repository's working files and leaves its git directory untracked.

**Forks.** A new fork's untracked area starts as a copy of its upstream's,
taken when the fork is made:

- The copy is the upstream's files at one instant. The upstream's untracked
  changes wait while it is taken, so an open database is copied as a power cut
  would leave it, and SQLite's write-ahead log recovers it when the fork first
  opens it.
- A fork never has part of a copy. The copy is made under
  `<state>/untracked/.staging/`, made durable, and renamed into place before the
  fork's step is recorded. A crash before the step leaves a copy no fork owns,
  which the next open removes.
- Each file is reflinked where the filesystem can (`FICLONE`), else copied. A
  file with several names is copied once, and its other names are links to the
  copy. FIFOs, sockets, and names that are not UTF-8 (which no view makes) are
  not copied.
- Later writes on either side stay on that side.
- A dropped fork's area is removed when its drop is recorded, whether or not
  anything built the fork.

The costs: every secret in the upstream's area (an `.env`, a token) is copied
into every fork; each copy takes space where reflinks are not available; and the
upstream's untracked writes, with every call on the volume, wait while the copy
is taken, for as long as copying the area takes.

**Where it lives.** `<state>/untracked/<tree>/` (mode 0700), made on first use
and reached only beneath it, never following a link. Directories in it that
stand for tracked directories take their mode and owner. Untracked data shares
the state area's disk: an area that fills it stops recording too (`ENOSPC` on
the journal).

### Moves across the halves

A rename's target is in the **tracked** class when a tracked entry holds the
name, **untracked** when an untracked entry holds it, and otherwise where the
rules would place a new name of the source's kind (so
`mv notes.md logs/notes.md` with `/logs/` excluded moves the file out).

| Source | Target class | What happens |
|---|---|---|
| Tracked file or link | Tracked | The tree's rename, as always |
| Tracked directory | Tracked | The tree's rename; its untracked entries move with it |
| Tracked file or link | Untracked | Moved out: its saved bytes, mode and owner are placed in the area, then its unlink is recorded |
| Tracked directory | Untracked | `EXDEV`: `mv` copies the files across, then removes the tree's |
| Untracked file | Tracked | Moved in: one save of the whole file under the new name, made durable, then the area's file is removed |
| Untracked link | Tracked, no entry there | Moved in: a new link, made durable, then the area's link is removed |
| Untracked link | Tracked, an entry there | `EXDEV` |
| Untracked directory, FIFO or socket | Tracked | `EXDEV` |
| Anything untracked | Untracked | A plain rename in the area |

`RENAME_NOREPLACE` answers `EEXIST` for a name in either half;
`RENAME_EXCHANGE` and `RENAME_WHITEOUT` answer `EINVAL`. A file moved in keeps
the identity of the tracked file it replaces and the identities of its
unchanged lines, as a save after an edit does. So Python's
`tempfile.NamedTemporaryFile` plus `os.replace` from an excluded temporary name
onto an allowlisted `config.yaml` records one save of `config.yaml`, and
history never shows the temporary name.

A hard link (`link`) is made within the untracked half; a tracked file that
`O_TMPFILE` made takes its first name in the tree, as always; a named tracked
file answers `EPERM`; a link across the halves answers `EXDEV`. `mkfifo` and a
unix socket's `bind` make the entry in the area; `mknod` of a device answers
`EPERM`. `O_TMPFILE` in an untracked directory answers `EOPNOTSUPP`, since
its file could only become untracked. A read-only view answers `EROFS` to all
of these.

The costs:

- A move across the halves copies the file's bytes. A move into the tree
  copies them into the journal under the volume's lock, so every call on the
  volume waits while it copies, for as long as the file takes.
- A crash during a move across the halves may leave both copies: the file in
  the area and in the tree.
- A crash during a tracked directory's rename, after its tree step, may leave
  its untracked entries under the old name.
- A descriptor opened on an untracked file before it moved into the tree
  answers `ESTALE` to writes and truncates; its reads keep the bytes it had.
- A file moved out of the tree ends its write-opens as an unlink does: what
  they had not saved is dropped (`tree OrphanDropped` on stderr).
- `tree OrphanDropped` is routine, not a loss. It is said for a write-open
  whose file was unlinked or replaced while it was open: what was written
  through it after that reaches no name, as on any POSIX filesystem, and
  every save begun before the unlink is in history ahead of it
  ([pending saves](#pending-saves)). Programs do this with their lock files
  and journals: a `git commit` in a nested repository says it about once, and
  so does a SQLite rollback-journal transaction.

## Nested repositories

A git repository inside a tree (a `git clone`, a `git init`, a bare
repository such as a program's checkpoints) is recorded as it is written,
its `.git` included. Every file of it is an ordinary tracked file: each
call journaled before it returns, each close a save, each rename built
after the file's earlier saves ([pending saves](#pending-saves)). git writes
its objects before the refs and the index that name them, so every history
commit holds a repository whose refs, `HEAD`, `packed-refs` and index name
objects that commit holds; `git fsck --full` of any commit laid out after
the repository's `git init` is clean. A reflog, which git appends in place
before it renames the ref, may name one more commit than its ref.

Nothing about it is a setting. `agentfs.nested` is deleted: a config that
sets it, at any value, refuses the mount and names the key
([operator settings](#operator-settings)). To record less, an operator
names paths in `info/exclude` (`.git/` keeps the working files and leaves
each git directory untracked; `node_modules/` keeps a clone's installs out)
or marks them `-agentfs`, as for any other path. A clone's own
`.gitignore` is ordinary content and decides nothing.

**Stored under keys.** Git refuses a tree entry named `.git`, so the
entries of each file under one are keyed entries
([what a commit holds](#what-a-commit-holds)), and a commit holding one is
`envelope-4`. History passes a remote's `git fsck`, except where the tree
holds a name fsck refuses that is not a `.git` spelling: a symbolic link
named `.gitmodules` is stored as written and fsck's `gitmodulesSymlink`
refuses it. `agentfs revert` refuses a
commit that changes a nested repository's objects or locks (restore its
directory instead), and `agentfs restore` never writes a lock or temporary
object from its commit nor removes one the head holds: [runbooks/nested-repositories.md](runbooks/nested-repositories.md)
lays a repository out of any commit with `git` alone, and
`ci/e2e-nested-git.sh` runs it on a remote's commits after a kill.

**Kept whole.** A new file under a `.git` (a component exactly `.git`, as
git names its directory on Linux), even one `info/attributes` marks a
group's member, or one `info/attributes` marks `-merge` or `binary` (a
binary file; a bare repository's files only where it marks them, otherwise
they are lines), is kept whole: one
blob per version in `files/` (`keyed-files/` under a `.git`), its leaf
`[identity, value, meta, {"whole": {}}]` with an opaque value, as a
database member's is. It is never aligned by lines: a landing, a sync or a
collision takes one side's bytes, never a merge of lines, and a loss is a
collision of kind `Opaque` naming both versions. A file keeps the form it
was made with: `index.lock` renamed onto `index` is the lock's file, kept
whole; a file renamed into a `.git` keeps its lines; a file already tracked
stays as it is when `info/attributes` changes.

**The crossing rules.** Between a fork and its upstream, a nested
repository's git directory crosses file by file, except:

| Path in a git directory | Its writes | Its delete |
|---|---|---|
| under `objects/` (loose objects, packs, `info/`) | land and sync | never lands or syncs: each tree prunes its own |
| a lock (`*.lock`) anywhere in it, a temporary object (`objects/**/tmp_*`, `objects/**/.tmp-*`) | never land or sync | never lands or syncs |
| anything else (refs, `HEAD`, `packed-refs`, the index, `config`, logs) | land and sync, won or lost whole where kept whole (merged by lines where a bare repository's file is lines) | lands and syncs |

Objects are immutable and named by their content, so the two trees' objects
union safely. A fork's prune stays the fork's: its landing keeps the
upstream's object, and the sync after it shows the object deleted, as the
fork left it. A lock or a temporary object is one process's, in one tree. A
lock renamed onto a path that crosses lands as a new file there. A git
directory is a `.git` or a bare repository: a directory holding a file
`HEAD`, a directory `objects/` and a directory `refs/` in the snapshot
judged (the base or the change for a landing, either side for a sync), the
tree's root among them. The innermost one above a path judges it, so a
submodule's git directory (`.git/modules/<name>`) judges its own objects
and locks.

Two views' gits never exclude each other: locks never cross, so a client in
a fork and one in its upstream can update one ref at once. A ref is the last
version a tree took: a fork's ref update made after a sync lands over the
upstream's, and the upstream's commit drops off that branch with no
collision recorded (it stays in the repository's objects and the upstream's
history). When a fork and its upstream each make one new name in a `.git`
(both commit on `refs/heads/main`, say), the fork sees its own commit: its
file at that name keeps its own bytes while its rename onto it, or a later
save, is undecided, and the upstream's file there is hidden from the fork
while they clash. Once its rename loses to the upstream's file, the next sync
shows the upstream's. A reflog may land out of order
between them. A new fork never holds a lock or a temporary object: when the
commit it starts from holds one (an `index.lock`, a `refs/heads/main.lock`),
the fork's branch starts with one `Sync` commit by the volume on that commit,
without it ([forks made at a commit](#forks-made-at-a-commit)). Once the
upstream's git renames its lock into place, the file there syncs into the fork
as any file does.

**A sync has no time bound.** A fork shows its upstream's saves once
history has built them and a take has synced them ([takes](#takes)), and a
take whose files keep changing waits until they stop. One git command saves
many files (a commit, a checkout, a `git gc`), so a fork trails its
upstream's nested repository while git works there and until the builder
catches up; no bound is promised.
Until the sync, the fork shows the repository as it was at an earlier sync,
which may lack files the upstream's git has since written (its index,
`packed-refs` or logs). Run git in the fork once the upstream's git command
has ended and the fork shows its result, or read history, which holds every
save.

## Recovery

On a stopped actor, preserve the state, fix the I/O or space problem and reopen. On
`CorruptJournal`, `MissingObject` or an unknown format, follow
[runbooks/recording-failures.md](runbooks/recording-failures.md#5-a-tree-state-area-that-refuses-to-open).
Nothing truncates journal records or resets history as repair.

## Limits

What the tree views do not support:

- **UTF-8 names only** in the tree, each component at most 255 bytes, and
  UTF-8 link targets; a `.git` in any spelling is recorded as a keyed entry
  ([what a commit holds](#what-a-commit-holds)). Hard links to a
  tracked file past an anonymous file's first answer `EPERM`; devices answer
  `EPERM`; FIFOs and sockets are untracked; extended attributes and ACLs are
  not supported.
- **Times.** Reads are not tracked: atime is the last time set, else the time
  the entry was made. A checkout of history shows checkout times, as git does.
- **A file no name reaches has no metadata steps.** `fchmod`, `fchown` and
  `futimens` of an `O_TMPFILE` file, or of a file unlinked while open, answer
  `EOPNOTSUPP`, so the `O_TMPFILE`, `fchmod`, `linkat` pattern fails at the
  `fchmod`. An `O_TMPFILE` file made in a set-group-ID directory keeps the
  caller's group, and `linkat` keeps it.
- **Rules not built.** Only `-agentfs`, `-merge` and `binary`, the
  database group attributes and `info/exclude` decide; other `agentfs.*`
  attributes, LFS, `respectTreeRules` and
  extended attributes on untracked files are not built. A lookup that misses
  and each create cost an `lstat` in the area, plus one per directory above
  the name.
- **Patches in part, and pushes in part**: a tree volume lands its patch
  queue at each start, and live patches while it serves ([patches](patches.md)), without landing approvals,
  merge drivers or notices, and serves no patch source over git; its pushes raise no alarm (failures are stderr lines), have no
  size limit and no LFS, push no fork's line, and never replace
  a diverged ref ([remotes](remotes.md#what-tree-volumes-pushes-do-not-do)). A
  patch or push setting not built is said at every boot and
  counted by `agentfs.not_built` ([operator settings](#operator-settings)). The
  recording commands (`status`, `push` and the rest) refuse a tree volume with `not built yet`.
- **Nested forks, transactions, `Client::Outside`, view profiles, several
  view hosts, upgrades and snapshot opens** are not built. The designs for them
  are in [target-architecture](target-architecture/README.md).
- **Telemetry export** carries the metrics [telemetry](telemetry.md) lists for
  tree volumes (among them `agentfs.not_built`, `agentfs.history.unverified` and the
  takes' counts), and the binary's own export failures, over OTLP when the `OTEL_*` variables name a collector
  ([telemetry](telemetry.md)). `--metrics-output` is the only other measurement.
- **Large files.** A save costs its own file: the builder's memory does not
  grow with the file (17 MiB for a 1 GiB save in one local run, its history
  built in about 40 s; see [performance.md](performance.md)). Still: the
  state area needs about three times a large file while history builds (its
  journal segments, its blob, its checkout), and its next versions wait whole,
  64 MiB of them or one more version, for the [repack](#history-trails-the-files); an edit that is not an append
  runs `git diff`, which holds both versions; a take expands its files' line
  maps line by line and reads the files it merges, through `git cat-file` for
  any over 8 MiB; and a line map keeps every deleted line and what each line
  was written over, so maps of files edited often grow with their edits, in
  the host's memory too, where each named file has one: a removed file's, or
  a replaced version's, goes with its name. Under 2 KB of each removed file or
  replaced version (its identity, times and name history) stays: its name
  history is stored in history and read again at every start, and only the
  rest goes when the host restarts.
- **A call can wait.** A call that starts new work in a tree waits while that
  tree's lag or overlay is over its limit
  (see [History trails the files](#history-trails-the-files)); every call
  waits while a take lands under the actor's lock. A take waits for its entry's
  write-opens to close, so a file held open holds the takes that write it. The
  model replays do not cover the waits; the mounted cases do.
- **Work still under the actor's lock.** A close's work is bounded
  ([File maps](#file-maps)), and compaction runs off the lock
  ([the journal](#the-journal)). What compaction leaves under it is the
  actor's walk onto carried frames at a built event, and a page fill or
  writeback that builds a file's image from every live open's calls
  ([telemetry](telemetry.md#the-volume-lock), `compaction` and
  `page_image`). Sequential writes
  are not merged into one piece, so an open of a million small appends holds a
  million pieces (peaks of 774 and 885 MiB in two local runs;
  [performance](performance.md#tree-views-release-build)).
- **The model replay makes no call over a pending save.** The library
  replay saves each close before it returns and settles after every call,
  because its invariants read git after each one; `tree_pending_saves.rs` and
  `e2e-tree-pending-saves.sh` cover pending saves instead.
- **A whole file's leaf grows with its saves.** A whole file's opaque value
  lists every version it was written over, and a rename over a file carries
  the replaced file's list on, so each save rewrites a leaf one entry longer:
  n saves of the index, a ref, `HEAD` or a `binary` file write O(n²) leaf
  bytes over its life, and each judgement parses the whole list. Nothing
  prunes it; a database member's leaf grows the same way, at each point.
- **Nested repositories cost history.** Each loose object, lock or index
  refresh is history commits of its own, and history keeps every version of
  every git file: each repack
  adds the repository again, and nothing prunes. Build outputs inside a
  clone (`node_modules/`, `.venv/`, `target/`) are recorded unless
  `info/exclude` names them: a large install can reach the 120 s lag gate
  and hold the tree's creates ([history trails the
  files](#history-trails-the-files)). A power cut loses what came after the
  last `fsync`, FSYNCDIR or built batch; git rarely fsyncs, so recent git
  commits can go, never half of one. In a fork, `git gc --prune=now` can
  prune an object that a ref landed later names (git's default two-week
  expiry keeps it). A nested repository is not pushed to its own `origin` or shown as a
  submodule: it is the tree's files, in the volume's history.
- **A restart copies every checkout.** Each start writes the private checkouts
  of the built point whole, so its time grows with the tree (38 to 39 s for
  100,000 files in one local run). It reads several pieces of the history and the
  checkouts at once, which matters most on a network disk
  ([performance](performance.md#opening-a-volume-on-a-network-disk)).
- **Shared mappings have a gap.** A write through an `mmap` is saved as a page. A
  mapped store that writes the bytes its page last held records nothing, so a
  descriptor write made meanwhile stands where Linux would keep the store: with a
  file `abcdefgh`, one writer `pwrite`s `WX` at 0, then another's mapped store writes
  back `ab`; Linux keeps `abcdefgh`, agentfs gives `WXcdefgh`. This was found by
  reading the code and has not been run. A store not yet written back is lost with
  the view host, which Linux would keep, and `stat` and `sendfile` show unsaved
  state.
- **Close-to-open** rests on kernel 7.0 and the sources of v6.8, v6.14 and v7.0: 64
  closes over a busy view, from the same process and another. A readahead in flight
  on the handle was not exercised.
- **The pack syncs** cannot be judged by prefix replay on ext4 and XFS (a later
  fsync carries the pack's directory entry). `ci/trees-object-dir-syncs.sh` proves
  only the order of system calls (pack files and `objects/pack`, then the built-log
  entry), not a crash.
- **Replays are not a proof.** The model's scenarios and seeded random interleavings
  are replayed on the model, the library and real mounts. They show no `mmap` call
  and no client call waiting on a take, and do not cover every interleaving.
- **A debug build and one runner.** Measurements are not budgets. Two runs of one
  mode have differed by up to two times.

## How it is verified

CI scripts judge the build; local `tree_actor`, `tree_git` and replay tests use real
repositories but are not FUSE or power-loss evidence. The scripts are mapped to their
jobs in [development.md](development.md); the method is in
`crates/agentfs-model/VERIFYING.md`.

- `e2e-trees.sh`, `e2e-trees-ordering.sh`: recording, objects, anonymous first link,
  immediate reopen; directories, modes, a moved directory and an executable
  script through a view, owners (chown, chgrp, a set-group-ID directory), links
  and times (`touch` makes no commit), and their history (`trees-posix.py`).
- `e2e-nested-git.sh`: a nested repository's `git commit` loop and `git gc`
  through a mount pushed to a remote, the host killed, and the remote's last
  and mid-loop commits laid out by the runbook's block, each `git fsck
  --full` clean and its log a prefix of the loop's.
- `e2e-tree-conformance.sh`: fixed model cases and byte calls against a plain Linux
  file.
- `e2e-tree-replay.sh`: the model's in-scope scenarios replayed on a fresh model, the
  library and real mounts, comparing each tree's files, directories, kinds and
  metadata, each collision's lost lines and each loss's cause by rules 13 and 14,
  with invariants read from git (D1 among them: every entry's parent has a `dirs/`
  record). The rules' scenarios for directories, metadata and links are also kept
  as traces in `crates/agentfs-conformance/tests/rules/`, which `cargo nextest run`
  replays on the model and the library. A mount makes only the calls one system
  call can: a chmod and a chown are two changes on Linux, so a trace that changes
  both at once, or makes a directory or link owned by another user, replays on the
  library alone.
- `e2e-tree-pagecache.sh`: shared-mapping behaviour in 21 cases, and 64 closes
  reopened.
- `e2e-tree-restart.sh`, `e2e-tree-recording-faults.sh`, `e2e-tree-enospc.sh`:
  view-host death, kills at each failpoint, state exhaustion.
- `e2e-tree-pending-saves.sh` (`trees-pending-saves.py`): a save worker's
  decision that fails, panics or kills agentfs (failpoint `tree.close_decide`)
  loses nothing, and two saves of one file closed in the other order than
  they were opened land in close order after a `kill -9` (cases `order` and
  `order-restarted`); `e2e-tree-pagecache.sh` also checks that a stat, an open and a
  rename after a slow close see its save, and that a delete right after a close
  leaves history with the save, then the delete. `tree_pending_saves.rs` holds
  the library's cases.
- `power-loss-trees.sh`: `dm-log-writes` replay on ext4 and XFS, on the upstream and
  a fork. At each checkpoint the volume opens, recovery saves what survived, the
  recovered files are a prefix of the calls made that holds every call before the
  last returned `fsync` or FSYNCDIR, and the refs rebuild from the journal alone.
  Its legs include closes and a rename with no fsync, and an editor's temporary
  file moved in from the untracked area, with and without an fsync. Its checker
  first refuses planted images (`power-loss-trees-check.sh self-test`). Its
  `groups` leg commits rows to three new SQLite databases through the mount
  (`delete` at `FULL` and at `EXTRA`, WAL at `FULL`) and replays to each
  returned `COMMIT` and to every flush in the log: every writer's point
  restores and passes `integrity_check`; a recovery point holds the files as
  the database left them, and restores once a commit of that database had
  returned (before one, SQLite may have left a file that is not yet a
  database, such as a new WAL database's synced first page read back as
  zeros); the head and a writer's point hold every row committed before the
  cut (at `delete` and `FULL`, every one before the last); and a database's
  group is adopted from its first file on (`trees-groups.py power`, which
  first refuses planted images).
- `measure-trees.sh`: plain-FUSE comparison, an hour of writes, 10,000 saves, 1 and
  100 MiB files, waits and a held log. `[phase1-measure]` in a pushed commit message
  runs them all.

Not tested: a fork's untracked copy taken while a program is writing through the
upstream's view. `mount` makes its fork before any view serves, so no built
launcher copies an area under live writes. `e2e-trees.sh` copies the crash image of
a SQLite database whose writer and view host were killed mid-write; the library's
`tree_rules` tests copy areas while threads change them under the area's hold.
