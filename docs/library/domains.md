# The library: the shared kernel and the domains

The tree views' records are kept by three domains, each a crate that is pure
over ports: Volume (`agentfs-volume`), Clients (`agentfs-clients`) and
Trees (`agentfs-trees`). They share one kernel, `agentfs-contracts`: the
values, capabilities, each domain's trait, errors and events, and the ports
an adapter implements. None does I/O, and no domain depends on another.
Each domain, the Rules domain (`agentfs-rules`) among them, is `no_std`
outside its tests, so the compiler refuses its code naming the file system,
a process or the network ([ranks](../architecture.md#ranks)). A fourth,
Replication (`agentfs-replication`), keeps no rows: it decides what a
volume's mirror sends to each remote ([Replication](#replication)). A
consumer reaches them as `agentfs::contracts`, `agentfs::volume`,
`agentfs::clients`, `agentfs::trees` and `agentfs::replication` ([the
library](agentfs.md)).

The kernel's values are each named from it alone, never through a crate
that uses them: a tree's identity (`agentfs_contracts::TreeId`, with
`NotATree`), and an entry's metadata as history records it
(`agentfs_contracts::meta`: `Kind`, `Perm` with `NotAPerm`, `Attrs` and
`Meta`), which the tree engine's calls take and the FUSE layer passes on.

The tree engine implements the ports over a served volume: [the domains'
store](engine.md#the-domains-store) says how a row is kept, and the
[architecture](../architecture.md#agentfs-contracts) maps every module. What
the domains do not do yet is on their design pages ([target
architecture](../target-architecture/README.md)).

## Rules

The Rules domain (`agentfs-rules`) places each new name of a tree, from the
operator's `info/exclude` and `info/attributes` alone
([trees](../trees.md#rules-and-the-untracked-area)). `RuleSet::place(path,
kind, facts)` takes the first of these that matches: the name's directory
is untracked; a FIFO or a socket; `-agentfs`; a pattern of `info/exclude`;
a database group's `-shm`. Each answers `Placement::Untracked` with its
reason. Anything else is tracked, with its form: a group's member its
group's; a new file under a `.git` (`agentfs_contracts::paths::within_git_dir`,
a component exactly `.git`) or one `info/attributes` marks `-merge` or
`binary` `Form::WHOLE`; any other `Form::LINES` ([forms](forms.md)). A
nested repository has no rule of its own: its files are placed as any
file's ([nested repositories](../trees.md#nested-repositories)).

`FilePatterns::parse(values)` is apart from those rules: a list of patterns
that names files, and `choose(path)` whether it names one. It decides which
files a [files branch](../branches.md#which-files-it-shows) shows, never what
is recorded.

`SQLITE_GROUP_ATTRIBUTES` is the six `info/attributes` lines that make
SQLite's files database groups (`*.db`, `*.sqlite`, `*.sqlite3` and each
one's `-*` siblings as `agentfs.commit=fsync agentfs.group=sqlite`), one
text for every launcher that turns them on; the CSI driver's `sqlite`
switch puts them before a claim's own attributes ([CSI](../csi.md#4-install)).

The paths a tree holds are the kernel's `agentfs_contracts::paths::TreeName`:
`RepoPath`'s rules with any spelling of `.git` allowed. `stored_at` says
whether history keeps a name's entries under the name or under its key
(`StoredAt::Named`, `StoredAt::Keyed`), and `is_dotgit` is git's own test of
a component it refuses.

## Rows and domain events

Each domain keeps its records as rows through the ports in
`agentfs_contracts::ports`. A port's write is durable before it returns, and
a row comes back as the domain's value with its audit stamps
(`agentfs_contracts::audit::Audited`). How the tree engine keeps that promise
(journal steps, chains, stamping) is on [the domains'
store](engine.md#the-domains-store).

Clients' `ClientStore` (`load`, `attach`, `rebind`, `end`) keeps one row per
tree: its attached clients (`ClientRow`: the id, the
grant and the pod context) and a fork's writer claim, each entry stamped. An
attach's step number is the client's ordinal. One `end` step removes every
ended client with its `AttachmentEnded`, then writes `LastDetached` for each
tree left empty. `release_claim` removes a dropped fork's writer claim with
`ClaimReleased` (nothing to release writes nothing).

`TreesService` (`agentfs-trees`) answers a second keyed `create` with its open
fork and ends forks (`end`, `end_keyed`) through Trees' `ForkStore` (`load`,
`create`, `create_at`, `on_line`, `end`, `drop_fork`). `settle(clients)` is its one judgement from
facts asked now: every open unkeyed fork no client is attached to (asked of
Clients' `attached_any`) ends, and every ended fork the store lets go drops.
It runs at boot after Clients' `reconcile`, at each `LastDetached` and after
each take, so an end a crash or a failed step left undone is judged again.
`ClientsService::on_fork_dropped` releases the claim, and `reconcile` (at
boot and at the drain) also releases the claim of every fork Trees reports
dropped. `detach` is idempotent within a run: rows are removed at an end, so
a client ended in an earlier run answers `UnknownClient`.

`TreesService::create_at(key, base, by, at)` makes a keyed fork of the root
started at `base`, a commit of the root's first-parent line, for the
integrator launcher alone: `by` is an `IntegratorCap`
(`agentfs_contracts::caps`), whose launcher is `integrator`
(`IntegratorCap::LAUNCHER`) and whose scope is `LaunchScope::Integrator`
(C2). An open fork under `key` is returned as it is,
whatever `base`; an ended one is `Ended`. A `base` off the root's line is
`TreeError::NotOnLine(base)`, asked of the store's `on_line` before any step,
so nothing is written and no fork number is taken. Otherwise the store's
`create_at` writes the fork and its row (`ForkCreated`, landing automatic) as
one step, as `create` does ([forks made at a
commit](../trees.md#forks-made-at-a-commit)).

Volume's `VolumeStore` (`load`, `record`) keeps the volume's lifecycle row:
one row step per move, `VolumeStaged`,
`VolumeDraining` (detail `Stop`) or `VolumeReleased` (detail `Keep`). Its
`StateArea` port makes and opens the volume, and `QueueFacts` reports what
the queues hold (`queued`) and which trees' takes are failing (`failing`).
`VolumeService` (`agentfs-volume`) stages the volume (`stage` opens the state
area), unstages it, and on each `rejudge` while it drains records the release
once no client is attached and no queue holds an entry of a tree whose take is
not failing;
`ClientsService::on_volume_draining` and `on_volume_staged` refuse and allow
attaches meanwhile ([trees](../trees.md#volume-lifecycle)). Its
`release_verdict` judges a row or a queue it cannot read as `Staged`: never a
release on facts nobody read.

A store answers a failure as one `StoreError`: `Stopped` (the store stopped,
or the outcome of a step is unknown), `NotDurable` (nothing recorded),
`Damaged` or `Refused` (a step the store refused; [the domains'
store](engine.md#the-domains-store) says which). Each domain's error has one
`From<StoreError>`: `Stopped` for a stopped or damaged store, its own word for
a refusal (`ClientError::UnknownClient`, `TreeError::ForkUnknown`), and
`NotDurable` or `Io` for a write that changed nothing.

A domain publishes its event to its `EventSink` once the store returns. The
service's queue ([`agentfs-service`](service.md#dispatch)) hands each on in
order, after the call that caused it returns, and dispatches the events
between the domains: a `LastDetached`
settles Trees, a `ForkDropped` releases Clients' writer claim,
`VolumeDraining` and `VolumeStaged` refuse and allow attaches, and each end
re-judges the volume's release ([trees](../trees.md#forks-keys-end-and-the-drop)). Each event is on record as
a commit on its chain ([trees](../trees.md#rows-and-event-commits)).

## Replication

`agentfs_replication::Mirror` is one remote's mirror of one volume, pure
over the `Remote` port (`agentfs_contracts::replication`), which
[`agentfs-transport`](transport.md) implements. Its driver, a thread of
the service ([mirrors](service.md#mirrors)), only waits and offers: every
decision is the mirror's. What it does on a remote is in
[remotes](../remotes.md#tree-volumes).

| Call | What it does |
|---|---|
| `Mirror::new(remote, published, volume, pace, retry, port)` | A mirror of the volume (`VolumeIdentity`: its name and UUID) on `remote`, its root also published as `published` (`agentfsRootBranch`), its attempts spaced at `pace` (`Pace`, below), failures retried on `retry` (`RetrySchedule::DEFAULT`: 60 s doubling to 15 min), never sooner than the interval |
| `rest(since)` | How long the driver waits after a built event before it reads what is built and offers it, the last attempt having started `since` ago |
| `wait()` | What the driver waits for next: `Wait::Built { after }`, a built point past the last offered, or `Wait::Retry { at_most }` after a failure |
| `offer(&carried, woke)` | The refs built at one point (`Carried`: the root, collision refs, row tips, notes tips), offered because a built event came or a retry wait ended (`Woke`). One attempt if due, else none; due at the first offer, after a failure only at the wait's end, after a cancel always, else when the root, the collision refs or the volume row changed. Answers `Offered { settled, changed }`: the attempt's `PushSettled`, and whether its outcome differs from the last in what an operator sees |
| `finish(&carried)` | The stop's last attempt, never retried; none when the last attempt carried the same values and either pushed with nothing diverged or refused, or found the prefix held by another volume |
| `settle(&carried)` | A settling stop's attempt: one attempt unless `stop_may_end(carried.at)`. Unlike `finish`, a last `HeldBy` is attempted again, because it does not settle |
| `stop_may_end(through)` | Whether the last attempt carried a built point at or past `through` and its outcome `settles`: pushed, nothing refused, every divergence saved |
| `last()`, `seen()`, `remote()` | The last `PushSettled`, the last built point offered, the remote's name |

`agentfs_replication::Pace` is one remote's pace
([how often a remote is synced](../remotes.md#how-often-a-remote-is-synced)):
`of_mirror(interval)` and `of_home(interval)` hold what an unset
interval means for each, `rest(since, why)` answers how long a sync wanted for
`why` (`Changes`, or a files branch's `Answer`) still waits, and
`again(delay)` a mirror's wait after a failure: the retry schedule's, never
under the interval. A home's calls and a files branch's are retried on the
schedule alone, because a stop, a move or a merge may wait for them.
Whoever syncs keeps the time of its own last start: the crate reads no clock.

`agentfs_replication::branch` decides for a [files branch](../branches.md):
`next(row, place, queued, tip, shown)` answers the one next `Step` from the
branch's record (`agentfs_contracts::branch::BranchRow`), what the branch
holds (`Tip`) and whether it shows the live files; `settled_without_change`
settles a commit that leaves nothing to queue, and `message` writes a
publish's message from the record, which `verdicts` reads back. It asks no
port: its driver, the service's, reads the facts and carries the step out.

`agentfs_replication::status::changes(publishes, waiting)` reads what the
branch says became of each of its newest 100 changes (`Change`: a commit, and
`Waiting`, `Live` or `Refused`) from the volume's own publishes there
(`branch::publishes` knows them by the branch and folder their message names)
and the commits no publish is made on yet. A host is told that and nothing
else, through the port `HostStatus` (`agentfs_contracts::branch`).

A remote-backed volume's home ([remotes](../remotes.md#homes)) is never a
mirror. Every write to it moves the volume's `line`, leased: the home's
compare-and-swap is the lock. `agentfs_replication::HomeLease` is that rule
over Replication's `Remote` and `LineObjects` ports (the transport's `GitProgram` implements both), as one hold (a pod uid):

| Call | What it does |
|---|---|
| `create(&tips)` | Makes the volume there: its tips and a released `line` naming them, every ref expected absent, in one atomic push. A prefix that holds only a large push's steps is free. A prefix whose line names this volume's id is adopted (`CreateRefused` otherwise) |
| `read()` | The `line` as the home holds it (`LineSeen`), or none |
| `prepare_take`, `prepare_stage`, `prepare_release` | The next line value built from a landed one: a take under a `TakeGrant`, a stage of new tips, the release of the last ones. The caller records it (`PhaseStore::record`) before it is sent. No line commit is written over a parent the cache lacks (the tips a take landed, before its lay-out fetched them): the line's full history is fetched first, and a fetch with no result is a `Remote` failure, retried. With no line on the home to fetch from, or a parent still missing after the fetch, it is a `Local` failure (a `create`'s too) |
| `send(&pending)` | One atomic push of the changed refs and the new `line`, every ref leased: `WriteResult::Landed`, or a result to judge |
| `judge(&pending)`, `confirm(&last)` | Whether a sent value landed, read back from the line: landed, overtaken by another hold, or not landed |
| `reaches_all(&tips)`, `fetch_history(&at)` | Whether the line's history holds every tip; the line's full history fetched into the cache's objects |
| `save_fenced(&tips)` | An overtaken cache's tips the line lacks, saved under `fenced/<hold>/` (create or forward), the line untouched |
| `exceptions()` | Every `fenced/*` and `diverged/*` ref under the prefix |

Volume decides each cache's phase on a node:
`agentfs_volume::phase::step(now, event)` is pure, from the cache's phase
record and one event (a Publish with its grant, an Unpublish, a write's
outcome, a lay-out, a view opened or closed, a save) to the next phase,
the effects to carry out in order and the CSI answer
([csi](../csi.md#15-remote-backed-volumes) has the phases and the
NodeUnpublish answers). `Volume::stage_for(at, pod, by)` stages for a
workload pod: its `VolumeStaged` names the pod, and a volume already staged
records nothing. `Volume::stage_anew(at, pod, by)` always records a
`VolumeStaged`, so a lay-out's stage names its own hold even over a row
staged for a pod that died.

The shared kernel's values say where every ref goes. `Prefix::of(&name)`
gives `refs/agentfs/<volume>/v<MAJOR>/` and the notes prefix: `carried`,
`collision`, `diverged`, `line`, `fenced`, `fenced_line`, `fenced_collision`
and `steps` (a `StepWriter`'s two) build each `RemoteRef`, which has a private field (`classify(name)` names
what a ref under the prefix is),
and `RemoteRef::published` the plain branch. `MAJOR` is the package's major
version. An attempt's `Outcome` is `Pushed { root_held, diverged, refused }`,
`HeldBy { holder }`, `Failed { kind, message, retry_in }` or `Cancelled`;
`root_held` is settlement: the prefix's root holds the carried root.

## Patches

`agentfs_patches::PatchRun` is one run of a volume's patch queue
([patches](../patches.md)), pure over the values in
`agentfs_contracts::patches`. It reads no store and makes no fork: the
service's `run_patches` ([the patch queue](service.md#the-patch-queue))
drives it, takes each patch through `integrate`, and records each verdict
it returns on the row `refs/agentfs/patches` (`PatchStore`).

| Call | What it does |
|---|---|
| `PatchRun::new(row, inbox, accept)` | A run over the inbox's patches (`InboxPatch`, sorted by number) from the row as recorded (`PatchesRow`), under `agentfs.patchAccept` |
| `next_action()` | The next action, in number order from 1: `Next::Take` (a patch to take as the keyed fork `fork_key(n, tip)`, `patch/<n>/<tip>`, at its parent), `Next::Decide` (a verdict with no fork: a duplicate, skipped, held for an unfit commit, waiting behind a held barrier, held `not_judged` under `approval` or `command`), `Next::Stop` (a gap) or `Next::Done`. A number whose row holds a final verdict for the tip the inbox holds now, or `landed` for any tip, is passed over |
| `judged(n, tip, verdict)`, `stopped(stop)`, `cleared()` | The row's next value and the event to record (`PatchJudged`, `QueueStopped`, `QueueCleared`); `judged` answers no row when the row already holds that verdict at that tip and no stop, `stopped` answers `None` when the row already holds that stop, and `cleared`, for a run that reached its end with no stop, `None` when the row holds no stop |
| `counts(row, inbox)` | How the queue stands (`QueueCounts`: `queued`, `held`, `blocked`), which the patch gauges read |

A verdict is final for its tip: landed, duplicate, skipped and held for any
reason but `not_judged` are never judged again while the inbox holds that
tip; `waiting` and `not_judged` are judged at every run. Only a held
barrier holds later patches.

## Domain invariants

The Volume, Clients and Trees domains hold these, and the code cites them by
their labels. A ban that `clippy.toml` holds binds the crates of this
workspace only: a consumer's build does not read it.

| # | Invariant | Enforced by |
|---|---|---|
| C1 | Only Clients mints a `ClientCap`, so only Clients makes a client writer | private fields; `ClientCap::mint` takes the composition root's `Minter`; in this workspace only, clippy bans `Minter::new` outside it; a consumer of the library is its own composition root ([the library](agentfs.md#the-consumer-api)) |
| C2 | A `ForksItCreates` launcher reaches only the forks it created, never the root; the `Integrator` launcher (`IntegratorCap`'s, the one `LaunchScope::Integrator`) reaches the forks it created and the root (a restore's writer), never another launcher's fork; a `Root` launcher reaches every open tree | `ClientsService::attach` checks the launcher's scope, and a fork against Trees' `facts(fork)`, before any row |
| C3 | A read-only client has no `ClientCap`: its session writes nothing | the session's authority is `Read` for a read-only grant |
| C4 | A fork has at most one read-write client, for life | the writer claim in the fork's clients row, kept after its client ends and released only at `ForkDropped` |
| C5 | A session binds one client, and the client acts only through it: its calls name no tree and no writer | `agentfs_engine::session` owns the `ClientCap` |
| C6 | `LastDetached{tree}` is published exactly once each time a tree's last client ends | the end and its events are one row step |
| C7 | Every end has an event (detach, reconcile, a fork's end); no lease or heartbeat ends an attachment | no clock in the domains |
| VO1 | `Released` only when the volume is not staged, no client is attached and every queue is empty | only the pure `release::decide` builds a `Cleared` |
| VO3 | A move and its event are one unit | one row step, its event commit built from it |
| VO4 | The release verdict reads only facts asked at judgement time; nothing polls | the verdict is pure over `ReleaseFacts`; no clock in the domain |
| VO5 | A volume's id never changes, and an `ensure` with another name at the same location writes nothing | `decide_ensure` answers `SpecMismatch` before any write |
| VO6 | A fork launcher or the integrator cannot `ensure`, stage or unstage the volume | `LaunchCap` with `may: Root`, else `NotPermitted` |
