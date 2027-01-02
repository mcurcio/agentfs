# The library: `agentfs-engine`

`agentfs-engine` is the tree engine. It serves git-backed tree views: one
actor per volume orders every save of its trees into a journal, builds them
into git history, lands forks into their upstream, and keeps the rows of the
Volume, Clients and Trees domains. It has no FUSE and no command line, and it
opens no remote. It is the recording engine's sibling
([`agentfs-core`](core.md)): neither depends on the other. A consumer reaches
it as `agentfs::engine`, through [the library crate `agentfs`](agentfs.md).

Use this layer when you build a different front end over tree views (the
[filesystem layer](filesystem.md#tree-views) is one), when you write tooling
that reads or changes a tree volume's state area, or when you build an
adapter like the [Kubernetes one](kubernetes.md).

This page lists the layer's main types and functions, with examples that
match the current signatures. `cargo doc -p agentfs-engine --open` is the
full reference. [Architecture](../architecture.md#agentfs-engine) maps every
module; [trees](../trees.md) says what a tree view does and promises.

## What the layer offers

| Need | Module | Main items |
|---|---|---|
| Git-backed tree views | `tree_actor`, `state_area` | `TreeActor`, `TreeStateArea` (the Volume domain's `StateArea` port; its `inspect` reads what a state area holds) |
| The domains' rows over a tree volume | `store`, `tree_actor` | `TreeStore` (the `VolumeStore`, `ForkStore`, `ClientStore`, `PatchStore`, `BranchStore` and `QueueFacts` ports), `Chain`, `RowDomain`, `RowWrite`, `RowEvent` |
| Line identity across saves | `agentfs_lines`, a leaf the library crate does not re-export: depend on `agentfs-lines` by name | `LineMap` (runs of lines, never bytes), `LineMap::align` (git's histogram diff over two `Image`s, read a line at a time), `LineMap::align_bytes_with`, `histogram_with` and `histogram_files_with` (the diff's `git` child started by the spawner passed: the tree engine passes `TreeGit::start`, a holder of the lease counted by `agentfs_git::git_cli`), `LineMap::append`, `LineMap::expand` (line by line, for the landing rules), `pieces` (where a merged file's lines are in its sources): the line-map library, generic over the caller's numbered version (`Id`). The tree engine reaches it through its lines store (`agentfs_forms::keep::Lines`, [forms](forms.md#the-stores)) and the store's ports, never directly |
| The landing rules the engine's takes carry out | `agentfs_referee`, which the library crate does not re-export: the engine is its one user ([page](referee.md)) | `land`, `sync`, `undecided` through the `Landed` port, `touches`, the queue's `eligible` and `cut`, and the values they read (`EventNumber`, `LineVersion`, `MergeFileIdentity`, `NameHistory`) |
| OpenTelemetry instruments | `telemetry` | `observe_process`, `observe_unverified`, `observe_takes`, `observe_collisions`, `observe_patches`, `observe_live_patches`, `observe_history`, `observe_home`, `observe_host_phase`, on a `Meter` the caller makes ([telemetry](#telemetry)) |

## Git-backed tree views

`tree_actor::TreeActor` is a git-backed volume whose saves are ordered by
one actor. It is not the recording engine
([`agentfs-core`](core.md)) and does not share its state format. `TreeActor::create(root, identity, root_owner, service)`
(a [test build](#test-builds)'s; a consumer creates through the service's `init`) makes a
volume with its identity (`agentfs_contracts::volume::VolumeIdentity`: a name
and an id). Its Root commit records the root directory with mode 0755 and
`root_owner` (an `agentfs_contracts::clients::FileOwner`, uid and gid, parsed from
`UID:GID`), or the creating process's effective uid and gid when `None`.
A launcher passes it as `VolumeSpec.root_owner`; `ensure` uses it only when it
creates the volume and never compares it, since a found volume's root owner is
content. `TreeActor::open(root, service)` (a test build's too; a consumer
stages through the service, whose state area opens with `Recording::open_with`)
recovers one and never creates (`Error::NotCreated`, `Error::Format` for
another format). `service` is the pod
context of the process that serves it, which its own commits carry. It holds
an exclusive lease on its state area (`Error::LeaseHeld` if another process
holds it; only taking the lease answers it, so an `agentfs host` start's exit
75 means the lease, and `Error::Busy` is a call refused while something it
waits for is in flight). Every process the engine starts for the volume holds the lease with it:
its git children (the builder's `git fast-import` and its alignment's `git
diff`, a read's git, the repack's git), each started through
`agentfs_os::inherited_lock::InheritedLock::spawn_with` (`TreeGit::start`, a
repo test's rule). No git command the engine runs as a holder forks: each is a single
process, so the lease reaches no grandchild. The kernel does not enforce
this; the test program `tests/tree_no_fork.rs` proves it, on a real volume's
writes, settles, alignment, repack, a fork's checkout, landing and sync, a
reopen and `verify_flagged`, and it names each git command it must see run. It
puts a test-built `git`, `agentfs-no-fork-git`, where the engine looks for git
(`tree_git::run_git_from`, a test build's). That `git` reports its pid, parent,
lease and arguments, installs a seccomp filter under which every fork it or a
process under it tries notifies the test, and then runs the real git in the
same process. The test records each fork, git or not, by name or by absolute
path, however short-lived, and lets it go on. The test process is also a child
subreaper, so a process that outlives its git is found too. The filter is the
test's: a release installs none, and no host needs seccomp.
`Recording::end_git_children()` ends every one of them at once, as a crash
ends them (SIGKILL), and returns once each has exited: then no process the
engine started holds the lease, and none starts. A call that needs git after
it answers `ENOTCONN` (`Error::TreeGit` of an I/O error), as does one whose git
it killed. A batch or a repack run it ends is a stop, as a crash's: neither
logs an alarm (`tree HistoryBuildFailed`, `tree RepackFailed`), and the repack
drops no index (`TreeGit::ended` is the one judge). Dropping the Recording
after it makes the journal durable and unlocks the lease; what the journal
holds and history lacks is built at the next open, as after a crash. `agentfs host` makes it, through the service's `Domains::abandon`,
before it exits 3 ([library/filesystem](filesystem.md#the-view-host-command)).
`state_area::TreeStateArea` offers it to the Volume domain as its
`StateArea` port, whose `inspect` reads what a state area holds (`Found`)
without the lease, takes no lock and writes nothing: `TreeStateArea::at(root).inspect()`.
`TreeStateArea::at(root).wait_for_lease()` returns once no process holds the
lease: it takes the lease, blocking, which is the event that every holder is
gone (a killed server's git children included), and lets it go at once. The
CSI supervisor waits on it before it starts a host again after one exited 75
([library/kubernetes](kubernetes.md)); a harness waits on it after a kill. It
blocks its thread.
A read that failed is `agentfs_contracts::volume::VolumeError::Unreadable`,
naming the path and the I/O failure. Its recorded calls are `write_open`, `write`, `truncate`,
`sync`, `close`, `mkdir`, `rmdir`, `symlink`, `rename`, `unlink`, `set_meta`,
`set_times` and `replace_file`; each write-open and namespace call names its writer as an
`agentfs_contracts::pod::WriterAt`, the writer and its pod context, which the
commit carries ([trees](../trees.md#volume-identity-and-trailers)). Every call names its tree by a `TreeId`, the shared kernel's (`agentfs_contracts::TreeId`; the engine does not re-export it): `root`, the
tree with no upstream, or `fork/<n>`, made at journal event `n`. `trees()`
lists them, the root first and then the forks by number; `TreeId` parses from
and prints as that text. A fork is made with its row, through the store
adapter below; `read` reads a saved file whole into memory and `files` lists them;
`file_map` gives a saved file as a `FileMap` (its pieces in the journal and the
checkout as built, never bytes in memory), which a reader reads with
`FileMap::read` or `reader` with the actor unlocked and keeps across later
saves, and `read_open` gives a write-open's; `take_next` and `progress`
move queued changes between a tree and its upstream, one take at a time per
volume (a take begun beside another, the service's take worker's among
them, waits for it; a fork dropped meanwhile makes it `Took::Empty`). Each returns a failed
take (`progress` passes over a sync that waits, `Error::Unruled`), its entry
still queued; `TreeActor::take_failures()` (`TakeFailures::counts`: `failing`,
`failed`) counts them for gauges without the actor's lock and
`TakeFailures::failing` names each failing entry;
`TreeActor::collisions()` (`Collisions::counts`, by tree) counts the
landings that dropped a fork's save, each also a `tree Collision` line
([collisions](../trees.md#collisions)); and
`Recording::progress` passes a failed tree to the next, answering
`Progress::Failed` when one failed and none landed
([trees](../trees.md#takes)). `QueueFacts::failing` answers the trees with a
failing entry, which a stop's drain does not wait for. A file a take adds to a tree is on a number the
take's step gives it, never its source tree's. `drain_changed` returns
the objects queue takes changed, each with its `TreeId`. A close that leaves
the bytes as they were commits nothing. `Error::errno()` maps each error to the errno a file call answers
with. The behaviour, the state format and the current limits are in
[trees](../trees.md); the FUSE adapter is in the [filesystem
layer](filesystem.md#tree-views).

A served volume (`Recording`) gates each call that starts new work in a tree:
`admit(tree)` returns at once, or `admit_then(tree, then)` runs `then` at once,
while the tree's lag and overlay are under their limits or the builder has
failed, else at the built event that brings them under
([trees](../trees.md#history-trails-the-files)). Each release of the actor's
lock (`ActorGuard`'s drop) reports every tree's overlay to the gate.
`Recording::set_overlay_limit(bytes)` sets the overlay limit (the service's
`Domains::stage` passes `OperatorSettings::overlay_limit()`); `History::overlay_bytes(tree)`
gives a tree's overlay as last reported, in estimated bytes (0 before any
report), and `History::lag()` the lags and the builder's health.

`Recording::set_largest_file(bytes)` sets the largest file the volume records:
a write, an append, a truncate, a page write or a `replace_file` that would
leave a recorded file larger is `Error::TooLarge` (`EFBIG`) with nothing
recorded, and `plan_inbox` refuses a patch that writes one
(`PlanRefusal::TooLarge`), while `plan_outside` lists it as unsupported. A
call counts what the file's other opens have not saved yet, in whatever order
they close; it reads every write-open of the volume to do so. The service sets
it, before anything is served, to the `agentfsMaxBlobSize` of a remote-backed
volume's home ([a remote's largest
file](../remotes.md#a-remotes-largest-file)); no other volume has one.

How an open volume keeps its journal, and its database groups' byte
trigger, is an option of its open, `Upkeep`,
fixed for the life of the open and stored nowhere:
`TreeActor::{create_with, open_with}`, `Recording::{create_with, open_with}`
and `TreeStateArea::with_upkeep` take one, and `create`, `open` and
`TreeStateArea::at` use `Upkeep::default()`. The `create` calls are a [test
build](#test-builds)'s; `TreeStateArea` creates in every build.

| Field | Default | Meaning |
|---|---|---|
| `segment_bytes` | 64 MiB | The next frame starts a new segment once the current one has a record and the frame would take it past this |
| `compact_from` | 64 MiB | The floor of compaction's due length. Unread with a gate |
| `point_after` | 64 MiB (`agentfs_forms`'s `POINT_AFTER`) | A group's byte trigger: a point before the write that takes the bytes written to its members since its last point past this. Another value is a test's parameter: the model's replay sets its own (24 bytes), on the library and, through a test build's `AGENTFS_POINT_AFTER` ([configuration](../configuration.md)), on mounts |
| `repack_from` | 50 | The fewest packs a roll-up of the history's small packs takes, unless they are 64 MiB together ([trees](../trees.md#history-trails-the-files)). Another value is a test's parameter, on mounts through a test build's `AGENTFS_REPACK_FROM` ([configuration](../configuration.md)) |
| `gate` | none | Crate-private, set by `Upkeep::gated`. A `CompactGate`: the compactor then compacts at every built event, and calls `at(gap)` at each of a compaction's five gaps (`Gap`), with no lock held. `Err` fails the compaction there |

In a [test build](#test-builds), `Upkeep::gated(gate)` is one frame per
segment with that gate, for a test that wants every built event to compact a
small volume. `ChannelGate::pair()`
is a gate in a test's hands: it gives the gate, a receiver of each gap the
compactor reaches, where it stays parked, and a sender of verdicts. Dropping
both ends leaves a gate that never parks. The library reads no environment
variable for any of it.

Compaction runs on history's compactor, behind the call path
([trees](../trees.md#the-journal)), so a caller waits on its events:

| Call | Returns |
|---|---|
| `History::checkpointed()` | The last checkpoint counted (`Checkpointed`): its `generation`, 0 for the one the volume opened at and one more for each this open published, and its `built` point |
| `History::compactor_through()` | The built point of the last built event the compactor is done with, compacted or not due |

A [test build](#test-builds) also waits on them: read the generation, act,
then wait past it. Nothing waits on a length or a timer.

Saves history could not check ([trees](../trees.md#when-history-cannot-check-a-save))
are flagged in their commits' `Agentfs-Unverified` trailer.
`TreeActor::verification()` gives the volume's `Verification` handle, whose
`counts()` (`UnverifiedCounts`: `unresolved`, `mismatch_confirmed`) never
takes the actor's lock; a launcher hands it to
`telemetry::observe_unverified` for the `agentfs.history.unverified` gauge.
`tree_actor::verify_flagged(root, by, release)` is `agentfs verify`: it takes
the state area's lock (`Error::Busy`), opens only its `history.git`, and
checks every standing flag with `release` (`tree_actor::release()`, this
binary as `agentfs <version> build <hash>`), answering a `VerifyReport` of
each `Checked` flag (`Outcome::Wrote(Verdict)`, `SameRelease` or
`NoEvidence`), the commits whose verdict note does not parse, and how many
flags stand. The notes refs are `tree_actor::VERIFY_REF` and
`tree_actor::EVIDENCE_REF`; `tree_git::TreeGit` reads and writes git notes in
git's layout (`notes`, `note`, `note_tip`, `write_note`, the last a
compare-and-swap of the notes ref).

### Tree names and keyed entries

A path a tree holds is a tree name (`agentfs_contracts::paths::TreeName`):
`RepoPath`'s rules, each component at most 255 bytes, but any spelling of
`.git` allowed, so a nested repository's git directory is recorded
([nested repositories](../trees.md#nested-repositories)). Any other path
is refused as `Error::Name` (`EINVAL`). `paths::stored_at(&name)` is the one
judge of how history stores it: `StoredAt::Named(RepoPath)` where git
accepts every component, `StoredAt::Keyed(TreeName)` where it refuses one
(`paths::is_dotgit`, as git's fsck). The engine's `history::format` places
every file entry through one function, `entry_path`: a named path under
`files/`, `lines/` or `pieces/`, a keyed one under `keyed-files/`,
`keyed-lines/` or `keyed-pieces/` by its path's blob id, the path in the
keyed leaf's JSON ([trees](../trees.md#what-a-commit-holds)). Every
history reader (replay, snapshots, checkouts, `verify_flagged`) reads keyed
entries, and a keyed entry at a path git accepts, a named one at a path it
refuses, a path held both ways or a key that is not its path's is
`Error::Format`. A commit is `Agentfs-Format: envelope-4` exactly where its
tree holds a keyed entry, else `envelope-3` where it holds pieces, else
`envelope-2`; a release that knows only the earlier formats refuses it.

A rename is built after its file's earlier saves: the builder commits each
save of the file begun before the rename (a directory's, every file under
it) just ahead of the rename, at its own event and date and the old name,
and passes over it at its own record; a batch never ends between the two,
or a restart would build the save again
([trees](../trees.md#pending-saves)).

### Operator settings

`operator_settings` reads and writes a tree volume's operator settings:
`<state>/config` (`operator_settings::FILE`), in git-config syntax, holding the
`include.path` lines a launcher writes (`agentfs init --include`). It is the
launcher's file, apart from `history.git/config`, which the engine rewrites and
its `git` children read.

- `write_includes(state, includes)` makes `includes` exactly the file's
  `include.path` lines. The file is written whole (a temporary file, fsync,
  rename, a directory fsync) with mode 0600. Each include must be absolute
  (`SettingsError::RelativeInclude`, nothing written).
- `OperatorSettings::read(state)` reads the file with libgit2, which follows its
  includes. It is the only way to make an `OperatorSettings` (the type has
  no `Default`), so the settings a volume is staged with were read. A missing file is empty settings; a file or include that cannot be
  read is `SettingsError::Read`. `includes()` gives the top-level includes as
  written, and `missing_includes()` those that do not exist: git skips them
  silently, so the launcher warns.
- `remotes()` is the one decision of which remotes the volume mirrors: every
  `[remote "<name>"]` with a `url`, in name order, as `Remotes { mirrored,
  left_out }`. Each mirrored `RemoteSpec` holds `pushurl` (else `url`),
  `agentfsRootBranch`, the five credential paths and the proxy, and has passed
  the transport's `git_remote::check` ([transport](transport.md#binding-a-remote)),
  so it binds. A bad name, a relative path, a bad root branch,
  `agentfsForkRemote = true` or a refused check is a `LeftOut { remote, key,
  value, why }`, its URL value redacted. The service's `stage` mirrors
  `mirrored` ([service](service.md#mirrors)).
- `entries()` gives every entry, key and value, in file order with includes
  resolved in place, for a caller that must know what a file sets beside
  what it binds (the CSI driver's check that a remote object's config sets
  only its own section).
- `not_built()` lists every configured key whose capability tree volumes do not
  build in full, one per key, sorted. Each is a `NotBuilt { key, capability }`.
  A `remote.<name>.url` is judged by `remotes()`: `Alarms` for a mirrored
  remote's, `Push` for a left-out one's. Nothing configured is silently
  ignored.
- `agentfs_contracts::settings::DELETED_KEYS` lists the keys agentfs no
  longer has, each a `DeletedKey { key, why }`, the one table both engines
  refuse ([configuration](../configuration.md#deleted-keys)): today
  `agentfs.nested`, since nested repositories are recorded as written. `read` refuses settings that set
  one, at any value, in the file or an include, as
  `SettingsError::Deleted { key, why }`, naming the key as written, so a
  mount or host exits before staging and nothing starts or stops recording
  silently.
- `overlay_limit()` gives `agentfs.overlayLimit`, the last value set, as a
  positive size, or `DEFAULT_OVERLAY_LIMIT` (32 MiB) unset; any other value is
  `SettingsError::BadValue { key, value, expected }`.
- `patches()` gives the patch queue's settings (`PatchSettings`):
  `remote`, the remote `agentfs.patchRemote` names, bound as `remotes()`
  binds a mirrored one (`none`: no remote; unset: the only remote, when
  exactly one is configured and it binds; else none); `fetch_timeout`,
  `agentfs.patchFetchTimeout` (30 s unset; `0` or `off`: `None`, the fetch
  skipped); `accept`, `agentfs.patchAccept` (`cleanMerge` unset, or
  `approval` or `command`). A timeout that is no duration, an accept that is
  none of the three, or a patch remote naming no remote the settings bind is
  `SettingsError::BadValue`. `patchRemote` and `patchFetchTimeout` are
  built (`BUILT_PATCH_KEYS`), and `patchAccept` is built at `cleanMerge`:
  `not_built()` reports it as `Patches` at any other value, since the queue
  holds every patch `not_judged` under it.

`classify(key, value)` is the one table. It compares the key lower-cased, and
the first match wins:

| Key | Capability |
|---|---|
| `include.path`, `includeIf.<condition>.path` | none: structure |
| `agentfs.overlayLimit` | none: tree volumes build it |
| `agentfs.lfsThreshold`, `lfs.*`, `remote.<name>.lfsurl`, `remote.<name>.lfspushurl`, `remote.<name>.agentfsLfsCredentials`, `remote.<name>.agentfsMaxLfsObjectSize` | `Lfs` |
| `BUILT_PATCH_KEYS`: `agentfs.patchRemote`, `agentfs.patchFetchTimeout` | none: tree volumes build them |
| `agentfs.patchAccept` | none at `cleanMerge` (the last value set), else `Patches` |
| every other `agentfs.patch*`, `agentfsPusher.*` | `Patches` |
| `BUILT_KEYS`: `remote.<name>.pushurl`, `.agentfsCredentials`, `.agentfsSshKey`, `.agentfsSshKeyPassphrase`, `.agentfsSshAgent`, `.agentfsKnownHosts`, `.proxy`, `.agentfsRootBranch`, `.agentfsPushInterval`, `.agentfsMaxBlobSize`, `.agentfsMaxPushSize`, `.agentfsFilesBranch`, `.agentfsFilesFolder`, `.agentfsFilesCheck`, `.agentfsFilesPattern`, `.agentfsGithubEnvironment`, `http.proxy` and `agentfs.loginDir` | none: tree volumes build them |
| `remote.<name>.agentfsPush`, `.agentfsForkRemote`, `agentfs.pushInterval`, `agentfs.forkRefs` | `Push` |
| `remote.<name>.url` | by `remotes()`: `Alarms` or `Push` |
| anything else, a remote's `fetch`, `push` and `mirror` among them | `Other` |

A test holds `BUILT_KEYS` to [configuration](../configuration.md#tree-volumes-the-operator-settings-file)'s
table of the keys tree volumes build.

`Capability::as_str` names each (`push`, `patches`, `lfs`, `alarms`, `other`) and
`Capability::meaning` says in one sentence what the volume does without it, for
the boot log. `telemetry::observe_process(&meter, &not_built)` registers the
`agentfs.not_built` gauge: per capability, the number of settings configured
and not built ([telemetry](../telemetry.md)).

### Directories, metadata, links and times

Paths nest: `a/b/f` is file `f` in directory `a/b`, and `""` is the root
directory, wherever a call reads an entry (`node`, `children`, `set_meta`,
`set_times`). Each component is at most 255 bytes (`Error::NameTooLong`).

A consumer makes these calls through a bound client's session guard
(`TreeSession::lock`, [sessions](#sessions)), every name reached through
`agentfs::` ([the consumer API](agentfs.md#the-consumer-api)). Here
`session` is a `TreeSession` from `Domains::sessions().session(id)`;
`agentfs-service`'s test
`the_engine_pages_directory_example_runs_through_a_session` runs it:

```rust
use agentfs::contracts::clients::FileOwner;
use agentfs::contracts::meta::{Attrs, Perm};
use agentfs::engine::tree_actor::{PathStep, RenameMode, SetTime};

let me = FileOwner { uid: 1000, gid: 1000 };
let exec = Attrs { perm: Perm::from_mode(0o755), owner: me };
let h = {
    let mut g = session.lock()?;
    g.mkdir("bin", exec)?;
    let h = g.write_open("bin/run.sh", Some(exec))?; // created 0755
    g.write(h, 0, b"#!/bin/sh\necho hi\n", false)?;
    h
};
session.close(h)?; // with the guard dropped
let mut g = session.lock()?;
// A step that meets a pending save answers `WaitFor` with nothing done:
// retry it once `Recording::when_saved_then` calls back.
let moved = g.rename("bin", "tools", RenameMode::Replace)?; // everything under it moves
assert!(matches!(moved, PathStep::Done(())));
g.symlink("run", "tools/run.sh", me)?;
g.set_times("run", None, Some(SetTime::At(0)))?; // no commit, never waits
for entry in g.children("", 0, 100)? { /* name, number, kind */ }
```

The bullets below name the engine's own calls, which also take the tree and
the writer (`tree`, `by`); the guard's calls of the same names take neither,
since the session holds both. `RenameMode` has no default: `Replace` is
`rename(2)`, `NoReplace` is `RENAME_NOREPLACE`.


- `write_open(tree, path, by, create)` creates a missing file when `create`
  gives its `Attrs` (permission bits and owner, `agentfs_contracts::meta`); `anonymous_open(tree, by,
  attrs)` is `O_TMPFILE`. `Attrs` is the part of an entry's `Meta` a caller
  chooses: the call gives the kind. In a set-group-ID directory a new entry
  takes the directory's group, and a new directory keeps the bit (Linux's
  `inode_init_owner`); an `O_TMPFILE` file does not (see
  [Limits](../trees.md#limits)).
- `mkdir` returns the directory's node number, `rmdir` removes an empty one
  (`Error::NotEmpty`), `symlink(tree, path, target, owner, by)` makes a link
  (mode `0777`, its bytes its target: 1 to 4095 bytes, no NUL) and returns its
  object, and `readlink` reads a link's target (`Error::Invalid` for anything
  else).
- `rename(tree, from, to, mode, by)` follows POSIX: a directory onto a file is
  `NotADirectory`, a file onto a directory `IsADirectory`, onto a directory
  with entries `NotEmpty`, into its own subtree `Invalid`, and
  `RenameMode::NoReplace` onto an entry `Exists`; onto an empty directory it
  replaces it, onto itself it changes nothing. A directory moves with every
  entry under it, each file keeping its object and identity; an open of one
  follows its object.
- `set_meta(tree, path, attrs, by)` is chmod and chown: the entry's kind kept,
  a step and a commit (`Meta by <writer>`) unless nothing changes.
  `set_times(tree, path, atime, mtime, by)` sets times (`SetTime::Now` is the
  step's time); it is a step that makes no commit.
- `node(tree, path)` gives a `Node`: its node number (`None` for the root; a
  view's inode is the number + 2), `Meta` (kind, mode, uid, gid), `Times`,
  length and link count. `node_at(tree, number)` finds a named entry by its
  number, with its path, and `open_node(tree, object)` a file no name reaches
  (an anonymous open's, or one unlinked while open). `children(tree, dir,
  skip, count)` lists one batch of a directory (`DirEntry`: name, number,
  kind).
- Times are each tree's own, and history never holds them. A call that
  changes a file's bytes (`write`, `truncate`, `page_writeback`, the truncate
  of `write_open_truncating` and `truncate_path`) moves its mtime and ctime to
  its record's time before it returns; a save's landing moves neither, so
  `set_times` never waits for one. A step's record time gives the times of
  what else it changes (an entry added, removed or renamed its directories').
  A replay and the builder move them at the same records, so a restart and a
  checkpoint's locals hold the same times.

### Landing directories, metadata and links

A fork's change lands in its upstream, and a sync brings the upstream's
decisions to the fork, by the same rules as lines and names (rules 13 to 15 of
the model, `crates/agentfs-model/MODEL.md`). The landing rules
([`agentfs-referee`](referee.md)) judge them with the
change's first parent (what its writer saw), the change, and the upstream's
head:

- **Metadata.** A file's or a directory's kind, mode, uid and gid are one
  value; whether the entry is there is part of it. A change's new value lands
  when the upstream still holds the value the change's first parent holds, or
  already holds the same new value. Otherwise the upstream's value wins and
  the change loses whole, with cause `metadata`. A value is compared, not its
  history: an upstream that went from the seen value to another and back
  counts as unchanged, so the change lands over it. A file's metadata follows its
  identity, so a rename and a chmod of one file both apply, and an atomic save
  carries the new file's metadata. On a view, `chmod(2)` and `chown(2)` are
  two steps and two changes: a program that runs both (`install -m -o`, say)
  in two trees can collide on the value between them, with cause `metadata`,
  where one change of both would agree.
- **Directories.** A directory is its path: two trees making one directory
  with one value agree, and an empty directory is kept. A directory's rename
  is one change: every entry under it moves with it, each file keeping its
  identity, and the change lands or loses whole. A change loses whole, with
  cause `directory-not-empty`, when it removes or moves a directory under
  which the upstream has an entry its first parent lacks, moves a directory
  onto a path under which the upstream has such an entry, or puts an entry
  onto a path where the upstream has an unseen entry of the other kind (a
  file where a directory is). It loses whole, with cause `directory-gone`,
  when it puts an entry into a directory its first parent has and the
  upstream no longer has.
- **Links.** A link is a file whose bytes are its target and whose kind is
  `symlink`: its target follows the line rules and its kind the metadata
  rule. Of two concurrent retargets the upstream's wins; replacing a file by a
  link keeps the file's identity and changes its kind.
- **Syncs.** A sync takes the upstream's metadata and directories, except the
  fork's own values the upstream's queue has not yet decided (their commit is
  not in the upstream's history), and every directory one of the fork's
  entries still needs, until the upstream decides. So every entry's parent is
  a directory of its tree at every step, and a decided upstream `rmdir` or
  directory rename reaches the fork. One case the rules do not decide: an upstream
  entry the fork never had, under a directory the fork's undecided change
  removed or moved. A sync that would show the fork that case fails with
  `Error::Unruled`, logged as a failed take, and stays queued: it goes through
  once the upstream decides the fork's change, and until then the fork shows
  its own tree. A sync that delivers the upstream's decision with it passes
  through.

A losing change keeps its collision ref, as for lines and names. Its
landing commit's `Agentfs-Collisions` line lists each rule 13 or 14 loss as
`{"cause":"metadata"|"directory-not-empty"|"directory-gone","path":"<path>"}`,
the path a file's path or a directory's with a trailing `/`, before the
change's other versions, which lose `Whole`. A take's read keys include every
directory these rules judged and every path an entry of the change arrives
at: a step that makes, moves or removes an entry under such a directory after
the decision refuses the take, which is decided again.

### Rules and the untracked area

The Rules domain is its own pure crate, `agentfs-rules`: no I/O, built once.
`RuleSet::build(&RuleTexts { exclude, attributes })` takes the
bytes of `info/exclude` and `info/attributes` and refuses a rule tree volumes do
not build (`RulesError::NotBuilt` for an `agentfs.<name>` attribute or
`filter=lfs`, `RulesError::BadValue` for `agentfs=<value>`, each with its line).
`place(path, kind, PathFacts { parent_untracked })` answers
`Placement::Tracked(form)` or `Placement::Untracked(reason)` for a new name,
the built-ins first: a new file under a `.git` (`paths::within_git_dir`) or
one `info/attributes` marks `-merge` or `binary` is `Form::WHOLE`, a group's
member its group's form, every other tracked name, directories and links
included, `Form::LINES` ([forms](forms.md)). The order is: an untracked
parent, a FIFO or socket, `-agentfs`, `info/exclude`, a group's `-shm`,
then tracked; `never_records(path)` says whether `-agentfs` marks it.
`OperatorRules` is the operator layer alone: `ignored(path, is_dir)` gives the
`info/exclude` pattern that excludes a new path and `attributes(path)` what
`info/attributes` sets ([trees](../trees.md#rules-and-the-untracked-area)).

The tree actor reads `<state>/history.git/info/exclude` and
`info/attributes` when it opens, before anything is written; a rule not built
fails the open with `Error::Rules` (`EINVAL`). `TreeActor::rules()`,
`Recording::rules()` and `TreeSession::rules()` give the rule set. Every call
that makes a name (`write_open` with a create, `mkdir`, `symlink`,
`first_link`, and `rename` onto a name with no entry) refuses one the rules
place untracked with `Error::Untracked { path, reason }` (`EXDEV`), before
anything is journaled; a path that is no tree name is refused first, as
`Error::Name`. A name the rules track keeps the form they answered for its
life: the shape holds it per object, a create, a first link and a replace
record it (skipped where it is `Form::LINES`, so their bytes are today's),
and the checkpoint and built log keep each file's that is not. A view never
sees a form: `SessionGuard::serving(path, kind, facts)` answers where a
name's bytes are served (`Serving::Journal` for a tracked entry or a name the
rules track, `Serving::Untracked` for one they place in the untracked area),
and the FUSE view routes each call by that alone. Rules decide only for new names: a path with an entry stays
recorded, except that an open moves each tracked file or link `-agentfs` now
marks into its tree's untracked area and records its unlink as writer `agentfs`
(placed first, so a crash between the two places it again at the next open).

`replace_file(tree, path, attrs, src, len, by)` (and `SessionGuard::replace_file`)
is one step that leaves `path` holding exactly the `len` bytes read from `src`,
with `attrs`' mode and owner: the atomic save a program makes by renaming a
finished file over `path`.
An existing file keeps its object and identity, and its unchanged lines keep
theirs (its lines are aligned as a close's save aligns them); a missing file is
created as a create would make it, refused with `Error::Untracked` where the
rules place it untracked. The bytes go to the journal in chunk records just
before the step, so an error from `src` (`Error::Io`, `UnexpectedEof` when it
ends early) or a crash before the step leaves `path` as it was. The commit is a
direct save's, `Direct by <writer>` with no `Agentfs-Open`, queued for the
upstream as every save is; the same bytes and metadata answer `Saved::Unchanged`
and commit nothing. A directory at `path` answers `Error::IsADirectory`, a link
`Error::Invalid`, a missing parent `Error::NotFound`. Opens of the file keep
their own copies and save over it at their close.

`TreeActor::untracked_area(tree)`, `Recording::untracked_area(tree)` and a
view's `TreeSession::untracked_area()` give a tree's `UntrackedArea`,
`<state>/untracked/<tree>/`, made on first use (`path()` names it). It is
reached only beneath its directory: `stat(path)` is an `lstat`, `entries(dir)`
lists a directory and `sync_dir(path)` fsyncs one. Every change goes through
`writing()`, which holds the area against a fork's copy and gives an
`AreaWrite`: `parent(path)` opens a path's parent for an `*at` call,
`containers(path, meta_of)` makes the directories above a path with the modes
and owners of the tracked directories they stand for, and `place(path, src,
len, meta)` puts a file or link in place atomically (written under
`<state>/untracked/.staging/`, fsynced, renamed). A caller holding it never
takes the actor's lock. `fork_with` copies the upstream's area as the fork's before the
fork's step, holding the upstream's changes while it copies; `drop_fork`
removes a dropped fork's area once its drop is recorded, and an open removes
every copy no fork owns.

### Sessions

`session::Sessions::new(recording)` holds the history service's sessions of a
served volume and is Clients' `SessionBinder`: `open()` gives a new
`SessionId`, unique per run; Clients binds a client's authority to it (a
`ClientCap` for a read-write client, its tree for a read-only one). A view
reaches its tree only through `sessions.session(id)`, a `TreeSession`, whose
`lock()` takes the actor's lock and reads the binding under it. The
`SessionGuard` it gives has `TreeActor`'s file calls with the tree and writer
left out: a write answers `Error::ReadOnly` (`EROFS`) without a writer, and a
handle call answers `NotFound` unless the open is this tree's and this
writer's. `admit_then`, `durable_then` and `durable_all_then` run unlocked.
`flush` answers a FLUSH at once, with no wait for the disk: `Error::Stopped`
once a journal fsync has failed, never that fsync's own error. `durable_all`
blocks the caller until every record so far is durable: what a view waits for
before a change outside the journal destroys bytes a record carries.

A member's calls ([members and points](../trees.md#members-and-points)) go
through `TreeSession::member(at)`, `at` a `MemberAt` (`Name(path)`, or
`Rename { from, to }`), which holds the gates of `at`'s groups in key order
(each after its group's own lag) and gives a `MemberCall` for one call.
`SessionGuard::is_member(path)` says whether a call at a name is a member's:
a name of an adopted group, present or free, or a free name of a group a
file there would adopt; `false` for a group that cannot be adopted, whose
names stay untracked. The tracked half never presents a member: `node`,
`node_at` and `children` answer as if its name were not the tree's.

| `MemberCall` | Does |
|---|---|
| `create(mode, owner)` | A free name, in this order: the group's record (`Entry::Group`) appended and made durable when this file adopts the group; a write of `0..0` asked; the area's file made (`O_CREAT \| O_EXCL \| O_RDWR`); the open's descriptor and its handle. `Exists` for a taken name, `Invalid` for a group not adoptable |
| `opened()` | A write-open of an existing member: its handle. The group's first write-open reads the `-journal`'s first byte in the area (SQLite's hot journal test) for the trigger |
| `writing(handle, range)`, `truncating(handle, to)` | Before the view's write or cut through its descriptor: a point due before it is copied first |
| `wrote(handle, zeroes_first)` | After the view's write, every write: `zeroes_first` when it began at offset 0 with a zero byte; a `-journal`'s header zeroed while in use is its transaction's commit, a point after the write |
| `truncated(handle, to)` | After the cut |
| `synced(handle)` | After the view's `fsync(2)`: a point due is appended. No wait for the disk: the view answers the FSYNC through `durable_all_then` |
| `closed(handle)` | RELEASE: `closed` of the object the open was made on, never looked up by its path; the group's last write-open makes a point |
| `unlink()` | Another writer's change pointed first, the area's unlink of the call's name, then its report |
| `rename()` | A `Rename` call: the joined group adopted first, durably, when this adopts it; another writer's change of either group pointed first; the area's rename; then its report in each group it leaves or joins: within one group its point; between two, one step holding both groups' points (`Change::Point` lists each group), the moved file keeping its object |

Every report through a handle names the object fixed at its open. A report
that makes a point copies and records it before it returns; a copy's failure
is the call's (EIO).

A view does not call `member` on its own thread: `member_then(at, job)`
queues `job` on the group's worker, a thread named `tree-group` per tree and
group that runs its queue's jobs in arrival order (the first group in key
order for a rename of two). `Ok`: `job` runs once there, never inline, with
the call held or the error that refused it. `Err` (`Invalid`, `Stopped`):
`job` is dropped unrun and the caller answers. A worker starts at a submit
when none runs and ends once its queue is empty and its group has no
write-open, so threads are bounded by the groups with a member open. Lock
order inside a job: the gates, then the actor, then the view's handles; no
`MemberCall` method is called under a view's lock. A client's end
(`Sessions::unbind`) closes each of its member write-opens by a job on its
group's worker. The volume's stop closes every group's queue first, so its
stop's point follows every member call; a fork's drop closes the fork's, and
is `Busy` while the fork has a member write-open.

Every wait for the disk takes a receipt, `tree_actor::Recorded`: proof the
journal appended through a record, minted only by the journal (an append,
`Durability::last()`), so no wait names a number of its own
choosing ([forms](forms.md#the-receipt) says what it does not prove). `Durability::make_durable(through)` and
the deferred waits take one; `TreeActor::durable_through(open)`, which an
FSYNC, an `msync(MS_SYNC)` and an `O_SYNC` write wait on, asks the triggers
and gives the receipt of every record appended so far, so a chmod or a
`futimens` of the file is covered; FSYNCDIR and a read-only descriptor's
fsync wait on `Durability::last()` ([forms](forms.md#the-receipt)).

A RELEASE goes in two halves ([pending saves](../trees.md#pending-saves)).
`TreeSession::start_close(handle)` begins the close under the lock and gives a
`tree_actor::Closing`: `Saved(saved)` when it saved at once, or
`Decide(SaveToDecide)`, a pending save. Every close (`close`, `close_with`,
`start_close_with`, recovery's) begins by asking the file's trigger and
recording what it answers ([forms](forms.md#the-one-asker)). `SaveToDecide::finish()` decides it with
the lock released and lands it under the lock, after any earlier-begun save of
the same file; dropped unfinished, a panic included, it stays pending as a failed
close (counted in `failed_saves`). `close(handle)` and `Recording::close_with` are
both halves on the caller's thread, for the CLI, tests and recovery;
`Recording::start_close_with(handle, check)` is the first half with a check run
under the same hold, which `TreeSession::start_close` uses. Once the session is
unbound, its client's end has closed its opens as saves, so
`TreeSession::start_close` answers `Saved(Unchanged)` and `TreeSession::close`
`Unchanged`, with nothing done: a RELEASE that reaches a view after the end
is not a failure.
`SessionGuard::open_map(path)` is what an open reads: the file as this client's
pending saves leave it (their own calls and the page-write pieces their saves
take, replayed on the saved map in close order), else the saved map; never
another open's unsaved calls, and it never waits for a save. **`open_map` and
`write_open` may release the guard's lock inside them and take it again**: when
the client's pending saves need a fold, the guard's hold takes a snapshot and
the fold runs with the lock released, so other views go on meanwhile. Anything
read through the guard before the call may have moved when it returns: read
what a reply names from the open (`open_object`), not the path again. The
content a read-only open gets is as of its snapshot; a write-open is recorded in
the snapshot's hold and gets its view in a second hold, with the file's page
writes made meanwhile on it. A failed fold closes a write-open, as a client's
end closes an open (saved after the pending saves it would have folded, not a
failed save), and is its answer; `Error::NotFound` when the client ended
meanwhile; `Error::Stopped` when
the actor stopped. `TreeActor::write_open`, the library's one-hold call for the
CLI and tests, folds under the lock. `unlink`, `rename` (onto `to`),
`replace_file` and `truncate_path` answer `tree_actor::PathStep`: `Done(value)`,
or `WaitFor(SavePending)` with nothing done while the file they would delete or
replace has a pending save. `SavePending` is made only by the core and must be
used: hand it and a retry of the whole call to `when_saved_then(pending, then)`,
which runs `then` once no save of that file begun before the refusal is pending
(at once when none is, else on the thread that lands the last of them, with the
lock released; `Error::Stopped` when the actor stops first);
`Recording::when_saved_then` is the same without a session. `SavePending::before()`
is the journal's next record at the refusal. The retry takes its guard with
`TreeSession::lock_retrying(Some(pending))`, which refuses it again only for a save
begun before that refusal, so a save begun later lands after the call and a client
that keeps closing the file never keeps it waiting. A rename of the pending
file itself goes first. `pending_save(path)` names the file's pending save, if
any, for a caller that reads the file to put it elsewhere (a move out of the
tree). Once the actor stops, a `finish` queued behind another save of its file
and a `settle` wake and answer `Error::Stopped`. `Recording::settle` waits until
every member call queued before it on a group's worker has run (a RELEASE's
`closed`, which may make the group's point, among them), then until
no save begun before it is pending (a close whose close record is below the
journal's next record when it starts; one begun after it, of any file, does not
hold it), then until history is built through every record by then; it is never called from a
thread that finishes saves or a group's worker. `TreeActor::metrics()` counts them in
`pending_saves`, `oldest_pending_save_ns` and `failed_saves`
([telemetry](../telemetry.md#pending-saves)).

`unbind` removes the binding and, under the same lock,
`TreeActor::close_writer` closes every open of the client's writer as a save,
in handle order, with no wait for the disk: each gets its close record first,
all before any save, so the end's order survives a restart; an open of a file
with a save in flight begun before the end is saved when that save lands, after
it. A failure (of an append or a save) is logged and an unsaved close stays
pending, saved at its tree's next step. Lock order: the actor, then the bindings.

### Restores, reverts and patches

A restore, a revert and a patch are each one Apply step
([the Apply step](../trees.md#the-apply-step)). `Recording` reads their plans
from history, on a stopped volume (it settles the builder first):

| Call | Does |
|---|---|
| `resolve(rev)` | A commit of history by a 40-hex id or any revision `git rev-parse` reads; one that is not agentfs's (no envelope and a parent) is `UnknownCommit` |
| `head_commit(tree)` | The tree's head commit in history |
| `plan_restore(tree, scope, from)` | An `ApplyPlan` writing `from`'s entries under `scope` (`RestoreScope::Whole` or a path) over the tree's head: each file and directory as `from` holds it, each entry the head holds there that `from` lacks removed, missing parent directories added. A database group with a member in the scope on either side is one `ApplyEntry::Group` at `from`, where `from` and the head hold its members differently (their pieces or metadata). Removes come first (deepest first), then directories (parents first), then files, then groups |
| `plan_revert(commit)` | An `ApplyPlan` undoing `commit`'s change over its first parent, against the root's head; a group `commit` changed a member of is one `ApplyEntry::Group` at that parent |
| `outcome(fork, base)` | A fork's `ForkOutcome` from history alone, so it answers after the fork dropped: `Waiting` (its entry is in the root's queue; `failing` when that take fails), `Lost` (its change kept under `refs/collisions/root/<n>`, with the paths its collisions name), `Landed` (the commit of the root's line that brought it) or `Unwritten` |
| `at_start(fork, base)` | Whether a fork made at `base` still stands at its start: its head is `base`, or the one commit its start made leaving out lock files. A fork that took a sync, or anything else, has moved: the service writes no integrator's Apply over it (rules ledger, R18) |

A plan is refused with a `PlanRefusal` (`PlanError::Refused`), and nothing is
recorded: `UnknownCommit`, `NotOnLine` (a revert's commit off the root's
first-parent line), `RootCommit`, `NothingAt` (a scope neither side holds),
`Untracked` (a path the operator's rules keep untracked), `GroupMember` (a
file history keeps whole outside any group, or a group's member in a patch,
which writes no group), `NestedObjects` (a revert
changing a path the crossing rules never carry whole: a nested repository's
objects or locks), `NotADirectory` (a patch's file under a path held as a
file), `TooLarge` (a patch's file over the largest the volume records) and
`RevertsNothing`. An `ApplyPlan` names its volume's
state area and is applied only there (`Invalid`).

`SessionGuard::apply(plan, source)` records the plan as one Apply step,
`Source` naming what it applies (`Restore`, `Revert` or `Patch`), the plan's
writer the commit's. It waits (`WaitFor`) while any entry's path has a
pending save; it skips each entry already as planned and answers
`Applied::Unchanged` when nothing is left, else `Applied::Recorded { step }`.
The step is checked on a copy of the tree before it is recorded, so a refused
step leaves the tree as it was. A `Group` entry reads every member at its
point from its pieces and writes them whole: the record lists them as a
point's members (`Change::Apply`'s `groups`), and once it is recorded the
members are placed in the tree's untracked area and the group's trigger
starts over; a group the point lacks has each member removed. A group
already as its point holds it, in the area and the tree, is skipped; a
group with a member write-open refuses the step (`Busy`).

A patch's plan comes from the volume's inbox (`inbox::InboxRepo`,
`<state>/inbox.git`: a bare repository whose objects are `history.git`'s
through an alternate, holding the patches under the volume's prefix exactly
as a remote names them, `refs/agentfs/<volume>/v0/inbox/<n>`). Nothing in it
writes `history.git`.

| Call | Does |
|---|---|
| `InboxRepo::ensure(state, prefix)` | The inbox, made when missing (under a temporary name, fsynced, renamed) |
| `InboxRepo::open(state, prefix)` | The inbox read only, `None` when there is none yet: what `patch status` reads with no lock |
| `patches()` | Every ref under `inbox/` named by a patch number (any other name is left out), in number order, each read by `read_patch` |
| `read_patch(number, tip)` | The one reader of a patch, from its commit alone (`InboxPatch`): its one parent (`base`), author, `Agentfs-Barrier: yes` trailer, whether it changes nothing (`empty`), and why it is unfit: `MergeCommit`, `TooLarge` (more than `MAX_PATCH_PATHS` changed paths), `Unsupported` (no parent, or each changed path outside `files/` and `dirs/`, keyed, misplaced, of a mode no file has, or the root directory's record) |
| `plan(patch, &recording)` | The patch's `ApplyPlan`: every `files/` and `dirs/` entry its tip changed from its parent, written over the parent's version of those paths. A file keeps the parent's owner and permissions, the owner's execute bit as its git mode says; a new file takes its directory's owner, `0644` or `0755`. Each directory a new file needs that neither the parent nor the patch holds is made, `0755`, owned as the directory above it (a git tree holds no directory records). Its blobs are read from the inbox when the step is applied. `NotOnLine`, `Untracked`, `GroupMember` and `NotADirectory` (a file under a path the parent keeps, or the patch writes, as a file) refuse it; an unfit patch is `Invalid` |

`layout` spells the volume's layout for a producer: `file_entry(path)`
(`files/<aa>/<bb>/<path>`, `KeyedPath` for a path history keys),
`file_mode(meta)`, `dir_entry(path)` and `dir_record(path, meta)`.

`inbox::producer_refs(state, prefix)` reads, with no lock, what a producer
reads of the volume, named as a plain git remote that carries the volume and
holds its inbox names it: the root's head and the Patches row as
`history.git` built them (`refs/agentfs/<volume>/v0/root`,
`refs/agentfs/<volume>/v0/rows/patches`) and each patch in the inbox, landed
or queued (`refs/agentfs/<volume>/v0/inbox/<n>`). A ref not built yet, or an
inbox not made yet, is left out. `serve-git` lists exactly these to a fetch.
`cli_serve_git.rs` holds what a fetch lists to the commits `history.git` and
`inbox.git` name, over git's protocol v2 and v0.
`InboxRepo::reading(path, prefix)` reads any bare repository as an inbox,
nothing made: `serve-git`'s hook reads a pushed tip through a scratch
repository whose alternates hold the push's quarantined objects.

A revert's or a patch's change is made in a keyed fork of the root started at
the commit it was written against (the store's `create_at`, below; the actor's
crate-private `TreeActor::fork_at_with(base, rows)`). Every fork's start leaves
out each lock and temporary object of a nested repository: if its start holds
one, the fork's first commit is one `Sync` commit removing it
([forks made at a commit](../trees.md#forks-made-at-a-commit)).

A live patch's landing ([live patches](../patches.md#live-patches)) is read
at every take from its Apply commit's trailers (`Agentfs-Source: patch <n>
<tip>`, `Agentfs-Land: live`; `tree_actor::live`). The root's take lands it
only as a fast-forward from its fork's base, and waits until the fork has
ended; a head that moved, at the decision or at the land (`HeadMoved`,
decided again), holds it `moved`, nothing written. Either way the take's one
step removes the entry and carries the Patches row's verdict, which the
store adapter writes through the `LiveRows` port (`ended`, `verdict`).
`TreeActor::live_verdicts()` counts the verdicts recorded since the actor
started; a superseded tip's (its number landed at another tip), which
`LiveWrites::recorded` says is not recorded, is not counted.

A change someone else made to a commit's files needs no fork
([trees](../trees.md#a-change-made-outside)):

| Call | Does |
|---|---|
| `plain_files(version)` | Each file and link of a commit that git can hold as a plain file: its path, blob and mode |
| `plain_changes(from, to)`, `plain_file(version, path)` | What `plain_files` answers differently for `to` than for `from`, at the cost of the folders the change rewrote; and its answer for one path |
| `plan_outside(from, base, changes, unsupported)` | An `OutsideChange` making `base`'s version of the paths `changes` names what they say, each blob read from the repository `from`; `unsupported()` lists the paths nothing can record, those given and those found |
| `record_outside(change, source)` | The change as one step, queued for the root; its take settles it on the files branch's row. `Error::Invalid`, nothing recorded, where the volume follows no files branch of `source`'s remote with a commit settled |
| `outside_queued()` | The sources of the changes still queued |

`plain::PlainRepo` turns those files into one folder of an ordinary branch and
a branch's commits into the changes they make to it, in a repository of its
own; it writes no ref. `plain::Shown` keeps the files the branch's patterns
choose from one version to the next (`tree`), and takes out of a commit's
changes those the branch may not make (`admit`).

### The domains' store

The Volume, Clients and Trees domains keep their records as rows on the
volume's one tree actor, through the ports in `agentfs_contracts::ports`;
their services, rows, events and invariants are on [the shared kernel and
the domains](domains.md). `store::TreeStore::new(recording)` implements the
ports over a served volume (`Arc<Recording>`): Trees' `ForkStore` (`load`,
`create`, `create_at`, `on_line`, `end`, `drop_fork`; `create_at` makes a keyed
fork of the root at a commit of the root's line, and `on_line` says whether a
commit is on it), Clients' `ClientStore`, Volume's `VolumeStore`, Patches'
`PatchStore` (the queue's row on `refs/agentfs/patches`, one row step per
`PatchJudged`, `QueueStopped` or `QueueCleared`, the event's detail the
number, tip and verdict, the stop as JSON, or nothing; `record` applies the
event to the row the actor holds, under its lock, as a live take's step
does, so neither writer loses the other's verdict, and writes no step for a
judgement of a number that landed at another tip) and `QueueFacts`. `patch_store::read_built(state)`
reads that row as `history.git` built it, with no lock, as `patch status`
does: `None` before any run, and it trails the journal while history lags. Each write is one journal step, the same commit point as a
save: a fork's branch and its row are one record, or a row step holds rows
alone. The store makes it durable (one group-commit fsync, outside the
actor's lock) before it returns. Each row is the domain's value with its
audit stamps (`agentfs_contracts::audit::Audited`): the store sets `created`
at a row's first write and keeps it, and sets `changed` at every write.

The actor names the chains but not their meaning: a row names its chain
(`tree_actor::Chain`: `Volume`, `Trees(fork)`, `Clients(tree)`, `Patches` or `Branch`), whose ref
form the actor checks, and its event (`RowEvent`: a kind such as
`ForkCreated`, a detail, the principal as `Agentfs-By` text, and its pod
context); what a row holds is the store's. `TreeActor::row(chain)` and
`rows(domain)` read the rows from
the actor's saved state, never Git, so they answer while history lags or the
builder fails. `TreeActor::fork_with`, `record_rows` and `drop_fork` run the
steps; they are crate-private (`fork_with` and `drop_fork` `pub` in a [test
build](#test-builds)), and only the store calls them (a clippy rule). `drop_fork(fork, rows)` is one
step that deletes the fork's branch and its queue's entries with its rows, and
forgets the tree at once; it answers `Busy` (the store's `Refused`) while its
upstream's queue holds an entry it queued, a file is open in it, or a fork names
it, so a drop never needs history. It is the one judge of whether a fork may
drop. An event carries its caller's pod context; an event by `agentfs` (a drop,
a claim's release, an end or a release the domains judge) carries
`service_at()`, the history service's, filled in by the store. The queue facts
are the journal's too: `queued()` never waits for history, and a stopped actor
answers `Stopped`, never an empty queue.

`TreeStateArea` is Volume's `StateArea`, `VolumeStore` and `QueueFacts` in one:
`open` recovers the volume and makes a `TreeStore` over it, to which the other
two delegate; before `open` the row, a write and the queues answer `Stopped`:
never a default nobody read.

`TreeStateArea` is also Volume's `Cache` for a remote-backed volume:
`facts()` reads what an open cache holds (its id, state, and its hold:
the pod uid of its last `VolumeStaged`, read from the built volume row,
which later events do not change), and `lay_out(identity, line, objects,
at)` makes a new state area at a home's `line` (a `LineSnapshot`): every
object of `objects` copied into the history repository, which holds the
line's whole history (no `shallow` file), each carried tip its built
pointer, the root's files read whole, a journal whose first record is
`line.floors.next_record()`, every directory it writes synced, then
opened; it answers a `LaidOut`, the identity and the forks whose rows on
the line were not dropped and were left out (`forks_left`). `with_rules(exclude, attributes)`
names the operator's rule files: a lay-out installs them before it reads each
file's form, and every `open` before it recovers the volume, saying `tree
RulesChanged` when they differ from those installed there.

`StoreError` from a tree actor failure: `Stopped` and an unknown fsync
outcome are `Stopped` (the reopen decides whether the step survived); a failed
append is `NotDurable` (nothing recorded); damaged state is `Damaged`; a step
the actor refused (a drop while anything holds the fork, a row or upstream
that is not there) is `Refused`. One function maps a tree actor failure to
its `IoKind` for every adapter (`store::io_kind`).

## Telemetry

The tree engine's instruments are `telemetry`'s, registered on a `Meter` the
caller makes (the `agentfs` binary's, the API's no-op meter when metrics are
off, which drops them). The library uses the OpenTelemetry API only and
starts no exporter: nothing is registered unless the caller registers it,
the binary's `mount` and `host` included. The signal names are in
[telemetry](../telemetry.md).

| Call | When | Instruments |
|---|---|---|
| `observe_process(&meter, &not_built)` | Once per process | `agentfs.not_built`, the latency figures, the work by stage (`agentfs.stage.*`), `agentfs.object.writes`, the Git children and their cost by command (`agentfs.git.*`), `agentfs.process.resident_memory`, `agentfs.process.written`, and the histogram `agentfs.request.duration`, which the first call's meter keeps |
| `observe_history(&meter, lag)` | Once per volume, before its patch queue runs | `agentfs.history.lag`, `.unbuilt`, `.unbuilt_age`, `.overlay`, from the actor's `history_lag()`, which keeps nothing of the volume alive |
| `observe_store(&meter, size)` | Once per volume | `agentfs.store.size`, `.packs`, `.objects`, from the actor's `store_size()`, which keeps nothing of the volume alive |
| `observe_unverified(&meter, counts)` | Once per served volume | `agentfs.history.unverified` |
| `observe_takes(&meter, counts)` | Once per served volume | `agentfs.takes.failing`, `agentfs.takes.failed` |
| `observe_patches(&meter, counts)` | Once per served volume | `agentfs.patch.queue_depth`, `agentfs.patch.held`, `agentfs.patch.blocked` (0 or 1), from a `QueueCounts` (`QueueRun::counts`) |
| `observe_live_patches(&meter, read)` | Once per served volume | `agentfs.patch.live_waiting` (0 or 1) and `agentfs.patch.live_verdicts` by `verdict`, from a `LivePatchReadings`: whether the last live run waits behind an at-start patch, and the actor's `live_verdicts()` counts |
| `observe_collisions(&meter, volume, counts)` | Once per served volume | `agentfs.takes.collided`, by `volume` (the name passed) and `tree` |
| `observe_home(&meter, home, read)` | Once per served remote-backed volume | From one `HomeReadings` read at each collection, by `remote` (the home's name): `agentfs.home.unsettled_age` in seconds, the counters `agentfs.home.fenced_saves` and `agentfs.home.stops_refused` (by `reason`, `forks_live` or `unsettled`), and the gauge `agentfs.home.forks_left`; the binary fills them from the service's `HomeWatch` |
| `observe_host_phase(&meter, read)` | Once per host of a remote-backed volume | `agentfs.host.phase_age` and `agentfs.host.step_age`, from one `HostPhase`; the binary fills it from `HomeWatch::now` |

Each `counts` is a `Weak` of a function the caller keeps alive as long as
the instruments should read it; each collection calls it and reads nothing
once it is gone. The functions read handles the actor gives once, which
are then read without its lock: `verification()`, `take_failures()` and
`collisions()` on the guard of `Recording::actor()`, and the volume's
name, `identity().name`. A library consumer reaches them as
`agentfs::engine::telemetry` and through `Domains::sessions().recording()`,
and makes the `Meter` with its own dependency on the `opentelemetry` API
crate at the version the engine uses (0.33): another version's `Meter` is
another type. The binary registers them this way at `mount` and `host`:

```rust
let (takes, collisions, volume) = {
    let actor = domains.sessions().recording().actor()?;
    (actor.take_failures(), actor.collisions(), actor.identity().name.as_str().to_owned())
};
let failed: Arc<dyn Fn() -> TakeFailureCounts + Send + Sync> = Arc::new(move || takes.counts());
telemetry::observe_takes(&meter, Arc::downgrade(&failed));
let collided: Arc<dyn Fn() -> CollisionCounts + Send + Sync> = Arc::new(move || collisions.counts());
telemetry::observe_collisions(&meter, &volume, Arc::downgrade(&collided));
// Keep `failed` and `collided` while the volume is served.
```

## Errors

Errors are `thiserror` enums, one per area; none is a catch-all.

| Type | Raised by |
|---|---|
| `tree_actor::Error` | Tree views; `Error::errno()` maps each to the errno a file call answers with |
| `tree_git::Error` | The tree volume's git store |
| `agentfs_contracts::volume::VolumeError` | `TreeStateArea`'s `StateArea` port |

## Test builds

The items only the workspace's tests and test builds call are behind the
`test-util` feature, off by default (the pattern of tokio's `test-util`). The
library crate `agentfs` never turns it on, and `ci/check-deps.sh` fails when
its build would (`ok   library features`). With it:

- `pub` where the engine also calls them, `pub(crate)` without it:
  `TreeActor::{create_with, open_with, fork_with, drop_fork}`,
  `Recording::{create_with, open_with}`, `TreeGit::{open_with_lease,
  init_with_lease}`, and `tree_actor::CompactGate`.
- Present only with it: `TreeActor::{create, open}`, `Recording::{create,
  open, kill}` (`kill`: every call answers `Stopped` and the drop makes no
  stop's point and no clean stop's mark, as a kill leaves a volume), `TreeGit::{open, init}`,
  `Upkeep::gated`, `tree_actor::{COMPACT_GATE_VAR, POINT_AFTER_VAR, REPACK_FROM_VAR}`, `ChannelGate` and
  `Gap`, `TreeGit::head`, and `tree_git::run_git_from(dir)`, which points
  every git the engine starts as a lease holder at `dir` (its `PATH` and
  `GIT_EXEC_PATH`), once per process.
- Built only with it: the binary `agentfs-no-fork-git`, the `git` that
  `tests/tree_no_fork.rs` puts in that `dir`.
- Present only with it, compaction's waits and the lock's count:

  | Call | Returns |
  |---|---|
  | `History::wait_checkpointed(after)` | Once a checkpoint of a generation after `after` is published. `WaitError::Stopped` at shutdown or once a compaction stopped the actor |
  | `History::wait_compacted(generation)` | Once the compaction that published that generation has ended: the segments it covers are unlinked, or its unlink failed and was logged. The publish comes before the unlink |
  | `History::wait_compactor(through)` | Once the compactor is done with a built event at or past `through` (`History::compactor_through`) |
  | `stages::holds_on_this_thread()` | How many holds of the actor's lock the calling thread has begun |

A second test feature, `oracle`, compiles in `tree_actor::oracle`, which
checks the streamed landing against the judge. It is armed from the start in
every process it is compiled into, and a workspace build turns a feature on
for every crate that links the engine, so every test that lands a change
checks it:

| Call | Does |
|---|---|
| `oracle::disarm()` | Turns the checks off in this process: the landing's allocator test, whose figures the checks' whole readings would add to |
| `oracle::armed()` | Whether the checks run in this process |
| `oracle::compared()` | The comparisons made so far, by kind (`Compared`: `fast_forwards`, `refusals`, `starts`, `listings`, `layouts`, `plains`), so a test shows which check ran |

The checks: every fast-forward the walk decides is compared with
`agentfs_referee::land`, `touches` and `consulted` over whole snapshots and
with the bytes the judge's take assembles; every landing on a tree's head
that the walk leaves to the judge must not be one the judge takes whole; a
fork's start is compared with the start read from whole snapshots; a
patch's plan's reads of its base with the base's whole layout; the plain
files read as a change from another version with both whole layouts; and the
commit after a head moved to a commit the builder did not write with a
whole listing of the tree. A disagreement fails the step with
`Error::OracleDisagrees`.

The engine's own tests, `agentfs-conformance`, and the tests of
`agentfs-service` and `agentfs-cli` turn `oracle` on. `ci/check-deps.sh`
fails when the library crate's build would turn it on.

`TreeActor::record_rows` and `close_writer` are crate-private in every build.
The engine's own tests reach these items through a dev-dependency on itself
with the feature; the FUSE layer's and the binary's tests, the binary's
`failpoints` build and `agentfs-conformance` turn it on. A crate that depends
on the engine by name can still turn it on. `Minter::new` is not behind it: a
consumer's `main` is its composition root and mints.

## What this layer does not do

- It does not mount anything or speak FUSE. That is the [filesystem
  layer](filesystem.md#tree-views).
- It has no command line, takes no signals and starts no OpenTelemetry
  exporter. The `agentfs` binary does those.
- It opens no remote: it does not push, fetch or run the patch queue. It
  reads which remotes a volume mirrors (`OperatorSettings::remotes`), the
  patch queue's settings (`OperatorSettings::patches`) and what they carry
  (`built_refs::BuiltRefs`); the service's mirrors push
  ([service](service.md#mirrors)), and the transport fetches the inbox
  (`GitProgram::fetch_inbox`, [transport](transport.md#the-inbox-fetch)).
- It does not share the recording engine's state format, and neither engine
  depends on the other.
- Its public types may change between versions; the Rust API is not
  versioned.
