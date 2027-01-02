# Architecture

How the code is organised and how a change travels from a write to a
remote. [guarantees](guarantees.md) says what agentfs promises and
[recording](recording.md) how it records; this page says *where* the code
is. The libraries behind it, and why each was chosen, are under
[Technology choices](#technology-choices).

## Crates

| Crate | Kind | What it is |
|---|---|---|
| `agentfs-core` | library | The recording engine: path rules, the journal, frozen copies, commits, pushes, restores, the patch queue, the history service, LFS, telemetry. No FUSE and no CLI |
| `agentfs-engine` | library | The tree engine, the recording engine's sibling: the tree views' one actor per volume over its journal, history and rows (`tree_actor`), its git store (`tree_git`), sessions, the domains' store adapters, the state area, the operator's settings and its OpenTelemetry instruments ([library](library/engine.md)). No FUSE, no CLI and no remote |
| `agentfs-service` | library | One tree volume composed: the Volume, Trees and Clients domains wired onto the engine's store as one launcher, the one queue that dispatches their events, the take worker that lands each fork, one Replication mirror per remote on its own thread over agentfs-transport, the patch queue's run (the Patches domain's walk, each patch integrated as a keyed fork), and the drain and last push at a stop, from the capabilities its caller mints ([library](library/service.md)). The `agentfs` binary serves its views on it; the domains decide |
| `agentfs` | library | The library under one name, the one crate a consumer depends on: re-exports only, the tree engine, the shared kernel, the domains and the service each as a module, whole ([library](library/agentfs.md)). No crate of the workspace depends on it |
| `agentfs-fuse` | library | The FUSE layer: a passthrough filesystem over the backing tree that calls the engine at every change boundary |
| `agentfs-cli` | binary | The `agentfs` command, the package's one binary (every subcommand is listed in [configuration](configuration.md#commands)); OpenTelemetry export |
| `agentfs-csi` | library and binary | The CSI driver: `agentfs-csi`, one per node beside csi-provisioner, which makes each claim's tree volume with `agentfs init` and supervises one `agentfs host` per volume in use on the node, each pod's view opened on it at the kubelet's target; as `agentfs-csi hosts`, the host keeper of the node's hosts pod, which parents those hosts so they outlive the plugin's restarts ([csi](csi.md)) |
| `agentfs-rules` | library | The Rules domain of the tree views, pure: where each new name of a tree lives, recorded or in its untracked area, from the operator's `info/exclude` and `info/attributes` ([trees](trees.md#rules-and-the-untracked-area)), and which files a files branch's patterns choose. Depends on `gix-ignore` and `gix-attributes` only; both engines and `agentfs-fuse` depend on it |
| `agentfs-referee` | library | The tree views' landing rules, pure and `no_std` outside its tests: every line, name, metadata and directory rule of a fork and its upstream as a plan (`land`, `sync`, `touches`), the queue's order and locks, and the values they read (event numbers, line versions, file identities, name histories). It reads history only through its `Landed` port. The tree engine is its one user; the crate `agentfs` does not re-export it |
| `agentfs-forms` | library | The storage forms of the tree views, pure and `no_std` outside its tests: when a tracked file is recorded (the triggers, each answering what is due) and how history keeps it (the stores, over the engine's ports), each a sealed contract with two implementations, lines and a database group's points and pieces, and one dispatch on each ([forms](library/forms.md)). Lines are every tracked file's but a member's; the points and pieces are a database group's members' ([members and points](trees.md#members-and-points)). The tree engine is its one user; the crate `agentfs` does not re-export it |
| `agentfs-align` | library | Git's histogram diff, called one way, for line identity (git-model §7), and the `git` program's isolated environment (`isolated`, with the `PATH` every `git` child gets). It is the lowest crate with no git2, so the model and the line maps run `git` as the engines do. The engines and `agentfs-model` all reach the diff through it, so line identity does not depend on how `git` is called |
| `agentfs-failpoints` | library | The one registry of failpoints, named places on the durable path where a test build can kill, fail, stall or park the process, and the gates a test drives over FIFOs. In a release build each point is an inlined `Ok(())` |
| `agentfs-os` | library | The operating-system leaves used outside the recording engine too: advisory file locks, atomic files, confined access to a directory tree, the mount table, the shared-filesystem check, listening Unix sockets, the allocator's arenas. Knows nothing of git, volumes or trees |
| `agentfs-git` | library | Git below both engines: the `git` program in an environment of its own and the count of the children it starts, every repack's memory bounds, and the process's one libgit2 setup. Knows no volume or tree layout |
| `agentfs-lines` | library | Line maps: which version wrote each line of a file, aligned across saves by `agentfs-align`'s histogram diff. It reads the images it is given and starts no process: the diff's `git` child comes from the spawner its caller passes |
| `agentfs-contracts` | library | The shared kernel of the domains around the git model ([the system](target-architecture/system.md)): values (the tree and volume identities, names, repository paths, the pod context, durations and sizes), capabilities and their minter, each domain's trait, errors and events, and the ports adapters implement. No I/O; depends on no other agentfs crate |
| `agentfs-volume` | library | The Volume domain, pure over its ports: `ensure`, the lifecycle and the release verdict |
| `agentfs-clients` | library | The Clients domain, pure over its ports: attachments, grants and each fork's one writer |
| `agentfs-trees` | library | The Trees domain, pure over its ports: each fork's lifecycle |
| `agentfs-patches` | library | The Patches domain, pure over the contract's values and `no_std` outside its tests: the queue's order at mount (gaps, barriers, duplicates, skips, holds final per tip), each patch taken as a keyed fork at its parent, and the row's next value; how the queue stands after a run (`counts`) |
| `agentfs-replication` | library | The Replication domain, pure over its ports and `no_std` outside its tests: one mirror of a volume's carried refs on one remote: when an attempt is due, what it sends under the volume's prefix and as its published branch, and how it judges what the remote holds |
| `agentfs-transport` | library | Git remotes through the `git` program, as Replication's `Remote` and `LineObjects` ports, and what both engines' remotes share: each remote's rules, credential and known_hosts files, proxies, URL redaction and the push stop. It links no libgit2, russh or tokio; the recording engine's libgit2 and SSH transports are `agentfs-core`'s own (`remote`) ([library](library/transport.md)) |
| `agentfs-conformance` | library and binary, tests only | The model's recorded calls against the real tree library and real mounts (git-model §18), and the home model's traces against real hosts of a cache (`crates/agentfs-model/VERIFYING.md`). Depends on `agentfs-engine` and `agentfs-model`, and for the home replay on `agentfs-service`, `agentfs-replication`, `agentfs-transport` and `agentfs-test-home`; nothing depends on it |
| `agentfs-test-metrics` | library, tests only | The one in-memory reader of OpenTelemetry metrics the engines' tests share: a meter over the SDK's in-memory exporter, and the point of a metric by name and exact attributes. Depends on no other agentfs crate |
| `agentfs-test-home` | library, tests only | A home on real git for the lease's, the transport's and the home replay's tests: a bare repository with or without `atomic`, a push paused in `pre-receive`, a client killed mid-push, a planted ref lock, an HTTP front that redirects and logs logins, and a front that holds each push and its reply (`HeldFront`). Depends on no other agentfs crate |
| `agentfs-repo` | library, tests only | Checks over the whole repository, as its tests: the documentation against the code, the workflows and CI scripts, the sources' repository-wide rules, the crates and their ranks. Its library is what the documentation tests share: a reader of the markdown in `docs/` and of the workspace as `cargo metadata` describes it. Its library depends on no other agentfs crate |

Which crate may depend on which is set by the ranks below, and a test
checks every manifest against them; there is no other list of the
dependencies.

## Ranks

The owner's three layers (AGENTS.md principle 10: the library, the
filesystem and the kubernetes adapter) are each made of one or more ranks;
packages that exist only for tests have a rank of their own. Every package
names its rank in its manifest (`[package.metadata.agentfs] rank`), and the
workspace manifest lists the ranks, each after every rank it uses, with the
ranks each may use (`[workspace.metadata.agentfs] ranks`). A normal or build
dependency on another package of the workspace must be in a rank its own
rank uses, so two packages of one rank never depend on each other unless the
rank uses itself. A dev-dependency may point anywhere, as a test of the binary
drives the CSI driver, but at a package that builds a sibling of a rank that
does not use itself: the sibling, or a package whose normal and build
dependencies reach it. So one engine's tests never build the other. No
package depends, dev included, on a package of a rank that no rank uses.
A rank of pure code is marked `no_std = true`: each of its libraries is
`no_std` outside its tests (`#![cfg_attr(not(test), no_std)]`), so its code
cannot name the file system, a process or the network, and the compiler
refuses any that does. `crates/agentfs-repo` checks the manifests, the
`no_std` line of each pure rank's libraries,
and this table against the workspace manifest.

| Rank | Uses | `no_std` | Layer | What it holds |
|---|---|---|---|---|
| `line-identity` | `line-identity` | no | the library | The alignment and the line maps: which version wrote each line of a file |
| `leaf` | `line-identity`, `leaf` | no | the library | Mechanisms over the operating system, git and the test build's failpoints, which know no domain value and are used outside the recording engine too, so it can be deleted whole |
| `shared-kernel` | none | no: the host's and views' messages carry std's `PathBuf` | the library | The shared kernel of the domains: values, capabilities, traits, events and ports, with no I/O |
| `domain` | `shared-kernel` | yes | the library | The pure domains over the shared kernel's ports, and the tree views' rules; no domain depends on another |
| `landing-rules` | `line-identity`, `shared-kernel` | yes | the library | The tree views' landing rules: how a fork's changes land in its upstream and what a sync shows, pure over the line maps and the shared kernel. The engine carries out their plans; no rank but `forms`, `engine` and `tests` uses it, so they are not the library's consumer API |
| `forms` | `line-identity`, `shared-kernel`, `landing-rules` | yes | the library | The storage forms: when a tracked file is recorded and how history keeps it, pure over the engine's ports, giving the landing rules' values. No rank but `engine` and `tests` uses it |
| `transport` | `leaf`, `shared-kernel` | no | the library | Git remotes behind Replication's `Remote` port through the `git` program, and each remote's rules, credentials, host keys, proxies and push stop. Both engines' remotes use it, so it ranks below them; it knows no volume layout |
| `engine` | `line-identity`, `leaf`, `shared-kernel`, `domain`, `landing-rules`, `forms`, `transport` | no | the library | What implements the ports and owns the state on disk; no engine depends on another |
| `service` | `leaf`, `shared-kernel`, `domain`, `transport`, `engine` | no | the library | One volume composed: the domains wired onto the engine's store, the one place a volume is composed, which the binary and the crate `agentfs` both use |
| `filesystem` | `leaf`, `shared-kernel`, `domain`, `transport`, `engine`, `service`, `filesystem` | no | the filesystem | The FUSE layer and `agentfs-cli`, whose binary `agentfs` is the composition root |
| `kubernetes` | `leaf`, `shared-kernel`, `domain`, `engine`, `filesystem` | no | the kubernetes adapter | The CSI driver |
| `umbrella` | `shared-kernel`, `domain`, `engine`, `service` | no | the library | The crate `agentfs`, consumers' one name for the library: re-exports only, one module for each library of the ranks it uses but the recording engine `agentfs-core`, which `crates/agentfs-repo` checks. No rank uses it, so no package of the workspace depends on it: a workspace crate names each item by the crate that holds it |
| `tests` | `line-identity`, `leaf`, `shared-kernel`, `domain`, `landing-rules`, `forms`, `transport`, `engine`, `service`, `filesystem`, `kubernetes`, `tests` | no | none | Packages that exist only for tests: the model, the conformance replay, the metric reader, the repository checks. No other rank uses it |

## Module map

Every module of every crate, one line each. A test
(`crates/agentfs-repo/tests/repo/docs.rs`) fails when a member of the
workspace has no section here, a module is missing from these tables or a
row names a module that no longer exists; `tests.rs` files are not listed.

### `agentfs-contracts`

| Module | Role |
|---|---|
| `lib.rs` | Crate root: the module list and the shared kernel's overview |
| `audit.rs` | Principals and the audit stamps every row carries (`Audited<T>`), written by the store adapter |
| `apply.rs` | An integrator's change (a restore, a revert, a patch): the entries an Apply step writes (`ApplyEntry`, by blob `ObjectId`, or a database group whole at a point), a restore's scope (`RestoreScope`) and who the change is for (`Source`) |
| `caps.rs` | Capabilities (`LaunchCap`, `ClientCap`) and the one `Minter` a composition root makes |
| `clients.rs` | The Clients domain's contract: client ids, grants, bindings, errors, events and the `Clients` trait |
| `forms.rs` | A tracked file's form, Rules' answer for its name (`Form`: when it is recorded, `When`, and how history keeps it, `Keep`), and where a name's bytes are served between steps (`Serving`), the views' only answer |
| `host.rs` | The view host's control messages, one JSON object per line on `agentfs host`'s standard input and back: the hello, requests (open, close, reconcile, fork create, fork end), replies and refusal kinds |
| `identity.rs` | A claim's identity record, the volume context's one key `identity` and its one parser (`parse`, `ClaimIdentity`); a claim's volume id (`claim_id`, UUIDv5 of its request name), the CSI handle of every volume; the names the chart's git server gives a volume: its repository (`ServerRepo`, `<install>/<id>.git`, one `Role`) and its logins (`LoginUser`, `<id>-<kind>.<generation>`) |
| `meta.rs` | An entry's metadata as history records it: its kind (file, link, directory), permission bits (`Perm`, four octal digits, else `NotAPerm`) and owner (`Meta`, compared whole), and what a create or chmod gives (`Attrs`) |
| `name.rs` | Validated names and labels (volume, pod field, writer, client, launcher, fork key, remote, published name) and the one safe-name rule |
| `paths.rs` | Repository-relative paths (`RepoPath`), a tree's names (`TreeName`: any `.git` spelling allowed) and how history stores one (`stored_at`, `StoredAt`: named, or keyed where git refuses it, `is_dotgit`), the part of a path inside its first `.git` (`within_git_dir`), the directory holding a path (`parent_of`) and the names git refuses to store |
| `branch.rs` | The files branch's contract: its settings (`FilesBranch`), its row on `refs/agentfs/branch` (`BranchRow`: the last settled commit and what it stands for, the publish being sent, the verdicts not told yet) and the events that move it, where the branch stands on it (`Tip`, `Since`), a change's source (`BranchSource`), and the port that shows a host's people what became of each change (`HostStatus`, `Change`) |
| `patches.rs` | The Patches domain's contract: patch numbers, an inbox patch's facts, `agentfs.patchAccept`, verdicts and hold reasons, where a run stopped, the row on `refs/agentfs/patches` and its events |
| `pod.rs` | The pod context a writer ran in, and a writer with it (`WriterAt`), as commits name them |
| `phase.rs` | A remote-backed volume's cache phase on one node: the phase record (`PhaseRecord`, `phase.json`) with its audit stamps, the plugin's one rule (`PhaseRecord::settled`), the host's answer (`Answer`), the record's port (`PhaseStore`) and `Recorded`, a pending line only it makes, and the summaries of a home write the transition function reads (`LineSummary`, `WriteOutcome`, `Judgment`) |
| `ports.rs` | The ports adapters implement: the state area, each domain's rows as journal steps, queue facts, sessions and the event sink |
| `remote.rs` | The ports a home is reached through: `Remote` (list, fetch, push) and `LineObjects` (the kept repository's line commits); `RefUpdate`, whose one lease only `line` carries; `AlarmLabel`, what a remote's answer says for an alarm, never a verdict |
| `replication.rs` | Replication's contract: a volume's prefix and the names of its refs on a remote (`Prefix`, `RemoteRef`), the two rules a ref moves by, the `Remote` port, the refs a mirror carries (`Carried`), a remote as configured (`RemoteSpec`), the retry schedule and what an attempt settled (`PushSettled`) |
| `replication/line.rs` | A home's `line` as a commit: its codec (`encode`, `decode`, `parents`, a take's one parent its previous value), `LineCommit` with one constructor per kind, and `LineValue`, the fencing token made only from a decoded message |
| `settings.rs` | Keys deleted from the git-config settings (`DELETED_KEYS`, `deleted`), the one table both engines refuse at any value |
| `tree.rs` | A tree's identity, `root` or `fork/<n>`, and a fork's number: the text history, refs and checkouts name a tree by |
| `trees.rs` | The Trees domain's contract: fork settings, facts, phases, errors, events and the `Trees` trait |
| `units.rs` | The units settings and flags are written in: `parse_duration`, `parse_size` (git's `k`, `m`, `g`), and `duration_arg`, the binaries' one value parser for a duration flag |
| `views.rs` | The Views domain's contract: mount points, mount options, errors and the `Views` trait |
| `volume.rs` | The Volume domain's contract: identity, spec, lifecycle, the release verdict's facts and blockers, errors, events and the `Volume` trait |

### `agentfs-rules`

| Module | Role |
|---|---|
| `lib.rs` | Crate root: the Rules domain's overview |
| `operator.rs` | `OperatorRules`: `info/exclude` and `info/attributes` parsed from buffers with `gix-ignore` and `gix-attributes`, case-sensitive, never a system, global or tree file |
| `patterns.rs` | `FilePatterns`: a list of patterns in `.gitignore`'s syntax that names files, the last match on a file or a folder above it deciding; which files a files branch shows |
| `set.rs` | `RuleSet`: one volume's rules, built once at open, refusing rules tree volumes do not build (`RulesError`); `place` judges a new name `Untracked` with its reason (an untracked parent, a FIFO or socket, `-agentfs`, `info/exclude`, a group's `-shm`, in that order) or `Tracked` with its form (a member's group, `Form::WHOLE` under a `.git` or for `-merge` and `binary`, else `Form::LINES`) |

### `agentfs-referee`

| Module | Role |
|---|---|
| `lib.rs` | Crate root, `no_std` outside its tests: the rules' error (`Error`: `Format`, `Ancestry`, `Lines`), a tree as the rules read it (`Snapshot`, `File`) and their plans (`Decision`, `Collision`, `Synced`); `land` composes verdicts, names, entries, placing and whole into a decision; `sync` keeps a fork's undecided versions and records; `touches` gives a step's lock keys; `consulted` the keys a landing reads |
| `ancestry.rs` | The one ancestry walk (`descends`) over names and lines alike, and the one union of line ancestries; an ancestry that is not a forest (`Broken`) |
| `crossing.rs` | The crossing rules of a nested repository's git directory, a `.git` or a bare repository (`crossing`, `Crossing`), applied by `land` and `sync` before their rules: a delete under `objects/` never lands or syncs, a lock or a temporary object never crosses, every other path crosses |
| `entries.rs` | Directories, metadata and links (rules 13 to 15): a landing's metadata and directory losses (`metadata`, `directory-not-empty`, `directory-gone`) and the directory keys it reads, and a sync's directories with the fork's undecided ones and those its entries need kept |
| `names.rs` | Names: a landing's name onto a path a live upstream file holds (R11.2), and a sync's names with the fork's undecided ones kept |
| `placing.rs` | Where versions go in a file's lines: a landing's applying lines and its joins (R10.4, R10.8), a sync's undecided lines (R10.6, R10.9) |
| `queue.rs` | Queue and locks: the keys a change holds (`Key`), P1 eligibility and the `Cut` of a prefix sync |
| `undecided.rs` | A fork's undecided versions and metadata and directory records, through the rules' questions to history (`Landed`, whose error is the caller's) |
| `values.rs` | A file's merge identity (`MergeFileIdentity`), its value as the rules judge it (`Value`: lines that merge, or an `Opaque` value won or lost whole, with its `OpaqueHistory`), and its name history (`NameHistory`, `NameVersions`, `NameVersion`) |
| `verdicts.rs` | Rule 3 for one change, for names and lines alike: each changed version's verdict and its loss so far |
| `version.rs` | The event number a step is given (`EventNumber`), the line versions it writes (`LineVersion`, `<event>:<index>`, ordered as their text; `NotALineVersion`), a step's new versions in order (`Versions`) and a file's line map (`Lines`) |
| `whole.rs` | R3e: a change lands whole or not at all; the collisions in their order |

### `agentfs-forms`

| Module | Role |
|---|---|
| `lib.rs` | Crate root, `no_std` outside its tests: the storage forms' overview, the seal of their two contracts (a closed set, compiled in) and `Part`, a part of a source image |
| `ranges.rs` | `Ranges`: one file's byte ranges, sorted, disjoint and joined |
| `when.rs` | The triggers: `Trigger`, one named method per event (write, sync, close, unlink, rename, fork, stop, recovery), what it makes due (`Due`, recorded only by the actor's `record_due`), the one dispatch on `When` (`Triggers`, `TriggerState`) and `serving`, a form's `Serving` |
| `when/at_close.rs` | `AtClose`, every tracked file's trigger: a save at a write-open's release, nothing at any other event |
| `when/at_points.rs` | `AtPoints`, a database group's trigger: a point (`PointPlan`) at each row of the trigger table, one `GroupState` per group; `POINT_AFTER`, the byte trigger |
| `keep.rs` | The stores: `Store` (extent, derive from the recorded bytes only, lay out, remove, check out, bytes, assemble), what a step derives from (`Prior`, `Changed`), `StoreError`, a file's value (`FileValue`: its landing value and the store's own record, `Kept`, both private inside) and the one dispatch on `Keep` (`Stores`) |
| `keep/leaf.rs` | A file's `lines/` leaf, its one codec for every store (`Leaf`, `encode`, `decode`): today's bytes for lines, a fourth element naming pieces for a member and whole for a file kept whole |
| `keep/lines.rs` | `Lines`, the lines store: a `files/` blob and a line map, appended or aligned once through the engine's diff |
| `keep/pieces.rs` | `Pieces`, a group member's store: `PIECE`-byte pieces at `pieces/<aa>/<bb>/<path>/<i>`, only the changed ones written, a zero piece one shared blob, and an opaque value |
| `keep/whole.rs` | `Whole`, the store of a file kept whole (under a `.git`, `-merge`, `binary`): one `files/` blob per version and an opaque value, won or lost whole, never aligned |
| `ports.rs` | The ports a store works through, which the engine implements: the alignment's diff (`Differ`), a commit's entries laid out (`Entries`, at a `Place` in a `Folder`, `BlobId`), a commit read back (`Commit`) and a private checkout (`Checkout`); `PortError`, the engine's error boxed |

### `agentfs-align`

| Module | Role |
|---|---|
| `lib.rs` | Git's histogram diff, called one way: one program lookup, one environment, one parse of the hunks, shared by the tree library and the model; `isolated`, the `git` program's environment of its own (every `git` child's `PATH`, `LC_ALL=C`, no system or global config), which `agentfs-git` and the tree store build on |

### `agentfs-failpoints`

| Module | Role |
|---|---|
| `lib.rs` | Named failpoints on the durable path, the one list of every point (`POINTS`), acting only in test builds with the `failpoints` feature ([crash model](#crash-model)), and the two test gates on FIFOs: the take gate (`TakeGate`) and `FifoGate`, a process parked at named places by a test script (the tree engine's compaction gate) |

### `agentfs-os`

| Module | Role |
|---|---|
| `lib.rs` | Crate root: the operating-system leaves' overview |
| `allocator.rs` | The process's allocator settings, one home: `limit_arenas` caps glibc's malloc arenas (`M_ARENA_MAX`), called first thing by each binary, never by the library |
| `block_device.rs` | Which block device a mount is on, and whether the kernel still uses it (an exclusive open), in any mount namespace; lowers the device's read-ahead |
| `confined.rs` | `openat2`-confined access to a directory tree (`Dir`, and the resolution flags `RESOLVE` and `proc_path` that agentfs-fuse's `backing.rs` shares), for restores, the recording engine's reads of the backing tree and the tree engine's untracked areas |
| `durable.rs` | `Durable`: a file system synced by many processes, closed to all of them by the first sync that fails, since the kernel reports a failed write once |
| `file_lock.rs` | `FileLock`, the one way agentfs takes an advisory file lock (`flock`, shared or exclusive, waiting or not), unlocked before its file is closed so a child process still sharing the file cannot hold it on; `clippy.toml` disallows the lock calls elsewhere. With the `test-util` feature, the lock tests' shared helper |
| `fsutil.rs` | Small filesystem helpers: atomic JSON state files under `<state>/meta`, fsyncing a directory, making directories durably, and a file's bytes reflinked or copied, shared by the recording engine, the tree engine and agentfs-csi |
| `inherited_lock.rs` | `InheritedLock`, a file lock its holder shares with the child processes it starts through it (the tree engine's lease on a state area): each child keeps the lock's open file across its exec, dies with the thread that started it, and is registered by a pidfd, so `end_children` ends them all and, when no child has started a process of its own, the lock is free once its holder exits; dropping it ends them before it unlocks. `exited`, the wait for a child's exit that leaves it unreaped. `clippy.toml` disallows the calls that share a descriptor elsewhere |
| `listening_socket.rs` | `Listener`, the one way agentfs listens on a Unix socket (control socket, history service, agentfs-csi), shut down (`SHUT_RDWR`) when stopped or dropped so a child process still sharing it cannot take connections no one answers; `clippy.toml` disallows raw listener construction elsewhere |
| `mountinfo.rs` | The one parser of `/proc/self/mountinfo`: device, root, mount point, fstype, source and super options of each mount, and the mount holding a path |
| `session.rs` | Ending every process left in a session whose leader has exited, in whichever process group |
| `open_mark.rs` | A file on a disk that its writers hold for as long as they write it, and that the keeper of the mount withdraws once the last let go |
| `shared_fs.rs` | Which filesystems a state area may live on: refuses NFS below 4.1, `nolock` and `local_lock` other than `none` whenever the lock is taken; tells a network filesystem from a node's own disk for agentfs-csi's base path |

### `agentfs-git`

| Module | Role |
|---|---|
| `lib.rs` | Crate root: git as both engines use it, and the remote timeouts libgit2 and the `git` program share |
| `child_usage.rs` | What an exited child used (processor time, bytes written), read before it is reaped: the one home of the raw `waitid` that returns it |
| `commit_graph.rs` | A repository's commit-graph, git's index of its commits: the one write of it (`WRITE`), the check that removes a damaged one and what a killed write left (`settle`), for the tree history's roll-up and the git server's clean-up and gate |
| `geometry.rs` | Which packs `git repack --geometric=2` merges (`roll_up`): what the tree history's roll-up picks, and what the git server's clean-up does; the large packs neither takes (`is_large`), and the input that tells git which packs to merge and which to leave (`stdin_packs`) |
| `git_child.rs` | `GitChild`, a running `git` whose time, processor time and bytes written are counted under its command (`GitCommand`) when it is waited for: the tree engine's children, the repack's and the remotes' |
| `git_cli.rs` | Running the `git` program on a state area's git directory, in an environment of its own: the one home for both engines' repacks and the patch merge; every repack's memory bounds (`PACK_CONFIG`); `counted`, the one site that starts the tree engine's Git children, and their count |
| `shared.rs` | Opening, with no lock, a repository its owner may be writing (`open_shared`): an opening that met `config` being replaced is made again. The tree store, `patch status` and a producer's push and fetch open a volume's store with it |
| `stale_locks.rs` | Removing the locks a killed `git` left in a repository, by its one writer at a start: the state area's store, the patch inbox and each remote's kept repository |
| `setup.rs` | The `libgit2` feature (on by default; the transport turns it off): the process's one libgit2 setup (`init`): fsync, cleared config search paths and home directory, and the remote timeouts; `clippy.toml` disallows every libgit2 option setter elsewhere |

### `agentfs-lines`

| Module | Role |
|---|---|
| `lib.rs` | The line-map library: line identities as runs, never bytes; histogram alignment streamed over images, its `git` child started by the caller's spawner (the `_with` calls); a merged file's pieces of its sources. Generic over the caller's numbered version (`Id`). Its I/O half, a file read as an image (`FileImage`) and the `_with` calls, is the default feature `io`, which the landing rules build without |

### `agentfs-volume`

| Module | Role |
|---|---|
| `lib.rs` | Crate root: the Volume domain's overview |
| `ensure.rs` | `ensure`'s one decision from what the state area holds |
| `release.rs` | The release verdict, pure: every blocker, and the `Cleared` proof only `decide` builds |
| `phase.rs` | A remote-backed volume's cache phase machine, pure: `step` from the record's phase and one event to the next phase, the host's effects and the plugin's answer; every pair of phase and event decided, an impossible one refused |
| `service.rs` | The Volume domain over its ports: ensure, stage, unstage and the Stop drain |

### `agentfs-clients`

| Module | Role |
|---|---|
| `lib.rs` | Crate root: the Clients domain's overview |
| `service.rs` | The Clients domain over its ports: attach, detach, reconcile and the per-tree index rebuilt from rows; no attach while the volume drains |

### `agentfs-trees`

| Module | Role |
|---|---|
| `lib.rs` | Crate root: the Trees domain's overview |
| `service.rs` | The Trees domain over its ports: every fork's row restored at boot, the facts Clients asks, the live forks, an unkeyed fork create (`ForkCreated` once its step is durable); end, end by key, the drop and the reaction to a tree's last detach (slice S5) |

### `agentfs-patches`

| Module | Role |
|---|---|
| `lib.rs` | Crate root: the Patches domain's overview |
| `admit.rs` | The inbox's one judge (`admit::inbox`), shared by `serve-git` and the chart's git server: a producer's push admitted whole only when every update creates or replaces an `inbox/<n>` not landed, whose tip reads as a fit patch, by a producer with the rights it needs |
| `run.rs` | One run of the queue (`PatchRun`): the next action from the row and the inbox (`Next`: take, decide, stop, done), each judgement's next row and event, a patch's fork key (`fork_key`), and the queue's counts the gauges read (`counts`) |

### `agentfs-replication`

| Module | Role |
|---|---|
| `lib.rs` | Crate root: the Replication domain's overview, and `Replica`, the calls a driver makes of either mirror |
| `admit.rs` | What a writer's push may change on the chart's git server, judged whole before git keeps it: a home by Rule L (`admit::home`: every changed tip the new line's, `line` moved only to the value naming it as previous, fenced and diverged saves created or moved forward), a plain repository (`admit::plain`: the volume's refs and its published branch, created or moved forward); step refs moved anywhere on either; nothing deleted |
| `branch.rs` | A files branch's one next step (`next`), decided from its row, the branch's tip and the live files; how a commit with nothing to queue settles; a publish's message, written and read |
| `mirror.rs` | One remote's mirror of one volume (`Mirror`): when an attempt is due and what its driver waits for (`Book`, shared with the home's mirror), an attempt's pushes of the carried refs, the owner check of a prefix another volume holds, divergence saves, the stop's last attempt, and whether an outcome settles (`settles`) |
| `pace.rs` | How often one remote is synced (`Pace`): the least time between two syncs' starts, for a mirror, a home and a files branch alike, and a mirror's wait after a failed one |
| `status.rs` | What a files branch says became of each of its newest changes, read from agentfs's own commits there (`changes`) |
| `lease.rs` | Rule L on a home (`HomeLease`): create, read, take under a grant, stage and release, each send of the one recorded pending, its judgement by a read of `line`, overtaken by content, a take's save of the line it fenced, divergences saved under `diverged/`, fenced saves |

### `agentfs-transport`

| Module | Role |
|---|---|
| `lib.rs` | Crate root: the module list |
| `connection.rs` | The transport's rules for one remote, their one home: an SSH remote's known_hosts, key or agent and no password or token, and no SSH key on any other remote (`ConnectionError`), checked for both engines (`check_rules`) |
| `github.rs` | What became of a files branch's changes, shown as GitHub Deployments (`GitHub`, a `HostStatus`): the one caller of GitHub's API ([files branches](branches.md#on-github)) |
| `http.rs` | The HTTP client `ref_watch` and `github` share: a remote's own proxy and CA, no redirect followed, TLS under the `https` feature |
| `ref_watch.rs` | A remote's ref watch: one blocking HTTPS request at `/watch/<path>` with `If-None-Match` and `Prefer: wait`, answered with the ref list and its tag, or `304` once the wait ends; a remote that answers no list offers none ([remotes](remotes.md#ref-watch)) |
| `remote_url.rs` | Pure URL helpers: transport, host, port, userinfo, SSH path, as libgit2 sees them |
| `proxy.rs` | `http.proxy` and `remote.<name>.proxy`: parsing and the one rule for a remote's proxy (`for_remote`), and which URLs libgit2 sends through it (`git_uses_proxy`) |
| `credentials.rs` | Credential, SSH key and passphrase files for remotes |
| `known_hosts.rs` | OpenSSH known_hosts parsing and matching, and `@cert-authority` host certificate checks |
| `watched.rs` | Files re-read when their stat stamp changes: credentials, keys, known_hosts |
| `stop.rs` | A remote's push phase (idle, attempting, updating a local remote, finishing) under one lock, and cancelling it at shutdown: nothing is sent after the cancel (`enter` refuses with `Cancelled`), and a local push already updating the remote's pack and refs is waited for until it reports, at most `LOCAL_UPDATE_CAP`, never cut off; `run`, `run_within`, `run_counted` (its output measured, not kept) and `run_read` (its output read as it comes), the one way a `git` child of `GitProgram` starts: in its own process group, refused once cancelled, a network child killed with its group by the cancel or its time limit |
| `failure.rs` | A remote URL's userinfo taken out of what is shown (`redact_url`, `scrub_userinfo`) |
| `program.rs` | `GitProgram`, the one transport of tree-volume remotes: the `git` program as the `Remote` and `LineObjects` ports of a home, a mirror and a patch remote; a login only through a credential helper scoped to its URL, a CA file and proxy per URL, SSH by OpenSSH with the remote's own known hosts and key, no redirect followed, git's text an alarm label only; a kept repository borrowing the objects of the repository every full fetch lands in; `check`, the one verdict on whether a configured remote can be bound; `fetch_inbox`, a tree volume's patch queue fetched into its inbox (`FetchedInbox`) |
| `program/steps.rs` | A push larger than its remote takes, sent in steps: the pack measured, the oldest commits or one commit's first files put under the writer's two step refs until the rest fits ([remotes](remotes.md#a-remotes-largest-push)) |
| `program/tests/ssh.rs` | Tests only: tree remotes over OpenSSH against the test home's SSH server: the host key checked before any key is offered, a key's passphrase, a stall, no user configuration read |
| `program/tests/stop.rs` | Tests only: the stop on `git` children: a call refused once cancelled, a path push run to its end, a network push killed with its group |
| `program/tests/inbox.rs` | Tests only: the inbox fetch: only numbered inbox refs fetched, a failed fetch leaving the inbox as it was, a fetch past its timeout killed |
| `program/tests/shallow.rs` | Tests only: a push reads the kept repository's shallow marks only when the history it sends or replaces is not all here |
| `program/tests/steps.rs` | Tests only: pushes in steps to a home that refuses a larger pack itself: a long history, one large commit, a file over the limit, a push cut short, a home that lost its refs, many lines at once, random histories |

### `agentfs-engine`

| Module | Role |
|---|---|
| `lib.rs` | Crate root: the module list and the tree engine's overview; the recording engine's sibling |
| `state_area.rs` | The `StateArea` port over the tree actor: inspect without the lock, create a volume with a new id and its root owner, open and keep the recovered volume, served (`Recording`), with the upkeep its caller gave (`with_upkeep`); once open, Volume's `VolumeStore` and `QueueFacts` through the `TreeStore` it makes |
| `telemetry.rs` | The tree engine's OpenTelemetry instruments, registered on a `Meter` its caller makes (the binary): `observe_process` (`agentfs.not_built`, the volume lock's, the lag gate's and the tree views' requests' latency figures, the journal's checkpoints, the Git children's cost, each request until its reply), `observe_store` (`agentfs.store.*`), `observe_unverified` (`agentfs.history.unverified`), `observe_takes` (`agentfs.takes.failing`, `agentfs.takes.failed`) and `observe_collisions` (`agentfs.takes.collided`, by volume and tree) |
| `session.rs` | The history service's sessions (`Sessions`, the `SessionBinder` port): each bound to a client's authority; a `TreeSession` locks the actor with its tree and writer (writes `EROFS` without one, handles only its own); a RELEASE in two halves (`start_close`, then `SaveToDecide::finish` elsewhere); opens read the client's pending saves (`open_map`, `write_open`), folding them with the actor's lock released (`ActorGuard::unlocked`) when they need a fold; an unlink, a rename onto a file, a replace or a path truncate of a file with a pending save is refused with `PathStep::WaitFor` and retried by `when_saved_then` through `lock_retrying`, refused again only for a save begun before the first refusal; unbind saves the client's opens and makes them durable; `SessionGuard::serving`, where a name's bytes are served (its tracked entry's form, else Rules' placement), the views' one question about a name's form |
| `store.rs` | The domains' store ports over one served volume (`TreeStore`): Trees' `ForkStore` (create, end, drop), Clients' `ClientStore` (attach, rebind, end, release a claim on each tree's Clients chain), Volume's `VolumeStore` (the lifecycle row on `refs/agentfs/volume`), Patches' `PatchStore` (the queue's row on `refs/agentfs/patches`), the files branch's `BranchStore` (its row on `refs/agentfs/branch`) and the `QueueFacts`, each write one journal step (a fork and its row, a drop and its row, or rows alone) made durable before it returns, off the actor's lock; the audit stamps' one home (`created` set once, `changed` each write); the ports' word for each actor failure |
| `tree_actor/mod.rs` | The tree actor: the actor, recovery and queue orchestration. A step is one unit of work: decided, appended to the journal as the change itself, applied to the saved state, with no git on the call path; creating a volume (its identity file, then `format` last), inspecting and opening a state area, recovery (history built through the journal, then abandoned opens closed); each tree's last head-moving step and the keys steps touched, which a take's land checks |
| `tree_actor/history/mod.rs` | Tree history: the store opened and created in one place, snapshots read from commits with each tree's object numbers, what a batch moved of each tree's object numbers and locals (`TreeMoved`), the owners of direct saves streamed from one `git log`, private checkouts, and the clean-up of a cut-short build's packs |
| `tree_actor/history/builder.rs` | The builder, on its own thread: reads durable records from its own cursor along the segments, replays each step on the built trees with the actor's transitions, packs a batch's commits with `git fast-import` (a file's blob streamed from its map), then installs pack, built-log entry (with what the batch moved of each tree's object numbers and locals), refs, `config` and checkouts in that order, and rebases the checked-out files' maps onto their checkouts for the actor to take; a rename's earlier saves of its file built just ahead of it, never split from it by a batch's end; a replay that disagrees with its record stops building (`Disagrees`) |
| `tree_actor/history/built_log.rs` | The built log, the builder's own file: one fsynced entry per batch naming the built point, the value each step's build gave its pointers, and what the batch moved of each tree's object numbers and locals |
| `tree_actor/lay_out.rs` | A remote-backed volume's cache laid out from its home's `line`: the state area a create writes, with the line's whole history, at its root instead of an empty root, its counters past the history's floors, every directory it writes synced, each file's form from how history keeps it (`FileValue::laid_out_form`), a database group's members laid out at the open |
| `tree_actor/history/compactor.rs` | History's compactor thread: at a built event, once the journal's linked files pass the due length (the due rule's one home), one compaction at the built point, never taking the actor's lock: wait until every record at or below it is durable, fold them, carry live frames, publish the checkpoint, tell History, unlink what is covered; then History is told the compactor is done with that event |
| `tree_actor/history/ports.rs` | The engine's side of the stores' ports, the one engine source that names the line maps' alignment and versions: `AlignDiffer` (git's histogram diff through the state area's `align/`, counted per state area in test builds), `FeedEntries` (a file's layout fed to the batch's packer), `GitCommit` (a commit read back through Git) and `PrivateCheckout` (a tree's checkout for the views) |
| `tree_actor/history/feed.rs` | The builder's packer: one `git fast-import` child per batch, fed blobs and commits; fsyncs the pack files it installed and their directory |
| `tree_actor/history/lag.rs` | The lag gate's arithmetic, pure: each tree's lag from its unbuilt steps and the builder's measured rates, each tree's overlay as the actor last reported it against the overlay limit, whether its new work may start (no journal length holds a tree), the health it gives, and the alarm and limit (constants) and the overlay limit's default |
| `tree_actor/history/format.rs` | A tree commit's layout, its one home: where each store's entries and each file's leaf are placed (a file's entries are its store's layout, its leaf `agentfs_forms::keep::leaf`'s), `files/` (git's file, executable and link modes, `git_mode` of an entry's metadata), `lines/` (identity, line map and metadata), `names/` and `dirs/` (one record per directory, the root's `dirs/root`) under two levels of hashed folders, the keyed entries of a path git refuses (`keyed-files/`, `keyed-lines/` with the path in its JSON, `keyed-pieces/`: `entry_path`, the one placement of a file entry) and the format trailer a tree needs (`envelope-2`, `-3`, `-4`), written as edits of the changed paths and read back as snapshots and checkouts; an event commit's one `row.json` |
| `tree_actor/baseline.rs` | Test builds only: a volume's history and journal as one text, a function of content alone (commits numbered by generation, tree and message; every commit id the journal or the built log names written as its number; clock, pod and salt values masked), and the gate that gives it one checkpoint at a step the caller makes; the storage forms' golden files read it (`forms_baseline`, the conformance `baseline` test) |
| `tree_actor/due.rs` | The one asker of the triggers (`Asking`: the dispatch, each write-open's `TriggerState` and each group's, the members its calls reported and their write-opens, each with the object fixed at its open, and the groups adopted and not yet pointed; `adoption`, `on_group_adopted`, `is_member_name`): every call asks at its event's moment (`on_writing`, `on_truncated`, `on_synced` through `durable_through`, `release`, `on_unlinked`, `on_renamed`, `on_forking`, `on_stopping`, `on_recovering`; a member's `on_member_writing`, `on_member_truncated`, `on_member_synced`, `on_member_closed`, `on_member_unlinked`, `on_member_renamed`, and each group's at a stop and a recovery) and hands the `Due` to `record_due`, its one consumer, which answers `Answered::Nothing` with the receipt of what is appended, begins RELEASE's close (`close_begin`, private to it) or begins a point (`point_begin`, `Answered::Point`); no other engine source names `Triggers`, `TriggerState` or `Due` (agentfs-repo's check) |
| `tree_actor/groups.rs` | Each group's gate, queue and worker, outside the actor's lock (`Groups`, `GroupHeld`, `GroupJob`): one member call at a time and a point's copy; each `(tree, group)`'s jobs run in arrival order on one `tree-group` thread, started at a submit and ended once its queue is empty and its group has no write-open; every job numbered as it is queued, so `settle` waits for each job queued before it; lock order: group gates, then the actor, then a view's handles |
| `tree_actor/points.rs` | A group's point: `PointStart` (begun under the lock, its first record appended), its copy of each member from the untracked area in batches of at most `COPY_BATCH` (the pieces its calls wrote, those it grew into and the last after a cut; whole at a first point, after a failed copy and at a recovery), `point_bytes`, `point_finish` (the `Point` step) and `point_here` (a stop's and a recovery's copy, with no call running); a group's members as a commit holds them (`members_at`), whether the area holds them (`area_holds`) and their layout in the area (`lay_group`), which an Apply step writes a group whole with |
| `tree_actor/call_path.rs` | The call path as a view host, the CLI and the conformance replay reach it (`Recording`): the actor behind its one lock, with durability waits outside it, blocking or deferred to a callback; History reached without the lock; a close begun under the lock (`start_close_with`) and its pending save decided and landed by `SaveToDecide::finish`, a file's saves in the order their closes began through the close epoch, with `when_saved_then` callbacks run once no save of the file begun before the refusal is pending; takes, each decided with the lock released, and `settle`, which first waits until every member call queued before it has run and no close begun before it is deciding or landing its save; dropping it makes every record durable and builds every step. The lag gate holds a tree's calls that start new work while its lag is over the limit, deferred to a callback for the view, or while its overlay is over the overlay limit; each release of the actor's lock reports every tree's overlay to the gate; `ActorGuard::unlocked` releases a held lock around slow work (an open's fold) and takes it again, each side a measured hold |
| `tree_actor/apply.rs` | An integrator's change in the tree engine: its plan (`ApplyPlan`, made only by the engine's planners: `plan_restore`, `plan_revert`, the inbox's `plan_inbox`, whose blobs the Apply step reads from the inbox), the refusals (`PlanRefusal`), the Apply step, a database group written whole as a point holds it (its members read from their pieces, then laid out in the untracked area), what an Apply step did (`Applied`), a commit resolved and a tree's head read, and where a fork made for the change stands (`ForkOutcome`), read from history alone |
| `tree_actor/history/built.rs` | History as built, the one owner of a tree volume's Git store: the built point, built snapshots (only it constructs one), built and failed events that wake waiters and the builder, the oldest unbuilt step's age and the builder's health |
| `tree_actor/history/message.rs` | Every message a tree-view commit carries, its one home: each message's bytes (Root, direct saves, landings, syncs, event commits) with the volume and pod trailers, and the readers of its trailers, the landed writer's among them (target git-model §5) |
| `tree_actor/history/refs.rs` | The ref layout of a tree volume's history, its one home: branches, queues and their entries, collision refs, the row chains under `refs/agentfs/`, and the tips that reach every save (target git-model §4) |
| `tree_actor/history/repack.rs` | The tree history's repack, a task of its own: at a built event once 50 small packs wait or 64 MiB of them, one run at a time beside the builder and never blocking it, its git a holder of the volume's lease (a stop kills its one process: git forks none, the no-fork tests), git's incremental repack: `multi-pack-index expire` of what the last roll-up superseded once a built event came after it (and at the next start), then the packs geometric repack would pick written into one by `pack-objects --stdin-packs`, with twice their size free, and preferred by `multi-pack-index write --preferred-pack`, then the new commits added to the commit-graph; a failed step drops the index, which the next run writes afresh; temporary files a dead git left go at the next batch end; it keeps every object and touches no ref |
| `tree_actor/history/retired.rs` | Deferred drops: the replaced saved maps and shapes a catch-up or a rebase lets go under the actor's lock, handed to History in O(1) and dropped on the volume's `tree-drops` thread, which answers no request; a shutdown joins it once every value handed over has dropped, so a base file's link is gone before the state area's lease is released |
| `tree_actor/history/walk.rs` | Two commits of a tree's history walked as git walks two trees: a folder whose id is equal on both sides is never listed, and each leaf that differs is visited with its id and mode on each side, under the tops a caller names (`files/`, `lines/`, `names/`, `dirs/` and the keyed folders); a leaf misplaced under its hashed folders is `Format` |
| `tree_actor/history/fast_forward.rs` | A landing streamed when its upstream has not moved: the change read by the walk alone, each changed identity's crossing judged per identity (`agentfs_referee::crossing::crosses_as_is`), the take's lists, lock keys and consulted keys built from it, and its bytes read file by file from the tip's store; a change that does not cross as it is goes to the judge (`take.rs`) |
| `tree_actor/history/take.rs` | Queue takes decided on built history: a landing judged by the referee into its upstream, and a fork's prefix sync planned from its upstream's commits, each as the head move, snapshot and collisions a take step records |
| `tree_actor/history/upstreams.rs` | Each fork's upstream, the shape of a volume's trees: added when a fork is made, checked at recovery, and written as the journal's checkpoint and Git's config |
| `tree_actor/history/verify.rs` | Saves history could not check: the flag (the `Agentfs-Unverified` trailer's fields), each flagged save's evidence under `refs/notes/agentfs-verify-evidence` (the builder its one writer) and its verdicts under `refs/notes/agentfs-verify`, the one check a start and `agentfs verify` share (a replay of the evidence by this release, which is the binary's own hash), `agentfs verify`'s lock and walk of the store alone, and the counts the alarm's gauge reads |
| `tree_actor/meta.rs` | The times each tree keeps for itself of an entry, which history never records (`Times`, `SetTime`); the metadata it does record is the shared kernel's (`agentfs_contracts::meta`) |
| `tree_actor/journal/mod.rs` | The actor's journal: salted checksummed frames in segments, each appended with one write and no fsync and carrying the durable mark, each returning where its tail is; the commit point for calls and steps (a step's record is the change itself and the pointer changes its build publishes), torn-tail and corruption rules across segments, the switch record (`Entry::Switch`), recovery from the checkpoint file, the carry files it names and every frame after its built point, with a missing or torn segment after that point judged as the first invalid frame, and the builder's reads of a frame at an offset (target git-model §3) |
| `tree_actor/journal/commit_point.rs` | The actor's appends to the journal, and what it does under its lock at a built point so the compactor can let the journal go behind it: the switch record (each pointer whose step is built named with the commit built for it, appended right behind a step's record or at a built event), and its positions moved to the frames a compaction carried |
| `tree_actor/journal/compaction.rs` | History's port onto the journal for compaction: the checkpoint in a file of its own with each field's source at the built point, carry files, publish by rename and a directory fsync, the unlink of covered segments the actor has rolled past, and the gate that parks or fails a compaction at each of its five gaps (`Gap`, `CompactGate`, `ChannelGate`) |
| `tree_actor/journal/durable.rs` | The journal's one numbering (`RecordNo`), the receipt every durability wait takes (`Recorded`, minted only in the journal: by an append, by `Durability::last`, by its readers) and its durable mark: one fsync leader whose fsync covers every record appended before it began (group commit), a new segment's directory entry first, and a waiter thread that answers deferred waits |
| `tree_actor/journal/readback.rs` | An open's calls read back from the journal with the actor unlocked: a snapshot of the segments and relocations taken under the lock, then each `Call` frame of one handle visited in record order, wherever compaction carried it |
| `tree_actor/journal/segment.rs` | The journal's segment files, about 64 MiB each and named by their first record, shared so a reader keeps one after it is unlinked, a place in a frame's tail named by its record and offset (`FramePos`), and where compaction carried each live frame (`Relocations`) |
| `tree_actor/journal/fold.rs` | What a journal's frames add up to, pure: pointers as the records name them, upstreams, live opens with their calls and close records, and page writes (target git-model §12) |
| `tree_actor/pointers.rs` | Branches, queue entries and collision refs, as oids built or as a record's targets (an oid, or a step's value): pure, no I/O |
| `tree_actor/recording/mod.rs` | Recording: a tree's file calls (open, read, write, truncate), each journalled (no fsync) before it returns, and the steps that save them: create, close, mkdir, rmdir, symlink, rename, unlink, chmod and chown, and times, each decided, appended and applied with no git; the whole-file replace (`replace_file`: its bytes in chunk records, then one step that keeps an existing file's object and identity); each entry as a view presents it (`Node`) and a directory's listing; "unchanged" compares only an open's own runs; pending saves: each close's start on record (its close record, whose number is the order a file's saves land in, live and at restart: `close_rank`), a close queued behind an earlier-begun save of its file, the refusal of a call that would delete or replace a pending file (`pending_save`), and what an open by the file's client reads (`open_content`: the saved map or one pending save's view, else a `PendingFold`, a snapshot folded with the lock released; a write-open in two holds, `write_open_begin` and `write_open_view`) |
| `tree_actor/recording/file_map.rs` | File maps: a file's bytes as pieces of journal frames and of the checkout's file as built (`BaseFile`), never bytes in memory, or as pieces of journal places alone (a replay that reads no byte); the one apply every map runs, reads per piece, the comparison of an open's runs, and the rebase onto a checkout |
| `tree_actor/recording/layout.rs` | A save's layout, what its record holds: the length and each range the close wrote (zeros or journal bytes by place), canonical so equality is exact; made from a close's calls or an open's view with the one apply, laid on the map before the save by the view, a restart's replay and the builder alike, the builder's replay of a recorded save, and the layout's chunk records |
| `tree_actor/recording/pages.rs` | The kernel's one page cache per file: page fills, page writes and the size replies for shared mappings, and the one rule of which page-write pieces a close applies, which the actor and the builder both run, and by which a client's pending saves are folded for its opens (rules ledger, R1.4) |
| `tree_actor/rows.rs` | Rows, domain-agnostic: a row chain (`Chain`: the volume's, a fork's Trees, a tree's Clients, the patch queue's, the files branch's) and its domain, a step's row writes and their events, each chain's row as the journal's records leave them (`SavedRows`, the one apply the call and the replay run), and a chain's row as history built it, read with no lock (`Chain::read_built`) |
| `tree_actor/stages.rs` | Measurements only, never read by a decision: runs and time per actor stage, the actor lock's holds by kind of work and the waits to take it, the lag gate's waits by cause, the tree views' FUSE requests by op, and the Git children the actor's path has started (counted at `agentfs_git::git_cli::counted`, the one spawn site; target git-model §18) |
| `tree_actor/store_size.rs` | `StoreSize`: what a volume's packs, their indexes, the multi-pack index and the journal take on disk, read from the files' sizes for the gauges |
| `tree_actor/oracle.rs` | Test builds only (feature `oracle`, armed at run time): each streamed fast-forward compared with the judge's whole reading (`agentfs_referee::land`, `touches`, `consulted` and the judge's bytes), and each landing the walk leaves to the judge checked not to be one the judge takes whole; a disagreement is `OracleDisagrees` |
| `tree_actor/outside.rs` | A change made outside the volume: planned on its base off the actor's lock (`OutsideChange`), recorded as one journal step with no fork and queued for the root, and what its take found (`OutsideTaken`), which the take's own step writes to the files branch's row through `LiveRows` |
| `tree_actor/live.rs` | A live patch's take, as the actor sees it: the patch a landing carries (read from its Apply commit's trailers), its outcome (`Landed`, `Moved`), and the `LiveRows` port through which the store adapter says whether its fork has ended and writes its verdict into the take's own step |
| `tree_actor/takes.rs` | Queue takes off the actor: a take's inputs read under the actor's lock, its decision made on a built snapshot with the lock released (`decide`, pure over the snapshot), and its land under the lock, refused (`FilesChanged`, `Held`, `HeadMoved`, `EntryGone`) when a step after the decision changed what it read in its tree; takes run one at a time; a landing that collided counted by tree (`Collisions`) and written as `tree Collision` where it lands |
| `tree_actor/untrack.rs` | Untrack at open: each tracked file or link the operator's `info/attributes` now marks `-agentfs` is placed in its tree's untracked area, then its unlink is recorded as writer `agentfs`; a crash between the two places it again at the next open |
| `tree_actor/untracked.rs` | Each tree's untracked area (`UntrackedArea`): its files the rules leave out, under `<state>/untracked/<tree>/`, reached only beneath it through `confined::Dir`; containers for tracked directories, atomic placement, a new fork's copy of its upstream's area taken while the upstream's untracked changes are held, and the sweep at open of copies no fork owns |
| `tree_actor/tree.rs` | A tree's shape (names, directories, objects, identities, metadata, times and each object's form, kept from when it was named) with its one transition per step (`Shape::apply`, POSIX's errors checked before a record) and the keys its write-opens hold (`Shape::held`), the actor's saved state (`SavedTree`) and the builder's (`Tree`, with line maps and name histories) |
| `at_once.rs` | Work on many items by a few threads, each with a worker of its own, answered in the items' order: a start's reads of the store and a new fork's first checkout, eight in flight, so a disk that answers late is not waited for once per read |
| `tree_git.rs` | The tree actor's Git store: durable objects, the rebuildable copy of the pointer refs in files format (the rebuild leaves `refs/notes/`, which is not a copy, as it is), git notes read and written in git's layout with a compare-and-swap of the notes ref, and the private checkouts through libgit2 in process (each file written to a temporary name and renamed into place); `config` and `HEAD`; the history walks and `init` as Git children, each started by `TreeGit::start` as a holder of the actor's lease (`agentfs_os::inherited_lock`), which forks no process (the no-fork tests) and is ended with the lease's other children; a failure after that end reads `ENOTCONN`. It knows no ref layout and no trailer |
| `operator_settings.rs` | A tree volume's operator settings: `<state>/config`, its `include.path` lines written whole and read with libgit2 following them, `classify`, the one table of keys tree volumes do not build yet (push, patches, LFS, other), `overlay_limit` (`agentfs.overlayLimit`, checked), `remotes` (the one decision of which remotes a volume mirrors and which are left out, with the transport's `check`), and `install_rules`, which installs a launcher's operator rule files as `info/exclude` and `info/attributes`, each written whole |
| `layout.rs` | A volume's layout as a producer writes a patch's commit: a file's and a directory's entry paths and records, read by the inbox's reader and `patch submit`; a test in `tree_actor/history/format.rs`, the layout's one home, holds them to it |
| `inbox.rs` | A volume's inbox repository (`InboxRepo`, `<state>/inbox.git`, borrowing `history.git`'s objects as an alternate): its patches read from their refs, each from its commit alone (`InboxPatch`: base, author, barrier, empty, unfit), and a patch's plan, the `files/` and `dirs/` entries its tip changed from its parent; what a producer reads of the volume under its prefix (`producer_refs`) |
| `plain.rs` | `PlainRepo`: a version's files as an ordinary git tree in one folder of a branch, the commits that publish it or hold a refused change again, and what a branch's commit changed in the folder; the one place history's layout and plain files meet for a files branch; what the branch tells of others' changes (`told`); `Shown`: the files the branch's patterns choose, kept from one version to the next, and which of a commit's changes may land |
| `patch_store.rs` | The Patches domain's row on `refs/agentfs/patches` as history built it, read with no lock (`read_built`), as `patch status` reads it |
| `built_refs.rs` | `BuiltRefs`: the refs a remote's mirror carries, at built points: the root's head, collision refs and row tips from the built event's pointers, the notes tips from the store; waits for the next built event or a retry's end, cancelled by the stop; History held weakly |
| `cache.rs` | One remote-backed volume's cache on a node: its lock (`CacheLock`, never removed), its directory, state area and kept repositories (`CacheDir`), a lay-out's `fetch.git`, and the phase record's adapter (`PhaseStore`), each write whole and durable, the record removed last; a landed line's lay-out input (`line_snapshot`: its tips, the root's owner, the journal's floors) |

### `agentfs-core`

| Module | Role |
|---|---|
| `lib.rs` | Crate root: the module list and the recording engine's overview |
| `volume.rs` | Opens a state area: crash recovery, then the [`Recorder`](#the-synchronous-step) used at every boundary and the `Committer` that turns records into commits |
| `record.rs` | What the journal stores: one record per change boundary, absolute state, never deltas |
| `journal.rs` | The durable change log: framed, checksummed records with group-commit `fsync` |
| `pending.rs` | Frozen copies in `pending/`: `FICLONE` reflink, else copy plus `fsync`; slot-numbered ids for fronts |
| `claims.rs` | Per-path ordering: a record claims its paths from decision to tracked-set update |
| `stamps.rs` | Freeze stamps: the history service orders fronts' writes of one path by the backing file's stat stamp at freeze; the last write journaled at each path |
| `tracked.rs` | The tracked set, git's index in agentfs: branch head plus durable records, a tree so a directory move is O(1) |
| `reconcile.rs` | Directory moves: the duties that reconcile a moved tree before its move is committed |
| `rules.rs` | Path rules: recorded or skipped, and why, from `info/exclude`, `info/attributes` and optionally tree rules |
| `visibility.rs` | The sandbox overlay's visibility gate: which names it shows and where a new or moved name goes, decided from the rules alone |
| `non_empty.rs` | A list with at least one element by construction (`config::Remotes::Pushed`) |
| `probe.rs` | Bounded, non-blocking reads of the tree rule files (`.gitignore`, `.gitattributes`) during the synchronous step |
| `checks.rs` | git fsck rules and remote limits, checked at record time and again at commit |
| `gitmodules.rs` | A port of git fsck's `.gitmodules` rules |
| `fsync_class.rs` | The `fsync` class for databases: membership and groups |
| `history.rs` | The bare history repository: records to commits with `Agentfs-*` trailers |
| `fork/mod.rs` | Forked volumes: a volume started from another's latest commit that publishes one change for a receiver to gate |
| `fork/identity.rs` | A fork's identity, fixed at create (source, base, push target, link: linked or unlinked), and its ref names |
| `fork/create.rs` | Creating a fork from a source's state area, without the source's lock or any credentials |
| `fork/finish.rs` | The finisher: the change and finish commits, publishing to the fork remote, the single decider of a refused publish, the operator's abandon, and the fork status DeleteVolume reads |
| `fork/listing.rs` | The published changes on a fork remote, each checked (fork name, finish trailers, change id, parent, tree), read in a receiver's repository with its own git |
| `fork/deliver.rs` | Library delivery of a published change: the `Delivery` contract, its four methods (inbox, branch, command, webhook), the payload (schema 1) and the one factory that validates a method; never used by the CSI driver |
| `fork/start.rs` | Starting a volume from a pinned commit of another worktree's branch on a remote, and the operator's `start accept` that saves an old-branch tip under the volume's own `accepted/*` refs |
| `fork/receive.rs` | A local-only source receiving its fork's branch, change and finish refs into its own history, never applied |
| `identity.rs` | Committer and author identities from templates |
| `service.rs` | The background loops: commit loop, one push loop per remote, repack |
| `push.rs` | Pushing the volume's own refs to each remote, with per-remote state and backoff |
| `remote.rs` | The recording engine's git remotes over libgit2: the process's git setup for remotes (`init`: libgit2's, then the SSH transport's registration, once), and the build's transports (`HTTPS`, `SSH`), which `config` refuses a remote without |
| `remote/auth.rs` | Credentials and host-key checks for one remote, for the recording engine's push and patch fetch, and the scope that hands an SSH remote to the SSH transport |
| `remote/claim.rs` | The branch rule's pure decider: `claim` (create or fast-forward, from the remote's value in the connection), of the recording engine's pushes |
| `remote/failure.rs` | A failed libgit2 push's kind (`classify`) |
| `remote/proxy.rs` | libgit2's proxy options for one connection (`git_options`) |
| `remote/stop.rs` | The push stop as libgit2's push negotiation reads it (`enter`: the transport's `Cancelled` as a libgit2 error) |
| `remote/ssh.rs` | `ssh` feature: agentfs's libgit2 subtransport for SSH URLs over russh: host key or certificate check before authentication, the key (decrypted) or ssh-agent identities, timeouts; `run_command` for `git-lfs-authenticate` |
| `remote/ssh/test_server.rs` | Tests only (with `ssh`): an in-process russh server that runs the real git and answers `git-lfs-authenticate`, and a client fixture, shared by the recording engine's tests over SSH |
| `push/lease.rs` | The recording engine's pure deciders beside the branch rule's claim (`remote::claim`): `start_branch_moved` (the start-branch alarm) and `lease_claim` (what the operator's lease push may drop) |
| `release.rs` | The one deletion decider: delete, keep or wait for a worktree, from its remotes mode, what each remote advertises, the journal's backlog, `onDelete` and a fork's status |
| `push_size.rs` | Measuring a push's git pack against `agentfsMaxPushSize` before connecting, and the first-parent step that fits |
| `repack.rs` | Periodic `git repack --geometric=2` of the history |
| `checkpoint.rs` | Checkpoints: one change-line commit per intent (`refs/agentfs/<volume>/change-line`), with the head's tree and the patches landed since as parents, merged back into the branch by a two-parent marker |
| `command.rs` | Running an operator's program without a shell: `PATH` only, its own process group killed at the deadline, input on stdin; the one runner of fork delivery's command method and the `patch-accept` hook |
| `restore.rs` | Restore and revert: plan from history, check, apply to a tree |
| `operations.rs` | Restores and reverts in progress: their writes become one operation commit |
| `lock.rs` | The state-area lock, an `flock` on `meta/lock`, taken only on a filesystem whose locks keep other nodes out |
| `local_socket.rs` | Unix sockets in the state area with peer-credential checks, for the control socket and the history service |
| `config.rs` | Operator settings from the history repository's own git config, and `config::KEYS` |
| `events.rs` | Alarm and event signals, handed to a non-blocking sink |
| `telemetry.rs` | The recording engine's OpenTelemetry instruments and spans over the API only; the binary picks exporters |
| `history_service/mod.rs` | One history service per volume fed by fronts |
| `history_service/wire.rs` | The gRPC contract `agentfs.history.v2` (generated from `proto/`) and its validated conversions to agentfs types |
| `history_service/bridge.rs` | Synchronous callers on a tokio runtime (Tokio's bridging pattern): multi-thread, or current-thread driven by its callers; for the client and the server |
| `history_service/server.rs` | The service's socket: tonic, per-connection admission by `Hello` (peer credentials, lease, identity) within a deadline, `grpc.health.v1`; `Recorder` calls off the runtime's workers |
| `history_service/client.rs` | A front's HTTP/2 connections to the service: multiplexed calls driven by the calling threads, and the listening stream's; deadlines on every call, never resends |
| `history_service/lease.rs` | A front's `flock` lease on its pending slot |
| `history_service/listener.rs` | A front's listening stream: answers the service's settle, open-for-writing and invalidate calls |
| `history_service/fronts.rs` | The service's links to listening fronts, called to serve live restores |
| `lfs/mod.rs` | Git LFS: large content as LFS objects with pointer blobs in history |
| `lfs/pointer.rs` | The canonical LFS pointer format |
| `lfs/policy.rs` | Which store a recorded file goes to: blob or LFS |
| `lfs/attributes.rs` | The managed `filter=lfs` block in the root `.gitattributes`, in history only |
| `lfs/cache.rs` | The local LFS object cache, `<state>/lfs/objects` |
| `lfs/endpoint.rs` | Each remote's LFS endpoint and credentials, in git-lfs's precedence |
| `lfs/ssh_auth.rs` | `git-lfs-authenticate` for SSH remotes: the command, running it over the SSH transport, and its answer |
| `lfs/client.rs` | The batch API client (basic transfer) and the standalone-file transfer |
| `lfs/pool.rs` | The worker pool that moves up to `lfs.concurrenttransfers` objects at once |
| `lfs/referenced.rs` | Which LFS objects commits reference: one tree, or a range of history |
| `lfs/lock.rs` | The cache lock, `<state>/lfs/lock`: shared by restores and fetches, exclusive for a prune |
| `lfs/prune.rs` | `agentfs lfs prune`: cached objects confirmed on every remote's endpoints, and their deletion |
| `lfs/upload.rs` | Which LFS objects a push must upload first |
| `lfs/fetch.rs` | LFS objects for restores and `agentfs lfs fetch`: cache first, then the remotes |
| `lfs/fake.rs` | An in-process LFS server for tests |
| `patch/mod.rs` | The patch queue for iac |
| `patch/attached.rs` | Whether a workload may be attached when a daemon starts, so the queue waits: the mount's attached mark (`meta/attached.json`), the pod scope it records (`PodScope`, from mountinfo) and the judgement of a start (`judge`: another pod's mark lands, anything else defers with a reason) |
| `patch/admit.rs` | The pushers `serve-git` authenticates and their rights (`pushers`, `authenticate`), and the recording engine's judgement of a push against its branch (`admit`), which no command runs now |
| `patch/accept.rs` | Acceptance rules: whether a cleanly merged patch may land (clean merge, approval, the `patch-accept` hook) |
| `patch/integrate.rs` | A patch branch, and merging it onto the branch head with the `git` program |
| `patch/submit.rs` | `agentfs patch submit`: the producer side, driving the producer's own `git` |
| `patch/fetch.rs` | Fetching the inbox refs from the patch remote, best effort |
| `patch/notify.rs` | Telling the integrator of every verdict change: the `patch-notify` hook and the notify webhook, with the delivered cursor in `meta/notify.json` |
| `patch/queue.rs` | Applying the queue at mount, before the workload sees the tree; judging it read only while a daemon holds the volume |
| `patch/status.rs` | The status ref iac reads, and the local cache in `meta/patch.json` |

### `agentfs-service`

| Module | Role |
|---|---|
| `lib.rs` | The crate's documentation and its API: one tree volume composed on one store as one launcher |
| `launch.rs` | `Launcher` (the minter, capability, pod context, upkeep, failing remotes' retry schedule and wait for a home not reached its caller's composition root made), `init` (Volume's `ensure`, the recovery every start makes, the operator settings' includes under its lock) and `end_fork` (Trees and Clients restored with no Volume, a keyed fork ended) |
| `domains.rs` | `Domains`: the volume staged through the Volume domain (its overlay limit set from the operator settings), or opened with nothing serving it (`open`: its state area's lock held, no Volume, take worker or mirror), Trees and Clients restored on one store, the one dispatcher that hands each domain event to its consumers, a view's client rebound or attached, forks made, found and ended, `unstage`, which begins the drain (`Unstaged`), and `abandon`, the stop with no drain, which ends the engine's git children and forgets the domains |
| `error.rs` | `ServiceError`: what the service's calls refuse with |
| `hooks.rs` | The two `pre-receive` hooks of a volume's repository, each judging a whole push before git keeps it: the chart's git server's (`server_pre_receive`: the login's user against the repository's volume, a writer by the repository's role, a producer by the inbox's one judge) and `serve-git`'s (`inbox_pre_receive`); the pushed objects read in quarantine, the repository's volume and role from its git config |
| `shared.rs` | One domain service shared on the service's thread (`Shared`): Trees, asked `facts` by Clients; Clients, asked `attached_any` by Volume (none until restored) |
| `events.rs` | The in-process event queue (`DomainEvents`): every domain service of a volume publishes to one, in order |
| `takes.rs` | A staged volume's take worker (`tree-takes`): the takes that land each fork in its upstream and sync it, one at a time, woken by built and failed events; its observer (`TakeEvent`, `observe_takes`) hears the files each take changed, then `Landed` or `Failed`; in a failpoints build the engine's take gate (`Recording::run_take_gate`, `AGENTFS_TAKE_GATE`) first |
| `files_branch.rs` | A staged volume's files branch: one thread that reads the facts, carries out each step the Replication domain answers, and prints a line when the branch stops, fails or recovers; on a remote-backed volume it pushes only what the home holds the record of |
| `reporter.rs` | What became of a files branch's changes, told to the remote's host on a thread of its own (`tree-status-<remote>`), which the branch's thread and the stop never wait for |
| `home_gate.rs` | What a remote-backed volume's home lets its other remotes be sent (`HomeGate`): the built point of the home's last landed write, closed once the cache is fenced; the mirrors wait on one and each files branch on its own |
| `mirrors.rs` | A staged volume's mirrors: one thread per remote the operator settings mirror, which only waits and offers built refs to its `Mirror`, printing a line for each change; `mirrors`, `settle_mirrors`, the stop's last push within the grace (`stop_mirrors`) and `credentials_under` |
| `integrate.rs` | An integrator's change written and judged: a keyed fork made at its base, its Apply step by the integrator's client (one left by a kill rebound), the root's takes run on the caller's thread until none can land now (`take_until_quiet`, `TakeFailing`), its outcome read from history (`Integrated`), and what a kill left finished from the keys alone (`finish_integrations`) |
| `recover.rs` | Restore and revert on a stopped volume: a commit resolved, a restore's plan written at the root's head (`Restored`), a revert integrated on its keyed fork (`revert_key`) |
| `patches.rs` | The queue at mount: the inbox fetched, each patch decided by `agentfs-patches`'s run, taken through `integrate`, and its verdict on the row (`QueueRun`); `queue_status`, the row and counts read with no lock |
| `home.rs` | A remote-backed volume made on its home: `init_on_home` (the volume made in a scratch state area, then created on its home by Rule L in one atomic push, or adopted when the prefix's line names the same id) and `home_spec` (the home's remote spec from the included settings) |
| `home_host.rs` | The host of one remote-backed volume's cache on a node (`HomeHost`): the phase record kept through the cache's store, each event stepped by the Volume domain's phase machine, the home's reads and writes by Rule L on a worker thread, the lay-out, the domains staged, the followers gated on the landed line, the cache kept once it settles (removed once fenced and saved, and by `evict` once its volume is gone); the patch queue's run and the views' open and close left to its caller (`HostWork`), its answers and wakes stepped in its caller's loop; an answer of a phase since left dropped, a failing home retried on the launcher's schedule |

### `agentfs`

| Module | Role |
|---|---|
| `lib.rs` | The library under one name: each module a re-export of one crate, whole |

### `agentfs-fuse`

| Module | Role |
|---|---|
| `tree_view.rs` | The view host (`ViewHost`, the `Views` port): each view a FUSE mount on its client's session, mounted as `agentfs:<volume>` and opened without waiting for history (stacked over a stale mount of its volume when asked, its stale layers detached when it ends), ended by a lazy unmount, with the metrics worker, `HostEvent`s to its owner and the page dropper the service's take worker calls; direct I/O, saved-reader snapshots, byte-call writes, FLUSH, FSYNC, FSYNCDIR and `O_SYNC` writes answered once durable, a RELEASE answered once its close is begun and its save handed to the view's save worker, an unlink or a rename onto a pending file answered from the thread that lands its save, the kernel's page fills, page writes and invalidations for shared mappings (rules ledger, R1.4), and a database group's members routed to their group's worker (`tree_view/members.rs`), with renames and links across forms `EXDEV` |
| `tree_view/answered.rs` | A FUSE reply that carries its request's clock (`Answered`), so one sent later from another thread is timed whole |
| `tree_view/members.rs` | A view's member calls: each call that changes a database group's member or may make its point queued on its group's `tree-group` worker (`TreeSession::member_then`) and answered from there, an fsync once every record is durable; the view's count of queued member calls, which its end waits for (docs/trees.md, "Members and points") |
| `tree_view/save_worker.rs` | A view's save worker: one thread per view that runs its pending saves' finishes in the order their RELEASEs were begun, each caught on its own, drained before the view ends (docs/trees.md, "Pending saves") |
| `tree_view/untracked.rs` | A view's untracked half: the inode table of area entries (`1<<62 \| n`, keyed by the backing file), attributes from `lstat`, and the passthrough calls on the tree's untracked area, never gated and never journaled |
| `lib.rs` | Crate root and overview |
| `ops.rs` | Every filesystem operation without the kernel, unit-tested against a real directory and state area |
| `fuse.rs` | The kernel adapter: `fuser::Filesystem` over `Ops`, and kernel passthrough negotiation |
| `session.rs` | What one FUSE session serves: the `Operations` trait that `fuse.rs` calls, implemented by `Ops` and by the overlay |
| `overlay.rs` | The sandbox overlay's session: the visibility gate and the view owner in front of the shared `Ops` |
| `overlay/tmp.rs` | The sandbox overlay's tmp layer: files a sandbox creates under names the rules skip, private to the overlay, in a store of the state area, moved into the tree by rename |
| `invalidate.rs` | Kernel cache coherence across a daemon's FUSE sessions: each session reports the changes it served (`Coherent`), and a worker thread sends them to the other sessions' kernels (`Invalidator`) |
| `access.rs` | Mode-bit permission checks, as the kernel's `generic_permission` decides them |
| `boundary.rs` | Recording a change boundary: builds the inputs and calls the recorder, or a front's client |
| `creds.rs` | Creating as the caller: a worker thread's filesystem uid, gid and groups switched for one system call |
| `dirty.rs` | Whether an inode changed since it was last recorded, so clean closes record nothing |
| `inodes.rs` | The inode table: FUSE node ids, backing inodes and their paths |
| `names.rs` | What a path in the mount is, for recording |
| `backing.rs` | Confined access to the backing tree, with `agentfs_os::confined`'s resolution flags and `proc_path`: paths as bytes and the kernel's attributes, the recording engine's FUSE half, which goes with that engine |
| `groups.rs` | fsync-class groups: holding writes while a group is captured, and scheduling captures |
| `sweep.rs` | The periodic sweep: files held open, failed records, the fsync-class timer |
| `privileges.rs` | What the daemon may do as the caller or as itself |
| `mount.rs` | Layout checks, mounting (also stacked over a stale mount, for `--on-stale-mount recover`) and unmounting |
| `stale.rs` | Stale agentfs mounts, shared by `mount.rs` and `tree_view.rs`: the mount state at a path (mountinfo read through `agentfs_os::mountinfo`), the volume a source names, detaching stale layers, and stacking a new mount over a stale one |

### `agentfs-cli`

| Module | Role |
|---|---|
| `launcher/mod.rs` | The tree engine's composition root: the launcher minted (`Launcher`, with the upkeep of a failpoints build's compaction gate), then `init`, `mount` and `fork end` through the service (`agentfs-service`; `mount` prepares its mount points, reads the operator settings, stages the volume; a fork; per view a client rebound or attached, the rest reconciled, each served by the view host and detached as its view ends; SIGTERM, SIGINT, the command's exit or the last view's end unstages, and it exits once Volume releases) |
| `launcher/inbox_watch.rs` | How a served volume hears that its inbox changed: inotify on `inbox.git` for a volume with no patch remote, else the patch remote's ref watch (backed off after a failure, logged once when the remote offers none); each change a trigger that runs the queue live |
| `launcher/serving.rs` | What `mount` and `host` share: the volume staged through the service with the settings read at boot, the patch queue run before any view (`patch_cmd::at_boot`, its counts the patch gauges read), the stop on signals installed, the view host started and its page dropper given to the service's take worker, the domains settled at each landing and failed take, each view's client detached as its view ends, and every unstage, closing the views once the drain begins, until Volume releases, or the stop with views open (`abandon`: the engine's git children ended, the domains and the view host forgotten, every mount left stale); one channel carries every trigger of the loop, and each command adds its own |
| `launcher/host.rs` | `agentfs host`: its standard input checked as a Unix stream socket, the boot as `mount`'s under `--launcher`, the hello line, then each request of its parent answered in order (a view opened, rebinding or attaching its client with the request's pod context and stacking over a stale mount of its own source; closed once it has ended; reconcile; a keyed fork created or ended); EOF, SIGTERM or SIGINT drains it |
| `launcher/home.rs` | `agentfs host --home`: the cache's lock taken under `--cache` (exit 75 while another host holds it), the cache's `HomeHost` opened from its record, the hello written before any lay-out, then the shared loop: `publish` and `unpublish` answered with the cache's phase, the host's work carried out (the patch run, the views opened and closed), view requests held until it serves; EOF or a signal abandons it (exit 3 with a record, 0 without), the cache's removal ends it (exit 0) |
| `launcher/mountpoint.rs` | Each view's mount point before staging: a live or foreign mount refused, a stale one refused, held or stacked over (`--on-stale-mount`), a bare one created, checked empty and sealed |
| `launcher/settings.rs` | The operator settings at every mount, read once: includes under a view refused, missing ones warned of, a bad overlay limit refused, each not-built key logged and counted; the volume is staged with the settings read |
| `launcher/verify.rs` | `agentfs verify`: every save history flagged unverified whose flag stands checked again by this release, one line per flag, and the one home of its exit status (0 none standing, 2 one standing, 1 an error, 75 the volume in use) |
| `launcher/command.rs` | `mount -- COMMAND`: the command spawned once every view is up, its exit a trigger of the loop, a stop sent on as SIGTERM through a pidfd |
| `mountpoint.rs` | Creating and sealing a bare mount point, shared by the launcher and the front |
| `pod_args.rs` | The pod flags (`--namespace`, `--pod`, `--pod-uid`, `--node`) one clap group shares between the recording engine's commands and `init`, `mount`, `fork end`, `restore` and `revert`, and the replica a process of the pod is (the pod name, else the host name) |
| `main.rs` | The CLI (`Cli`), command dispatch, the tree-volume guard of every recording command, `probe`, `status`, `record`, `flush`, `push` (direct) and `run` |
| `daemon.rs` | Signals and shutdown for `run`, `front` and a held `mount` |
| `front.rs` | `agentfs front`: a front of a history service, which only the CSI node plugin starts, and `record --history-service` |
| `serve_history.rs` | `agentfs serve-history`: the history service of a volume |
| `serve_git.rs` | `agentfs serve-git`: a tree volume as a git server for its patch queue (`git http-backend` behind an HTTP server), fetches from a scratch repository per request holding the refs a producer reads (`inbox::producer_refs`), pushes into `inbox.git`, and its `pre-receive` hook, which admits a whole push by the pushers' rights and `InboxRepo::read_patch` over the quarantined objects |
| `server_clean_up.rs` | `agentfs server-hook pre-auto-gc`: the chart's git server's clean-up of a repository after a push, in place of git's own: what an interrupted one left removed, the room checked, the loose objects and small packs written as one pack, the disk synced, then what it merged removed. Large packs are left alone and named to git. The new commits then go into the commit-graph |
| `server_hook.rs` | `agentfs server-hook pre-receive`: the chart's git server's hook, the push's input and `REMOTE_USER` handed to `agentfs_service::server_pre_receive`, a refusal relayed to the pusher. `post-receive`: the ref watch's notice. `reference-transaction` and `receive-report`: the disk synced before a push's refs move and before the client hears of it |
| `server_gate/mod.rs` | `agentfs server-gate`: what stands in front of the chart's git server's repositories: their names, and which are open, kept outside the claim |
| `server_gate/front.rs` | `server-gate front`: the CGI program nginx runs: `503` for a repository not open or a closed server, a ref list held until the disk is synced, the rest handed to `git http-backend` |
| `server_gate/check.rs` | `server-gate open-all` and `check`: whether a repository is whole: its refs and loose objects read, its new packs verified, everything its refs reach looked up |
| `hold.rs` | `mount --on-stale-mount hold`: a restarted sidecar waiting out a stale mount (`recover`, which stacks over it, is the view host's) |
| `control.rs` | The control socket of a running daemon (`run`, `serve-history`), through which `push`, `checkpoint` and `fork finish` act |
| `push_now.rs` | `agentfs push` through a running daemon: the daemon's handler and the client |
| `evict_cmd.rs` | `agentfs evict`: a settled cache of a remote-backed volume removed from this node under its lock, its phase record last (`agentfs_service::evict`); the node plugin runs it once the volume's PersistentVolume is gone |
| `recovery.rs` | `agentfs restore` and `agentfs revert` on a stopped tree volume: the composition root that mints the `cli` launcher and the integrator's capability, opens the volume (`Domains::open`), makes one service call and reports |
| `patch_cmd.rs` | `agentfs patch` on a tree volume: `submit` (one commit in the volume's layout pushed to the next inbox number, leased, through the producer's `git`), `apply` (the queue run on a stopped volume), `status` (the row and counts with no lock), and the queue's run at a `mount`'s or `host`'s boot, which never fails it |
| `patch_dir.rs` | `patch submit --dir`: the directory walked once by the volume's rules (`agentfs-rules`), each file it records written into the producer's repository through `git hash-object --stdin-paths`, each file of the base it lacks removed, each path left out named |
| `recording_patches.rs` | The recording engine's patch queue as `serve-history` still runs it at its start |
| `checkpoint_cmd.rs` | `agentfs checkpoint`: through a running daemon's control socket (its commit loop cuts it), else under the state-area lock |
| `fork_cmd.rs` | `agentfs fork create`, `finish` (`--retry`), `status`, `abandon`, `list` and `deliver` (`fork end` is the launcher's) |
| `start_cmd.rs` | `agentfs start accept --tip`: a started volume's answer to the start-branch alarm |
| `lfs_cmd.rs` | `agentfs lfs`: fetching objects into the local LFS cache, and pruning it |
| `otel.rs` | Telemetry export: the OpenTelemetry SDK, exporters (http/protobuf, http/json, gRPC on its own runtime) and the environment it reads; the resource's identity (`Identity`), the instrumentation scope and the export-failure counter |
| `otel/tls.rs` | The `otlp-tls` feature: TLS to the collector (CA bundle or system store, client certificate) for the HTTP and gRPC exporters |
| `reference_tests.rs` | Test only: checks docs/configuration.md against the CLI's flags and variables |

### `agentfs-model`

| Module | Role |
|---|---|
| `lib.rs` | Crate root: the executable model of the owner's landing rules, in plain words in its `MODEL.md` |
| `world.rs` | The model: the root and each fork as a git branch, each save a commit naming one writer, and the rules on top |
| `service.rs` | The model's history service, its composition root: the trees and one mirror, with the step list over both |
| `recording.rs` | Recording: the opens and their byte calls, the object each open holds, the orphans, and each close's save with its line identities |
| `queue.rs` | Each tree's landing queue, the locks a take holds and the opens it waits for, the prefix a sync may deliver, the calls deferred behind a transaction |
| `referee/mod.rs` | The referee: every line and name rule of one fork and its upstream, a plan to land or to sync, read from git through its port |
| `referee/ancestry.rs` | The referee's ancestry: what git answers about versions and commits, and whether a writer saw a version |
| `referee/names.rs` | The referee's names: two files claiming one path at a landing, the fork's names shown back at a sync |
| `referee/placing.rs` | The referee's placing: where applied and kept versions go, and the joins no tree may show |
| `referee/undecided.rs` | The referee's undecided versions, at a landing and at a sync |
| `referee/verdicts.rs` | The referee's verdicts: each line identity's, then a file's existence coupled with its content |
| `referee/whole.rs` | The referee's whole: a change lands whole or loses whole |
| `entries.rs` | Directories, metadata and links: what a tree holds beside its files' lines, how a landing judges it, what a sync keeps |
| `groups.rs` | Database groups (rule 16): members and their forms, the records a point writes, a group's one version at a landing and a sync, its lock key, and each tree's members and opens |
| `home.rs` | The home protocol of remote-backed volumes on the real `git`: nodes with caches and phase records, mirrors, a producer, each push split into Send and Apply (`HomeWorld`, `Action`), the invariants checked after every step (`check`), Kubernetes' attachments (`kube`) |
| `home/check.rs` | The home protocol's invariants I1 to I6 and liveness, read from the home's refs and the records after every step |
| `home/kube.rs` | Kubernetes' attach-detach as the home protocol sees it: one attachment per handle, a detach after an OK unpublish or a forced one of an unhealthy node |
| `world/points.rs` | Database groups' calls on a tree (rule 16): each member call, the point it makes and at which moment, and a take's write of a group into a tree |
| `patches.rs` | Producer patches (rules 18 and 19): the refs a patch's states live in (its inbox ref, its keyed fork, its verdict), the verdicts and the live trailer, read from git |
| `nested.rs` | Nested repositories (rule 17): which files are kept whole, which git directory a path is in (a `.git` or a bare repository), and how its files cross between a fork and its upstream |
| `content.rs` | File content as a sequence of lines, each a version of a line identity |
| `program.rs` | A program's line edits as the byte calls a program makes |
| `mirror.rs` | A mirror: a remote copy of the root's history, pushed in its own step |
| `git.rs` | The one adapter: the `git` program with a fixed identity and pinned dates |
| `check.rs` | The invariants, read back from the repository and the trees after every step |
| `check/lineage.rs` | What each version was written over, read from the version records in git, the checks' oracle |
| `check/points.rs` | Rule 16's invariants (G1 to G4, the group's lock), judged by the checks' own member oracle fed by the group calls as made |
| `check/held.rs` | Rule 19's invariants (`expect_held`): every patch in its inbox, in flight or judged, the verdicts in number order and unchanged, and across each step a verdict recorded only in the step that took its entry, a live patch landed only as a fast-forward from its parent or held `moved` on an unchanged root |
| `digest.rs` | A run's outcome as one digest, read only from git |
| `calls.rs` | The calls a test makes of a tree system, shared by the model and the real system, recorded with what each tree showed |
| `bin/phase1-oracle.rs` | Fixed phase 1 mounted conformance cases driven by the model, written as JSON |

### `agentfs-conformance`

| Module | Role |
|---|---|
| `lib.rs` | Crate root, one call per kind of replay, each recording what the system did into a sink; which traces fit a real mount |
| `compact_turns.rs` | Compaction under a replay: the volume compacts at every built event, and its compactor is parked at each gap of a compaction in turn while one whole replayed call runs. The library replay's compaction gate, and the thread that answers a mount's FIFO gate |
| `engine_names.rs` | `EngineNames`: the engine's `TreeId` of each tree of a trace, the root as `root`, fork n as the n-th fork made |
| `git_history.rs` | Its own reader of the engine's commits (`git cat-file`, `git hash-object` for the hashed folders, `lines/` and `names/`, the keyed entries of a nested repository's files and their whole leaves), and `EngineHistory`: the collisions and heads a replay compares, read from git |
| `home.rs` | `HomeReplay`: the model's home traces (`agentfs_model::home`) replayed on real hosts of a cache against a `TestHome`, compared after each step: the home's refs, the line's kind and hold, each node's phase; out-of-scope actions end a trace's replay, counted (`scope`, `replay_seed`) |
| `library.rs` | `Library`: the shared calls on `Volume`, seeded as the model's first commit |
| `mounted.rs` | `Mounted`: the shared calls as real system calls on a mount of a failpoints build, each take through the take gate |
| `invariants.rs` | What must hold in the real system, read from `git`, its own reader of line maps and name histories and its own byte oracle, never `tree_actor` |
| `bin/phase1-replay.rs` | `phase1-replay model\|library\|mount DIR [--record OUT]`: replays the traces, with floors, against `open-findings.txt`; `--record` writes what the system did with each |

### `agentfs-test-home`

| Module | Role |
|---|---|
| `lib.rs` | Crate root: `TestHome`, `Pause` and `HttpHome`, a home on real git the lease's tests drive, and `HeldFront`, an HTTP front that holds each receive-pack request unsent until `HeldPush::apply`, its answer until `deliver`, and closes the client's connection at `lose` (the home replay's network) |
| `ssh.rs` | `SshHome`: an in-process SSH server over a `TestHome` that runs the real git and logs each key offered, a stalling server, and `SshClient`, a key made with `ssh-keygen`, with or without a passphrase |
| `tls.rs` | `HttpsHome`: the HTTP front behind TLS, its certificate from a fresh private CA whose file a test hands to `agentfsCAInfo` |

### `agentfs-test-metrics`

| Module | Role |
|---|---|
| `lib.rs` | Crate root: the in-memory metric reader the engines' tests share |

### `agentfs-repo`

| Module | Role |
|---|---|
| `lib.rs` | Crate root: the repository checks' overview |
| `doc_tables.rs` | A small markdown reader (headings, tables, code spans) for the documentation tests of this crate, `agentfs-core`, `agentfs-cli` and `agentfs-csi` |
| `workspace.rs` | The workspace as `cargo metadata` describes it: members, their dependencies, features and targets, and the ranks |

### `agentfs-csi`

| Module | Role |
|---|---|
| `lib.rs` | Crate root, the driver name and overview |
| `main.rs` | The `agentfs-csi` command (`Cli`): one node plugin serving every service, after it takes the node lock, connects to the host keeper and reconnects to its hosts; it exits when the keeper is gone, and carries out the node's switch; refuses a base path on a network filesystem. With `--controller-only`, the controller Deployment's Identity and attach step; `hosts`, the host keeper; the subcommands `server-setup` and `server-admin` of the chart's git server |
| `csi.rs` | The CSI v1 protocol, generated at build time |
| `server.rs` | Serving the CSI services on a Unix socket |
| `identity.rs` | The CSI Identity service and the topology key |
| `controller.rs` | The Controller service on each node: CreateVolume reads its claim once (`ClaimReader`), freezes the claim's settings and the class's remotes into the volume context and runs `agentfs init` on this node (topology); DeleteVolume refuses a volume in use, drains it through its host and keeps it; a recording-format volume is refused; on the chart's git server, the repository ensured and the volume's login written to its Secret before the init |
| `attach.rs` | The attach step: ControllerPublish's verdict (a remote-backed volume on any node, a node-homed one on its own), ControllerUnpublish, and the controller Deployment's Controller service |
| `node.rs` | The Node service: validates calls, resolves the claim (a static PV adopted over a kept volume), hands publishes to the supervisor; this node's topology |
| `supervisor.rs` | One `agentfs host` per volume in use, reached through the `Hosts` port: the running hosts reconnected to at start (the recorded views a host does not serve opened, the served views no record names closed), hosts stopped by `stop` and none at shutdown, every start admitted by the node's switch; views opened at the kubelet's targets, one pod per claim, the host restarted with its views replayed when it crashes, stopped after its last view; release by the host's drain. A remote-backed volume's host is sent the pod's `Publish` (`UNAVAILABLE` while it lays out) and `Unpublish` (`ABORTED` until its cache settles); with no host the cache's phase record answers, a host that exits unsettled is restarted, and at the plugin's start every unsettled cache gets a host that is never sent `Publish` |
| `launcher.rs` | Starting the `agentfs` children from one long-lived thread, each with a parent-death signal: `init`, and `host` with its control socket, a listener bound here, as its standard input |
| `host_client.rs` | The plugin's end of one connection to a host's control socket: one task owns the stream, calls answered by id, cancel-safe; `stop`, and `close`, which ends the connection and leaves the host serving |
| `hosts.rs` | The supervisor's port to the node's hosts (`Hosts`: start one, or find it running; connect to its control socket) and its implementation over the launcher, each host a child whose control socket is a listener handed to it as its standard input. ([csi](csi.md#2-architecture)) |
| `keeper.rs` | The host keeper, `agentfs-csi hosts`, the hosts pod's one process: it starts and parents every host of its node and reports their exits, one supervisor connection at a time. ([csi](csi.md#2-architecture)) |
| `keeper_protocol.rs` | The host keeper's wire: its hello (its release and running hosts), the start request and its replies, the hosts' exit events. |
| `keeper_client.rs` | The plugin's end of the host keeper's socket, the plugin's `Hosts`: waits for the socket by an inotify event, refuses a keeper of another release, sends each host's exit on its watch. |
| `node_switch.rs` | The node's switch to a new release, a pure judge: both agentfs pods deleted once nothing holds the node, a plugin pod outdated alone deleted at once, no start admitted while switching. ([csi](csi.md#9-operations)) |
| `rollout.rs` | The node's two agentfs pods as the API shows them: a watch of their pods, DaemonSets and revisions, and each pod's delete with a uid precondition. |
| `mounter.rs` | The node plugin's mount operations: what is mounted at a target, lazy detaches |
| `params.rs` | StorageClass and PersistentVolume parameters, with the refusals of what is not built; a view's pod context |
| `volume.rs` | The supported access modes |
| `disk.rs` | Which node may hold a volume's base disk, pure: from the helpers and nodes the cluster shows, the attach or detach step's next move |
| `disk_objects.rs` | The objects volumes' own disks are made of: the disk's claim, the helper's StatefulSet and its finalizer, the events; and what is read back from them |
| `disk_api.rs` | What both sides of a volume's own disk do through the cluster's API: take a hold off, say something on a claim |
| `volume_locks.rs` | One lock per volume of the node, for whoever changes what a host of it would start on |
| `disk_holding.rs` | The controller's side of a volume's own disk: makes and ends helpers until one node has the disk, or none, and says on the claim what it waits for ([csi](csi.md#16-volumes-on-a-disk-of-their-own)) |
| `node_disk.rs` | The node plugin's side (`NodeDisks`): claims the disk, finds its mount and the device behind it, asks for a fresh mount, and takes a helper's finalizer off once this node's kernel no longer uses the device |
| `fake_cluster.rs` | Tests only: an in-memory Kubernetes API with the kubelet's and the StatefulSet controller's part |
| `helper.rs` | The helper pod's process, `agentfs-csi helper`: keeps a base disk open for its volume's hosts and ends once the last let go |
| `claim.rs` | A claim's settings: its three annotations checked (the Rules domain's checks, the SQLite switch, unknown keys, a fork claim's), the rule files they make, the context's 4096-byte limit ([csi](csi.md#4-install)) |
| `remotes.rs` | The remote objects: each remote's Secret `agentfs-remote-<remote>` read by name through its grant (`LiveRemotes`) where a class names it, parsed and checked (the refusals, `claimNamespaces`), and laid out as the node's copy of it ([csi](csi.md#4-install)) |
| `bound_claim.rs` | Which claim a volume serves, by its Bound PersistentVolume (`BoundClaims`): asked at a host's start when a remote's object gives a claim a files branch ([csi](csi.md#4-install)) |
| `records.rs` | The driver's persisted records: the claim record (`csi.json`) and the published records |
| `evict.rs` | The node plugin's eviction watch: this driver's PersistentVolumes listed, then watched, and `agentfs evict` run for each settled cache whose volume none names (`gone`, the pure decision) |
| `layout.rs` | Where the driver keeps things |
| `error.rs` | Errors mapped onto gRPC status codes |
| `server_home.rs` | The chart's git server as a remote, on the driver's side: every name on the server (install, repository, Secret, ConfigMap), the volumes' random logins and their hashes, the admin's `ensure` and `revoke` requests and their answers, the HTTPS admin client, and the per-volume settings a host includes ([csi](csi.md#15-remote-backed-volumes)) |
| `server_admin.rs` | `agentfs-csi server-admin`: the server's repositories, each with its role (and whether its producers may push live patches), and its logins' hashes on its claim; a login's rotation by generation; a save's resolve; and the admin requests served on a Unix socket |
| `server_watch.rs` | The git server's ref watch, served by the admin service behind nginx: a repository's ref list with its SHA-256 tag, a request with that tag held until the `post-receive` hook's notice or its wait's end (240 s at most), then `304` |
| `server_setup.rs` | `agentfs-csi server-setup`: the server pod's init step: the install's random login, the default certificate, and the CA ConfigMap and install Secret it publishes |
| `kube.rs` | A minimal in-cluster Kubernetes client over the pod's token: create, get and replace of Secrets and ConfigMaps, list and watch, and a delete with a uid precondition |

## Data flow

### The synchronous step

What happens before a change boundary's call (`close` after a write,
`unlink`, `rename`, `fsync` in the fsync class, ...) returns to the
workload. Its cost is measured in
[performance.md](performance.md).

```text
workload ── close(2) ──▶ kernel FUSE ──▶ fuse.rs ──▶ ops.rs
                                                     │ dirty.rs: changed since last record?
                                                     ▼
                                               boundary.rs
                                                     │
                       ┌─────────── single process ──┴── front ──────────────┐
                       ▼                                                           ▼
          volume.rs Recorder::record                                 volume.rs Recorder (front)
            claims.rs   claim the paths                                rules.rs, checks.rs
            rules.rs    recorded or skipped?                           pending.rs freeze into its slot
            tracked.rs  (ignore rules: untracked only)                 history_service/client.rs ── Record ──▶
            checks.rs   fsck rules, remote limits                      server.rs: claims, rules again,
            pending.rs  freeze: reflink, else copy+fsync               journal.rs append + group fsync
            journal.rs  append + group-commit fsync                    ◀── durable reply ──
            tracked.rs  update; release the claims
                       │                                                           │
                       └──────────────────────────────┬────────────────────────────┘
                                                      ▼
                                        the call returns to the workload
```

A record that cannot be made durable fails the call with `EIO`; a
path the rules skip returns at once with nothing frozen.

### After the call returns

```text
journal.rs + pending/ ──▶ service.rs commit loop (every commitWindow)
                              volume.rs Committer ─▶ history.rs: blobs (lfs/ for large files),
                                                    trees, commit with Agentfs-Seq ─▶ branch
                          service.rs push loop per remote (every pushInterval)
                              push.rs (+ lfs/upload.rs, agentfs-transport) ─▶ remote
                          repack.rs (every repackInterval)
```

### Mount start

`agentfs mount` takes the state-area lock (`lock.rs`), opens the volume
(`volume.rs`: journal replay, dropping committed records, removing orphan
frozen copies), runs the patch phase (`recording_patches.rs`, `patch/fetch.rs`,
`patch/queue.rs`) before anything can see the tree, then mounts
(`mount.rs`) and starts the background loops (`service.rs`). A front
(`front.rs`) instead leases a pending slot and connects to
`serve-history`, which holds the lock and runs the loops.

### Restores and reverts

`agentfs restore` and `revert` (`recovery.rs`) run on a stopped tree
volume: they open it with nothing serving it (`Domains::open`) and make one
call of the service (`recover.rs`, `integrate.rs`), written by a client of
the launcher `integrator`. A restore is one Apply step at the root's head; a
revert is a keyed fork made at its commit holding one Apply step, landed by
the take rules. `mount` and `host` finish what a kill left of either at boot,
before binding any view (`launcher/serving.rs`,
`Domains::finish_integrations`). The recording engine's `restore.rs` has no
command.

### The push loop

One loop per remote (`service.rs`), every `pushInterval`, with backoff
after failures. Each attempt (`push.rs`, `push_once`), in this
order:

1. takes the remote's push lock (a repack waits a second and tries again
   while any push holds one, so a push never reads a pack being deleted) and reloads the
   remote's push state, since another process may have pushed;
   with `agentfsMaxPushSize` set, measures the pack the remote lacks
   (`push_size.rs`) before connecting: over the limit, only the longest
   first-parent step that fits is pushed below (branch only, its LFS
   objects, applied refs held), and a single commit over it fails as
   `too_large`;
2. **LFS objects first** (`lfs/upload.rs`, `lfs/client.rs`): every
   object referenced at a managed path by a commit the remote lacks is
   uploaded through the batch API before any ref, so a ref never reaches
   the remote ahead of its objects, up to `lfs.concurrenttransfers`
   at once (`lfs/pool.rs`), with objects over the remote's
   `agentfsMaxLfsObjectSize` refused first. A failure ends the attempt at
   stage `lfs` with no ref pushed. The remote's proxy (agentfs-transport's `proxy.rs`), if
   set, carries these requests and libgit2's `http(s)` connections below;
3. **refs**: the branch and the volume's `diverged/*` and `accepted/*`
   refs, never forced. In libgit2's push negotiation, from the branch's
   old value in that connection, `agentfs_core::remote::claim` decides: the branch is
   created or fast-forwarded only; one another worktree wrote stops the
   push before anything is sent, and is a divergence.
   The push state records the last pushed commit. For a started volume
   pushing to its start remote, the start branch is listed first and
   `start_branch_moved` raises the start-branch alarm;
4. **the queue**, for the patch remote only and after every branch
   attempt, failed or not: the status ref (forced, a snapshot) and,
   only when the branch push worked, the `applied/<n>` refs; then, once
   those are on the remote, the deletion of each applied `inbox/<n>`,
   leased on the oid listed. Its failures never count against the branch.

### A tree volume's mirrors

The tree engine's push path ([remotes](remotes.md#tree-volumes)). At
`stage`, the service (`agentfs-service`'s `mirrors.rs`) starts one thread per
remote the operator settings mirror (`operator_settings.rs`, `remotes()`,
each remote checked by agentfs-transport's `program::check`):

```text
tree actor's builder ── built event ──▶ built_refs.rs BuiltRefs (root, collision refs, rows: History's
                                         built pointers; notes tips from the store)
                                              │ next(after) / carried()
                                              ▼
 mirrors.rs Driver (tree-mirror-<remote>) ── offer ──▶ agentfs-replication mirror.rs Mirror: due? which refs,
                                                       which rule; a stopped ref's owner; a save's name
                                                              │ Remote::list / push, LineObjects::owner
                                                              ▼
                                               agentfs-transport program.rs GitProgram: the git program,
                                               "<commit>:<ref>" refspecs leased at the listed values,
                                               relisted after; stop.rs runs each child ─▶ remote
```

The driver only waits as the mirror asks (a built point past the last, or
the retry schedule's end) and offers what is built; it prints a `tree
Push...` line when an attempt's result changes. At the stop
(`Domains::stop_mirrors`, which `agentfs mount` and `host` call with
`--push-grace` after the drain), every record appended is built, each
mirror not settled gets `Mirror::finish`, and the grace's end cancels every
attempt through its `PushStop`, as the recording engine's shutdown does
below.

### Shutdown

SIGINT, SIGTERM or an external unmount start it (`daemon.rs`); a second
signal exits at once with status 130, which the journal makes safe. For
a recording mount (`front.rs`, `mount.rs` `Mounted::shutdown`, and the
history service's `service.rs`):

1. a request in progress through the control socket gets up to the
   control socket's grace to finish (`control.rs`);
2. the mount is unmounted (lazily if busy) and the FUSE session gets up
   to `--unmount-grace` to end; files still open after that are
   abandoned, and their later changes are not recorded;
3. the sweep and the fsync-class timer stop; a final sweep records every
   armed inode with a handle still open and retries the repair queue,
   and every changed fsync-class group is captured;
4. paths still unrepaired are saved in `meta/repairs` and listed on exit;
5. the commit loop stops after a final commit of everything journaled
   (exit status 1 if it fails: the records stay journaled for the next
   open);
6. each remote that lacks commits gets one more push of the final
   commit, all within `--push-grace` from the stop (pushes in progress
   included); at the deadline every push is cancelled (agentfs-transport's `stop.rs`),
   one still running is abandoned on its thread, unless it is updating a
   local remote's pack and refs, which is waited for up to
   `LOCAL_UPDATE_CAP`, and `--push-grace 0s` skips the final push. `run` and
   `serve-history` stop the same way (`Service::shutdown`), so the
   last commit before a stop reaches the remotes when they answer in
   time, and otherwise goes out on the next start.

## Technology choices

Each choice is the right technology for its job. agentfs uses libgit2
through `git2` and its own LFS, HTTP and SSH clients, and runs the `git`
program where git does the job better.

| Need | Choice | Why |
|---|---|---|
| FUSE | `fuser` 0.18, vendored with the upstream `FUSE_TMPFILE` dispatch backport | Multi-threaded dispatch with cloned fds and passthrough (`BackingId`). Its default features are pure Rust: `mount(2)` as root, `fusermount3` otherwise, no libfuse. The backport exposes anonymous file creation; provenance is in `vendor/fuser/AGENTFS-PATCH.md`. It sends the attribute inode number as the node id, so `st_ino` is the node id |
| Git objects, commits, push, credentials | `git2` (libgit2), set up once per process by `agentfs_git::init` | It has no filter or merge-driver registration, and its fsync option is only reachable through `libgit2-sys`. libgit2's options are process-wide, so one function sets them all (fsync, no config outside the repository, no home directory, the remote timeouts) and `clippy.toml` disallows every setter elsewhere; `agentfs_core::remote::init` then registers the SSH transport, inside a `Once` every path that opens a remote passes first (`history::init_git` calls it). `clippy.toml` also disallows every git2 call that creates a transport (a remote, a clone, a submodule's clone or update), so each site that opens one is marked: the recording engine's; the tree engine and agentfs-transport, which links no libgit2, open none |
| TLS and SSH transports (recording engine) | `git2`'s `https` feature (OpenSSL) behind agentfs's `https` cargo feature. For SSH, agentfs's own libgit2 subtransport over `russh` (ring and the pure-Rust `rsa` crate), with libgit2 built without libssh2 | `https` is a C library, so it is feature-gated and default builds stay free of OpenSSL. `ssh` needs no OpenSSL or libssh2 (`ci/check-deps.sh` checks), and russh gives the transport the host key before authentication, a host key algorithm preference and host certificates, which libssh2 cannot negotiate. The `rsa` crate has a timing side-channel advisory on private-key operations: Ed25519 keys are recommended |
| Remotes for tree volumes | the `git` program, one transport for a home, every mirror and the patch fetch (`GitProgram`): explicit `<commit>:<ref>` refspecs, each a fast-forward or a create expected absent, and the remote relisted after a push to judge what landed; SSH by OpenSSH through `GIT_SSH_COMMAND` (`-F /dev/null`, the remote's `agentfsKnownHosts` with strict checking, its one key or agent, no prompts); login through a credential helper scoped to the URL, the CA file and proxy per URL, all through `GIT_CONFIG_*`, never the global config | One client for every tree remote: git's own transports carry smart HTTP(S), SSH and paths, its lease compares and swaps on every transport (libgit2's local transport updates without comparing), and OpenSSH checks the host key before any key is offered. Whether a push landed is read by listing the remote, never from git's text, so a lost reply or a killed child is judged the same way. The recording engine keeps its libgit2 transports until M9 deletes it |
| A remote-backed volume's pushes to its home | the `git` program: `git push --atomic --porcelain --no-verify` with explicit refspecs, `line` leased (`--force-with-lease=<ref>:<value>`) at the value its writer last landed and each tip a plain fast-forward; `git fetch` of `line` by name, its full history (the owner, 2026-12-08: "Q2. Full history"); credentials, CA file and proxy as for every tree remote | Each write to a home lands whole or not at all (the owner, 2026-12-07: "1. A"), so the home's push is atomic. libgit2 never asks for the `atomic` capability (1.9.7, the pinned version, requests only `report-status`, `push-options` and `side-band-64k`), and git's lease is the per-ref expected value the rule needs. |
| SSH host keys (recording engine) | agentfs's own known_hosts parser over `base64` and `sha1_smol` | Pure Rust. The transport checks host keys with it before any authentication and never reads `~/.ssh` |
| Ignore and attribute rules | `gix-ignore`, `gix-attributes` | Pure Rust, fed only buffers agentfs reads itself, so nothing global can leak in. libgit2's rules cannot do this: it always loads every working-tree `.gitignore` on the path, merges every source by git's precedence without saying which file an attribute came from, takes `core.excludesFile` from the merged system and global config, and `git2::Repository` is not `Sync`. gitoxide has no push, so it does not replace `git2` |
| LFS | agentfs's own client over `ureq` 3 and `sha2` | No LFS client library exists. `ureq` is pure Rust with no TLS by default and proxies through its built-in `CONNECT` support. The `https` feature adds its `native-tls` (OpenSSL). agentfs builds `ureq`'s connector chain itself, through `ureq`'s `unversioned::transport` API, which is outside its semver promise: a `ureq` upgrade must check the chain against `ureq`'s `DefaultConnector`. The reason is that `ureq`'s TCP transport fails a read that returns `EINTR`, and Linux never restarts such a read after a signal |
| Telemetry | `opentelemetry` (API) in the core; `opentelemetry_sdk` and `opentelemetry-otlp` in the binary, with `tokio` (one worker, started only for gRPC). The `otlp-tls` feature adds rustls (ring) | OTLP http/protobuf, http/json and gRPC. The default build is pure Rust with no OpenSSL, ring, aws-lc, cmake or protoc. `otlp-tls` adds ring only. `ci/check-deps.sh` checks both |
| Patch pushes to agentfs | `agentfs serve-git`: git's own `git http-backend` behind `tiny_http` | git's server is the prior art for serving git: receive-pack's quarantine and `pre-receive` give "admit before keeping". A fetch is served from a scratch repository holding only the refs a plain remote shows a producer, its objects `history.git`'s and `inbox.git`'s through alternates: git cannot rename refs or list two repositories' refs in one advertisement, and a scratch made per request caches nothing. The list names refs and does not limit objects. A push goes into `inbox.git`, so it never writes the engine's store. The hook reads the quarantined objects through a scratch inbox whose alternates name them, since libgit2 opened on a path ignores git's quarantine variables. `tiny_http` over `hyper`: the binary has no async runtime outside OTLP gRPC, and a request is a CGI run. Plain HTTP, with TLS left to a fronting proxy. Only the smart endpoints are routed, since dumb HTTP would hand out every object |
| A remote's ref watch | `ureq` 3; HTTPS only under the `https` feature, through native-tls, with roots from `agentfsCAInfo` or the platform's verifier; served by the admin service on `hyper` | Git's smart HTTP cannot wait for a ref change, so the watch is two HTTP standards, `If-None-Match` (RFC 9110) and `Prefer: wait` (RFC 7240), on a URL of its own. One blocking request at a time needs no async runtime. The `https` feature already carries the HTTPS clients on OpenSSL, so the default build links no TLS (`ci/check-deps.sh`); without it a watch over HTTPS is off and live patches land at the next start. The server holds the request in the admin service, never in fcgiwrap, so a held watch takes no git worker |
| A merged change's status on GitHub | GitHub's Deployments API over `ureq` 3 and `serde_json`, the client and login of the remote itself | A Deployment is GitHub's own record of what is live where, shown on the pull request with no file in the repository. Four calls need no GitHub client library |
| Patch submission | the producer's `git` CLI (`ls-remote`, `fetch`, `commit-tree`, `push --force-with-lease`) | It runs with the producer's own credentials and config, and the lease makes a number create-only |
| Tree actor | Its call path runs no git: a step's journal record is the change itself. A builder thread makes the commits behind it: `git fast-import` packs each batch, `git2` (libgit2) reads history and writes the copy of the refs and the private checkouts; the `git` program for history walks; serde and CRC32 for the journal and the built log; histogram alignment and a pure line and name referee (`agentfs-referee`) | The call path's cost then grows with the change, not the tree, and a save is power-cut safe once an fsync, an FSYNCDIR, an `O_SYNC` write or the builder made its records durable (a close does not wait for the disk). `git fast-import` over libgit2 for the builder: it builds each commit's trees from path edits of its parent's, deltifies a listing rewritten per commit, streams a large blob in bounded memory, and writes one pack per batch, where libgit2 would write each object loose or hold a batch in memory. Its durability is agentfs's: fast-import installs the pack before its index, the builder fsyncs every new pack file and `objects/pack`, then fsyncs the batch's built-log entry, and only then copies refs, so nothing names an object that might be lost. Its commits are the bytes `git commit-tree` writes for the record's date in `+0000`. Pointer refs are a copy in git's files format, written in one locked libgit2 transaction that checks every old value; `refs/notes/` is not a copy, and the rebuild leaves it alone; fast-import's own refs (`refs/build/*`) are scratch: fast-import writes them before the batch's built-log entry, so they may name commits not yet built; nothing reads them, and they are deleted after each install and at recovery. At recovery each tip's folders are read and its files looked up, eight at a time. The `git` program stays where it does the job: `log` rebuilds each save's commit at open. agentfs writes `config` and `HEAD` itself, because git's `config` rename has no fsync. Every git child on the actor's path starts at one counted site (`agentfs_git::git_cli::counted`): the builder's alignment `git diff` and its `git fast-import` |
| Memory allocator | glibc's malloc, capped at two arenas (`allocator::limit_arenas`, `M_ARENA_MAX`), set first in each binary's `main` before any thread starts; the library never sets it | glibc keeps up to eight arenas per CPU, and memory one thread frees stays resident in its own arena. Capped, a tree view's `memory_create` figure (anonymous memory per file, release build, local ext4, 50,000 files) went from 2.67 to 1.64 KiB a file, with the many-file `create` unchanged. jemalloc (`tikv-jemallocator` as the global allocator, measured on the same build) gave 2.02 KiB a file, a restart peak of 100,000 files within a few MiB of capped glibc's (322 MiB against 328 to 333) and a slower start (48 s against 38 to 39), so it would add a C library built from source for no gain. `malloc_trim` after the fact is not used: it returns memory already wasted instead of not wasting it |
| Persistent maps | `imbl` 7 (`OrdMap`, `OrdSet`, `Vector`) | A tree view's state crosses from the builder to History and the actor as a snapshot: a clone is O(1) and shares every node a batch did not change, so a batch allocates in proportion to its own changes, never the tree's (Okasaki's persistent trees, as Clojure's maps). A large file map's pieces use the same map. A point lookup costs about 1.5 to 2 times a `BTreeMap`'s; the many-file `create` figure measures it |
| A database member in history | fixed 4 KiB pieces, each a git blob at a fixed name (`pieces/<aa>/<bb>/<path>/<i>`), only the pieces a point changed written again; the size is not a setting ([trees](trees.md#what-a-commit-holds)) | A SQLite page is 4 KiB by default, so a changed page is one piece, and a fixed name keeps an unchanged piece's id as the file grows. Measured on synthetic 60 to 85 MiB databases before it was built: a whole copy a point added 35 to 41 MiB of history (with git's deltas on, a full repack took 3.9 to 9.8 GiB of memory); pieces added 17 to 43 KiB a point and repacked in 7 to 17 s within 196 to 423 MiB, and 64 KiB pieces cost 2 to 11 times more. The same choice as LiteFS's page sets, kept as git objects; [performance](performance.md#database-groups-bars) has the built figures |
| Line identity | `agentfs-align`: git's histogram diff, called one way | The library and the model use the same call, so line identity does not depend on how `git` is called. The release of `git` still decides what a diff answers, so one release is pinned (`ci/git-release`) |
| Repack | the `git` CLI (`git repack --geometric=2`, git 2.32 or later) | libgit2 has no repack or gc. The commit loop runs it with system and global config off. The tree history's repack task runs git's incremental repack instead (`multi-pack-index` and `pack-objects --stdin-packs`, git 2.32 or later), its `expire` deferred to a later built event, because git and libgit2 find a pack before they open it and would miss one deleted in between ([trees](trees.md#history-trails-the-files)) |
| Patch merge | the `git` CLI: `git merge-tree --write-tree --merge-base` (git 2.40 or later), merge drivers from `$GIT_DIR/info/attributes` and `merge.<name>.driver`; mergiraf in the image | libgit2 cannot register merge drivers, so git merges. `rebase` lands as one commit like `merge`, since N commits would need N records and break "held whole" on a crash between them. Before merging, each configured driver's first word must be an executable, else the patch is not judged, because git reads a driver that cannot run as a conflict. mergiraf is a syntax-aware merge driver run as its own program and never linked; the image installs a checksummed static binary, with its licence and source location in `/usr/share/doc/mergiraf` |
| Container image | `debian:trixie-slim` with `fuse3`, `libssl3t64`, `ca-certificates`, `git`, `tini` and `mergiraf`; both build and base images pinned by digest. Ships `agentfs` and `agentfs-csi` | Not distroless: the daemon runs `git repack`, and operators follow the runbooks with `git` through `kubectl exec`. `tini` is a subreaper, since the node plugin shares the host's pid namespace. It runs as root. `linux/amd64` only |
| Front and CSI gRPC | `tonic` and `prost`, on `tokio`. The front's client is `hyper`'s HTTP/2 over the Unix socket | A request `hyper` hands back unsent is known never to have left, which tonic's `channel` would hide. No TLS: the sockets are node-local. `ci/check-deps.sh` checks the default build links no ring or rustls |
| gRPC codegen | `protox` and `tonic-prost-build` in `build.rs` | A pure-Rust protobuf compiler: no `protoc` on build hosts or in the image |
| Signals | `signal-hook`'s `iterator::Signals` on a thread of its own | SIGTERM and SIGINT become messages on a channel the command already waits on (`run`'s wake channel, `mount`'s loop): a signal is an event, never a flag a loop polls, and nothing runs in the handler. The standard crate for safe signal handling in Rust |
| Volume ids | the `uuid` crate (version 4, random; version 5 for a remote-backed CSI volume) | The standard Rust implementation of RFC 9562: parsing and the hyphenated text in `agentfs-contracts`, random generation (its `v4` feature, the OS's random source) only in the state-area adapter that creates a volume. `agentfs-csi` derives a remote-backed volume's id from its handle (`v5`, a namespace of its own) and passes it to `agentfs init --volume-id`, so a create retried on any node makes the same id and adopts only its own prefix |
| The chart's git server's logins and TLS | `getrandom` for the logins (256 random bits each), `sha1` and `sha2` for their hashes in nginx's `{SSHA}` form (the salt drawn from the password, so one password has one hash), `rcgen` on `ring` for the default certificate, `hyper`'s HTTP/1 client over `tokio-rustls` (ring) for the admin and Kubernetes calls, one connection each, `hyper` for the admin service on a Unix socket, two REST calls for Kubernetes | The server holds only hashes, so the Secret is a password's one copy and no login crosses the network after its create; a retried create sends the hash the server holds. No OpenSSL in `agentfs-csi`. A Kubernetes client crate (kube-rs) would bring far more than create, get and replace of two kinds of object. Not `reqwest`: its rustls feature, unified across the workspace, would leave `agentfs-cli`'s telemetry client with rustls and no crypto provider. nginx keeps auth and git's smart HTTP; the admin service is the only new endpoint |
| CSI spec | `csi.proto` v1.13.0, vendored in `crates/agentfs-csi/proto` | Pinned by copy; updating it is a deliberate change |
| CSI sidecars | csi-provisioner (`--node-deployment`, in the node plugin pod), csi-node-driver-registrar and livenessprobe from `registry.k8s.io/sig-storage`; csi-attacher in a controller Deployment of its own, with its own account | Pinned by digest in `deploy/csi/kustomization.yaml` |
| Ordering a remote-backed volume's nodes | Kubernetes' attach step: `attachRequired: true`, external-attacher with leader election, a ControllerPublish that does no work ([library/kubernetes](library/kubernetes.md#the-attach-step)) | The attach-detach controller already attaches a ReadWriteOnce or ReadWriteOncePod volume to one node at a time, and detaches it only after the old node's kubelet has unpublished it, so the new pod waits for the old one's leaving with no agentfs code; the scheduler's ReadWriteOncePod check does not, since it drops a pod whose phase is terminal before its volumes are torn down. Forced detach (the out-of-service taint, or a node not Ready six minutes after the detach was asked for; never a Ready node) is a node's death, or a planned move held until its node turned unready, which the home's fence already covers. The attacher patches PV finalizers of every node, so it runs under its own account rather than the node plugin's, whose admission policy limits it to its own node's PVs and to PVs shaped as remote-backed (a handle `<pv>.home-<remote>` and a `volumeId`), which are cluster-wide ([CSI](csi.md#10-security)) |

## Crash model

What a crash at each point leaves, and what the next open does. "Returned" means the workload's call returned success.

| Crash during | State left | On the next open | Failpoint |
|---|---|---|---|
| The freeze, before the journal append | A frozen copy no record names | Removed as an orphan; the call never returned, so nothing was promised | `pending.after_freeze`, `journal.before_write` |
| The journal append or its `fsync` | A torn final frame | Fails its checksum and is discarded; the call never returned | `journal.before_fsync` |
| After the journal `fsync` (call returned) | A durable record and its frozen copy | Replayed: committed by the next commit loop. Records hold absolute state, so replaying twice gives the same tree | `journal.after_fsync`, `record.after_journal`, `fuse.after_record` |
| A commit, before the branch ref moves | Loose objects only | The records are still uncommitted and are committed again; the objects are reused or left for gc | `lfs.after_cache_insert`, `commit.after_tree`, `commit.sync_objects`, `commit.after_object` |
| A commit, inside the branch ref update (libgit2 writes `<ref>.lock`, then renames it) | Maybe `refs/heads/agentfs/<volume>.lock` | Ref lock files are removed at open, with a warning (see [recording](recording.md)); the records are committed again | none (the power-loss workflow) |
| After the branch ref moves | The commit's `Agentfs-Seq` names its last record | Records up to that sequence are dropped from the journal and their frozen copies removed | `commit.after_ref`, `commit.after_sync`, `journal.truncate.after_tmp`, `journal.truncate.after_rename`, `commit.before_pending_remove`, `pending.remove.between` |
| A push | The remote either has the new ref or not; pushes are never forced | The push loop pushes again at start; a push that already landed changes nothing the second time | `push.after_remote_update`, `state.json.before_rename` |
| A front's process | Its leased slot's frozen copies; maybe a request in flight | The kernel releases the lease. A request that may have been journaled is never resent; the boundary failed with `EIO`. A restarted front passes its old slot to drain it | `front.after_reply` |
| The history service | Fronts' requests fail with `EIO` until it is back | The service reopens the volume as above; fronts reconnect | `service.after_record` |
| A restore or a revert on a tree volume | Maybe a revert's keyed fork, with or without its Apply step, and the integrator's client attached to it or to the root | The rerun finds the fork by its key and writes its Apply at most once; the next `mount` or `host` finishes it before binding any view, so no left client blocks a drain; a database group a restore wrote is laid out from history at the next open | `service.integrate_attached`, `service.integrate_applied`, `tree.apply_before_lay` |
| A tree volume's patch run, after a patch's fork ended and before its verdict's row step | The fork ended, maybe landed; no verdict for it on `refs/agentfs/patches` | The next run judges the ended fork from history before the walk, so a moved ref meets a landed patch, never a second change | `service.patch_integrated` |
| A push, after the LFS upload and before the ref push | Objects on the LFS server that no pushed ref references yet | The next attempt computes the objects again from the commits the remote lacks; the batch API skips those the server already has | `push.after_lfs_upload` |
| A push that found the branch diverged, after naming the ref the local head is saved as | The name in the push state as `pending_ref`; maybe the ref on the remote | The next attempt pushes the same name again (a no-op or a fast-forward), so the head is saved once, never under a second name | `push.diverged.after_pending`, `push.diverged.after_ref` |
| A push, between the branch push and the queue push | The branch on the remote; the queue refs as they were | The queue push follows the next attempt. Inbox refs are deleted only after their applied refs are on the remote, so the highest inbox number there never goes down | none |
| A repack (`repack.rs`; also a stop, which kills it) | git writes new packs before it deletes old ones, so every object is still in some pack or loose; maybe a temporary pack file | Nothing to do: the next round repacks again and ignores the temporary file. A repack never prunes, so nothing the journal or a ref needs is lost | `repack.running` |
| The patch phase at mount, after a patch's tree write and before its record (`patch/queue.rs`) | The backing tree holds the patch's content; history does not; `meta/patch.json` names the patch in flight | The next run's check finds those paths already written and records them as the patch. If the producer replaced or withdrew the patch meanwhile, the paths are put back to the branch head's state first | `patch.after_tree_write` |
| The patch phase, after the record and before its commit | A journaled patch record | Journal replay commits it with its `Agentfs-Inbox` trailer, and the trailer scan finds it applied; it is never applied twice | `patch.after_record` |
| The patch phase, after the commit and before the ref moves | The commit on the branch; `inbox/<n>` still there, no `applied/<n>` | The next run finds the commit by its trailers and finishes the ref moves (`applied/<n>` set, `inbox/<n>` deleted): what is applied is decided by the branch, never by refs | `patch.after_commit`, `queue.after_status` |
| A namespace record that failed (`EIO`), with paths on the repair queue | `meta/repairs`, rewritten whenever the queue changes (`meta/fronts/slot-N.repairs` for a front) | The next mount (or the front reusing the slot) re-derives each path's absolute state from the backing tree and records it before it serves any request; a queue left in the temporary file (a crash before its rename) is loaded too | `repairs.before_rename` |
| The daemon of a mount in a pod | A stale FUSE mount: the workload's calls fail with `ENOTCONN`, never reaching the bare directory beneath | The kubelet restarts the sidecar, which runs `mount --on-stale-mount recover`: it takes the lock, replays the journal and bind-stacks a new mount over the stale one, which propagation carries into the workload containers; at its stop it detaches the stale layers. With `hold` it mounts nothing and the pod is restarted by hand ([runbook](runbooks/crashed-sidecar.md)) | none |
| A CSI volume's `agentfs host` | A stale mount at each of its pods' targets | The supervisor starts the host again with backoff (1 s to 30 s); it opens each recorded view again, stacked over its stale target, rebinding its client, then reconciles | none |
| The CSI node plugin (deleted, upgraded or crashed) | Its hosts see EOF on their standard input and drain; the published records on the hostPath | Reconcile at plugin start: records whose target the kubelet removed are dropped, and one host per volume opens the rest again, stacked over the stale mounts. Containers that mount with `HostToContainer` see the new mount; others after a container restart ([runbook](runbooks/csi-recovery.md)) | none |

The Failpoint column names the failpoints (`agentfs_failpoints`,
test builds only) that stop the process at that point; the crash
harnesses kill or fail at each of them and check
that nothing promised is lost and nothing is committed twice: the recording
engine's matrix in `agentfs-core/tests/crash_points.rs`, the processes in
`agentfs-cli/tests/crash_daemon.rs` (run by `ci/crash-tests.sh`). `none`:
covered by the process-level tests named in [development](development.md) instead.

The daemon never holds the only copy of anything a returned call
promised: content is in `pending/` and the journal, both `fsync`ed, until
it is in a commit.
