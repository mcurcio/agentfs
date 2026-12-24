# Telemetry

agentfs exports OpenTelemetry metrics, traces and logs over OTLP,
configured with the standard `OTEL_*` environment variables. With no
endpoint set, telemetry is off and costs nothing. This page lists every metric, span, log
record and alarm event, with its attributes, and how to turn export on.

`mount`, `run`, `record`, `flush`, `push`, `serve-history`,
`fork finish` and `fork abandon` export telemetry (`restore` and `revert`
export none); a front (`mount` or `record` with `--history-service`)
exports its own. `host`, the CSI driver's per-volume process, exports
the `agentfs.not_built` gauge, the mirrors its start left out
(`agentfs.remote.dropped`), the patch gauges, the latency figures ([below](#the-volume-lock)), its work
by stage, history's lag, its phase and step ([below](#a-hosts-phase-and-step))
and the export-failure counter through the
`OTEL_*` variables the node plugin passes on ([csi.md](csi.md#9-operations));
the plugin itself exports nothing.

```sh
export OTEL_EXPORTER_OTLP_ENDPOINT=http://otel-collector:4318
agentfs run
```

- **Variables:** an endpoint enables export, per signal or for all;
  `OTEL_{TRACES,METRICS,LOGS}_EXPORTER=none` or `OTEL_SDK_DISABLED=true`
  turn it off. `OTEL_EXPORTER_OTLP_PROTOCOL` picks **http/protobuf** (the
  default), **http/json** or **grpc** (per signal too). An `https://`
  endpoint needs a binary built with `otlp-tls` (the image is): it
  verifies the collector against `OTEL_EXPORTER_OTLP_CERTIFICATE` or the
  system store, and sends a client certificate for mutual TLS; a bearer
  token goes in `OTEL_EXPORTER_OTLP_HEADERS`. Anything else is reported
  with a `warning: telemetry:` line on stderr and that signal stays off.
  Telemetry problems never stop a command. Every variable agentfs and the
  OpenTelemetry SDK read, including sampling (`OTEL_TRACES_SAMPLER`: on a
  busy volume, sample), is in the
  [configuration reference](configuration.md#environment-variables).
- **Failed exports** (collector down, an HTTP error) print
  `warning: telemetry: <signal> export failed: ...` on stderr, at once and
  then at most once a minute while they keep failing, and a
  `telemetry: <signal> export recovered` line when they work again. Each
  failure is also counted in `agentfs.telemetry.export_failures`.
- **Resource:** `service.name`, `service.version`, `service.instance.id`
  (the replica), `process.pid`, `agentfs.volume`, and `k8s.*` from the pod
  flags (`AGENTFS_NAMESPACE`, `AGENTFS_POD`, `AGENTFS_POD_UID`,
  `AGENTFS_NODE`).
- **Shutdown** flushes telemetry, waiting up to 5s, so a collector that is
  down can add up to 5s to a short command.

## Signals

agentfs exports these signals through the OpenTelemetry API only. The
recording engine's go through `agentfs_core::telemetry`; the tree volumes'
figures (`agentfs.not_built`, the latency figures, the journal's
checkpoints, the stages, the `git` programs' cost, the store's size, history's lag, a host's phase and step,
`agentfs.history.unverified`, the failed takes, the
collided landings and a remote-backed volume's unsettled home) through
`agentfs_engine::telemetry`, on the binary's meter. The binary picks the
SDK and the exporter.

## Metrics

| Metric | Type | Use |
|---|---|---|
| `agentfs.record.duration` | histogram | Cost of the synchronous step, by trigger |
| `agentfs.record.failures` | counter | Recording errors, by trigger |
| `agentfs.journal.backlog` | gauge | Entries recorded but not committed |
| `agentfs.journal.checkpoints` | counter | Journal checkpoints the tree volumes' compactors published since the process started ([trees](trees.md#the-journal)) |
| `agentfs.commit.count` | counter | Commits made |
| `agentfs.commit.failures` | counter | Commit passes that failed; the records stay journaled |
| `agentfs.repack.failures` | counter | Periodic repacks that failed |
| `agentfs.push.unpushed_commits` | gauge, per remote | Backlog |
| `agentfs.push.oldest_unpushed_age` | gauge, per remote | Backlog age, the main push alarm |
| `agentfs.push.failures` | counter, per remote, reason and stage | Rejected, non-fast-forward, authentication, untrusted host, network, too large (`too_large`); stage `git`, `lfs` for the LFS upload before the git push, or `queue` for the patch remote's queue refs |
| `agentfs.push.diverged` | gauge, per remote | 1 while diverged |
| `agentfs.start.moved` | gauge, per remote (the start remote of a started volume) | 1 while the start-branch alarm holds, as the last push to that remote saw it; 0 before the first push and after one that does not raise it |
| `agentfs.push.limited` | counter, per remote | Pushes that sent only part of the backlog because it was over `agentfsMaxPushSize` |
| `agentfs.remote.misconfigured` | gauge, per remote | 1 for each invalid `[remote]` section |
| `agentfs.remote.dropped` | gauge (`{remote}`), per remote and `reason` | 1, for the host's life, for each mirror the CSI driver started a volume's host without (`agentfs host --dropped-remote`): its remote object refused or not read at the start, and no copy of it on the node, or its `claimNamespaces` leaving out the namespace of a pod the host serves, so the volume records without it; `reason` is the refusal's kind (`missing`, `not-granted`, `bad-definition`, `claim-namespace`, ..., or `unreached`, `copy-failed`). No point when none was. The volume is the resource's `agentfs.volume`. Alert `AgentfsRemoteDropped` ([runbook](runbooks/remote-objects.md#a-mirror-dropped-at-a-start)) |
| `agentfs.not_built` | gauge, by `capability` | Operator settings a tree volume has configured whose capability it does not build in full yet: `alarms` (a mirrored remote: its pushes run, and their failures are stderr lines, never alarms; [remotes](remotes.md#the-log-lines)), `push`, `patches`, `lfs` or `other`; no point for a capability with none ([engine](library/engine.md#operator-settings)) |
| `agentfs.remotes.mode` | gauge, by `mode` | 1, with the volume's remotes mode: `pushed`, `none_valid` or `local_only` |
| `agentfs.precheck.rejected_paths` | counter | Paths refused by fsck or limit checks, by stage and reason |
| `agentfs.patch.queue_depth` | gauge | Patches queued after the last applied one, the blocked one included. On a tree volume (`mount`, `host`): the inbox's patches with no final verdict after the last run, the boot's or a live run's |
| `agentfs.patch.blocked` | gauge | 1 while the patch queue is blocked. On a tree volume: 1 when the boot run stopped (a gap or a failure) or could not run |
| `agentfs.patch.held` | gauge | Patches set aside (held, waiting, awaiting or not judged) at the last run. On a tree volume: patches held for the tip the inbox holds (`not_judged` included) after the last run |
| `agentfs.patch.live_waiting` | gauge | A served tree volume's: 1 while its last live run stopped at an at-start patch with a live patch behind it, which waits for the next start ([patches](patches.md#live-patches)); 0 otherwise, observed from the start. Alert `AgentfsLivePatchWaiting` |
| `agentfs.patch.live_verdicts` | counter (`{patch}`), by `verdict` | A served tree volume's live patches judged since the process started: `landed` (a fast-forward of the root), `moved` (held, the root's head was not the patch's parent) and `not_fast_forward` (held, its fork took a sync at its start), zero included |
| `agentfs.state.bytes` | gauge | Size of the state area by part; part `tmp_layer` is the sandbox overlay's tmp files |
| `agentfs.telemetry.export_failures` | counter, per signal | Telemetry exports (traces, metrics, logs) that failed; counted by the binary, exported once metrics get through |
| `agentfs.front.round_trip` | histogram, by request | A front's round trip to the history service (`record`, `tracked`, `ping`), in seconds |
| `agentfs.front.service_failures` | counter, by stage | A front's failed requests to the history service: `connect`, `timeout`, `request` (connection lost or malformed reply), `refused`, `service` |
| `agentfs.history.unverified` | gauge, by `verdict` | A tree volume's saves history flagged because the builder's replay did not match the save's record: `unresolved` (no verdict yet, or a verdict note that does not parse) and `mismatch_confirmed` (a later release's check still differs), both always observed, zero included; read from history at each start ([trees](trees.md#when-history-cannot-check-a-save)). Alert `AgentfsHistoryUnverified` |
| `agentfs.takes.failing` | gauge (`{tree}`) | A tree volume's trees with a queue entry whose last take failed and that is still queued: every later change of that tree waits behind it, and the volume's stop leaves its entries queued. Always observed, zero included ([trees](trees.md#takes)). Alert `AgentfsTakeFailing` |
| `agentfs.takes.failed` | counter (`{take}`) | A tree volume's takes whose decision or land failed since it opened, each attempt counted. Always observed, zero included ([trees](trees.md#takes)) |
| `agentfs.home.unsettled_age` | gauge (seconds), per remote (the home) | A remote-backed volume's home ([remotes](remotes.md#homes)): seconds since the home stopped holding every change the node's cache recorded, counted from the first write to the home prepared, or failed, after the last stage or release that landed on its `line`, so a hung push counts; 0 once one lands. A host starts at 0. Alert `AgentfsHomeUnsettled` (over 15 minutes) |
| `agentfs.home.fenced_saves` | counter, per remote (the home) | A remote-backed volume's fenced saves that landed values under `fenced/<hold>/`: another host took the volume's line, so what this cache recorded and the line lacks is saved there, not on it ([remotes](remotes.md#homes)). Observed for each remote-backed volume hosted, zero included. Alert `AgentfsHomeFencedSaves` |
| `agentfs.home.stops_refused` | counter, per remote and `reason` (`forks_live`, `home_unreachable`, `refused`) | A remote-backed volume's leaving cache could not release its line yet, the cache kept and NodeUnpublish answered `ABORTED`: a fork not dropped, the home unreachable, or the home refusing the write (or its line naming another volume). Each wait counts once. Alert `AgentfsHomeStopRefused` |
| `agentfs.home.forks_left` | gauge, per remote | Forks whose rows on the home were not dropped and that this host's lay-out left out of its cache: their changes not landed in the root are only on the home. 0 for a cache the host did not lay out. Alert `AgentfsHomeForksLeft` |
| `agentfs.home.ref_locked` | counter, per remote (the home) | A remote-backed volume's writes to its home refused by a ref lock a killed push left on a path home (`tree HomeRefLocked`): every write is refused until an operator removes the lock ([runbook](runbooks/stuck-pushes.md#a-stale-ref-lock-on-a-home)). Alert `AgentfsHomeRefLocked` |
| `agentfs.takes.collided` | counter (`{take}`), by `volume` and `tree` | A tree volume's landings that dropped a fork's save since it opened, by the tree each landed in: the fork's commit is kept under `refs/collisions/<tree>/<loser>` and named in the landing's `Agentfs-Collisions` trailer; a database group's whole transaction is one. Each also writes `tree Collision` to stderr. A point appears with the first such landing in that tree ([trees](trees.md#collisions)) |
| `agentfs.host.phase_age` | gauge (seconds), by `phase` and `blocked` | A remote-backed volume's host: seconds its cache has been in its phase (`laying_out`, `serving`, `leaving`, `settled`, `fenced`, `removing`), and for a leaving one why it waits (`building`, `forks_live`, `home_unreachable`, `refused`; else `none`). One point; none with no cache on the node ([below](#a-hosts-phase-and-step)) |
| `agentfs.host.step_age` | gauge (seconds), by `step` | The same host: seconds it has waited for each step, one point per step waited for. An age that keeps growing is a hung host ([below](#a-hosts-phase-and-step)) |
| `agentfs.history.lag` | gauge (seconds) | A tree volume's worst tree: the estimated time to build its recorded steps into history, which the lag gate compares with its limit, 120 s ([trees](trees.md#history-trails-the-files)). Always observed from before the patch queue runs, so a landing shows |
| `agentfs.history.unbuilt` | gauge (`{step}`) | Steps recorded and not built into history, over every tree |
| `agentfs.history.unbuilt_age` | gauge (seconds) | Seconds since the oldest of those was recorded; it grows while the builder hangs, 0 with none |
| `agentfs.history.overlay` | gauge (bytes) | The largest overlay of a tree, estimated, which the lag gate compares with `agentfs.overlayLimit` |
| `agentfs.stage.time` | counter (seconds), by `stage` | The tree engine's work by stage, the metrics file's `stages` ([below](#the-stages)) |
| `agentfs.stage.runs` | counter, by `stage` | Runs of each stage, each counted at its end |
| `agentfs.stage.longest` | gauge (seconds), by `stage` | The longest run of each stage since the process started |
| `agentfs.object.writes` | counter (`{object}`) | Objects a tree volume handed to Git's store: a landing's progress |
| `agentfs.git.children` | counter (`{process}`) | `git` programs a tree volume's process started on its own path: not the repack's, nor its remotes' |
| `agentfs.git.runs` | counter (`{process}`), by `command` | `git` programs of a tree volume that ended, the repack's and its remotes' included ([below](#what-git-costs)) |
| `agentfs.git.time` | counter (seconds), by `command` | Seconds they ran, each from its start to its exit |
| `agentfs.git.cpu_time` | counter (seconds), by `command` | Processor seconds they used |
| `agentfs.git.written` | counter (bytes), by `command` | Bytes they wrote to disk |
| `agentfs.process.written` | counter (bytes) | Bytes the process wrote to disk, its ended children's included |
| `agentfs.store.size` | gauge (bytes), by `part` | The lengths of the files a tree volume's history and journal have now: `packs`, `pack_indexes` (each pack's own), `multi_pack_index` (the one index over every pack) and `journal` ([below](#what-git-costs)) |
| `agentfs.store.packs` | gauge (`{pack}`) | Packs its history is kept in |
| `agentfs.store.objects` | gauge (`{object}`) | Objects its multi-pack index names; no point with no index |
| `agentfs.process.resident_memory` | gauge (bytes) | The process's resident memory (`VmRSS`), its `git` children not included: one volume's under the CSI driver |
| `agentfs.host.open_files` | gauge (`{file}`) | Files open now across every view of a view host (`agentfs host`): counted at each open that returns a handle and each release of one ([csi](csi.md)) |
| `agentfs.host.quiet` | counter (`{moment}`) | Times a view host's open files fell to zero since it started: how often nothing on its volume was in use, the moments its node could switch to a new release ([csi](csi.md)) |
| `agentfs.history_service.fronts` | gauge | Fronts connected to this history service |
| `agentfs.history_service.superseded` | counter | Front writes the history service skipped because a newer state of the path was already journaled (freeze stamps) |
| `agentfs.history_service.resyncs` | counter | Paths the history service recorded again as the backing tree has them, after a front's change it could not order (identical stamps from two slots, a late removal or symlink) |
| `agentfs.fuse.create_as_caller_fallbacks` | counter | Objects a root daemon created as itself and then gave to the caller, because creating as the caller was refused (a device node, or a caller whose groups are unknown) or could not be set up |
| `agentfs.fuse.racy_rechecks` | counter, per outcome | Boundaries that would have recorded a file again only because its last record was racy: `skipped` when its bytes were that record's frozen copy, still the last state journaled at its path, else `recorded` |
| `agentfs.reconcile.records` | counter | Records made reconciling moved directories |
| `agentfs.reconcile.failures` | counter | Moved directories given up on after 5 failed reconciliations over at least 30 s (`reconcile_failed`) |
| `agentfs.sandbox_overlay.refusals` | counter, by `reason` | Changes the sandbox overlay refused, each counted once: `not_recordable` (a name the rules skip for that kind: a directory they could record nothing beneath, a recorded file moved to a skipped name), `kind` (a symlink, hard link or special file), `cross_device` (a directory move, `EXDEV`), `hidden` (the source, or an entry at the target, is hidden), `rules_error` (the rules could not decide: `EIO`), `ownership` (an owner, group, set-id or sticky-bit change), `xattr` (an extended-attribute change). Reads of hidden names are not counted |
| `agentfs.fork.publish.duration` | histogram, per remote | Seconds from a fork's finish commit to its fork remote holding the change and finish refs: one point per fork, when the published mark is written |
| `agentfs.lock.hold` | counter, by `kind` | Seconds a tree volume's lock was held, by kind of work ([below](#the-volume-lock)) |
| `agentfs.lock.holds` | counter, by `kind` | Holds of the volume's lock each kind of work ran in |
| `agentfs.lock.hold.longest` | gauge, by `kind` | Seconds of the longest share of one hold each kind of work took, since the process started |
| `agentfs.lock.wait` | counter | Seconds callers waited to take the volume's lock |
| `agentfs.lock.waits` | counter | Waits to take the volume's lock, one per hold |
| `agentfs.lock.wait.longest` | gauge | Seconds of the longest wait to take the volume's lock, since the process started |
| `agentfs.gate.wait` | counter, by `cause` | Seconds calls waited at the lag gate before starting new work, by why they waited (`lag`, `overlay`: [below](#the-volume-lock)) |
| `agentfs.gate.waits` | counter, by `cause` | Calls held at the lag gate |
| `agentfs.gate.wait.longest` | gauge, by `cause` | Seconds of the longest wait at the lag gate, since the process started |
| `agentfs.request.time` | counter, by `op` | Seconds the tree views spent answering FUSE requests, by op (`lookup`, `getattr`, `open`, `create`, `read`, `write`, `flush`, `release`, `readdir`, `setattr`, `unlink` (with `rmdir`), `rename`, `fsync` (with `fsyncdir`), `other`) |
| `agentfs.requests` | counter, by `op` | FUSE requests the tree views answered |
| `agentfs.request.duration` | histogram (seconds), by `op` | Each FUSE request from its handler's start until its reply is sent, a wait for the lag gate or the disk included; not its wait for the view's thread ([below](#the-volume-lock)) |
| `agentfs.request.longest` | gauge, by `op` | Seconds of the longest FUSE request of each op, since the process started |

Metric attributes are short and low-cardinality: `trigger`, `remote`, `kind`, `cause`, `op`, `command`,
`phase`, `blocked`, `step`,
`reason` (a refusal label, a push failure kind or a sandbox overlay
refusal), `stage` (`record` or
`commit` for refused paths, `git`, `lfs` or `queue` for push failures) and `part`
(`git`, `journal`, `pending`, `lfs`, `meta`, `tmp_layer` of
`agentfs.state.bytes`; `packs`, `pack_indexes`, `multi_pack_index`, `journal`
of `agentfs.store.size`). Paths never become metric
attributes. Span and log attributes are namespaced `agentfs.*`.

`agentfs.state.bytes` is the apparent size (the sum of file lengths) of each
part, not allocated blocks: reflinks make both misleading, and apparent size
is deterministic. The journal backlog and the push gauges are read when
metrics are collected: the backlog from the open journal; unpushed commits,
oldest unpushed age (seconds since the oldest unpushed commit's committer
time, 0 when none) and divergence from each remote's push state plus a walk
of the branch, shared by the three push gauges in one collection.

**Sandbox overlay refusals.** `agentfs.sandbox_overlay.refusals{reason}`
counts each change a sandbox made through the overlay that was refused
([guarantees](guarantees.md)), once, with `reason`
one of:
- `not_recordable`: a name the rules skip for that kind (a directory
  they could record nothing beneath, a recorded file moved to a
  skipped name);
- `kind`: a symlink, hard link or special file;
- `cross_device`: a directory move, answered `EXDEV`;
- `hidden`: the source, or an entry at the target, is hidden;
- `rules_error`: the rules could not decide (`EIO`);
- `ownership`: an owner, group, set-id or sticky-bit change;
- `xattr`: an extended-attribute change.

Reads of hidden names are not counted: a hidden name answers like a
missing one. A steady count usually means a sandbox's tool works in a
way the overlay does not offer
([guarantees](guarantees.md#the-sandbox-overlay)).

### The volume lock

A tree volume has one lock: every recorded call and every lookup in every
view of the volume takes it ([trees](trees.md#recording-and-durability)).
`mount` and `host` export how long it is held, by kind of work, and how
long callers wait to take it. The same figures are in the
`--metrics-output` file, under `stages`: `lock_hold.<kind>` and
`lock_wait`, each with its `count`, `nanos` and `max_nanos`
([configuration](configuration.md)). A wait is counted as its caller takes
the lock, and a hold before its lock is let go, so the file, which is read
in a hold, shows exactly one `lock_wait` more than `actor_lock` holds.

A hold's time is split between the kinds of work that ran in it. A kind's
time is its own: work of one kind run inside another (catching up with
history inside a close) counts to the inner kind only. Every hold is one
`other` hold, whose time is what no other kind claimed. The kinds:

| `kind` | The work |
|---|---|
| `compaction` | The actor's walk onto the frames a compaction carried, at a built event. The compaction itself runs on history's compactor and holds no call ([trees](trees.md#the-journal)); its time is the `compaction` stage |
| `catch_up` | Moving the saved trees onto history's built point, at a step or a built event |
| `drops` | Dropping a map or shape under the lock. It reads zero: what catching up lets go is dropped on the volume's `tree-drops` thread, off the lock ([trees](trees.md#history-trails-the-files)) |
| `close` | A close's first half and its land, a close decided under the lock, and pending closes saved again |
| `take` | A take's inputs, the entries it leaves waiting, and its land |
| `fork_copy` | A fork's step, its untracked area's copy included |
| `page_image` | A page fill or writeback building a file's image from every live open's calls, and the library's one-hold `TreeActor::write_open` (the CLI and tests) folding a client's pending saves of the file onto the saved bytes. A view's open folds them with the lock released, so it holds no `page_image` |
| `other` | Everything else: the call's own work |

Two more waits stall a request without the lock. A call that starts new
work waits at the lag gate while history trails
([trees](trees.md#history-trails-the-files)); each wait is counted from
the call held to the event that admits it, under the first `cause` that
held it: `overlay` (the tree's overlay is over its limit) or `lag` (the
lag limit). In the metrics file these are `gate_wait.<cause>`. And a tree
view answers its FUSE requests on one thread, so a request waits behind
every earlier one of that view: each request is timed from the handler's
start to its return, by `op`, which is how long it held that thread. A
reply that waits for the lag gate or the disk is sent later from another
thread, and that wait is not in the request's time:
`agentfs.request.duration` is the request until its reply is sent, wherever
that happens, so an `fsync` there includes the disk. Neither includes the
time a request waited for the view's thread before its handler began. In the
metrics file these are
`requests.<op>`, each with `count`, `nanos`, `max_nanos` and `buckets`,
where `buckets[i]` counts the requests under 2^`i` µs (the last, every
longer one).

The longest values are kept since the process started, so a longest
share or wait belongs to the whole run; compare two collections of the
counters for an interval. `ci/trees-figures.py` reports these per workload
([performance](performance.md#tree-views-release-build)).

### The stages

`agentfs.stage.*` export what the `--metrics-output` file has under
`stages` for the work of the actor and of history: `journal_append`,
`journal_fsync`, `compaction`, `align`, `objects`, `ref_copy`, `checkout`,
`queue_plan`, `snapshot_read`, `judge`, `sync_merge`, `prior_decisions`,
`event_owners` and `repack`. A stage may enclose another (`queue_plan`
encloses `snapshot_read` and `sync_merge`; `journal_append` encloses
`journal_fsync`), so the stages do not add up to the wall clock. A run
counts when it ends: while a long one is under way its stage stands still,
and `agentfs.object.writes`, `agentfs.history.unbuilt_age` and
`agentfs.host.step_age` are what move.

### What git costs

`agentfs.git.runs`, `.time`, `.cpu_time` and `.written` split a tree
volume's `git` programs by `command`: `fast-import` (the builder's pack of
each batch), `pack-objects`, `multi-pack-index write` and `multi-pack-index
expire` (the repack), `push`, `fetch` and `ls-remote` (its remotes),
`cat-file`, `diff`, `log` and `rev-list`, and `other` for the rest. Each
program counts once it has ended and been waited for, with what the programs
it started itself used, so a `push` includes its transport's. A command that
never ran reads 0.

Processor time and bytes are the kernel's own accounts of the process. Bytes
count what a program made the page cache write: a write to a filesystem in
memory is none, and one its disk's filesystem adds (a journal, a copied
block) is not seen. `agentfs.process.written` is the same account for the
whole process, so what it holds above the sum of `agentfs.git.written` is
agentfs's own writes: the journal, checkouts and the untracked area. A
program's peak memory is not reported: the kernel's figure starts at the
memory of the process that started it.

`agentfs.store.size` sums the files listed now, which can be less than the
disk holds: a deleted pack or journal segment that something still has open
keeps its space until it is let go, at the latest at the volume's stop.
Loose objects, a pack being written, the untracked areas and the remotes'
repositories are not in it. Compare it with the filesystem's own usage.

### A host's phase and step

A remote-backed volume's host ([csi](csi.md)) that waits prints nothing
while it waits. `agentfs.host.step_age{step}` names what it waits for, with
one point for each thing it waits for at once:

| `step` | The host waits for |
|---|---|
| `confirm` | its home, to confirm after a restart that the line is still this host's; a serving host serves meanwhile |
| `read`, `take`, `send`, `judge`, `reach`, `fetch_history`, `stage`, `release`, `save_fenced` | its home: the read or write of that name, its retry's delay included |
| `lay_out`, `reopen` | its own disk: the cache laid out, or a kept one opened |
| `run_patches` | the patch queue's run, every landing in it |
| `open_views`, `close_views` | its views: `close_views` lasts until every view's mount is gone and the volume has drained |
| `build_journal` | history, to build every record appended: before a lay-out's stage or a fenced save, and once a leaving cache's views closed |

A serving host with nothing to write to its home waits for no step. Each change
of phase, or of why a leaving cache waits, also writes `tree HomePhase:
<volume>: <phase>[, waiting: <blocked>]` to stderr.

### Pending saves

A tree view answers a release before the file's save lands; its save worker
lands it ([trees](trees.md#pending-saves)). The `--metrics-output` file has three
keys for them, beside `history`:

| Key | What |
|---|---|
| `pending_saves` | Saves begun and not landed: being decided, queued behind an earlier save of the same file, or failed and awaiting a retry |
| `oldest_pending_save_ns` | The age of the oldest of them, in nanoseconds; 0 with none. A save worker that hangs shows here, since no timer fails a slow save |
| `failed_saves` | Saves whose decision or land failed, or that were dropped unfinished, since the volume opened. Each also writes `tree SaveFailed` to stderr |

### Failed takes

A queue take that fails stays queued and is tried again at each built event
([trees](trees.md#takes)). The `--metrics-output` file has two keys for them:

| Key | What |
|---|---|
| `failed_takes` | Takes whose decision or land failed since the volume opened, each attempt counted |
| `failing_takes` | Trees with a queue entry whose last take failed and that is still queued; `tree TakeFailed` on stderr names the entry |

### The files bridge

`agentfs-bridge` ([bridge.md](bridge.md)) exports its own instruments, as
the service `agentfs-bridge`, over OTLP http/protobuf when an
`OTEL_EXPORTER_OTLP_ENDPOINT` is set. Each gauge is set at every cycle.

| Metric | Type | Use |
|---|---|---|
| `agentfs.bridge.requests` | gauge, by `state` | Requests the bridge follows, by their state (every state, 0 when none) |
| `agentfs.bridge.oldest_approved_seconds` | gauge (s) | How long the earliest approval not yet landed has waited; 0 when none |
| `agentfs.bridge.projection_lag_seconds` | gauge (s) | How long the volume's root has moved without a projection on the files branch; 0 when shown |
| `agentfs.bridge.checks` | counter, by `result` | Checks run: `pass`, `fail` |
| `agentfs.bridge.live_verdicts` | counter, by `verdict` | Verdicts read of the bridge's live patches: `landed`, a held reason (`moved`, ...), `skipped`, `duplicate`, `waiting` |
| `agentfs.bridge.moved_in_a_row` | gauge | The bridge's patches held `moved` in a row |
| `agentfs.bridge.forge_reads` | counter, by `answer` | Forge API requests: `ok`, `not_modified` (an ETag's 304, which costs no rate limit), `not_found`, `refused`, `error` |
| `agentfs.bridge.forge_skew_seconds` | gauge (s) | The forge's clock less the bridge's, from its `Date` header |
| `agentfs.bridge.reviews_refused` | counter, by `reason` | Approval rule refusals, by the rule's reason (`by_author`, `by_app`, `not_at_head`, ...) |
| `agentfs.bridge.canary` | gauge, by `result` | 1 at the last canary's result: `closed`, `open`, `failed` |
| `agentfs.bridge.volume_unreadable` | gauge | 1 while the volume's refs or its PersistentVolume cannot be read |
| `agentfs.bridge.forge_unreachable` | gauge | 1 while the forge's API cannot be read |
| `agentfs.bridge.files_branch_diverged` | gauge | 1 while the files branch has moved under a projection's lease |

## Spans

Spans `agentfs.record` (trigger, inputs, caller uid and pid, the
sequence number when journaled, paths skipped), `agentfs.commit` (first and
last sequence numbers, records, paths refused, the commit id or
`agentfs.commit.empty`) and `agentfs.push` (remote, previous and new head,
outcome, on failure the reason, the stage and any diverged ref, and when
the backlog references LFS objects `agentfs.lfs.objects`,
`agentfs.lfs.uploaded` and `agentfs.lfs.bytes`). Each span is
current while its operation runs, so alarm logs raised inside it carry its
trace. Record and commit spans are not linked; they correlate through the
sequence numbers. `agentfs.patch` covers one patch at mount (inbox number,
patch oid, outcome, the commit or the block reason); a push to the
patch remote carries the queue push's result as `agentfs.push.queue`
(`pushed`, `failed`, or `branch_not_ours`: nothing written).
`agentfs.fork.finish` covers writing a fork's change and finish commit,
once (`agentfs.fork`, `agentfs.fork.change` when there is one,
`agentfs.fork.unrecorded`), and `agentfs.fork.publish` one publish call
(`agentfs.fork`, `agentfs.remote`, `agentfs.fork.publish.outcome`:
`published`, `pending` or `refused`, and `agentfs.fork.refused.reason`),
with its `agentfs.push` spans inside it. `agentfs fork finish`
exports like `push`.

## Logs

A structured log record for every alarm condition, and at INFO
for a fork's lifecycle (`ForkFinished`, `ForkPublished`, `ForkAbandoned`:
`Event::is_logged`): the event name
(`agentfs.path_refused`, `agentfs.push_failed`, ...), WARN for a refused
path, a failed patch fetch, an ignored patch, a deferred patch queue, an
identity fallback and a limited push, and ERROR for every other alarm, the event's message as the body and its fields
(path, reason, remote, kind, heads, ...) as attributes; a push failure
carries its stage as `agentfs.push.stage`.

A tree volume's patch queue logs on stderr, not as alarms
([patches](patches.md#telemetry)): `tree PatchHeld: patch=<n> tip=<t>
reason=<r>[ paths=<p,...>]` for each patch held, `tree PatchBlocked:
patch=<n> reason=gap|failed[: <why>]` when a run stops (and `tree
PatchBlocked: the queue did not run: <why>` at a boot whose run could not
start), `tree PatchFetchFailed: remote=<r>: <why>` for a failed
fetch, and `tree PatchFetchLeft` for a fetch still running when a stop
stopped waiting for it. A live patch's take logs `tree LivePatch: patch=<n> tip=<t>
landed at=<c>` or `tree LivePatch: patch=<n> tip=<t> held moved
head=<h>` (a superseded tip, whose number landed at another tip, logs
only `tree LivePatchSuperseded` and is not counted), a live run that
stops at an at-start patch `tree PatchWaiting:
patch=<n> behind=<m> reason=at_start`, a patch remote that offers no ref
watch `tree PatchWatch: remote=<r>: <why>: its live patches land at the
next start`, once, and a failed watch request `tree PatchWatchFailed:
remote=<r>: <why>; asked again in <n>s`
([remotes](remotes.md#ref-watch)). The gauges above carry the counts.

## Events

The engine reports alarm conditions as events to a sink
(`agentfs_core::events::EventSink`). The telemetry layer wraps the
process's sink once (`Telemetry::sink`), turning events into the counters
and logs above; the CLI also prints alarms to stderr.

| Event | Raised when |
|---|---|
| `PathRefused` | A path fails the checks for what agentfs records (size limits, fsck rules, a `.git` component), at record or commit time, with the reason's label (for example `blob_too_large`, `lfs_object_too_large`, `max_size`) |
| `RecordFailed` | The synchronous step fails |
| `CommitFailed` | Turning records into a commit fails; the records stay journaled and are retried |
| `ReconcileFailed` | Reconciling a moved directory failed 5 times over at least 30 s, with both paths and the error: the move is committed as journaled, and files beneath the destination that recording the tree would have added, dropped or recorded again differ from the tree until each changes again or is recorded with `agentfs record` |
| `PushFailed` | A push attempt fails, with the remote, the kind (`unreachable`, `auth`, `untrusted_host`, `non_fast_forward`, `refused`, `local`, `too_large`), the stage (`git`, or `lfs` when uploading LFS objects failed and no ref was pushed; `too_large` at stage `lfs` is an object over the remote's `agentfsMaxLfsObjectSize`), the head, the last pushed commit, the consecutive failure count and the next retry; stage `queue` for the patch remote's status, applied and inbox refs, which never counts against the branch |
| `Diverged` | The local head was saved under a diverged ref |
| `StartBranchMoved` | A started volume's start branch holds commits it does not have: the start remote, the branch, the pinned commit and the tip, at every push to the start remote while it holds; an error, like `Diverged`; log event `agentfs.start_branch_moved` with `agentfs.remote`, `agentfs.start.ref`, `agentfs.start.pinned`, `agentfs.start.tip` |
| `PushLimited` | A push sent only part of the backlog because it was over the remote's `agentfsMaxPushSize`: the commit pushed, the head, the limit and the first-parent commits left; the next step follows at once; a warning |
| `RemoteMisconfigured` | A `[remote "<name>"]` section is invalid, so that remote is left out; raised when a volume opens and by `agentfs push` |
| `RepackFailed` | The periodic `git repack` failed, or refreshing the object database after it; tried again an interval later |
| `PushSucceeded` | A push attempt succeeded, including one with nothing new (not an alarm; sinks filter) |
| `PatchBlocked` | A patch could not be applied at mount: the inbox number, the patch, the reason and the queue depth; inbox 0 with reason `failed` when the queue could not run at all; the volume mounts anyway |
| `PatchHeld` | A patch was set aside whole, held (the reason) or not judged (the rule), while the queue went on: the inbox number, the patch, the verdict, the reason and the message; raised at every run it stays so |
| `PatchRuleFailed` | The acceptance rule could not judge a patch: the inbox number, the rule and why (a hook that did not start, failed, or ran out of `agentfs.patchAcceptTimeout`); the patch is not judged |
| `PatchFetchFailed` | Fetching the inbox from the patch remote failed or timed out; the queue runs with what was already fetched |
| `NotifyFailed` | Telling the integrator of the patch queue's verdict changes failed: the method (`hook`, the `patch-notify` hook; `webhook`, `agentfs.patchNotifyUrl`) and why; the same changes are sent again at the next queue run or apply |
| `PatchQueueDeferred` | A start did not land the patch queue because a workload may be attached: the reason (`unclean_stop`, `stale_mount`, `fronts_running`, `workload_attached`) and the patches queued; raised at each such start while any is queued; the queue was judged instead, and the patches land at the next start with nothing attached; a warning |
| `PatchIgnored` | An inbox entry the queue never applies: `stale` (at or below the last applied number, with another commit; deleted on the remote by the queue push) or `malformed`; a warning |
| `PatchApplied` | A patch was applied as a commit (not an alarm; sinks filter) |
| `PatchDuplicate` | A queued patch commit was already applied under an earlier inbox number, so it was consumed with a marker commit and not applied again (not an alarm) |
| `ForkFinished` | A fork wrote its finish commit, with the fork and its change (none when nothing changed); once (not an alarm, logged at INFO) |
| `ForkPublished` | A fork's fork remote holds its change and finish refs at exactly their ids: the fork and the remote; once, when the published mark is written (not an alarm, logged at INFO) |
| `ForkRefused` | A fork's fork remote refuses its publish for good: the fork, the remote, the reason (`another_writer`, `too_large`, `rejected`, `remote_gone`, `unsafe`) and the remote's message; once, when the refusal is recorded; nothing retries it until `agentfs fork finish --retry` ([fork-refused.md](runbooks/fork-refused.md)) |
| `ForkParentFinished` | A fork of a fork finished after its parent had, so its change could not roll up into the parent's queue and was published as a top-level fork's, at `refs/agentfs/<fork>/change`: the fork and its parent; once, before the published mark, which records it; again only at the next publish after a crash between the alarm and the mark, which leaves the fork finished. Nothing is lost and nothing lands it ([runbook](runbooks/patch-queue.md#9-forks-of-forks)) |
| `ForkInboxNotCarried` | A fork published to its fork remote, and its inbox there holds entries its finished history did not land, most often a fork of it that finished after its last mount: the fork, the remote and the inbox numbers; when the fork is published. Its change does not carry them and nothing lands them ([runbook](runbooks/patch-queue.md#9-forks-of-forks)) |
| `ForkAbandoned` | An operator abandoned a fork on record, with the reason (not an alarm, logged at INFO) |
| `HistoryServiceUnavailable` | A front's request to the history service failed (unreachable, timed out, lost or refused) after it last succeeded: raised once per outage; boundaries fail with `EIO` until it is back |
| `HistoryServiceRestored` | A front's request succeeded again after `HistoryServiceUnavailable` (not an alarm; sinks filter, the CLI prints it) |
| `IdentityFallback` | The history service could not render a journaled front origin's committer (the identity templates changed across a restart); that pod's records are committed with the service's own committer, keeping the pod trailers; once per pod |

A sink is called from the synchronous step, on the FUSE threads, so it must
never block. Backlog gauges (`unpushed_commits`, `oldest_unpushed_age`) come
from each remote's push state, not from events.

A sink is called from the synchronous step, on the FUSE threads, so it never
blocks. Backlog gauges (`unpushed_commits`, `oldest_unpushed_age`) come
from each remote's push state, not from events.

## Export

The binary reads the standard `OTEL_*` variables. A signal is
exported only when an OTLP endpoint is set for it
(`OTEL_EXPORTER_OTLP_<SIGNAL>_ENDPOINT`, else `OTEL_EXPORTER_OTLP_ENDPOINT`);
with none, with `OTEL_SDK_DISABLED=true`, or with
`OTEL_<SIGNAL>_EXPORTER=none`, telemetry is a no-op and nothing is built.
Each signal goes over the protocol `OTEL_EXPORTER_OTLP_<SIGNAL>_PROTOCOL`,
else `OTEL_EXPORTER_OTLP_PROTOCOL`, names: `http/protobuf` (the default),
`http/json`, or `grpc`. The HTTP exporters use a blocking client on the
SDK's batch threads; the gRPC exporter (tonic) needs a tokio runtime, so a
one-worker runtime (`agentfs-otlp`) is started only when a signal uses gRPC,
and the batch threads drive each export to completion on it. Headers
(`OTEL_EXPORTER_OTLP_HEADERS`) go out as HTTP headers or gRPC metadata, so
a bearer token is `Authorization=Bearer%20<token>`.

### TLS to the collector

(`https://` endpoints) is the `otlp-tls` cargo
feature, built into the image: rustls on ring for both transports (no
OpenSSL, no aws-lc; `ci/check-deps.sh` checks each feature set). A CA bundle
(`OTEL_EXPORTER_OTLP_CERTIFICATE`, per signal or general) is the only trust
when set, so a private collector CA is pinned; unset, the system store is
used. A client certificate and key (`OTEL_EXPORTER_OTLP_CLIENT_CERTIFICATE`,
`..._CLIENT_KEY`), set together, give mutual TLS; one without the other is a
misconfiguration. Every file is read and parsed when the exporter is built,
so a bad file turns its signal off with a warning naming it at start rather
than failing every export; rotating a certificate takes a restart. For the
HTTP exporters agentfs builds its own blocking client with that rustls
configuration and so applies `OTEL_EXPORTER_OTLP_TIMEOUT` itself; the gRPC
exporter gets tonic's TLS settings from the same files. Without the feature
an `https` endpoint is reported as needing it.

An unknown protocol, an `https` endpoint in a build without `otlp-tls`, an
`OTEL_EXPORTER_OTLP_TIMEOUT` that is not a number of milliseconds (checked
for every endpoint), or TLS settings that cannot be used are reported
with a warning and that
signal stays off: a
telemetry misconfiguration never stops a command, in keeping with telemetry
never affecting the filesystem. Telemetry is flushed at exit, waiting at
most 5 seconds.

## Alarms

Alarms are alert rules on these metrics in the consumer's monitoring stack.
agentfs emits the signals; it does not page anyone itself. Example rules
ship in `deploy/alerts`, as a Prometheus rules file and a generated
`PrometheusRule`, each alert linking its runbook
([deployment.md](deployment.md#alerts)). They name the metrics as
Prometheus's default OTLP translation does (`agentfs.record.failures` is
`agentfs_record_failures_total`, `service.instance.id` is `instance`), and
each counter rule also matches a counter's first sample, since a counter
appears at its first count and `increase()` alone needs two. Under the
CSI driver one `instance` (the node plugin's pod) runs every volume on
its node, each in its own `agentfs host`, so there `agentfs.volume` must be
promoted to the label `agentfs_volume`, and the rules join a volume's
series on it. The
`alerts` workflow runs promtool's checks and unit tests on them and
checks them against the binary's metrics in a real Prometheus. The CSI driver
reports failed calls through the kubelet's events on the pod (FailedMount
with the call's error) and the provisioner's on the claim and PV
(ProvisioningFailed, VolumeFailedDelete); it emits no Events of its own,
having no API access. A PV the driver will not delete (a recording-format
volume) stays `Released`: kube-state-metrics'
`kube_persistentvolume_status_phase` can alert on it.

## Alerts

Example Prometheus alert rules on these metrics, each linking its
runbook, are in [`deploy/alerts`](../deploy/alerts), as a rules file and a
`PrometheusRule` ([deployment.md](deployment.md#alerts)); the CSI chart
installs them with `alerts.enabled=true` ([helm.md](helm.md#3-values)).

One of them, `AgentfsNotBuilt`, is for tree volumes: it warns, at once
and for as long as the setting stays, while `agentfs_not_built` counts a
configured operator setting whose capability tree volumes do not build
in full yet, labelled by `capability` (`alarms` for each mirrored remote,
until tree volumes' push alarms are built); it links
[Operator settings](trees.md#operator-settings). The `alerts` workflow
causes it from a real tree mount whose settings name a remote.
`AgentfsHomeUnsettled` is for remote-backed volumes: it is critical once
`agentfs_home_unsettled_age_seconds` has been over 15 minutes for 5
minutes, and links [stuck-pushes.md](runbooks/stuck-pushes.md#homes); the
workflow checks its metric from a real `agentfs host` whose home refuses
its stop's push, and promtool's unit tests its threshold. So are
`AgentfsHomeFencedSaves` (critical, at the first count of
`agentfs_home_fenced_saves_total`; links
[divergence.md](runbooks/divergence.md#a-dead-nodes-tail)),
`AgentfsHomeStopRefused` (warning, at the first count of
`agentfs_home_stops_refused_total`) and `AgentfsHomeForksLeft` (warning,
while `agentfs_home_forks_left` is above zero), both linking
[stuck-pushes.md](runbooks/stuck-pushes.md#homes): the workflow checks
that the same host exports their metrics, and promtool's unit tests check
when they fire. `AgentfsRemoteDropped` (warning, while
`agentfs_remote_dropped` is above zero) is for a CSI volume's host started
without a mirror it could not read, labelled with the volume, the remote
and the refusal's kind, and links
[remote-objects.md](runbooks/remote-objects.md#a-mirror-dropped-at-a-start):
the workflow checks that a host given `--dropped-remote` exports it, and
promtool's unit tests check when it fires. The other
rules but `AgentfsTelemetryExportFailing` are on the recording engine's
metrics, which no launcher emits any more; promtool's unit tests check
them.

The `agentfs-bridge` group is for the files bridge, each alert on one of
its gauges and linking its procedure in
[files-bridge.md](runbooks/files-bridge.md): `AgentfsBridgeApprovedNotLanded`,
`AgentfsBridgeProjectionLag`, `AgentfsBridgeMovedRepeatedly`,
`AgentfsBridgeVolumeUnreadable`, `AgentfsBridgeForgeUnreachable`,
`AgentfsBridgeForgeClockSkew`, `AgentfsBridgeFilesBranchDiverged` and
`AgentfsBridgeCheckSandboxOpen`. promtool's unit tests check when they
fire; the `alerts` workflow does not run a bridge.

`AgentfsGitServerDiskLow` is for the chart's git server, which exports no
metric of its own: it reads the kubelet's
`kubelet_volume_stats_available_bytes` over
`kubelet_volume_stats_capacity_bytes` for the server's claim
(`repos-agentfs-git-server-<n>`), warns once that has been under a tenth
for 10 minutes, and links [home-server.md](runbooks/home-server.md).
promtool's unit tests check that it fires only on that claim.
