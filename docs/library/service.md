# The library: `agentfs-service`

`agentfs-service` hands a consumer a working tree volume. It wires the
Volume, Trees and Clients domains ([the shared kernel and the
domains](domains.md)) onto the tree engine's store as one launcher, and hands
each domain event to its consumers through one queue, runs the takes that
land each fork in its upstream ([Reading history and landing
forks](#reading-history-and-landing-forks)), and runs one
Replication mirror per remote ([Mirrors](#mirrors)). At a stop it gives the
remotes a last push and drains the volume until Volume releases it (the binary drains first, then pushes). It is the one place a volume is
composed: the `agentfs` binary's `init`, `mount`, `host` and `fork end` use
it ([the filesystem](filesystem.md)), and a consumer reaches it as
`agentfs::service` ([the library](agentfs.md)). `crates/agentfs-repo`
checks that only it, the crate `agentfs` and the tests depend on the domains
it composes (`only_the_service_composes_the_domains`).

It mints nothing. Its caller's composition root mints the capabilities, as
the binary's launcher does, and hands them in.

## The launcher

A `Launcher` is who opens a volume. Its fields are private:

- `Launcher::new(minter, cap, at)` takes the caller's `Minter`, which only
  Clients uses to mint each read-write client's `ClientCap` (C1 in the
  [domain invariants](domains.md#domain-invariants)). It also takes the
  `LaunchCap` every call is made as, and the `PodContext` every call is
  made at. The volume keeps its journal with `Upkeep::default()`.
- `with_upkeep(upkeep)` sets how the volume keeps its journal
  ([the engine](engine.md#git-backed-tree-views)).

The caller mints the capability with `LaunchCap::mint(&minter, id,
LaunchScope::Root)`. Volume refuses a fork launcher (VO6).

## The calls

- `init(state, spec, &launcher, includes)` runs Volume's `ensure` as the
  launcher: it creates the volume, or finds it (VO5). Then it makes the
  recovery every start makes. When `includes` is not empty, it writes them
  as the operator settings' includes ([the
  engine](engine.md#operator-settings)) under that recovery's lock. It
  answers the `Ensured` id and outcome, and holds no lock once it returns.
- `end_fork(state, launcher, &key)` restores Trees and Clients with no
  Volume, so it judges no release. Then it ends the keyed fork under `key`.
  The fork drops now if nothing holds it, else at a later `stage`'s
  settle. It holds the state area's lock while it runs.
- `Domains::stage(state, launcher, &settings)` stages the volume through
  Volume. It refuses a bad overlay limit in `settings` before it stages
  anything. It recovers the volume and never creates one. It sets the
  overlay limit before any view opens, then restores Trees
  and Clients on one store, starts the take worker ([Reading history and
  landing forks](#reading-history-and-landing-forks)), and starts one mirror for each remote
  `settings.remotes()` mirrors ([Mirrors](#mirrors)). It holds the state
  area's lock until the
  `Domains` is dropped. `settings` is `OperatorSettings::read(state)`, the
  one value that type has: read it once, check it, and stage with it.
  Nothing ties it to `state`, so a caller that passes another volume's
  settings gets that volume's overlay limit and remotes.

- `Domains::open(state, launcher)` opens the volume with nothing serving
  it: it takes the state area's lock and holds it until the `Domains` is
  dropped (`Volume(Busy)` while another holds it), recovers the volume, and
  restores Trees and Clients as the launcher. It stages nothing, so it
  judges no release, and starts no take worker and no mirror: the calls
  that need takes make them ([Restores and
  reverts](#restores-and-reverts)). `restore` and `revert` run on it.

A `Domains` is not `Send`: its services and their queue are shared on one
thread. Its calls:

| Call | What it does |
|---|---|
| `sessions()` | The `Sessions` a bound client's view reaches its tree through ([sessions](engine.md#sessions)) |
| `bind(tree, label, access, at)` | One view's client on a new session, at `at`: the restored client of this launcher, tree, label and access rebound, else a new one attached, live and consistent per file. Answers the `Binding` or the `ClientError` |
| `detach_all(ids)` | Detaches each client, its opens saved first |
| `reconcile(live)` | Ends this launcher's clients not in `live` and releases dropped forks' claims; answers how many it ended |
| `settle()` | Ends every unkeyed fork no client is attached to, drops every ended fork nothing holds, and re-judges the release: at boot, after each landing and after each failed take |
| `observe_takes(observer)` | The take worker's observer from now on, in place of any earlier one; then `settle()`, so a landing before it is settled too ([below](#reading-history-and-landing-forks)) |
| `fork(upstream, key, settings)` | A fork of `upstream`: the open one under `key`, or a new one. Its branch and its row are one step, durable when it returns |
| `end_keyed(key)` | Ends the keyed fork under `key`; it drops once nothing holds it |
| `keyed(key)` | The fork under `key` and its phase, whatever the phase; never makes one |
| `unstage(views)` | The drain begins (below); answers `Unstaged` |
| `abandon()` | The stop with no drain, which consumes the domains (below) |
| `released()` | Whether Volume has released the volume |
| `mirrors()` | Each mirror's last built point offered, last result and, until a read succeeds, why its last read of the built values failed (`MirrorStatus`), in remote name order; empty for zero remotes. A failed read is a `tree PushFailed: <remote>: local: ...` line, retried on the mirror's schedule; only the stop ends a mirror |
| `settle_mirrors(at_most)` | Waits until every record appended before the call is built, with zero remotes too, then until each mirror has been offered that point, or failed to read it, and is not mid-attempt, or `at_most` passes; answers `mirrors()`. `at_most` bounds the mirrors' wait, not the build's. A save still pending at the call is not waited for: `Recording::settle` waits for those too ([reading history](#reading-history-and-landing-forks)) |
| `stop_mirrors(grace)` | The stop's last push (below); answers `mirrors()` |
| `home_watch()` | A remote-backed volume's `HomeWatch`, none for any other: `remote()` and `unsettled_for()`, how long the home's line has not held every recorded change (from the read of the values whose attempt first left it unsettled, a fenced writer included, until an attempt settles it, or from the read of the values an attempt still in flight carries; zero while it holds them and no attempt runs; a new host starts at zero), readable from any thread through the stop's push too; `fenced_saves()`, the home's attempts that saved values only under `fenced/`; `stops_refused()`, a `StopsRefused` of the settling stops refused (`forks_live`, `unsettled`); `forks_left()`, the forks whose rows this host's lay-out left on the home (`LaidOut::forks_left`). The binary's `agentfs.home.*` figures read it |
| `credentials_under(at)` | A mirrored remote's credential file at or under the mount point `at`, both resolved (`CredentialUnderView`: the remote, the key and the path), if any |
| `stopped()` | Whether the tree actor has stopped after a recording failure |
| `take_until_quiet()` | The root's and the forks' takes, on this thread, until none can land now ([below](#restores-and-reverts)) |
| `integrate(by, writer, key, base, plan, source)` | An integrator's change on the keyed fork `key` made at `base` (below); answers `Integrated` |
| `finish_integrations(by)` | What a kill left of the integrator's work finished from the keys alone (below) |
| `resolve(rev)`, `plan_restore(scope, from)`, `plan_revert(commit)` | A commit on the root's line; a restore's or a revert's plan, what a dry run prints |
| `restore(by, writer, scope, from)`, `revert(by, writer, commit)` | A restore at the root's head; a revert on its keyed fork (below) |

## Reading history and landing forks

A staged volume runs its own take worker, a thread named `tree-takes`
that `stage` starts and the stop joins. It makes the takes that land a
fork's change in its upstream and sync a fork from it
([takes](../trees.md#takes)), one at a time, each decided off the actor's
lock. It is woken by the volume's built and failed events, never a timer.
A library consumer's forks land and its syncs show with nothing else
running.

The worker tells an observer what each take did, on the worker's thread.
The consumer installs it with `Domains::observe_takes(observer)`, an
`Arc<dyn Fn(TakeEvent) + Send + Sync>`:

| Event | What the observer does |
|---|---|
| `TakeEvent::Changed(changed)` | The files the take changed, each as its tree and object number: whoever caches their contents drops them. The `agentfs` binary passes the view host's `ViewHost::page_dropper()`, which drops the kernel's pages ([the filesystem](filesystem.md)). It comes before the take's `Landed` |
| `TakeEvent::Landed` | A take landed. Have the `Domains`' own thread call `Domains::settle()`: it ends and drops the forks the landing let go, and re-judges the release |
| `TakeEvent::Failed` | A take failed and none landed: its entry stays queued. Call `Domains::settle()` as for `Landed`: a drain does not wait for a failing tree |

A `Domains` is not `Send`, so the worker cannot settle it: the observer
hands the event to the domains' thread, as the binary's loop does over its
one channel. Forks land without an observer; without one nothing is
settled after a landing, and a drain that waits for a fork to end waits
until the next `settle()`.

Until a take lands a fork's change, the upstream does not show it, whatever
the fork's `Landing`. `Landing::Automatic` means the worker lands it without
anyone asking.

To read history with git, wait for the build first: `Recording::settle()`
waits for every save begun before it, then until every record appended is
built; `settle_mirrors` waits for the records appended, and the mirrors.
A take the worker has not made yet is not waited for. A consumer's own
`Recording::take_next` takes in turn with the worker: takes run one at a
time per volume ([takes](../trees.md#takes)).

## Restores and reverts

An integrator's change is a restore, a revert or a patch: one Apply step
written for someone outside the mount ([the engine](engine.md)). Its writer
is a client of the launcher `integrator`, made with the `IntegratorCap` the
caller's composition root mints beside its own `LaunchCap`
(`IntegratorCap::mint(&minter)`) and passes as `by`. That launcher's scope,
`LaunchScope::Integrator`, lets its clients attach on the root and on the
forks it created (C2 in the [domain invariants](domains.md#domain-invariants)).
The calls run on a volume no view serves: `Domains::open`, or a stage before
any view is bound.

- `take_until_quiet()` settles history, then takes (`Recording::progress`)
  until no take can land now: the queues are empty, or every entry left
  waits (held, or refused by the rules). It calls `settle()` after each
  landing. It takes on the caller's thread whether or not a take worker
  runs: takes run one at a time per volume. It never waits on a timer, and
  never for an empty queue, which a held entry would never give. It answers
  `TakeFailing { tree, entry, reason }` when a take failed and an entry of
  the root's queue is failing; a fork's failing sync alone is no error.
- `integrate(by, writer, key, base, plan, source)` takes until quiet (a
  `TakeFailing` refuses it, nothing recorded), then finds the keyed fork
  `key` of the root, or makes it at `base` (`Trees::create_at`; a `base`
  off the root's line is `NotOnLine`). While the fork holds no Apply
  (`Recording::outcome(fork, base)` is `Unwritten`), its one writer writes
  `plan` as one Apply step authored as `source`: the integrator's client a
  kill left attached to the fork, rebound whatever its label, else a new
  read-write client labelled `writer`. It writes only while the fork stands
  at its start (`Recording::at_start`: its head is `base`, or the one
  commit its start made leaving out lock files). A fork that took a sync of
  the root's later lines first is `IntegrateError::Moved { key }`: nothing
  is written and the fork is left open, because an Apply over the sync
  would land over those lines. A key another launcher's fork holds is
  `IntegrateError::KeyTaken { key }`, nothing written: the integrator's
  keys are its own. Then the key is ended through `end_integration`, the
  one way an integrator ends a key: each integrator's client on the fork is
  detached first, so an ended fork never keeps one to block a drain. The
  takes run until quiet again, and
  the outcome is read from history: `Landed { at }`, `Lost { kept, paths }`
  (kept under `refs/collisions/root/<kept>`), `Waiting { failing }` (its
  landing not decided; `failing` when the root's take failed after the
  Apply), or `Unchanged` (the plan wrote nothing). A key whose fork has
  ended answers that fork's outcome and records nothing. The writer of an
  integrator's fork ends only here, after its Apply returned, or with its
  key, so a `ClientError::ForkTaken` on an open fork that holds no Apply is
  an error, never read as `Unchanged`. An error between the writer's attach
  and its Apply leaves the writer attached, as a kill does: the fork's one
  writer claim outlives its client (Clients, C4), so ending it would leave
  the fork unwritable, and the next integration of the key rebinds it.
- `finish_integrations(by)` finishes what a kill left: each open fork
  `revert/<C>` the integrator made is finished as `revert C` would, when
  it holds its Apply or an integrator's client is attached to it; one with
  neither is left open for the next `revert C`, and so is one that holds
  no Apply and moved past its start, its client ended. Then each integrator's
  client on the root (a restore's) is ended, so none blocks a drain. A
  fork `patch/...` is left to the patch run ([the patch queue](#the-patch-queue)). It answers each fork it
  finished with its outcome.
- `restore(by, writer, scope, from)` finishes integrations and takes until
  quiet (a `TakeFailing` is the line `tree TakeFailing: tree=<t>
  entry=<e>: <reason>; the restore goes on`). It plans against the root as
  it then is (`plan_restore`): an empty plan is `Restored::AlreadyMatches`,
  with no client attached. Otherwise an integrator's read-write client on
  the root, labelled `writer`, writes the plan as one Apply step and is
  detached; the answer is `Restored::Recorded { commit, plan }`. No fork,
  nothing judged.
- `revert(by, writer, commit)` finishes integrations, takes until quiet (a
  `TakeFailing` refuses it: `RecoverError::TakeFailing`), plans
  (`plan_revert`), and integrates the plan under `revert_key(commit)`,
  `revert/<C>`, at `commit` with `Source::Revert { commit }`. A second
  revert of one commit answers the first one's outcome and records nothing.
- `resolve(rev)` is the commit `rev` names (`Recording::resolve`), refused
  with `UnknownCommit`, or `NotOnLine` when it is not on the root's line.

A plan's refusals are `RecoverError::Refused(PlanRefusal)`, nothing
recorded. A kill at any point leaves what the next call finishes: the fork
by its key, a left client rebound, the Apply written at most once. A
revert's fork is made at its commit and its Apply written there because
nothing lands in the root between the quiet queue and the Apply: no client
is bound while it runs. A caller that integrates beside bound writers would
first have to make the fork's create and its Apply one journal step.

## Mirrors

`stage` starts one mirror per remote the operator settings mirror
(`OperatorSettings::remotes()`, [the engine](engine.md#operator-settings)),
each on its own thread, `tree-mirror-<remote>`, with a `GitProgram`
([transport](transport.md)) bound to the volume's `history.git` and its kept
repository `<state>/replication/<remote>.git`. Zero remotes start none. Each
thread only waits as its Replication `Mirror` asks and offers it what is
built, read from History's built pointers
(`agentfs_engine::built_refs::BuiltRefs`), never the store's refs; every
decision is the domain's ([domains](domains.md#replication)). Mirrors read
only built values, so a remote never delays a save. When an attempt's
result changes what an operator sees, the thread prints a `tree Push...`
line ([remotes](../remotes.md#the-log-lines)).

**No credential in a view.** A caller that mounts a view asks
`credentials_under(mount point)` first and refuses the view on an answer:
the workload could read the secret. The `agentfs` binary's `mount` and
`host` do, before each view; a library caller mounting its own views must
too. `mount` also asks the free function `credentials_under(remotes, at)`
at boot, before the volume is staged, so a mount refused there starts no
mirror and attempts no push.

**The stop.** `stop_mirrors(grace)` stops the take worker (a take in
progress finishes), then builds every record appended, gives each
mirror not settled through it one last attempt (`Mirror::finish`), all
within `grace` (`0` skips it), then cancels every attempt: one still
negotiating sends nothing, a local or `file://` update past its negotiation
is waited for at most `LOCAL_UPDATE_CAP` (10 s) more, and a network attempt
still sending is left on its thread, which holds only its read-only handle.
It prints one `final push: <remote>: <outcome>` line per remote and is
idempotent. The binary calls it with `--push-grace` before the domains
drop. Dropping a `Domains` without it stops and joins the take worker, then
is the stop with no grace, and `abandon()` lets the take worker start no
other take, cancels every mirror, waits only for a local update, and joins
none. Bounds: `stop_mirrors` takes at most the build, plus `grace`, plus
10 s; a drop or `abandon` at most 10 s.

**Features.** `https` and `ssh` turn on the transport's features of the
same names; without them an `https://` or SSH remote is left out at boot.
`failpoints`, for test builds only, lets a test drive the takes through
`AGENTFS_TAKE_GATE` ([configuration](../configuration.md)), and turns on the
service's failpoints `service.integrate_attached` (after an integration's
writer is attached or rebound), `service.integrate_applied` (after its
Apply is recorded), `service.patch_integrated` (after a patch's
integration returns, before its verdict is recorded).

**A remote-backed volume** ([remotes](../remotes.md#homes)).
`init_on_home(state, spec, launcher, includes, home)` makes the volume as
`init` does, in the scratch state area `state`, then creates it on its home
by Rule L (`HomeLease::create` over the transport's `GitProgram`): its tips
and a `line` naming them, in one atomic push, each ref expected absent. A
prefix whose line names the same volume id is adopted, so a retried create
answers the same id; one of another id is `HomeCreate`. The caller removes
`state`. `home_spec(settings, home)` finds the home among the mirrored
remotes.

`HomeHost` is the one host of a node's cache of the volume. `open(cache,
lock, volume, settings, launcher, publish, notify)` takes the cache whose
lock its caller holds, binds the home, and resumes from the cache's phase
record when there is one. `publish(pod)` mints the pod's take grant from
the `PublishCap` and steps the phase: the line taken, the cache laid out
from the landed take, the domains staged, the patch queue run and the views
opened, each in turn. `unpublish()` steps the stop: the views closed, the
release written once every record is built and no fork is live, then the
cache kept, settled (removed only once fenced and saved, or by `evict`). Each answers at once with the cache's phase and its CSI
answer (`PhaseAnswer`), and returns the caller's work (`HostWork`:
`RunPatches`, `OpenViews`, `CloseViews`). The home's reads and writes run
on the host's worker thread; their results, and the host's own wakes (a new
built point, a retry due), reach the caller through `notify` as
`HomeEvent`s, which it hands to `on`. `watch()` gives the figures the
`agentfs.home.*` metrics read (`HomeWatch`), and `HomeWatch::now` where the
host stands: its phase, why it waits and the steps it waits for, with how long.
`abandon()` stops the worker and drops the domains with nothing stepped or
written: the record and the line stay for the next host.

## Errors

`ServiceError` holds what the caller decides on:

- `Volume`: Volume's refusal or failure. A busy state area is always
  `Volume(VolumeError::Busy)`, from every call, because every call opens
  through the engine's state area.
- `Settings`: `init`'s includes not written, or `stage`'s overlay limit
  refused.
- `Forks` and `Clients`: the forks' or the clients' rows not read.
- `Fork`: `end_fork`'s refusal, such as `TreeError::KeyUnknown`.
- `MirrorThread`: a mirror's thread could not be started.
- `TakeThread`: the take worker's thread could not be started.
- `NoHome`, `HomeProgram` and `HomeCreate`: a remote-backed volume's home
  is no mirrored remote, cannot be bound to the `git` program
  (`BindError`), or refused the create (`CreateRefused`).
- `CacheDir`: the node's cache not read, laid out or removed.
- `PhaseRefused`: the cache's phase machine refused an event.
- `NoPod`: a `publish` named no pod uid.
- `HomeLocal`: the cache's own objects failed a write to the home; the host
  ends, and the next one resumes from the record. A commit the cache lacks
  is never this: the lease fetches it, and a fetch that fails is retried on
  the schedule like any unreachable home.

`bind`, `fork` and `end_keyed` answer their domain's error. `integrate`
and `finish_integrations` answer `IntegrateError` (`NotOnLine`,
`TakeFailing`, Trees', Clients' and the engine's); `restore`, `revert` and
the plans answer `RecoverError` (`Refused`, `TakeFailing`, `Integrate`,
Clients' and the engine's). A staged volume
is always served: that is an invariant, not an error.

The service reports a failure its caller cannot act on as the tree library
reports one: a stderr line `tree <Name>: ...`. The next boot judges again
from asked facts. The names are `EventFailed` (an event's consumer failed),
`UnstageFailed` (the volume stays staged, and the next stop asks again),
`ReconcileFailed`, `SettleFailed` and `DetachFailed` (the next boot's
reconcile ends the client).

## The patch queue

`run_patches(by, state, settings)` is one run of the volume's patch queue
([patches](../patches.md)), on a volume no view serves, as the integrator
`by`. `settings` is `OperatorSettings::patches()`, or that with
`fetch_timeout: None` to skip the fetch. In order:

1. `finish_integrations(by)`, then `<state>/inbox.git` made if missing
   (`InboxRepo::ensure`).
2. The fetch of `inbox/*` from `settings.remote` within
   `settings.fetch_timeout`: `Fetch::Skipped` with no patch remote or the
   fetch off, `Fetch::Fetched` with the refs it moved, or `Fetch::Failed`
   with the line `tree PatchFetchFailed: remote=<r>: <why>`; the run goes
   on with what the inbox holds.
3. `take_until_quiet()`, only when the run has patch work: an open fork
   keyed `patch/<n>/<tip>` (step 4), or a first action of the walk (step 5)
   other than done. A run with neither takes nothing, so a boot with an
   empty inbox changes no view. A boot's run that has patch work takes on
   its own thread, outside the take worker and any test's take gate
   (`AGENTFS_TAKE_GATE`): a replay through that gate keeps the inbox empty.
   A failure here, or in step 1's finishing, is the stop `failed`,
   recorded, and the run ends.
4. Each open fork the integrator keyed `patch/<n>/<tip>` (a kill's leftover)
   is finished from its key: its plan read from the inbox by the tip's id,
   whether or not `inbox/<n>` still names it, then `integrate`; one that
   holds no Apply yet has decided nothing, so it is ended unwritten, its
   writer with it (`end_integration`), when
   `inbox/<n>` no longer names its tip, and left open while
   `agentfs.patchAccept` is not `cleanMerge`. Then each
   ended or dropped fork so keyed whose verdict the row lacks (a kill after
   its landing, before the row step) is judged from its outcome: `Landed`
   is recorded landed, and `Lost` held `conflict` when the row holds no
   record for the number. A ref moved by `--replace` or `--skip` then meets
   a patch already landed, never a second change.
5. The Patches domain's walk (`PatchRun::next_action`) until it is done or
   stops. Each take is `integrate(by, "patches", patch/<n>/<tip>, parent,
   plan, Source::Patch { .. })` with the plan `InboxRepo::plan`; its outcome
   is the verdict: `Landed` landed, `Lost` held `conflict` (its paths),
   `Unchanged` skipped, `NotOnLine` held `parent_not_in_history`, `Moved`
   held `conflict` with its key ended (a replaced tip is a new key); a plan the
   rules refuse (an untracked path, a group member, a file under a path
   held as a file) held `unsupported`;
   `Waiting` and every other failure the stop `failed`.

Each verdict and stop is one row step on `refs/agentfs/patches`
(`PatchStore::record`, which applies it to the row as the store holds it,
so a live verdict the take worker recorded during the run is kept, and the
run's row becomes the store's) before the next action is asked; a held patch logs
`tree PatchHeld: patch=<n> tip=<t> reason=<r>[ paths=<p,...>]` and a stop
`tree PatchBlocked: patch=<n> reason=gap|failed[: <why>]`. The answer,
`QueueRun`, holds the fetch, the verdicts in order, the stop, and `counts`
(`agentfs_patches::counts` of the row and the inbox after the run), which
`agentfs_engine::telemetry::observe_patches` reads. `held_or_stopped()` is
whether a patch was held or the run stopped. `ServiceError` is answered
only for a row not read or recorded (`Patches`) or an inbox not made or
read (`Inbox`). A second run over the same inbox records nothing: a held
patch is never judged again for its tip.

The binary's `mount` and `host` call it at boot, after
`finish_integrations` and before any view is bound, with the settings read
at boot; a run that answers an error is one line and never fails the boot
([filesystem](filesystem.md)). `agentfs patch apply` calls it on
`Domains::open`.

`run_patches_live(by, state, settings, fetch)` is one live run, on a volume
whose views serve ([live patches](../patches.md#live-patches)): the inbox
fetched when `fetch`, then live patches judged in number order, each taken
as a keyed fork made at its parent. A live patch whose parent is not the
root's settled head is held `moved` with no fork. Otherwise the take worker
lands its fork only as a fast-forward of the root, or holds it `moved`, its
verdict in the take's own step (the engine's `LiveRows`). The run stops at
the first at-start patch it has not judged (`QueueRun::waiting`, the two
patch numbers, nothing recorded) and at a live patch whose take waits for an
open file (`QueueRun::in_flight`), and runs no root take itself. The
binary's `mount`, `host` and a home's host call it when the volume's inbox
changes ([filesystem](filesystem.md)).

`queue_status(state, volume)` reads how the queue stands with no lock and
no network, as `patch status` does: the row as `history.git` built it
(`patch_store::read_built`, an empty row before any run) and the inbox's
patches (`InboxRepo::open`, none before any run), with their `counts`.

## The files bridge

`bridge::VolumeBridge` is the files bridge's volume side
([the files bridge](bridge.md)): the producer-side client of one volume's
history, implementing the port `agentfs_contracts::bridge::VolumeSide`. It
holds no state area and serves no view. Every call runs `git` in one bare
repository the bridge owns (`VolumeBridge::open(dir, settings, rules)`, made
when missing), with that repository's own credentials: its objects are the
volume's commits it fetched, the forge's commits its caller fetched into it
(`fetch(remote, refspecs)`), and the tips and projections it made.
`BridgeSettings` names the volume, its id, its remote, the volume's
directory the files branch holds (`path`) and the identity the bridge's
commits carry. `rules` are the volume's `info/exclude` and
`info/attributes` as its claim froze them (`agentfs_rules::RuleTexts`);
`None`, or rules that do not build, fail safe: every preview is refused
`RulesUnreadable`.

| Call | What it does |
|---|---|
| `refs()` | Lists the volume's refs on its remote: the root's head, the Patches row's tip and each `inbox/<n>`; fetches the root and the row into `refs/bridge/root` and `refs/bridge/rows/patches` |
| `preview(ask)` | The request's tip on `H`, or its refusal, from history objects only: the merge bases and the projections they are, each commit's names, the touched names' entries in `B`, `H` and the head, `agentfs_bridge::base` over them, then the tip (a scratch index read from `H`, only the `files/` entries written), R, P, the binding's digest (the git blob id of `Binding::canonical`) and the diff of the touched names as the files branch names them |
| `submit(tip, slot)` | The tip pushed to the inbox through `agentfs_transport::inbox`: `Slot::Next`, or `Slot::Replace(n)` leased on what the remote lists; a tip an inbox patch or a row record already holds is not pushed again, and its number is the answer. `Slot::Skip(n)` pushes an empty live patch on the root's head as last fetched, leased on `tip`, the patch it withdraws |
| `verdict(n, tip)` | The row's verdict for `n` at `tip`, as last fetched; a landed number keeps its landing, so a withdrawn tip that landed reads landed |
| `project(root, previous, merged)` | One deterministic commit: the tree of `root`'s projected names at the files branch's root, first parent `previous`, second `merged`, the bridge's identity at `root`'s committer date, the trailers `Agentfs-Root` and `Agentfs-Volume-Id`. The same inputs give the same commit in any repository |
| `projection_tree(root)` | The check input of `root`: its projected names as the files branch holds them |
| `moved_in_a_row()` | The `moved` holds of the bridge's tips in a row, from the row's chain as last fetched: each step's changed records, a tip the bridge's when its repository holds it with the `Agentfs-Bridge-Request` trailer |

The preview's cost is one listing of R's `files/` tree, each name judged by
the rules, and one tree written for P; the touched names' entries are read
by path. On a root of 120,000 files with one file changed, it took 5.8 s, of
which 4.6 s is P (`the_previews_cost_on_a_large_root` in
`crates/agentfs-service/tests/bridge.rs` at
`AGENTFS_BRIDGE_PREVIEW_FILES=120000`, an unoptimized test build on one
machine; a release build was not measured).

## The files bridge's loop

`bridge::driver::Driver` is the loop that runs the bridge
([files bridge](../bridge.md#the-loop)): generic over the three ports
`Forge`, `VolumeSide` and `Validator`, it holds the requests it follows and
steps each one's machine (`agentfs_bridge::machine::step`), so an adapter
supplies only the ports. The `agentfs-bridge` binary runs it with GitHub, a
Kubernetes Job and a `VolumeBridge` ([kubernetes](kubernetes.md#the-files-bridge-agentfs-bridge-kube)).

| Call | What it does |
|---|---|
| `Driver::new(forge, volume, validator, approver, signals)` | A loop with nothing followed yet: the first cycle steps every open request from `Published` |
| `cycle(poll_forge)` | The volume's refs; when `poll_forge`, the files branch's tip, the root it projects and the open requests; each request's machine stepped and its actions carried out through the ports; then the root's projection. A side that cannot be read is the cycle's error, and nothing is decided |
| `states()` | Each followed request's state |

Beyond the ports it needs two small traits: `ForgeObjects` (fetch the files
branch and a request's head into the volume side's repository, read the root
a projection names, the bridge's bot account) and `VolumeExtra` (the `moved`
count, and whether an error is the inbox's answer to a leased push, which
`VolumeBridge` implements). It reports through `Signals`, an adapter's
metrics, every method a no-op by default (`NoSignals`).

Each action is deduplicated by what the forge or the volume already shows:
a preview by its key, a check by its input, a submit by its tip, a report
by its text (in memory: a restart may repeat the last report). Submits go
one at a time, the earliest approval first. A request's approval is judged
with `Clock::Forge`, the times the forge set. A projection is pushed leased
on the branch's last tip; a refused lease sets `files_branch_diverged` and is
never forced. The loop's tests run it against fakes of all three ports
(`src/bridge/driver/tests.rs`).

## Dispatch

Each domain publishes its event once its step is durable. After the call
that caused it returns, the service hands each event, in order, to its
consumers:

- `LastDetached` settles Trees (an unkeyed fork no client is attached to
  ends), then re-judges the release.
- `AttachmentEnded` re-judges the release.
- `ForkDropped` releases the fork's writer claim in Clients.
- `VolumeDraining` stops attaches and begins the drain; `VolumeStaged`
  allows them again.
- `VolumeReleased` makes `released()` true.

## The drain

`unstage(views)` asks Volume to unstage. If that begins the drain:

1. `views`, the clients of the caller's views, are detached, their opens
   saved.
2. This launcher's other clients end: the release is judged from the
   Clients index alone.
3. Other launchers' attached clients are logged as `tree DrainBlocked`. The
   release waits for them, and only their own launcher ends them
   ([recovery](../runbooks/csi-recovery.md)).
4. `Unstaged::Draining` is answered, and the caller closes every view it
   serves.

When Volume releases the volume at once, nothing was attached, so steps 1
to 3 find nothing to do. A second `unstage`, or one that failed, answers
`Unstaged::Unchanged`. The answer is `#[must_use]`.

## The stop with no drain

`abandon()` takes the domains by value and leaves the volume as a crash
leaves it: staged, its clients attached. It first ends the engine's own
processes (`Recording::end_git_children`, [engine](engine.md)), then forgets
the domains, so no drop runs and nothing waits on a session. Once the caller's
process exits, the volume's lease is free. Its error is the end's (a signal or
a wait the kernel refused): the domains are forgotten all the same, and the
lease is free once each git child has exited. `agentfs host` calls it when it
is stopped with views open, then exits 3.

## Costs

- One thread: a `Domains` is not `Send`.
- `init` and then `stage` recover the volume twice. The second recovery
  replays nothing new.
- `stage` does not read the operator settings: the caller reads them once
  and passes them in. Remotes are read then: a change takes effect at the
  next `stage`.
- A volume's release does not wait for its remotes: records built after the
  last push within the stop's grace reach a remote at a later start, or
  never if the state area is lost first.
