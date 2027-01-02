# Changelog

All notable changes to agentfs are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions will
follow [Semantic Versioning](https://semver.org/spec/v2.0.0.html) once
there are releases.

## [Unreleased]

Nothing has been released yet. `main` has the following, built since the
design was reviewed on 2026-10-12.

### Fixed

- **A node that had an old part of a large volume's history could wait for the
  rest without end.** To answer, the chart's git server read each newer commit by
  itself from its disk, in silence, until the node gave up and asked again,
  while the first answer was still being prepared. The server now keeps git's
  commit-graph, an index of the commits, from its start on; passes on at once
  what git says while it packs a fetch; and stops packing for a client that is
  gone (docs/runbooks/home-server.md, "The server's disk").

- **`patch status`, a producer's push or a live patch could fail once in a
  while for no reason.** Each opens a served volume's history while it is
  written, and a fork that began or ended in that instant replaced a file under
  the read, which came back as an I/O error. The store is now opened again.

- **The git server's clean-up of a large repository read it many times over.**
  Once the newer packs held half the objects of the largest, git merged
  everything into one pack again. On a repository larger than the memory
  for file caches that read the disk for hours, and could run out of memory
  and start over. The server now does the clean-up itself, never
  merges a pack of 512 MiB or a million objects or more, and logs each clean-up's start and end
  (docs/runbooks/home-server.md, "The server's disk").

- **Each merge of a volume's small packs walked its whole history.** Beside
  a history of ten million objects, merging fifty small packs took 85 s of
  processor time and 1.8 GB of memory; it now takes 6 s and 0.6 GB, and writes
  a pack of the same size. A pack of 512 MiB or a million objects or more is no longer merged
  again, so a large history is never read and written whole; one save that
  large stays a full copy on disk (docs/trees.md, "The repack").

- **A large volume on a disk of its own read many times its history to open.** Network
  disks often come with megabytes of read-ahead, which each of a start's many small
  reads then cost. The node plugin now lowers such a disk's read-ahead to
  128 KiB, Linux's own default (docs/csi.md §16).

- **A new claim on a disk of its own could be sent to a node that cannot keep
  it.** During an upgrade the scheduler could place the claim's first pod on a
  node still on an older release, which refused the claim for as long as that
  node had another volume in use. The chart's classes with `baseStorageClass`
  now allow only nodes whose plugin can keep such volumes; an upgrade adds the
  rule to a class in place, with nothing to delete. The chart now refuses such a
  class while `disks.enabled` is off. A class written by hand needs the same `allowedTopologies`
  (deploy/csi/example/disk-storageclass.yaml).

- **A volume waited up to 15 minutes to send its saves once its home was
  back.** A home that cannot be reached, or is still checking its
  repositories, is now asked again every 15 s for as long as it is away.

- **A database told to stop being recorded was overwritten with zeros.** A
  volume opened with `-agentfs` (or a claim's `sqlite: "false"`) on a database
  its history already held wrote that many zero bytes over the file. The
  database now leaves history whole, its files untouched.

- **A fork's database could replace one its root keeps unrecorded.** After a
  mark was removed, a fork's new database of the same name landed over the
  root's file, which no history held. That landing now waits, and
  `tree TakeFailed` names the file to move away.

- **The git server could store a growing file's history a thousand times too
  large.** Two files saved together could make a push of over 100 objects,
  which git keeps as it came: one file's version record stayed a delta of the
  other's for good. The server now lets each clean-up judge pushes of up to
  500 objects again. Records already stored that way stay so
  (docs/runbooks/home-server.md, "The server's disk").

- **A pod could never take or release its volume when its home had just lost
  that very write.** Written again within the same second it was the same
  commit, sent under a shallow mark, and the home refused it every time
  (`shallow update not allowed`). A push now reads only the marks it needs.

- **A kill or a power cut could stop a volume's syncs to one remote until
  someone deleted files by hand.** The small repository a volume keeps for
  each remote could be left with a lock, or with an empty or zeroed file, that
  failed later fetches and pushes there. A start now removes the locks and
  makes those files again, and logs `tree KeptRepaired`.

- **`git fsck` of a volume's history could fail after a power cut on its
  node.** git keeps a list of its commit-graph files that it does not sync, so
  a cut could leave the list full of zeros. No history was lost, and git still
  read and sent it whole; the next roll-up wrote the list again. A start
  now checks the list and drops such a graph.

- **A database file cut short and grown back was recorded with the bytes it
  held before the cut.** The mount read it right, with zeros past the cut; its
  history, and so a restore, a fork or a mirror, did not. A cut now counts as
  written from its new length on.

- **A database's change could stay unrecorded after a failed fsync.** A point
  that could not begin (the state area could not be opened, for example out of
  file handles) failed the call, but the next call took its change for
  recorded. It is now owed until it is made: the group's next call, or a stop,
  makes it.

- **Opening a WAL-mode SQLite database to read it made a commit.** Its last
  close makes and unlinks a log, which counted as a change; so did writing the
  bytes already there. A database is now compared with its last point first,
  and one that is the same records nothing.

- **A power cut on the chart's git server could lose saves it had
  confirmed, and shut the volume out of its own home.** git synced a push's
  objects but not the names it gave them, so after a cut the home could show an
  older save, or refs whose objects were gone. The volume, which by then held
  no other copy, took the older value for another pod's and stopped sending.
  Now the server confirms a push, and lists a ref, only once it is on disk; it
  checks every repository at each start and keeps a damaged one closed; and a
  volume that finds its own older save on its home goes on from it, sending
  again what its cache holds (`AgentfsHomeLostWrites`,
  docs/runbooks/home-server.md, docs/runbooks/stuck-pushes.md). A push now waits for the
  claim's disk to sync, twice for its objects and names and twice for its ref lists.

- **A tree volume's host grew by a copy of a file's line history at each
  save that replaced it.** A program that saves by writing a new file and
  renaming it over the old one left the old version's line map in the
  host's memory until the host restarted, and each version's map is longer
  than the last. A batch of saves of one file also held every version's map
  until it ended. Both are let go now; under 2 KB of each replaced version
  still stays, part of it across restarts ([trees](docs/trees.md#limits)).

- **A client killed during a push left a git process spinning on the git
  server.** `git http-backend` never gives up on a request cut short, so
  such a push could keep a CPU busy and one of the server's git processes
  (`server.cgiWorkers`) until the server restarted. nginx now hands it the
  whole request even when the client is gone; a dead client's fetch also
  runs to its end.

- **The chart's git server's disk filled with small files.** Each save of a
  server-homed volume left loose objects, several times their packed size on
  disk, and git's own gc, which would pack them, also rewrites the
  repository's large packs. The server now packs the loose objects after a
  push that finds 10,000 of them, and merges the small packs; a large pack
  is rewritten only once the newer ones hold half its number of objects,
  nothing is dropped, and a clean-up the disk has no room for is skipped (docs/runbooks/home-server.md).

- **A push to the chart's git server cost a walk of the whole volume.** git
  checked that a push was complete by listing every file of the pushed tree,
  so a one-file save of a large volume took seconds. The server now compares
  the pushed trees with their parents'. That check, and the merging of packs,
  need git 2.98.0, so the server's image builds its own git from source.

- **A tree volume no longer rewrites its whole history index at nearly every
  save.** The history's repack ran as soon as two small packs waited, and each
  run made git write the index over every object twice. On a volume of 70,000
  files that was 44 MB of disk writes for a save of a few bytes. The repack now
  waits for 50 packs, as git's own automatic repack does, or for 64 MiB of
  them, so versions of a large file take more disk between repacks ([trees](docs/trees.md#history-trails-the-files)).

- **A `git fast-import` that died during a batch was left as a zombie.** The
  batch failed with `Broken pipe` and its child was never waited for. It is
  now reaped, and the error is git's own exit status and first line, or no
  space left when that was the cause.

- **A database's first create could fail `ENOENT` with its file made.** A
  tree view numbered an untracked file or a group member by its backing
  file, and forgot an unlinked name only after the unlink returned. A file
  made meanwhile at another name, by another group's call on another thread,
  could get the number the unlink freed and so the unlinked file's inode,
  which the kernel still held. Its create failed `ENOENT` though the file was
  made, and SQLite then opened the database, its `-wal` or its `-shm`
  read-only (`attempt to write a readonly database`). A reused number whose
  known names no longer lead to it is now a new inode.

- **A killed push no longer stops a local remote's pushes for good.** A
  tree volume's process killed inside libgit2's ref update on a path or
  `file://` remote left `<ref>.lock`, and every later push of that ref was
  refused (`tree PushRefused: <remote>: <ref>: failed to lock file`). A
  mirror now removes the ref locks under the volume's own prefix when it
  starts, before its first push, with a `tree RefLockRemoved` line each.
  Locks on the published branch and `packed-refs.lock` stay for an operator
  (docs/runbooks/stuck-pushes.md).

- **A fork's change could stop landing in its root for good.** When a fork
  replaced a new file with another by rename while its root's landings lagged,
  the root gave two files one object, refused the landing, retried it forever,
  held every later change from that fork behind it, and never finished a stop's
  drain. A take now numbers the files it adds from the receiving tree and never
  reads another tree's object map.

### Changed

- **A release of the driver can leave the git server running.** The chart's
  `server.agentfsImage` and `server.image` keep the server on its release
  while the driver moves on, so an upgrade does not close every repository
  while the server reads it again.

- **A setting of the shared class is changed without deleting it.** The
  runbook gives the class a new name and keeps the old one in the same
  upgrade. CI upgrades the charts of the commit before to each commit's, so
  no release needs an object deleted by hand first.

- **What a CSI volume records can change after it is made.** Edit the claim's
  `exclude`, `attributes` or `sqlite` annotation and restart its pod. It took
  a rebind to a static PV before. A claim whose annotations differ from its
  PV's attributes (one made with `claimAdmission` off, or bound to a static
  PV) records by its annotations from its next pod's start.

- **A mirrored remote is synced at most once a minute unless its settings say
  otherwise.** `remote.<name>.agentfsPushInterval` is the least time between two
  syncs to that remote, apart from saves: `5m`, or `0` for one after every
  change, which was the only behaviour before. A stop still sends the last
  changes at once, and a home with no interval is still sent every change
  (docs/remotes.md, "How often a remote is synced").

- **A tree volume records no file larger than its home takes.** With
  `remote.<name>.agentfsMaxBlobSize` on the home, a write, a truncate or a
  move that would leave a larger recorded file answers `EFBIG`, and a patch
  that writes one is held `too_large`. The key was logged as not built before
  (docs/remotes.md, "A remote's largest file").

- **A tree volume's push larger than its remote takes goes in steps.** With
  `remote.<name>.agentfsMaxPushSize` set, a push is measured first, and one
  over the limit has its oldest commits, or a large commit's files, sent ahead
  in pushes within it. The key was logged as not built before
  (docs/remotes.md, "A remote's largest push").

- **A pod starts or leaves soon after its home is back.** Each NodePublish and
  NodeUnpublish of a remote-backed volume asks a home that failed again at
  once. Before, it was asked when the retry schedule's wait ended, up to 15
  minutes later
  (docs/csi.md, "Remote-backed volumes").

- **Breaking: a volume's producer login has a Secret of its own.** On the
  CSI chart's git server, CreateVolume writes the producer login into
  `agentfs-producer-<pv>` (`username`, `password`) and the writer login
  alone into `agentfs-home-<pv>`, so a producer's account can be granted
  `get` on its one Secret without the writer login. **Consumers must act:**
  every producer reads `username` and `password` from
  `agentfs-producer-<pv>`, no longer `producerUsername` and
  `producerPassword` from `agentfs-home-<pv>`. The driver moves nothing for
  an existing volume (it never reads, changes or deletes a Secret): the
  upgrade runbook's commands give each volume its producer Secret, and
  only they remove the old keys. Upgrade the git server before the nodes:
  a create that finds the producer Secret of an earlier attempt sends the
  server's commit a new field, `keep: ["producer"]`, which an older server
  refuses (docs/runbooks/upgrading-the-csi-driver.md, "To the producer
  Secret").
- **Breaking: each CSI remote is a remote object.** A remote of the CSI
  driver is the Secret `agentfs-remote-<remote>` in the driver's namespace
  (`config`, a required `claimNamespaces`, and each file's contents under
  its own key), which the node plugin reads by name, only for a remote a
  class names, through a Role and RoleBinding of its own (its grant). Before
  each host start it writes the node's copy of the remote (files first,
  `config` last, 0700 and 0600) and, while a host uses it, rewrites the copy
  whenever the object changes, so a rotated credential reaches the next
  push; a deleted object removes the copy. CreateVolume refuses a claim
  whose namespace the remote's `claimNamespaces` leave out
  (`PERMISSION_DENIED`), and every refusal names its kind and
  `docs/runbooks/remote-objects.md`. A host start is refused only for a
  remote-backed volume's home with no copy on the node; a mirror refused
  with none is left out of the start, and the host exports
  `agentfs.remote.dropped` for it (alert `AgentfsRemoteDropped`) until its
  next start. The ConfigMap `agentfs-csi-remotes`,
  the Secret `agentfs-csi-credentials`, the CSI chart's `credentials` and
  `remotes` values and the flag `--remotes-dir` are removed: each remote is
  a release of the chart `charts/agentfs-remote`, which renders its Secret
  and grant and can mint a GitHub App's token into it with the External
  Secrets Operator, or is made out of band. Move each remote before
  upgrading (`docs/runbooks/upgrading-the-csi-driver.md`, "To remote
  objects").

- **A patch lands in memory that does not grow with its files beyond the
  tree's own.** A landing on the tree's head walks the two commits and reads
  only the folders that differ, with no whole snapshot of either side; a
  fork's start and a patch's plan read their commit the same way; the take's
  step and its build apply the take's own lists and touch only its keys; a
  long record is streamed into its frame. Measured on Rust's heap (not
  libgit2's or the `git` children's): a take of 10,000 new files held
  31.6 MB beyond the tree's state and now holds 7.7 MB; a landing's builds
  hold about 1.7 KiB for each file the patch adds or edits; the whole landing
  of 10,000 new files peaks 35.5 MB above what was live before it, against
  49.2 MB. The build of the patch's new fork still grows with the tree,
  about 105 bytes a file of it (1,047 before); every other phase of a re-seed
  of 100 files no longer does (docs/performance.md, "Landing a patch").

- **Landing a large patch holds one piece of it in memory, not all of it.**
  The Apply step streams its files' bytes one blob at a time; a landing on
  the tree's unmoved head that the crossing rules leave whole fast-forwards
  with no line judged; libgit2 caches no parsed trees and maps at most 256 MiB of
  pack files. A patch may carry 131,072 paths (was 4,096).

- **`agentfs.patchFetchTimeout` bounds the patch remote's answer, not the
  transfer** (tree volumes). A boot waits at most that long for the remote
  to list its inbox; the patches listed are then fetched whole, with only
  the stall limits of every remote call. A patch of several GB was cut off
  at 30 seconds and, its fetch being atomic, started over at every boot.
  The start of a volume with no home remote waits at most 30 seconds in all:
  a bigger patch is fetched whole while the volume serves, and lands at its
  next start.

- **A patch remote that is down is asked again while the volume serves, and
  raises the alarm** (tree volumes). A start's failed fetch was the last until
  the next start, and nothing but its log line said so. The volume now fetches
  again until the remote answers, with `agentfs.patch.blocked` at 1 until then,
  and a fetch that was killed no longer leaves a ref lock that every later one
  is refused by.

- **A CSI claim sets what its volume records; named profiles are gone**
  (the owner, 2026-12-11). Three claim annotations,
  `agentfs.mcurcio.github.io/exclude`, `attributes` and `sqlite` (on by
  default: the SQLite lines, `agentfs_rules::SQLITE_GROUP_ATTRIBUTES`, come
  first), are read once at CreateVolume and frozen into the PV's volume
  context, which now has six keys (`identity`, `mirrors`, `patchRemote`,
  `exclude`, `attributes`, `sqlite`, at most 4096 bytes). The chart's
  admission policy `agentfs-claim-settings` refuses changing them after.
  The install defines remotes, one file per remote in the ConfigMap
  `agentfs-csi-remotes` (the chart's `remotes`, the flag `--remotes-dir`),
  and a class names where history goes: `homeRemote`, `mirrors` and
  `patchRemote`. A definition setting anything but its own section, or
  `agentfsRootBranch`, is refused. The claim record (`csi.json`) is version
  2. A PV of a release with profiles is refused, naming `profile`, until it
  is rebound to a static PV
  ([runbook](docs/runbooks/upgrading-the-csi-driver.md#from-a-release-with-named-profiles)).
  A profile with exactly one mirrored remote and no `agentfs.patchRemote`
  read its patches from that remote: its class must name it as
  `patchRemote`, as a node-homed class defaults to `none`. A fork claim's
  record of the old release still reads, and DeleteVolume of an old
  volume's claim keeps it without its last push. The node plugin reads
  each claim it provisions, with the `get` its account already had, and
  logs a create the provisioner passed no claim for.
- **`serverMirror: "true"` feeds its repository.** Each host start of a
  server-mirrored volume defines it as the remote `agentfs-server` once
  NodePublish has stored its login; before, no host pushed to it.
  `patchRemote: agentfs-server` is accepted beside it.

- **The chart's git server homes each volume in a repository of its own,
  over HTTPS, with a login of its own** (the owner, 2026-12-08). A class with
  `homeRemote: agentfs-server` keeps each volume in `<install>/<volume>.git`
  on the server `homeServer.url` names (the chart's own by default). Its
  login, made by the server at CreateVolume and written by the node plugin to
  the Secret `agentfs-home-<pv>`, reaches that repository alone, and the
  server's hook takes only the volume's prefix. The server serves HTTPS only,
  with a certificate it makes at run time (or `server.tls.existingSecret`, or
  cert-manager), and its CA in the ConfigMap `agentfs-git-server-ca`; nothing
  is made by Helm's `lookup`. `server.install` names the install in every
  name on the server, so two installs share one server apart. Such a PV's
  name must hold a UUID. New: `agentfs-csi server-setup` and `server-admin`,
  the flags `--server-url` and `--server-ca`, and the remote key
  `agentfsCAInfo`. Removed, with no upgrade path: the one shared
  `history.git`, `server.credentials` and the `agentfs-server` credentials
  key; delete server-homed claims before upgrading
  (docs/runbooks/home-server.md). The server runs `server.cgiWorkers` git
  requests at once (16 by default; the image's `GIT_SERVER_CGI_WORKERS`)
  and waits up to an hour for each; its probes ask `GET /healthz`, which
  nginx answers itself, and the container exits when fcgiwrap or nginx
  does, so a dead fcgiwrap restarts it.
- **`deploy/csi` and the CSI chart pin the agentfs image by version.**
  Both name `0.1.0`, the chart's `version`, never `latest`: the node plugin
  and the hosts pod must run one build, and a restart pulled `latest`
  again. From `main`, pin a commit's image or a digest (docs/csi.md,
  "Install"). A plugin whose keeper is another build while both pods run
  their current templates names the moving tag as the cause.
- **A tree volume's stop does not wait for a take that keeps failing.** The
  release no longer waits on a tree whose queue take is failing (a failed
  builder's included): the volume is released with that tree's entries still
  queued, each named on stderr (`tree DrainLeft`), and the next start decides
  them again.
- **A remote a tree volume cannot push to is left out, saying why**
  (`warning: remote <name> is left out: <key> = "<value>": <why>`): a bad
  name, a relative credential path, a bad `agentfsRootBranch`,
  `agentfsForkRemote = true`, a password or token in the URL, or a URL or
  key the transport refuses. A view whose mount point is, or holds, a
  mirrored remote's credential file is refused: `mount` exits 1, `host`
  refuses the open (`mount_failed`). The `not built` capability `push` now
  names only the push settings tree volumes do not build (a left-out
  remote's `url`, `agentfsMaxBlobSize`, `agentfsMaxPushSize`,
  `agentfsPush`, `agentfsForkRemote`, `agentfs.pushInterval`,
  `agentfs.forkRefs`); a remote's `fetch`, `push` and `mirror` are `other`.
- **The recording engine's remotes code moved to `agentfs-transport`**
  (the SSH transport, credentials, known_hosts, proxies, the branch claim
  and the push stop), unchanged in behaviour and messages; `agentfs-core`
  pushes through it.
- **CSI `onDelete: delete`** is refused with "a deleted claim's volume is
  kept, because no remote is sure to hold all of its history".
- **The landing rules are a crate of their own, `agentfs-referee`.** `land`,
  `sync`, `touches`, the queue's order and locks, and the values they read
  (`EventNumber`, `LineVersion`, `MergeFileIdentity`, `NameHistory`) moved
  out of the tree engine, with their own error (`agentfs_referee::Error`,
  mapped into the engine's as before) and their tests, which run in seconds.
  The crate and the four domains are `no_std` outside their tests, from the
  ranks the workspace manifest marks `no_std = true`, which agentfs-repo
  checks; `agentfs-lines`' file and process half is its default feature `io`,
  which the landing rules build without (`ci/check-deps.sh`)
  (docs/library/referee.md).
- **Each library item has one path.** An entry's metadata (`Kind`, `Perm`,
  `Attrs`, `Meta`) is the shared kernel's, `agentfs::contracts::meta`, and a
  tree's identity is `agentfs::contracts::TreeId` only: the engine no longer
  re-exports them, and agentfs-repo refuses a crate the library re-exports
  that re-exports another crate's item. A permission that is not four octal
  digits is `NotAPerm`. The engine's `Error::Reconcile` is `Error::Lines`.
  `History::wait_checkpointed`, `wait_compacted`, `wait_compactor` and
  `stages::holds_on_this_thread` are behind the engine's `test-util`
  feature (docs/library/engine.md, "Test builds").
- **The CLI's package is `agentfs-cli`.** Its directory is `crates/agentfs-cli`
  and its binary is still `agentfs`; build it from source with
  `cargo build --release -p agentfs-cli`. The package `agentfs` is the
  library crate (below).
- **`agentfs init` and `mount` run the tree engine.** `agentfs trees` is gone:
  `init --volume NAME [--include FILE]... [--owner UID:GID]` creates or finds a
  tree volume (`<name> <id> created|found`), `mount ROOT` serves it (with every
  former `trees mount` flag, plus `--on-stale-mount refuse|hold|recover`,
  `--seal-mountpoint` and a trailing `-- COMMAND` that runs once every view is
  up and drains the mount when it exits), and `fork end --fork-key KEY` ends a
  keyed fork. Each mount logs, at every boot, every operator setting whose
  capability tree volumes do not build yet (`not built: remote.origin.url
  (push): ...`) and counts them in the `agentfs.not_built` gauge, and refuses
  an include under a view. A view restarted after a crash stacks over the stale
  mount its predecessor left. `init`, `mount` and `fork end` refuse `--root`
  (`AGENTFS_ROOT`) and a recording state area (move it with
  `docs/runbooks/upgrading-the-sidecar.md`); every recording command (`status`,
  `push`, `restore`, `run` and the rest) refuses a tree volume, saying it is not
  built yet; the check reads the tree format's marker, refuses when it cannot
  read it, and covers `fork create --source-state`. `mount` refuses a mount
  point inside the state area, an include under a view at any depth, and
  every other refusal before it creates or seals a mount point; it logs an
  `includeIf` line as not built, logs not-built settings on a held boot too,
  stacks only over a view's own stale mount (never a new unkeyed fork over a
  crashed one's), and detaches dead layers left under `<state>/stack/` at
  start.
- **The sidecar, its chart, the Docker examples and Hermes run the tree
  engine.** The sidecar's init container runs `agentfs init --include
  /etc/agentfs/config`, and the sidecar mounts `/agentfs/workspace` with
  `--on-stale-mount recover` and `--seal-mountpoint`; the rule files are
  `history.git/info/exclude` and `info/attributes`, and there is no backing
  tree. The Docker examples create the volume with `init --include --owner`
  (no chown), and Hermes' migration Job copies the files in through `mount
  -- COMMAND`. History is `/data/state/history.git`, branch `root`. A remote
  or patch source in their settings is logged as not built at every boot.
  `docs/runbooks/upgrading-the-sidecar.md` moves a recording volume onto a
  tree volume, archiving the old state area.
- **The CSI driver runs the tree engine.** CreateVolume runs `agentfs init
  --volume <name> --include <profile>.config` and installs the profile's rule
  files; the node plugin runs one `agentfs host` per volume in use on its node,
  driving it over the child's standard input (a Unix socket only the plugin
  holds; JSON lines, protocol v2: `open`, `close`, `reconcile`, `fork_create`,
  `fork_end`, each request and reply in an envelope with an id, answered in
  any order, so a close that waits for a held file stalls only the requests
  about its mount, client or fork). A plugin refuses a host of another
  protocol version (`FAILED_PRECONDITION`). EOF, SIGTERM or SIGINT drains a host with no view open; a host
  with views open exits 3 at once and leaves their mounts stale, as a crash
  does, so a plugin restart keeps every pod's view and a fork claim's one
  writer. A drain logs `tree DrainBlocked` naming the clients of other
  launchers it waits for. Views mount as type `fuse.agentfs`. NodePublish opens a view directly at the
  kubelet's target with the pod's context (`Agentfs-Pod`, `Agentfs-Namespace`,
  `Agentfs-Pod-Uid`, `Agentfs-Node` trailers); there is no NodeStage. A crashed
  host, or a restarted plugin, opens every published view again, stacked over
  the stale mounts, rebinding each client. Only NodeUnpublish ends a view's
  record: an open the new host refuses keeps it, and one refused for a
  reason that can pass is tried again with backoff (docs/csi.md,
  "Recovery"). One pod per claim: a second is
  refused (`several pods on one volume are not built`). DeleteVolume of a root
  claim drains the volume through a host and keeps its directory
  (`csi.retained.json`); a static PV mounts a kept volume again. A **fork
  claim** (a fork class, `fork: "true"`, `landing: automatic`, with a
  `dataSource` claim on the same node) is an in-volume fork of its source,
  owned by Trees under the claim's PV name, served by the source's host and
  landing in the source automatically; DeleteVolume ends it. Refused as not
  built: `onDelete: delete`, `startFrom`, `workloadMounts`, `link: unlinked`
  and `remotes`, `landing: approval` and forks of forks (both refused by
  Trees). Each host logs push, patch and LFS settings as `not built:` and
  counts them in `agentfs.not_built` through the `OTEL_*` variables the plugin
  passes on. A recording-format volume is never served or deleted: NodePublish
  and DeleteVolume answer `FAILED_PRECONDITION` naming the directory and
  `docs/runbooks/moving.md`, which archives it and moves its files onto a tree
  volume. `agentfs host --launcher ID --volume NAME` is new, and
  `agentfs_contracts::host` holds its messages.

### Removed

- `agentfs-csi`'s named profiles: the StorageClass parameter `profile`,
  the flag `--profiles-dir`, the ConfigMap `agentfs-csi-profiles`
  (`deploy/csi/profiles/`) and the chart's `profiles`.
- The recording engine's standalone mount (`agentfs mount BACKING MOUNTPOINT`,
  with `--passthrough`, `--threads`, `--unmount-grace`, `--push-grace`,
  `--workload-mount` and the sandbox overlay's `--sandbox-overlay` and
  `--sandbox-owner`; the fronts keep their own), `probe --sandbox-overlay`, and
  the recording `init` (`--branch`).
- `agentfs-csi`'s recording-engine flags: `--mount-dir`, `--passthrough`,
  `--front-threads`, `--stage-wait`, `--publish-wait`, `--unpublish-grace`,
  `--unstage-grace`, `--history-wait` and `--release-scan-interval`
  (`AGENTFS_CSI_RELEASE_SCAN_INTERVAL`), with the release scan, the push and
  fork finishing it ran, NodeStage and NodeUnstage, and start classes.
- The sandbox overlay's manifests: `deploy/examples/sidecar-sandbox-overlay`,
  the sidecar chart's `sandboxOverlay` values and the overlay runbook. No
  launcher offers the overlay.
- The CI jobs that drove the standalone recording launcher: remotes over
  HTTP, HTTPS and SSH, shared and failing remotes, LFS, patches, several
  pods, NFS, SQLite, recovery, the runbooks, mergiraf, the Docker
  restart-and-patch job, and the `bench.yml` and `power-loss.yml`
  workflows. The recording engine is covered by its Rust tests.

### Added

- **Volumes on a disk of their own, with no remote or with remotes that may be
  down.** A class with
  `baseStorageClass: <class>` has the CSI driver make each volume a disk of that
  class (iSCSI, a cloud's block storage), which follows the pod between nodes
  and asks no remote anything. A disk moves only once the old node's kernel has
  let it go; after a node's death the volume waits until someone says that the
  node is off. Its class may name `mirrors`, one of them the `patchRemote`: none
  holds a start, a stop or a move, and their logins stay off the disk
  (`agentfs.loginDir`). The chart installs what it
  needs with `disks.enabled: true`
  ([csi](docs/csi.md#16-volumes-on-a-disk-of-their-own),
  [runbook](docs/runbooks/disk-volumes.md)).

- **A files branch: a tree volume's live files as plain files on an ordinary
  branch, changed by pull request.** `agentfsFilesBranch` and
  `agentfsFilesFolder` on a remote keep one folder of that branch equal to the
  live files, and a commit anyone else puts there lands in them while the
  workload runs, by the rules that land a fork: whole, beside live edits of
  other lines, or not at all. A refused change is told on the branch and kept on
  `agentfs-retry/<commit>` to try again (docs/branches.md). On Kubernetes a
  remote's object gives one claim its branch (`filesBranch` in the remote chart;
  upgrade the driver first). A remote-backed volume has one
  too: the branch is sent only what its home holds, and follows the volume to
  its next node. A volume that used one cannot be opened by
  an older release.

- **A merged pull request shows on GitHub whether it is live.** Where the
  remote of a files branch names an environment (`agentfsGithubEnvironment`,
  `filesBranch.githubEnvironment` of the remote chart), agentfs keeps a
  Deployment to it for each change: queued, live, or refused with the reason.
  The login then needs Deployments: write and Pull requests: read. Nothing
  waits for GitHub ([docs](docs/branches.md#on-github)).

- **What git costs, how long requests take and how big the store is.** Tree
  volumes export each `git` command's runs, time, processor time and bytes
  written (`agentfs.git.runs`, `.time`, `.cpu_time`, `.written`), the
  process's bytes written (`agentfs.process.written`), a histogram of each
  FUSE request until its reply (`agentfs.request.duration`), and
  `agentfs.store.size`, `.packs` and `.objects`. `setattr`, `unlink`,
  `rename` and `fsync` are now ops of their own in the `agentfs.request*`
  figures, so `other` is smaller than before (docs/telemetry.md).

- **A hung host and a stalled landing say why.** A remote-backed volume's
  host exports its phase (`agentfs.host.phase_age`) and each step it waits
  for (`agentfs.host.step_age`), and prints `tree HomePhase` at each change.
  Tree volumes export how far history trails (`agentfs.history.lag`,
  `.unbuilt`, `.unbuilt_age`, `.overlay`), their work by stage
  (`agentfs.stage.*`), `agentfs.object.writes`, `agentfs.git.children` and
  `agentfs.process.resident_memory`. `tree HistoryLagging` and `tree
  HistoryStalled` name the lag and the overlay, each with its limit
  (docs/telemetry.md).

- **One CSI class for every namespace.** A class's `mirrors` and
  `patchRemote` may name `{pvcNamespace}`, the remote named after the
  claim's namespace (`agentfs-remote-<namespace>`), resolved at CreateVolume
  and written by name into the PV's volume context. The CSI chart's
  `remoteClass` makes such a class, homed on the git server, so a workload
  adds nothing cluster-wide: its remote, a release of `charts/agentfs-remote`
  named after its namespace, whose `claimNamespaces` left empty admits that
  namespace alone. A claim from a namespace with no remote is refused
  `no-namespace-remote`, naming the remote chart to install; a namespace
  named `none` or `agentfs-server` has none (docs/csi.md, "One class for
  every namespace"). `none` is refused as a remote's name.

- **A remote's `claimNamespaces` is judged at each host start.** The CSI
  node plugin judges each remote a volume's host uses by the namespace of
  each pod it serves, so a static or rebound PV reaches a remote only from
  a namespace it admits, and narrowing `claimNamespaces` takes effect at the
  next start: a home that does not admit it refuses the start, and a mirror
  is left out with `--dropped-remote <remote>=claim-namespace`.

- **A patch from a directory.** `agentfs patch submit --dir DIR` builds one
  patch from a directory, as the volume's rules record it, and queues it: a
  volume seeded with one Apply step and one commit, with no trip through the
  mount. A second run sends only the paths that changed against the
  published root (docs/patches.md, "A patch from a directory").

- **Remote-backed CSI volumes.** A class with `homeRemote: <remote>` keeps
  each volume's history on that remote of its profile, its home, and a node
  only a cache: the PV names no node, so the pod lands on any node and a
  drain moves it. CreateVolume makes the volume on the home (`agentfs init
  --home`, a retry adopting the prefix of the same name) and keeps nothing on
  the node; the handle is `<pv>.home-<remote>`, and only ReadWriteOncePod is
  accepted. One ref on the home coordinates the nodes, `line`
  (`refs/agentfs/<volume>/v<major>/line`): a commit whose
  `Agentfs-Line-*` trailers name its kind (create, take, stage or release),
  the pod uid that holds it (its hold) and every carried tip. A start takes
  the line for its pod, leased at the value it read, lays the cache out from
  the take's tips with full history, and serves only once its `VolumeStaged`
  lands on the line (`agentfs host --home`); it waits (exit 69,
  `Unavailable`) while the home cannot serve it. Every write to the home is
  one `git push --atomic` of the changed tips and a new `line`, `line`
  leased with `--force-with-lease` at the value the writer last landed and
  each tip a fast-forward; a home must advertise `atomic`. A write whose
  result is unknown is judged by reading `line` back, never sent again
  blindly. A planned move's NodeUnpublish answers `Aborted` until the
  home's line holds every recorded change and the line is released, with
  no deadline. After a node's death the new pod takes the line, saving the
  value it overtook under `fenced/<hold>/line`; the dead pod's later writes
  land nothing (`tree HomeOvertaken`) and save only what the line lacks,
  under `fenced/<its hold>/` (`tree PushFenced`). The volume's other
  mirrors trail its home: they are sent only values at or before the last
  stage or release that landed on the line, and nothing once the cache is
  fenced (`tree MirrorHeldBack`). A start whose home redirects waits as
  `Redirected`, and the CO is told to fix the URL. DeleteVolume keeps the
  volume on its home. Homes made before this change are not read: replace
  every node plugin pod (the chart uses `OnDelete`) before moving a
  remote-backed volume.
  `agentfs.home.unsettled_age` and the example alert `AgentfsHomeUnsettled`
  report a home left behind; `agentfs.home.fenced_saves`
  (`AgentfsHomeFencedSaves`) a forced move's tail saved under `fenced/`,
  `agentfs.home.stops_refused` (`AgentfsHomeStopRefused`, by `reason`) a
  planned stop refused for a live fork or an unsettled home, and
  `agentfs.home.forks_left` (`AgentfsHomeForksLeft`) forks a lay-out left on
  the home; a host flushes them at its exit. A lagging mirror of a
  remote-backed volume catches up from the new node's cache after a move, a
  patch on a base older than the move lands, a fenced tail or a stage never
  served reaches no mirror, and a stop that ended without the home settled
  is refused (service tests), which the host turns into a non-zero exit. The new pod of a
  planned move starts only once the old node's leaving has settled: the
  driver now has the attach step (below). Forks of remote-backed volumes and homes on a disk attached where
  the pod lands are not built (docs/csi.md, "Remote-backed volumes").

- **The CSI driver's attach step.** The CSIDriver says
  `attachRequired: true`, and a controller Deployment runs csi-attacher
  (pinned by digest, its own account, leader election) beside
  `agentfs-csi --controller-only`, which answers ControllerPublish and
  ControllerUnpublish and does no work. It runs two replicas that prefer
  different nodes, at priority `system-cluster-critical`, with livenessprobe
  on its socket and a PodDisruptionBudget of `maxUnavailable: 1`, so a
  drain of the leader's node leaves the other replica to take the lease. Kubernetes attaches a ReadWriteOnce
  or ReadWriteOncePod volume to one node at a time, and detaches it only once
  the old node's kubelet has unpublished it, so a remote-backed volume's new
  pod waits (a `FailedAttachVolume` event) until the home holds every change of the
  old one, under a plain `kubectl drain`. A node-homed volume is attached
  only to the node its PV names. The node plugin's account may now read
  VolumeAttachments, as csi-provisioner needs for a driver that attaches.
  `attachRequired` is immutable: an install
  from before this deletes the CSIDriver object
  (`kubectl delete csidriver agentfs.mcurcio.github.io`) before
  `kubectl apply -k deploy/csi` or `helm upgrade` (docs/csi.md,
  "Requirements"). Deleting the CSIDriver unmounts nothing, but rolling a
  node of a release before the hosts pod stops its hosts: a pod left running
  on one of its volumes reads `ENOTCONN` until it is deleted, so drain the
  node first (docs/runbooks/upgrading-the-csi-driver.md). A volume an earlier release
  made, its context `{profile, volume}` (or a static PV's `volumeName` and
  `onDelete`) with no identity record, reads as a volume on its node: it is
  attached to the node its PV names, and NodePublish serves it, adopting a
  static PV that release never published when the volume on the disk has
  its name. `ci/e2e-csi-upgrade-from-main.sh` upgrades a volume in use from
  main's driver as the upgrade runbook says.

- **Failed takes are visible.** A take that fails writes `tree TakeFailed`
  when it starts failing; the metrics `agentfs.takes.failing` and
  `agentfs.takes.failed` and the example alert `AgentfsTakeFailing` report it,
  and the recording-failures runbook says what to do.

- **Tree volumes push to their remotes.** Every launcher of a tree volume
  (`agentfs mount` and `agentfs host`, so the sidecar, the Docker examples,
  the CLI and the CSI driver) mirrors each `[remote "<name>"]` of its
  operator settings: the volume's root, collision refs and rows under
  `refs/agentfs/<volume>/v<major>/`, its notes under
  `refs/notes/agentfs/<volume>/v<major>/`, created or fast-forwarded, never
  forced and never deleted, over paths, `file://`, HTTP(S) and SSH with the
  recording engine's credential, host-key and proxy keys. An attempt is due
  at start and whenever the root or a collision moves; a failure is retried
  60 s doubling to 15 min. A ref another writer moved is saved under
  `diverged/<ref>/<found>`; a prefix holding another volume's commits (a
  reused name, a re-created volume) is left alone. Until alarms are built,
  each change of a remote's state is a stderr line (`tree PushFailed`,
  `PushDiverged`, `PushRefused`, `PushHeldBy`, `PushSettled`), and each
  mirrored remote's `url` is logged and gauged as not built `(alarms)`
  (docs/remotes.md, "Tree volumes").
- **`remote.<name>.agentfsRootBranch`** publishes the root as
  `refs/heads/<name>` on that remote too. A new name never deletes or moves
  the branch under the old one.
- **`mount` and `host` take `--push-grace DURATION`** (default `5s`): at a
  stop each remote gets one last push of every record built, printed as
  `final push: <remote>: <outcome>`.
- **`agentfs-replication` and `agentfs-transport`.** The Replication domain
  (`agentfs::replication`, pure and `no_std`) decides each mirror's
  attempts; the transport crate holds the remotes' code both engines push
  through (docs/library/transport.md). `agentfs-service`'s `Domains` gains
  `mirrors`, `settle_mirrors`, `stop_mirrors` and `credentials_under`, and
  the features `https` and `ssh`.
- **`agentfs-service`: a working volume from the library.** A consumer
  serves a tree volume through `agentfs::service`: its composition root
  mints a `Launcher`'s capabilities, `init` makes or finds the volume,
  `Domains::stage` serves it with the operator settings it read, and
  `unstage` drains it until it is released. The binary's `init`, `mount`,
  `host` and `fork end` use the same crate, the only one that composes the
  domains (docs/library/service.md). `agentfs init` now prints a failed
  recovery as `error: <reason>`, and a recovery that finds another format
  with the same message as a create that finds one. `agentfs fork end`
  prints a state area it cannot open in the Volume domain's words
  (`opening tree state: no volume here: create it first ...`), exit status
  unchanged.
- **`agentfs-engine`'s `test-util` feature.** The engine's items only tests
  call (creating a volume with a hand-made id, opening one around the
  service, the compaction gate, opening the git store directly) are behind it, off by default, and the library
  crate `agentfs` never turns it on; the row writes and a client's end are
  crate-private (docs/library/engine.md, "Test builds").
- **The library crate `agentfs`.** The one crate a consumer depends on: the
  tree engine, the shared kernel and the Volume, Clients, Trees and Rules
  domains under one name (`agentfs::engine`, `agentfs::contracts`, ...), with
  a doctest that opens a tree volume through it. It does not re-export the
  recording engine or the FUSE layer. No crate of the workspace depends on it
  (docs/library/agentfs.md). The domains' contract and invariants are on
  their own page, docs/library/domains.md.
- **`AgentfsNotBuilt`.** An example alert rule, a warning while
  `agentfs_not_built` counts a configured operator setting whose capability
  tree volumes do not build yet, labelled by capability. The telemetry,
  OTLP-transport and alerts checks run it against a tree mount.

- **Tree views: launcher support.** A new tree volume records its root
  directory with the owner its launcher names (`VolumeSpec.root_owner`,
  `UID:GID`), else the creating process's. A tree volume's operator settings
  are `<state>/config`, git-config syntax, holding `include.path` lines that
  libgit2 follows; every configured key tree volumes do not build yet (push,
  patches, LFS, other) is classified, and the `agentfs.not_built` gauge counts
  them by capability. Tree views mount as `agentfs:<volume>` with subtype
  `agentfs`, so `probe` and stale detection see them, and a view can stack over
  a stale mount of its volume left by a view host that died, detaching the
  stale layers when it ends. The stale-mount helpers are one module,
  `agentfs_fuse::stale`, shared with the recording mount.
- **Tree views: operator rules and the untracked area.** A tree volume reads
  `history.git/info/exclude` and `history.git/info/attributes` when it opens.
  A new name they leave out (`-agentfs`, an `info/exclude` pattern), a `.git`
  name, anything inside a nested repository and anything under an untracked
  directory lives in the tree's untracked area: an ordinary Linux file the view
  merges into the tree, never journaled, gated, landed or in history, so
  secrets, SQLite databases, sessions and logs work through the mount and stay
  out of history. A tracked entry wins its name, and rules decide only for new
  names. A new fork starts with a copy of its upstream's untracked area, taken
  at one instant while the upstream's untracked writes are held; a dropped
  fork's area is removed. A rule tree volumes do not build (`agentfs.<name>`,
  `filter=lfs`) refuses the volume, naming its line. The Rules domain is the
  new pure crate `agentfs-rules`.
- **Tree views: a whole-file replace, and `-agentfs` on tracked paths.**
  `TreeActor::replace_file` makes the atomic save a program makes by renaming
  a finished file over a tracked one in one step: the file keeps its identity
  and its unchanged lines keep theirs, and history never shows the temporary
  name. A tracked file or link that `-agentfs` marks leaves history when the
  volume opens: its bytes, mode and owner move to the tree's untracked area and
  one `Unlink by agentfs` commit records it. The recording engine's operator
  rules use the Rules domain's matcher.
- **Tree views: moves between the tree and the untracked area.** A rename
  from an excluded temporary file onto a recorded name (Python's
  `NamedTemporaryFile` plus `os.replace`, an editor's atomic save) records one
  whole-file save that keeps the file's and its unchanged lines' identities,
  and history never shows the temporary name; a descriptor still open on the
  temporary file answers `ESTALE` to writes. A tracked file or link renamed
  onto an excluded name moves out: its removal is recorded and the area holds
  its bytes. Directories across the two answer `EXDEV`, so `mv` copies. A hard
  link within the untracked area works; `mkfifo` and a unix socket's `bind`
  work and are never recorded; `O_TMPFILE` in an untracked directory answers
  `EOPNOTSUPP`.
- **Tree views: M2 fixes.** A directory's record in history is named by its
  path's blob id, with the path inside, so a clone or checkout of history
  works however deep a directory is. `fsync` and close of a descriptor make
  every record so far durable, a `chmod` or `futimens` of the file included.
  A save no longer moves a file's atime. A sync that would show an upstream
  entry under a directory the fork's undecided change removed fails and waits
  for the upstream's decision instead of hiding the entry. A take adds at most
  2^20 directories.
- **Tree views: forks land directories, metadata and links by the model's
  rules.** A fork's change lands in its upstream, and a sync brings the
  upstream's decisions back, by rules 13 to 15: an entry's kind, mode, owner
  and group are one value, which lands over the value its writer saw; a
  directory is its path, so two trees making one directory agree, and a
  directory's rename moves everything under it as one change; a link is a file
  whose bytes are its target. A change that loses by these rules loses whole,
  and its landing's `Agentfs-Collisions` names the cause and the entry:
  `metadata`, `directory-not-empty` or `directory-gone`. The conformance replay
  runs the rules' scenarios on the library and on real mounts, comparing each
  tree's directories, kinds and metadata and each loss's cause, and reads
  invariant D1 (every entry's parent is a directory) from history.
- **Tree views: owners, links and times.** A view presents each entry's
  recorded owner and group; root can `chown`, an owner can `chgrp`, and the
  kernel lets each user do what the recorded modes and owners allow
  (`default_permissions`). A set-group-ID directory gives new entries its
  group, and new subdirectories keep the bit. `symlink` and `readlink` are
  served, links rename and unlink like files, and opening a link answers
  `ELOOP`; a regular file's `mknod` is a create, any other `EPERM`. `touch`
  and `utimensat` set times that survive a restart and build no commit. The
  mount root starts owned by the process that ran `trees init`, mode 0755: a
  chown through the mount gives it to a workload. `trees mount --owner`
  (`AGENTFS_OWNER`) and the grant's presented owner are removed.
- **Tree views: directories, modes and links.** A tree view serves
  directories: `mkdir`, `rmdir`, files in any directory, and renames across
  directories, a directory moving with everything under it, with POSIX's errors.
  Each entry's kind, permission bits and owner are recorded (`lines/` is
  `[identity, line map, meta]`, each directory a `dirs/` record, the root's
  `dirs/root` in the Root commit), files keep git's modes in history (`100755`
  for an executable, `120000` for a link), and `chmod` through a view is
  recorded. The view shows each entry's recorded mode and times. The library also records symbolic links, owners
  (`set_meta`) and explicit times (`set_times`, no commit); times are each
  tree's own, kept by the journal, never in history. Commits are
  `Agentfs-Format: envelope-2` and the state format `agentfs-trees-11`:
  earlier tree volumes do not open.
- **Tree views: recovery converges after a lost event.** An unkeyed fork with no
  client attached ends at the next judgement (boot, a last detach, a landing),
  so a crash between a client's end and the fork's end, or between a fork's
  create and its first attach, no longer leaves the fork open for good; the
  boot's reconcile releases the writer claim of a fork that dropped before its
  claim was released. The Stop drain ends every client of its launcher, and a
  reconcile that cannot record says `tree ReconcileFailed`. Every event a
  launcher's call causes carries the launcher's pod trailers, and every event by
  `agentfs` the serving process's. The tree e2e scripts bound each wait on a
  mount (a drain that never releases fails within two minutes).
- **Tree views: the volume's lifecycle.** `trees mount` stages the volume
  (`VolumeStaged` on `refs/agentfs/volume`) before it serves. SIGTERM, SIGINT or
  unmounting every view drains it (`VolumeDraining Stop`): no client attaches,
  each client is detached with its open files saved, each view unmounts lazily,
  and once no client is attached and every queue is empty the volume is released
  (`VolumeReleased Keep`) and the process exits 0. A failed builder holds the
  release (the volume stays draining, recording goes on); a stopped actor exits 1.
  Each move is one journal step with its event commit, durable before it returns.
  The recording-failures runbook's section 7 covers a tree mount that will not
  start or stop; the domains' invariants are in docs/library/core.md.
- **Tree views: fork keys, end and drop.** `trees mount --fork-mount DIR` mounts
  a new fork, which ends when its view is unmounted, or with `--fork-key KEY` the
  open fork under that key: a second create under a key returns its fork and
  writes nothing. `trees end --fork-key KEY` ends a keyed fork (exit 75 while a
  mount holds the volume). An ended fork drops once its upstream's queue holds
  nothing of it, no file is open in it and no fork names it: one journal step
  (`Change::Drop`) with its `ForkDropped` row, after which its branch, queue
  entries and checkout are gone while its row chain, collision refs and landed
  saves stay; its writer claim is released (`ClaimReleased`). Ends and drops are
  commits on the fork's chain (`ForkEnded`, `ForkDropped`), judged from the
  journal at boot, after each landing and at each end, so a failing builder holds
  none back (docs/trees.md, "Forks: keys, end and the drop"). `trees fork`,
  `--sandbox`, `--fork`, `--sandbox-writer` and `--sandbox-read-only` are gone:
  use `--fork-mount`, `--fork-key`, `--fork-writer` and `--fork-read-only`.
- **Tree views: clients and sessions.** Each view of `trees mount` is a client of
  its tree, attached through the Clients domain, and every save names it:
  `Agentfs-Writer: <label>#<n>@<launcher>/<tree>` (`root-client#5@cli/root`), its
  number the attach's journal step. A view reaches its tree only through its
  client's session (`agentfs_core::session`): a read-only client's writes answer
  `EROFS` (`--read-only`, `--fork-read-only`), and a session reaches only its
  own open files. A fork has one writer for life: a second read-write mount of it,
  live or after a clean unmount, exits 1. After a kill the next mount rebinds the
  client (same id, the new pod context); a clean unmount detaches it, its open
  files saved and durable first. Attach, rebind and end are commits on
  `refs/agentfs/clients/<tree>` (`Attached`, `Rebound`, `AttachmentEnded`,
  `LastDetached`), durable before they return, never waiting for history. The
  view host is `agentfs_fuse::tree_view::ViewHost` (docs/trees.md, "Clients").
  `--writer` and `--fork-writer` are now client labels: safe names of at most
  64 bytes.
- **Tree views: volume events on record as commits.** A fork's row is a commit
  on its own chain, `refs/agentfs/trees/fork/<n>`, beside the fork: its tree is
  `row.json` (the row with its audit stamps) and its message the event
  (`ForkCreated`, with `Agentfs-Kind`, `Agentfs-By`, `Agentfs-Event` and the
  volume and pod trailers, `Agentfs-Format: row-1`). The fork's branch and its row
  are one journal record, durable before the call returns; the event commit is
  built behind it. A mount's new fork is created through
  the Trees domain on the new store adapter (`agentfs_core::store::TreeStore`).
  Rows and queue facts are read from the journal, never Git, so they answer while
  the builder lags or fails (docs/trees.md, "Rows and event commits"). The tree
  state format is `agentfs-trees-10`; a state area of any other format is
  refused, never converted.
- **Tree views: a large file costs its save, not memory.** A line map holds each
  line's identity and version as runs, never its bytes: bytes have one home, the
  file. A save's alignment reads both versions a line at a time (a new file and an
  append run no `git diff`), git streams blobs over 8 MiB, and a take's merged
  files are written from their sources into chunk records of at most 16 MiB, so a
  take of any size records. A 1 GiB save builds in about 40 s with the builder at
  17 MiB (one local run); the figures add `history_1g` and `memory_1g`. Opening a
  volume never waits for history: it serves the journal's records replayed on the
  trees as built, and a failed build raises its alarm without refusing the open.
  No record after a checkpoint names a step the checkpoint covers
  (docs/trees.md, "What a commit holds", "File maps"). The tree state format is
  `agentfs-trees-9`; a state area of any other format is refused, never
  converted.
- **Tree views: file maps and journal segments.** No file's bytes are held in
  memory: a file is a map of journal frames and its checkout as built, so a write
  costs its own bytes at any file size and a close compares only the bytes the
  open touched. The journal is a directory of 64 MiB segments (`journal/`); a
  compaction writes a checkpoint segment and drops the segments behind it, and a
  file held open pins only its own frames. Checkouts write each file by rename, so
  a reader keeps the version it opened. A save record carries a digest of the
  file's pieces in place of a checksum. A map holds no descriptor: a checked-out
  base is a hard link in `bases/`, read through a cache of 256 open files. The
  figures add `close_1g` and `write_1g` (docs/trees.md, "File maps").
- **Tree views: a save costs its change, not the tree.** A commit keeps each
  file's bytes, line map and name history under two levels of hashed folders
  (`files/<aa>/<bb>/<name>`, `lines/...`, `names/<cc>/<dd>/<id>`), and the builder
  rewrites only the changed files' folders. `metadata.json`, `namespace.json` and
  the object table refs (`refs/agentfs/objects/<tree>`) are gone: object numbers
  live in the journal's checkpoint. A new file's first save runs no `git diff`.
  Checkouts mirror `files/` (docs/trees.md, "What a commit holds").
- **Tree views: history is built behind the calls.** A step's journal record is the
  change itself; the call path runs no git. A builder thread makes the commits with
  `git fast-import` behind it, and Git's refs, commits and checkouts show only what
  is built (`Recording::settle` waits for it), recorded in `built.log`. A failed
  build is retried and never fails a call.
- **Tree views: takes are decided off the actor.** A queue take is decided on
  built history with the actor unlocked, so calls go on while it judges, and lands
  only if nothing it read changed since; otherwise it is decided again
  (docs/trees.md, "Takes").
- **Tree views: a call is journalled without an fsync.** A write, create, rename
  or unlink is in the journal before it returns and survives a crash of agentfs;
  close, fsync, an `O_SYNC` write or an fsync of the view's directory make it
  power-cut safe, with waits sharing one fsync. The journal's frames are `AFJ3`.
- **Recording.** A FUSE filesystem (`agentfs mount`) that durably records
  every change boundary (a close after a change, a rename, a delete, a
  link) before the call returns, through a journal with group commit and
  crash recovery, then commits it to a git branch the workload cannot see.
  Kernel passthrough is used on Linux 6.9 and later.
- **Path rules in git's own files**: `.gitignore`, `.gitattributes`,
  `.lfsconfig` and `$GIT_DIR/info/*`, with nested repositories and
  worktrees excluded by default.
- **Pre-commit checks**: git's fsck rules, including `.gitmodules`, and a
  per-remote maximum blob size, at record time and at commit time.
- **Remotes**: any number per volume, or none; local, `file://`, `http://`,
  `https://` (the `https` feature) and SSH through agentfs's own russh
  transport (the `ssh` feature), with token, key, ssh-agent and
  passphrase credentials re-read when rotated, verified host keys and
  `@cert-authority` host certificates, HTTP proxies, and a per-remote
  maximum push size that pushes a backlog in steps. Pushes are
  fast-forward only; a divergence is saved and alarmed, never overwritten.
- **Git LFS**: large files stored as LFS objects, uploaded before the
  commits that reference them, with concurrent and resumable transfers,
  `agentfs lfs fetch` and `agentfs lfs prune`, and a per-remote object
  size limit.
- **The `fsync` class** for databases changed in place, such as SQLite:
  whole-group captures at `fsync`, on a timer and at close, each a
  consistent point in time; hourly geometric repacks.
- **Recovery**: `agentfs restore` and `agentfs revert`, live through a
  running mount or directly, each recorded as one commit; operator
  runbooks for each failure mode.
- **The patch queue**: producers queue single-commit patches on a volume's
  remote (`agentfs patch submit`); each mount applies them in order before
  the workload sees the tree and blocks on the first that fails, with an
  alarm.
- **Several mounts of one volume**: `agentfs serve-history`, the volume's
  only writer of history, and fronts (`agentfs mount --history-service`)
  that hand it each change over gRPC on a Unix socket; each pod commits as
  itself.
- **The CSI driver** (`agentfs-csi`): agentfs volumes as
  PersistentVolumeClaims for unprivileged pods on one node, with operator
  profiles per StorageClass and crashed volume hosts restarted. Several
  nodes writing one volume are not supported, by decision.
- **Forked volumes**: a fork of a volume for a sandbox, created, finished
  and published as one change, and delivered by inbox, branch, pull
  request head, command or webhook.
- **Telemetry**: OpenTelemetry metrics, traces and logs, exported over OTLP
  gRPC or http/json, with TLS (`otlp-tls`); alarms on stderr.
- **Deployment**: the container image `ghcr.io/mcurcio/agentfs`, example
  Kubernetes manifests for the sidecar and the CSI driver, `docker run`
  and Compose examples, Helm charts for the CSI driver and the sidecar
  (published to `oci://ghcr.io/mcurcio/charts`), and example Prometheus
  alert rules with runbooks.
- **Tree views identify their volume and writers** ([trees](docs/trees.md)):
  `agentfs trees init --volume NAME` (required) gives a volume a random id,
  finds it again under the same name with nothing written, and refuses
  another name. Every commit carries `Agentfs-Event`, `Agentfs-Volume`,
  `Agentfs-Volume-Id` and the writer's pod context (`--namespace`, `--pod`,
  `--pod-uid`, `--node`); a landing merge names the writer it lands. `trees
  mount` never creates a volume, mounts with FUSE `allow_other` unless
  `--no-allow-other`.
- **Testing**: end-to-end CI against real FUSE mounts, git servers over
  HTTP, HTTPS and SSH, LFS servers, an OpenTelemetry collector, NFS, kind
  clusters and csi-sanity; crash injection and power-loss replay on XFS
  and ext4; benchmarks against a budget.
- **Project**: dual MIT and Apache-2.0 licence files, contributing guide,
  security policy, code of conduct, issue and pull request templates, and
  the pixel-art logo in `docs/assets/`.

[Unreleased]: https://github.com/mcurcio/agentfs/commits/main
