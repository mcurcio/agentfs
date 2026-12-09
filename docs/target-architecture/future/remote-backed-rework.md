# Remote-backed volumes, reworked around one lease

**Design of the rework of remote-backed volumes (a volume whose history lives on a git remote, its home, while a
node holds only a cache of it). Slices S1a, S1b, S2, S9, S3a and S3b are built; S4 to S11 are not, and each has its
frozen page (section 13). The commit that lands the last slice deletes this page and moves the behaviour into [remotes](../../remotes.md#homes),
[csi](../../csi.md#15-remote-backed-volumes) and the library pages.** Layers: domain, system, module, and a frozen
page per slice. The owner approved this design and its slice plan on 2026-12-09 ("Approved"); his answers are in
[OWNER-GUIDANCE.md](../../../OWNER-GUIDANCE.md) (2026-12-07 to 2026-12-09). Everything not quoted is a design
choice.

The rework replaces the home protocol built so far (a `holder` ref beside `line`, libgit2 remotes beside the `git`
program, marker files and log-text waits) with five decisions, one per root cause found under the review of 19
findings:

1. **Rule L.** `line` is the one ref every write to a home moves, leased; the server's compare-and-swap is the lock.
2. **One phase record** per cache on a node, written by one writer and judged by one pure transition function.
3. **One transport,** the `git` program, for every tree-volume remote.
4. **The chart's git server is a full remote:** a home, a mirror, a patch remote, a published branch.
5. **One identity record** per volume, parsed by one function.

## 1. Requirements and guidance

| # | Statement | Source and kind |
|---|---|---|
| R1 | "a planned move waits until the git server has everything" | owner, 2026-12-07, **absolute requirement** |
| G1 | Each push to the home is atomic: "1. A" | owner, 2026-12-07, guidance |
| G2 | Serve only once the claim is on the home: "Q1. Wait" | owner, 2026-12-08, guidance |
| G3 | "Q2. Full history" | owner, 2026-12-08, guidance |
| G4 | One repository per volume on one server: "Q3. I meant (A)"; "https + one login-per-volume" | owner, 2026-12-08, guidance |
| G5 | A dead node's volume moves after the forced detach: "there is no reason to hold up the cluster" | owner, 2026-12-08, guidance |
| G6 | "We can keep the one key for now": stale writers are fenced by a lease the server checks | owner, 2026-12-08, guidance |
| G7 | "the CSI remote is a true remote and should be usable for all of the normal features"; rework around the root causes; the `git` program as the one transport | owner, 2026-12-08 and 2026-12-09, guidance |
| G8 | Hermes and its databases move under normal Kubernetes procedures; no node pinning; secrets between services are Kubernetes Secrets | owner, 2026-12-06 and 2026-12-08, guidance |
| Q1 | The chart's git server is one replica, on storage that can move, its outage in the runbooks: "1. No" (to high availability) | owner, 2026-12-09, guidance |
| Q2 | One producer login per volume: "2. Yes" | owner, 2026-12-09, guidance |
| Q3 | The recording engine keeps its libgit2 and SSH remotes inside `agentfs-core` until M9 deletes it: "A" | owner, 2026-12-09, guidance |

AGENTS.md principles 1, 5 ("Recording failures are the only failures that surface to the workload"), 6, 7 and 9 are
the background.

## 2. Facts the design rests on

Each was probed on git 2.47.3 with no system or global configuration; S1b turns each into a test of
`agentfs-transport`, so the probe scripts are not kept.

| | Fact |
|---|---|
| F1 | receive-pack checks each command's old value inside its ref transaction (`cannot lock ref ... expected`) |
| F2 | With `--atomic`, one failed command fails them all |
| F3 | A ref pushed at the value the server holds sends no command: no hook and no lock sees it. **This is the bug in the built protocol:** a stale holder's push that leaves `holder` as it was lands |
| F4 | A lease (`--force-with-lease`) is a force: a leased non-fast-forward lands with no hook objecting |
| F5 | A plain refspec in an `--atomic` push: the client refuses a non-fast-forward and sends nothing; the server compares and swaps from the advertised value |
| F6 | `receive.deny*` cover only `refs/heads/` |
| F7 | Only `pre-receive` sees every command of a push |
| F8 | `http.followRedirects=false` stops a redirect before a request reaches the target; a credential helper scoped to a URL is never asked for another |
| F9 | Kubernetes keys attachments by `driver^volumeHandle`, and force-detaches only a node unhealthy at that instant or tainted out-of-service |
| F10 | A push whose reply the client lost can land later; re-sending the same commit at the same lease lands it exactly once, in either order |
| F11 | A commit whose one parent is a `line` value fetched at depth 1 can be pushed, leased, from the shallow repository |
| F12 | A diverged save sent create-or-forward is forwarded by each later write; sent create-only, it refuses the next write whole |
| F13 | `receive.maxInputSize` bounds a whole push; set per location it bounds only that location |
| F14 | Default fsck refuses a `lines/` leaf of a `.gitattributes` and a directory named `.gitattributes`; ignoring every fsck id but `hasDotgit` lands them while `.git` stays refused |
| F15 | A ref lock left by a killed receive-pack refuses every later write (`File exists`), unlike a lost swap (`but expected`); once removed, the same pending lands |
| F16 | `git http-backend` names `REMOTE_USER` as the committer of each ref update; with `core.logAllRefUpdates=always` the reflog says which login moved `line` |
| D1 | A push held in `pre-receive` loses to one that lands meanwhile |
| D3 | A kept repository fetches only the difference |
| D5 | `REMOTE_USER` given to `git http-backend` reaches `pre-receive` |
| D6 | receive-pack's automatic maintenance may prune an old `line` commit; gc with alternates packs only local objects |
| D7 | A get-only `credential-store` helper answers its URL, refuses another, and survives a `reject` |
| E1 | A `pre-receive` hook reads the pushed objects with `git cat-file` in quarantine |
| E2 | git accepts `core.fsync=objects,reference` |
| E3 | git's text marks each refusal (`(stale info)`, `(non-fast-forward)`, `(atomic push failed)`, a hook's message, `File exists`, `but expected`); it names alarms only, never a verdict |

Not checked: GitHub's and GitLab's `atomic`, nginx itself (D5 and F16 used a CGI bridge), the askpass path.

## 3. The domain model

```
 Kubernetes attach-detach ──NodePublish──▶ CSI adapter ──Publish/Unpublish──▶ Volume (phase record)
                                                                               │ take / stage / release
 Patches (inbox, queue at mount) ──reads inbox──▶ home repository ◀──git──── Replication (Rule L, followers)
 Server admin (repositories, roles, logins) ──ensure / revoke / resolve──▶ home repository
```

| Context | Owns | Not its job |
|---|---|---|
| Volume | identity; a cache's phase; when a view opens or closes; the answer to NodeUnpublish | who holds the home (the line says); git |
| Replication | `line`, Rule L, the one pending, divergence saves, followers (mirrors, the published branch) | Kubernetes; when to start or stop; logins |
| Patches | the inbox's one judge (shared with `serve-git`), the queue at mount | the line |
| CSI adapter | Kubernetes events into host messages; "settled or not" from the record | writing the phase record; judging the line |
| Server admin | repositories, one role each; random logins, hashed, by generation; acceptance; resolving `fenced/*` and `diverged/*` for an operator | phases; which node holds |

**`line`** is the lock and the snapshot: one commit with the empty tree, its fields in trailers, under the volume's
prefix on the home.

```rust
pub struct LineCommit {           // replication::line; fields private, one constructor per kind
    volume: VolumeId,             // a line naming another id is refused at a take (I5)
    kind: LineKind,               // Create | Take | Stage | Release; Held after a take or a stage, else Released
    hold: Option<Label>,          // the pod uid holding; none only at create
    previous: Option<LineValue>,  // the value this one replaced
    from: Option<Label>,          // a take: the hold it replaced
    tips: Carried,                // root, rows, collisions, verify notes: the one `Carried`
}                                 // parents: the tips; a take's one parent is `previous` (F11)
pub struct LineValue(CommitId);   // THE fencing token; made only by the codec
pub struct TakeGrant(GrantKind);  // caps; minted from a Publish message or an operator's command
pub enum GrantKind { Attached { pod: Label }, Operator { from: Label } }
```

The line wins over every other record: `rows/volume`'s `VolumeStaged` is never read to judge it, and the published
branch is not a tip.

## 4. Rule L

**Rule L.** Every write to a home moves `line`, leased at the value its writer last landed, in one atomic push with
every tip it changes, each tip sent plain (F4, F5). The server then checks the lock on every write (F1, F2), and git
refuses a rewrite of any other ref (F5).

| Write | `line` becomes | Also in the push |
|---|---|---|
| create | `{create, released}` | every tip, created |
| take | `{take, hold B, held}`, same tips | from a held line whose value is not a take: `fenced/<A>/line` = that value, created |
| stage | `{stage, hold B, held}`, new tips | the tips that changed |
| release | `{release, hold B, released}` | the tips that changed |
| fenced save | not moved | `fenced/<self>/*`, create or forward |
| patch | not moved | `inbox/<n>`, judged by the inbox's one judge |

**One pending, re-sent until resolved.** Before a send the writer records `pending`, the new line value, durably in
its phase record. A write that does not report landed is judged by reading `line`, never by git's text: equal to
`pending`, landed; equal to the pending's `previous`, not landed, and the same pending is sent again with its other
refs re-derived from a fresh listing; anything else, overtaken. No new pending is built while one is unresolved, so
a push that lands late is the one awaited (F10).

**Overtaken** is judged by content. A cache with no view open, its journal built, whose every tip the fetched `line`
reaches, has lost nothing and settles; otherwise it is fenced and saves under `fenced/<self>/*` what the home lacks.
No start adopts a line because it names its hold.

**A take** needs a `TakeGrant`. From `released`, any grant. From `held` by A: an `Attached` grant (A's node was
detached, normally or forced, F9) or an `Operator` grant naming A. B reads `line` at depth 1, takes (F11), then
fetches full history (G3) before serving.

**Divergence.** A write compares each tip's ref on the home with the line's tips. A ref another writer moved keeps
its value; the writer's value goes to `diverged/<ref>/<found>`, create or forward, so later writes forward the same
save (F12); `line` still moves and `PushDiverged` is raised. A divergence alarms; it never blocks a write or a settle.

**Followers.** Mirrors and the published branch are fed only landed values, after the line, each in a push of its
own (create or forward). A refusal or a divergence there alarms and never holds a stop.

Two alternatives were weighed: a `holder` ref plus a fresh holder commit on each push (two refs read for one
question, and a request-then-grant that both writers lease at one value), and a server hook that checks the holder
(works only where hooks run, so not on any remote: principle 6). The chart's server keeps a hook as defence in
depth (F7).

## 5. The phase of one cache on one node

The phase record, `phase.json`, lives beside the cache. Its one writer is the host holding the cache's lock. The
transition function `phase::step` is pure, in `agentfs-volume`, and tested over every pair.

| From | Event | To |
|---|---|---|
| none, or `Settled` here | Publish, with a grant | `LayingOut` (from `Settled`: an incremental fetch) |
| `LayingOut` | laid out, patches run, stage landed, view open | `Serving` |
| `LayingOut` | overtaken; or unpublished with no take landed or pending | `Settled` |
| `LayingOut` | unpublished after a take landed, no write pending | `Leaving` |
| `LayingOut` | unpublished, a take or stage pending | `LayingOut`, `Aborted` |
| `Serving` | Unpublish, no write pending | `Leaving` |
| `Serving` | Unpublish, a write pending | `Serving`, `Aborted` |
| `Serving` | overtaken (the view is open) | `Fenced` |
| `Leaving` | release landed, its tips the cache's; or overtaken, built, and the line reaches every cache tip | `Settled` |
| `Leaving` | overtaken, and unbuilt or the home lacks a cache tip | `Fenced` |
| `Fenced` | view closed and every recorded change saved | `Removing` |
| `Settled` | evicted (at once while no cache is kept) | `Removing` |

```rust
pub enum Phase {                               // contracts::phase; absent: no cache on this node
    LayingOut { pod: Label, line: Option<LineValue>, pending: Option<LineValue> }, // line: the take landed
    Serving   { hold: Label, line: LineValue, pending: Option<LineValue> },
    Leaving   { hold: Label, line: LineValue, pending: Option<LineValue>, blocked: Option<Blocked> },
    Settled   { line: Option<LineValue> },     // holds nothing the home lacks
    Fenced    { hold: Label, view_open: bool, saved: bool },
    Removing,
}                                              // every record: created and changed (at, node, pid, by)
```

| Phase | NodeUnpublish answers |
|---|---|
| `Serving`, `Leaving`, `LayingOut` with a take landed or pending | `Aborted` until `Settled` (R1) |
| `Fenced` | `Aborted` until its view is closed and every recorded change is saved under `fenced/` (R1) |
| `LayingOut` with no take, `Settled`, `Removing`, absent | OK |

- **One pending, so `Leaving`'s is its release.** An Unpublish while a take or a stage is pending answers `Aborted`
  and the cache stays where it is; the kubelet's next NodeUnpublish, after the write resolves, moves it to `Leaving`.
- **Restart** resumes from the record and resolves `pending`; a `LayingOut` with no take landed settles: no take is
  ever resumed from disk. **Publish while leaving** waits for `Settled`; the kubelet retries.
- **Fenced keeps recording** (principle 5): each new record is saved under `fenced/<self>/`.
- **Leaving waits on events** (built, a fork ended, the pending resolved); only a failing home backs off.
- **Durability before send**: only durable objects are sent; a cache lacking a line value it recorded alarms and
  refuses to write.
- **Until the kept cache (S8) exists,** `Settled` goes straight to `Removing` and every start lays out in full.

## 6. One transport: the `git` program

The `git` program serves every tree-volume remote, with leases, `--atomic` and receive-pack on local paths too.
libgit2's local transport neither compares and swaps nor asks for `atomic`, and two transports kept two sets of
credential, TLS, proxy and SSH rules equal by hand. The cost is a child process per call and `openssh-client` in the
image.

- `GitProgram` starts git through `agentfs_git::git_cli::command` (an empty environment, no system or global
  configuration): `protocol.allow` for `file`, `https`, `http`, `ssh` only; `http.followRedirects=false` (F8); stall
  limits; the CA file and proxy per URL. A login over `http://` is refused when the remote is bound.
- **The login** reaches git only through `credential.<url>.helper`, scoped to the remote's URL (`useHttpPath`): a
  get-only wrapper around git's own `credential-store`, reading a 0400 file (D7). `http.extraHeader` is gone.
- **SSH** is OpenSSH through `GIT_SSH_COMMAND`: `-F /dev/null`, agentfs's known hosts only, strict host key checking,
  no agent unless configured, timeouts; host certificates by `@cert-authority`; a passphrase by
  `SSH_ASKPASS_REQUIRE=force`.
- **Children** run in their own process group; a waiting thread reports each exit as an event. The stop cancels a
  push not yet started; a started push to a network remote is killed with its group, and one to a path remote runs to
  its end, so it leaves no ref lock. A stale lock gets the label `RefLocked` (F15) and its own alarm,
  `AgentfsHomeRefLocked`, naming the runbook.
- **The recording engine** keeps its libgit2 and SSH code inside `agentfs-core` until M9 deletes it (Q3). Until
  then there are two transports.

## 7. The chart's git server as a full remote

Each repository on the chart's server has one **role**, set by server admin when it makes it. Each login is a user
`<id>-<kind>.<generation>` in the repository's nginx login file; nginx passes `REMOTE_USER` to `pre-receive`, which
is `agentfs server-hook pre-receive` (the git-server image carries the binary) and refuses a push without it.

| Role / login | `pre-receive` admits (all else refused; nothing deleted) |
|---|---|
| home / writer | `admit::home`: each changed tip equals the new line's tip (collisions create-only); `line`'s `previous` is its old value; `fenced/<hold>/*` and `diverged/*` create or forward |
| plain / writer | `admit::plain`: refs under the prefix and the published branch, create or forward; `diverged/*` create or forward |
| either / producer | `admit::inbox`: only `inbox/<n>`, judged by the inbox's one judge, reading verdicts from the line's tips |

- **Acceptance refuses only what agentfs never writes.** The writer's location has no pack or body bound (F13; the
  alarm `AgentfsGitServerDiskLow` guards the disk). The producer's location has its own login file, a body bound and
  `receive.maxInputSize`. fsck ignores every id but `hasDotgit` (F14); a test fails when the image's git differs from
  the version the list was taken from.
- **A stale ref lock** (F15) is removed at the server's start, before it serves: one replica (Q1), so no
  receive-pack runs then. On a path home an operator removes it (runbook).
- **Logins** are random 256-bit tokens. The Secret is the create's last write, its commit record, and is never read
  (RBAC cannot grant `get` on the dynamic `agentfs-home-<pv>` names; erratum 2026-12-09). Under the volume's start
  lock: a dry-run create (`dryRun=All`) probes the Secret, and one that exists is a finished create, answered OK
  with nothing touched; otherwise new logins, `revoke` (a failed attempt's hashes), `ensure` with the new hashes,
  `init`, then the Secret's create (`AlreadyExists` there is `INTERNAL`); a different hash is `LoginMismatch`. Each volume has a
  writer login and a producer login (Q2). NodePublish refuses a Secret whose user names another volume.
- **Rotation by generation:** both generations are valid until `finish`, which waits on the home (R1): `line`
  released or last moved by the new generation (F16), and no `fenced/*` unresolved.
- DeleteVolume revokes the volume's logins and keeps the repository (principle 7). Server admin removes a
  `fenced/*` or `diverged/*` ref only on an operator's request.
- **Patches.** A server-homed volume's patch remote may be its home: the queue at mount reads `inbox/*` while laying
  out; its verdict row moves with the stage.

## 8. The identity record

One volume-context key, `identity`, written by CreateVolume (or an operator's static PV), parsed by one function. The
CSI handle is the volume id for every volume: the `.home-` handle form goes.

```rust
pub struct ClaimIdentity {                  // contracts::identity
    pub version: u32,                       // 1
    pub volume: VolumeIdentity,             // id = UUIDv5(agentfs namespace, CSI request name)
    pub home: VolumeHome,                   // Node | Remote(RemoteName) | Server(ServerRepo)
    pub server_mirror: Option<ServerRepo>,  // the chart's server as a plain follower
}
pub struct ServerRepo { pub install: InstallId, pub path: ServerPath, pub role: Role } // <install>/<id>.git (G4)
pub fn parse(handle: &str, context: &BTreeMap<String, String>) -> Result<ClaimIdentity, IdentityError>;
```

An unknown version, a missing key or a handle that is not the id is an `IdentityError`.

## 9. The cache on the node and the plugin

```
<plugin root>/locks/<id>         one host or one evict at a time; never removed
<plugin root>/caches/<id>/
  phase.json                     the phase record; the last file removed
  fetch.git                      a lay-out's fetches, before state/ exists; removed once laid out
  state/                         the state area: every later fetch lands in its history repository; never pruned
  remotes/<name>.git             line commits only, borrowing fetch.git's objects, then state/'s; refs keep/line, keep/pending
```

The kept repository's alternates are safe because the borrowed store only grows. NodePublish sends `Publish`; while
the host lays out it answers `Unavailable` with the phase, and the kubelet's retry finds it serving. NodeUnpublish
sends `Unpublish` and answers from the reply. With no host running, the plugin reads the record: settled answers OK;
anything else starts a host with `--resume`. At plugin start every record not settled gets a host. End of input on
the host's channel keeps its meaning (the plugin's shutdown) and never releases a line.

## 10. Invariants and who enforces each

| Invariant | Enforced by |
|---|---|
| **I1. One writer on the line.** Each `line` value names the previous one, and only a take changes the hold | the server, at run time (F1, F2, F5); construction: no home write omits `line`, one pending at a time, a next value built only from a landed one; the chart's `pre-receive` (tips only with `line`); the model |
| **I2. Nothing reaches a follower the home did not take** | construction: followers are fed only landed values; a follower never holds a stop; the model |
| **I3. A planned stop never frees the node before the home holds everything** (R1) | construction: `Settled` only from a landed release whose tips equal the cache's, or an overtaken, built cache the line reaches; the NodeUnpublish table; pure transition tests, the model, a drain end to end with a live writer |
| **I4. Recording is never lost silently.** Every recorded commit is reached from `line`, `fenced/` or `diverged/`, or is in a cache not `Removing` | construction: `Removing` only from `Settled` or a closed, saved fence; `fenced/*` and `diverged/*` alarm until an operator resolves them. A dead node's unsaved tail is the one loss (G5) |
| **I5. A cache writes only to its identity's home, as its volume** | one parser (construction); a login names its volume, checked at NodePublish; a take refuses another id |
| **I6. Only a granted pod takes** | construction: `TakeGrant` minted only from a Publish message or an operator's command; Kubernetes' attach order (F9); one pod per claim; the model |

## 11. Verification

| Layer | What | Where |
|---|---|---|
| Protocol | I1 to I6 after every step, liveness, and the mutants below, on the real `git` | `agentfs-model`, module `home` |
| Conformance | the model's traces replayed on the real service and transport | `agentfs-conformance` |
| Pausing home | `pre-receive` waits on a FIFO (D1); a client killed mid-push (F10); a front that holds a push and its reply | the test crate `agentfs-test-home` |
| Every fact | F1 to F16, D1 to D7 each a test | `agentfs-transport`'s tests, `ci/` |
| Transitions | `step` over every pair; the NodeUnpublish table | `agentfs-volume` |
| Server | many under-limit blobs in one stage; tree history's awkward names; `.git` refused; a planted ref lock; a producer patch; rotation's finish | `ci/e2e-chart-server.sh` |
| Owner goal (G8) | Hermes on a server-homed claim with a live writer: drain, plugin restart, forced detach | `ci/e2e-hermes-kind.sh` |

**The model's world:** a bare home, N nodes with caches and phase records, two mirrors, a producer, and Kubernetes'
attach-detach (one attachment per handle, detach after an OK unpublish, forced detach only of an unhealthy node,
plugin restarts). Pushes are the real `git` program to a local path, each split into Send and Apply so any action
runs between; Lose drops the reply. Actions: Publish, Record, Build, Attempt, MirrorAttempt, Unpublish,
PluginRestart, Crash, PowerCut, Die, Return, ForcedDetach, OperatorWrite, ProducerPush, HomeDown, HomeUp.

**Mutants,** each of which must fail a check: lease the hold unchanged (the built protocol); feed a follower the
built point; resume a take from the record; take a held line without a grant; mint a new pending while one is
unresolved; unpublish OK at `Serving`; unpublish OK at `Fenced` before the save; remove a fence with its view open;
save a divergence create-only; settle with line tips short of the cache's; settle an overtaken leaving cache whose
journal is unbuilt.

**The ledger.** Rule L, the one pending and the NodeUnpublish table are design choices the owner approved with this
design (2026-12-09, "Approved"); S9 writes them to the [rules ledger](../rules-ledger.md) as `approved`, and R1 as
`owner`.

## 12. Slices

Few large slices, each green alone. Each owns every test, CI script, alert rule, manifest and tested doc row its
change breaks; a file passes from a slice to a later one, never between parallel ones. **Order:** S1a; **S1b ∥ S2 ∥
S9**; S3a; S3b; then milestone 2: **S4 ∥ S6**; **S5 ∥ S7**; **S8 ∥ S10**; S11. S8 and S10 wait for S5 and S7 because
S8 changes the host S10 replays and both need S6's transport; each pair's shared files have one owner (section 13,
"Milestone 2"). The tracer is two slices, package-depth first: S3a builds
the host of a cache in the service, beside the built protocol, which stays live, so every script and the plugin keep
working; S3b cuts the CLI, the plugin and the scripts over to it and deletes the built protocol. S3b crosses the
packages of the host protocol's two ends, the tracer's exception: the new requests and their consumers are one compile
unit. A docs slice per milestone (after S3b, S5, S7, S11) carries the prose pages and runbooks. Every slice has its
frozen page (section 13); milestone 2's interfaces, manifests and module rows are committed with its pages.

| Slice | Owns | Done when | Status |
|---|---|---|---|
| **S1a shared types** | `agentfs-contracts` (`remote`, `phase`, `replication::line`, `caps`); the skeletons of S1b's, S2's and S9's modules and the test crate `agentfs-test-home`; their rows in `docs/architecture.md`, `AGENTS.md`, `Dockerfile`; `Cargo.toml`, `Cargo.lock` | the codec round-trips; a take's parents are its `previous`; `PhaseRecord::settled` follows the table; no grant without a `Minter`; the workspace is green | built |
| **S1b lease on real git** | `crates/agentfs-replication`, `crates/agentfs-transport`, `agentfs-test-home` | Rule L, the one pending, overtaken by content, divergence, take from depth 1, create needs `atomic`, redirects and login scope, each proved on real git with its mutation | built |
| **S2 phase machine** | `crates/agentfs-volume`, `crates/agentfs-engine` | `step` decides every pair; the NodeUnpublish table; the record on disk survives a failpoint; the lock outlives the cache | built |
| **S9 model** | `crates/agentfs-model`, the rules ledger | I1 to I6 and liveness checked each step; the eleven mutants planted and red; the ledger green | built |
| **S3a tracer, the service half** | `HomeHost` in `agentfs-service`, beside the built protocol; the step's one change; `Prefix::fenced_line`; the engine's lay-out input; the "interface only" rows of `docs/architecture.md` | one remote-backed volume on a `file://` home through `HomeHost`: Publish, take, lay-out, stage, `phase.json`, Unpublish `Aborted`, release, OK, the cache removed; a stale writer refused under a paused push; a lost reply sent again; the built protocol untouched | built |
| **S3b tracer, the cutover** | the host protocol v3 and its two ends (`agentfs-cli`'s host, `agentfs-csi`'s node side), `init_on_home` on the lease, the home's telemetry, the deletion of the built protocol, and every CI script, alert rule, manifest and tested doc row that breaks | the same volume through the real `agentfs host` and the real plugin: Hello before any lay-out, NodePublish `UNAVAILABLE` then OK, NodeUnpublish `ABORTED` then OK; a plugin restart never publishes and never releases; the e2e scripts on the new layout | built |
| **S4 identity and logins** | contracts' `identity`, `VolumeHome::Server`; the CSI controller, attach, parameters and server admin; admission manifests; their e2e lines; `uuid`'s `v5` | one parser; a retried create keeps its id; a re-created claim gets a new repository; another volume's Secret refused; `ensure` mismatch; `revoke` keeps the repository | not built; page frozen |
| **S5 the server as a full remote** | `admit` in replication and patches; `server-hook`, `serve-git`; server admin's generations; the git-server image; the fsck list; the chart; `AgentfsGitServerDiskLow` | the hook refuses a tip without `line`, deletion, no user; producer only to the inbox; the writer unbounded; tree history's names land; `.git` refused; a lock removed at start; rotation's finish waits | not built; page frozen |
| **S6 one transport for tree remotes** | SSH and fetch in `GitProgram`; libgit2's tree remotes deleted; the mirror domain onto the new port; the patch queue's fetch from the home onto `GitProgram`; the image's `openssh-client` | host key checked before authentication; no `~/.ssh`; passphrase; stall; a path push runs to its end on a stop; a patch fetch from an `https` home reads its `agentfsCAInfo` (today the tree host's patch fetch goes through libgit2 and logs `PatchFetchFailed: ... the SSL certificate is invalid` on a private CA) | not built; page frozen |
| **S7 the recording engine keeps its own** | `agentfs-core` takes `remote_auth`, `claim`, the SSH transport and its test server, `failure`, `proxy`, the libgit2 half of `stop` and the build-feature check (Q3); `agentfs-git`'s libgit2 setup behind a default feature | `agentfs-transport` reaches no `git2` and no `russh` | not built; page frozen |
| **S8 cache kept across moves (may be cut)** | the kept cache, the service's reopen, the eviction watch and its RBAC | only the difference is fetched; the same line reopens; eviction removes the record last | not built; page frozen |
| **S10 conformance** | `agentfs-conformance`'s home replay; the model's `home::run`; `agentfs-test-home`'s held front; the planted corpus's `bytes_point_after` re-anchored | the model's regression seeds replayed on the service and `TestHome`, each to its end or a power cut that lost records; no stale anchor in the planted corpus | not built; page frozen |
| **S11 acceptance** | the Hermes job, workflows, runbooks' markers | Hermes on a server-homed class with a live writer survives a drain, a plugin restart and a forced detach | not built; page frozen |

**Deleted by the rework:** `holder` and `HolderRecord`; the `Home` port, `Taken`, `LinePushed`, `Outcome::{Held,
Fenced, LineMoved}`; `HomeMirror`; `HomeRemote` and its `extraHeader`; libgit2 remotes and russh on the tree side;
`decide_start` and `StartBlocked`; the `.laying-out` marker and `state.settled`; the log-text waits; the `.home-`
handle form; derived logins and the admin key; the shell `update` hook. **Migration: none**: the feature is
unreleased, and test clusters re-create their volumes.

## 13. Frozen pages

A frozen page is the exact surface a slice introduces or changes, its owned files, its tests with the mutation that
turns each red, and its land command. An implementer who finds a frozen signature wrong appends to
`.claude/errata.md` and stops: the change comes back through an erratum, never a local edit. Private items, test
helpers and the bodies are the implementer's.

**Rules for S1b, S2 and S9, which run at once in one checkout.** Each touches only its owned paths. None edits
`Cargo.toml`, `Cargo.lock`, `Dockerfile` or `docs/architecture.md`: S1a added every dependency and module row they
need, and S3a rewrites the rows' "interface only" words. A new module file beyond the skeletons needs a row, so new
code goes in the skeleton files or a `tests.rs` beside them (the module map does not list `tests.rs`); anything else
is an erratum. Format with `cargo fmt -p <own crate>`; `cargo fmt --all --check` may fail on a sibling's work in
progress. `agentfs-engine` builds `agentfs-transport`, which S1b changes: S1b keeps `agentfs-transport` compiling at
every save, and S2 retries a build that fails in a crate it does not own, never editing it. Each slice removes the
`#![allow(unused_variables, ...)]` its skeletons carry.

### S1a: shared types (landed)

Owned and landed: `crates/agentfs-contracts` (`remote.rs`, `phase.rs`, `replication/line.rs`, `caps.rs`), the
skeletons below, the crate `agentfs-test-home`, and their rows in `Cargo.toml`, `Cargo.lock`, `Dockerfile`,
`AGENTS.md` and `docs/architecture.md`. Its surface, as committed:

```rust
// agentfs_contracts::replication::line
pub struct LineValue(CommitId);              // Copy, Ord, serde as the commit's hex
impl LineValue { pub fn decoded(at: CommitId, message: &str) -> Result<(Self, LineCommit), NotALine>;
                 pub fn commit(&self) -> CommitId; }
pub enum LineKind { Create, Take, Stage, Release }   // fn as_str(self), fn state(self) -> LineState
pub enum LineState { Held, Released }
impl LineCommit {                            // fields private
    pub fn create(volume: VolumeId, tips: Carried) -> Self;
    pub fn take(volume: VolumeId, hold: Label, previous: LineValue, from: Option<Label>, tips: Carried) -> Self;
    pub fn stage(volume: VolumeId, hold: Label, previous: LineValue, tips: Carried) -> Self;
    pub fn release(volume: VolumeId, hold: Label, previous: LineValue, tips: Carried) -> Self;
    // volume(), kind(), state(), hold(), previous(), from(), tips()
}
pub struct LineSeen { pub value: LineValue, pub line: LineCommit }
pub struct PendingLine { pub line: LineCommit, pub value: LineValue }
pub struct NotALine(pub String);
pub fn encode(line: &LineCommit) -> String;  // subject `agentfs line <kind>`, then the trailers
pub fn decode(message: &str) -> Result<LineCommit, NotALine>;
pub fn parents(line: &LineCommit) -> Vec<CommitId>;  // a take: its previous alone (F11)

// agentfs_contracts::caps
pub struct TakeGrant(GrantKind);             // no serde; compile_fail doctest without a Minter
pub enum GrantKind { Attached { pod: Label }, Operator { from: Label } }
impl TakeGrant { pub fn attached(_: &PublishCap, pod: Label) -> Self;   // was `&Minter`: S3a's interface commit
                 pub fn operator(_: &Minter, from: Label) -> Self; pub fn kind(&self) -> &GrantKind; }
pub struct PublishCap(());                   // not Clone, no serde; compile_fail doctest without a Minter
impl PublishCap { pub fn mint(_: &Minter) -> Self; }

// agentfs_contracts::remote
pub enum AlarmLabel { Unreachable, Auth, UntrustedHost, Redirected, NoAtomic, SwapLost, NonFastForward,
                      AtomicFailed, HookRefused, RefLocked, TooLarge, Local }
pub enum Expect { Absent, Forward, Lease(LineValue) }
impl RefUpdate {                             // fields private: only `line` builds a lease
    pub fn create(name: RemoteRef, to: CommitId) -> Self;
    pub fn forward(name: RemoteRef, to: CommitId) -> Self;
    pub fn line(prefix: &Prefix, to: &LineValue, was: Option<&LineValue>) -> Self;
}
pub enum Depth { One, Full }
pub enum Pushed { Landed, NotLanded { label: AlarmLabel, message: String } }
pub enum RemoteFailure { NotSent { label: AlarmLabel, message: String },
                         Unknown { label: AlarmLabel, message: String }, Cancelled }
pub struct LocalFailure { pub message: String }
pub enum LineReadError { NotALine(NotALine), Local(LocalFailure) }
pub trait Remote {
    fn list(&mut self, patterns: &[&str]) -> Result<BTreeMap<String, CommitId>, RemoteFailure>;
    fn fetch(&mut self, refs: &[RemoteRef], depth: Depth) -> Result<(), RemoteFailure>;
    fn push(&mut self, updates: &[RefUpdate], atomic: bool) -> Result<Pushed, RemoteFailure>;
}
pub trait LineObjects {
    fn write_line(&mut self, line: &LineCommit) -> Result<LineValue, LocalFailure>; // durable on return
    fn read_line(&mut self, at: CommitId) -> Result<(LineValue, LineCommit), LineReadError>;
    fn reaches(&mut self, tip: CommitId, of: CommitId) -> Result<bool, LocalFailure>;
}

// agentfs_contracts::phase
pub enum Phase { /* section 5 */ }           // fn pending(&self) -> Option<&LineValue>; serde tag "kind"
pub enum Blocked { Building, ForksLive, HomeUnreachable, Refused }
pub enum Writer { Host, Evict, Operator }
pub struct PhaseStamp { pub at: UnixNanos, pub node: Label, pub pid: u32, pub by: Writer }
pub struct PhaseRecord { pub version: u32, pub volume: VolumeId, pub phase: Phase,
                         pub created: PhaseStamp, pub changed: PhaseStamp }
impl PhaseRecord { pub const VERSION: u32 = 1; pub fn settled(record: Option<&Self>) -> bool; }
pub enum Answer { Ok, Aborted(Option<Blocked>), Unavailable(Option<Blocked>) }
pub struct Recorded<T>(T);                   // fn get, fn into_inner; made only by PhaseStore's provided methods
pub enum StoreError { Io { message: String }, Unreadable { message: String }, OtherVolume { found: VolumeId },
                      NotPending, Line(LineReadError) }
pub trait PhaseStore {
    type Lock;
    fn read(&self) -> Result<Option<PhaseRecord>, StoreError>;
    fn write(&mut self, phase: Phase, by: Writer, lock: &Self::Lock) -> Result<PhaseRecord, StoreError>;
    fn record(&mut self, phase: Phase, pending: PendingLine, lock: &Self::Lock)
        -> Result<Recorded<PendingLine>, StoreError>;           // provided: refuses a phase not holding it
    fn recorded(&self, objects: &mut dyn LineObjects)
        -> Result<Option<Recorded<PendingLine>>, StoreError>;   // provided: a restart's pending, read back
}
pub struct LineSummary { pub value: LineValue, pub hold: Option<Label>, pub state: LineState } // fn of(&LineSeen)
pub enum WriteOutcome { Landed { line: LineValue, diverged: usize }, JudgeNext }
pub enum Judgment { Landed(LineValue), NotLanded, Overtaken { by: Option<Label> } }
```

Tests (each red under its mutation, checked once): `codec_round_trips_every_kind` (drop the `from` trailer);
`a_takes_one_parent_is_its_previous` (a take's parents are its tips); `decode_refuses_what_disagrees_with_the_kind`
(skip the state check); `settled_follows_the_unpublish_table` (a `LayingOut` whose take landed counts as settled);
`a_pending_line_is_recorded_only_with_its_phase` (drop `record`'s check); `only_the_line_is_leased` (build the
line's update as a plain forward); the `compile_fail` doctest on `TakeGrant` (make its field public). Pinned wire
forms: `the_message_is_pinned`, `the_record_is_pinned`.

### S1b: the lease on real git

Owns `crates/agentfs-replication`, `crates/agentfs-transport`, `crates/agentfs-test-home`. Writes the bodies of the
skeletons `agentfs-replication/src/lease.rs`, `agentfs-transport/src/program.rs` and `agentfs-test-home/src/lib.rs`;
the old `HomeMirror` and `HomeRemote` stay untouched until S3b deletes them.

```rust
// agentfs_replication (re-exported from the private module `lease`)
pub struct Landed { /* private */ }          // fn value(&self) -> &LineValue; fn line(&self) -> &LineCommit
pub enum WriteResult { Landed { line: Landed, diverged: Vec<Divergence> },
                       JudgeNext { label: AlarmLabel, message: String } }
pub enum Judged { Landed(Landed), NotLanded, Overtaken { by: Option<Label> } }
pub enum CreateRefused { NoAtomic, OtherVolume { found: VolumeId }, Unmarked, Remote(RemoteFailure), Local(LocalFailure) }
pub enum TakeRefused { NotGranted { held_by: Label }, OtherPod { granted: Label },
                       OtherVolume { found: VolumeId }, Local(LocalFailure) }
pub enum LeaseError { Remote(RemoteFailure), Local(LocalFailure), OtherVolume { found: VolumeId } }
impl<R: Remote + LineObjects> HomeLease<R> {
    pub fn new(remote: R, volume: VolumeIdentity, hold: Label) -> Self;
    pub fn hold(&self) -> &Label;
    pub fn remote(&mut self) -> &mut R;
    pub fn create(&mut self, tips: &Carried) -> Result<Landed, CreateRefused>;
    pub fn read(&mut self) -> Result<Option<LineSeen>, LeaseError>;
    pub fn prepare_take(&mut self, seen: &LineSeen, grant: &TakeGrant) -> Result<PendingLine, TakeRefused>;
    pub fn prepare_stage(&mut self, from: &Landed, tips: &Carried) -> Result<PendingLine, LocalFailure>;
    pub fn prepare_release(&mut self, from: &Landed, tips: &Carried) -> Result<PendingLine, LocalFailure>;
    pub fn send(&mut self, pending: &Recorded<PendingLine>) -> WriteResult;
    pub fn judge(&mut self, pending: &Recorded<PendingLine>) -> Result<Judged, LeaseError>;
    pub fn confirm(&mut self, last: &LineValue) -> Result<Judged, LeaseError>;  // never NotLanded
    pub fn reaches_all(&mut self, tips: &Carried) -> Result<bool, LeaseError>;
    pub fn fetch_history(&mut self, at: &Landed) -> Result<(), LeaseError>;
    pub fn save_fenced(&mut self, tips: &Carried) -> Result<Vec<RemoteRef>, LeaseError>;
    pub fn exceptions(&mut self) -> Result<Vec<RemoteRef>, LeaseError>;
}

// agentfs_transport::program
pub enum BindError { LoginOverHttp { remote: String }, Protocol { remote: String, protocol: String },
                     Credentials { remote: String, source: io::Error }, NoGit, Kept { path: PathBuf, source: io::Error } }
impl GitProgram { pub fn bind(spec: &RemoteSpec, kept: &Path, state: &Path, stop: Arc<PushStop>) -> Result<Self, BindError>;
                  pub fn spec(&self) -> &RemoteSpec; }
impl Remote for GitProgram {}  impl LineObjects for GitProgram {}
pub fn label_of(git_says: &str) -> AlarmLabel;

// agentfs_test_home (tests only; S1b may add helpers)
impl TestHome { pub fn new() -> io::Result<Self>; pub fn without_atomic() -> io::Result<Self>;
    pub fn path(&self) -> &Path; pub fn url(&self) -> String; pub fn refs(&self) -> io::Result<BTreeMap<String, String>>;
    pub fn operator_write(&self, name: &str, to: &str) -> io::Result<()>; pub fn plant_ref_lock(&self, name: &str) -> io::Result<()>;
    pub fn pause_in_pre_receive(&self) -> io::Result<Pause>; pub fn kill_client_keep_server(&self) -> io::Result<()>;
    pub fn http(&self, login: Option<(&str, &str)>) -> io::Result<HttpHome>; }
impl Pause { pub fn arrived(&self) -> io::Result<()>; pub fn release(self) -> io::Result<()>; }
impl HttpHome { pub fn redirecting_to(to: &HttpHome) -> io::Result<HttpHome>; pub fn url(&self) -> &str;
                pub fn logins_seen(&self) -> Vec<String>; }
```

Contract points: `send` lists the prefix afresh, leases `line` at the pending's `previous` and sends every changed
tip plain; a tip another writer moved is kept and this value saved under `diverged/`, create or forward; a take
from a held line whose value is not a take also creates `fenced/<that hold>/line`. `judge` decides only from a read
of `line`. `prepare_take` refuses a line of another volume. git runs through `agentfs_git::git_cli::command` with
`protocol.allow` for `file`, `http`, `https`, `http.followRedirects=false`, the login through a get-only
`credential.<url>.helper` (`useHttpPath`), `core.fsync=objects,reference` in the kept repository.

| Test | Mutation that turns it red |
|---|---|
| `stale_writer_refused_while_paused`: A's stage paused in `pre-receive` while B takes; A's stage refused | send a stage without `line` |
| `lost_reply_sent_again`: the client killed after the server applied; `judge` says landed | build a new pending after `NotLanded` |
| `swap_lost_is_judged_by_reading_line` | take git's text as the verdict |
| `stale_lock_is_its_own_label` (F15) | label a ref lock `SwapLost` |
| `overtaken_by_content`: an overtaken cache whose tips the line reaches is told so | judge by the line's chain of holds |
| `divergence_converges` (F12): a moved tip saved, the next two writes land | save the divergence create-only |
| `take_from_depth_one` (F11) | give a take its tips as parents |
| `create_needs_atomic` | push the create without `--atomic` |
| `redirect_is_a_failure` (F8): the target never sees the login | follow redirects |
| `login_only_for_its_url` (F8, D7) | an unscoped credential helper |
| `login_over_http_refused` | drop `bind`'s check |
| `one_pending_at_a_time` (unit, fakes): `send` after `NotLanded` sends the same value | prepare a new pending |
| `take_needs_its_grant` (unit, fakes): every grant against released, held by A, held by another | let an `Operator` grant naming A take from C |
| `facts::*`: F1 to F5, F10 to F12, F15, D1, D3, D7, E1 to E3 each as a test on real git | the probe's own negation |

Run: `cargo clippy -p agentfs-replication -p agentfs-transport -p agentfs-test-home --all-targets -- -D warnings`;
`cargo nextest run -p agentfs-replication -p agentfs-transport -p agentfs-test-home`. Land:

```sh
git add -A -- crates/agentfs-replication crates/agentfs-transport crates/agentfs-test-home \
 && git commit -m "feat(replication): rule L on real git through the git program" -- \
    crates/agentfs-replication crates/agentfs-transport crates/agentfs-test-home \
 && git push origin HEAD:claude/bold-hopper-72ixu2
```

### S2: the phase machine and the cache on disk

Owns `crates/agentfs-volume` and `crates/agentfs-engine`. Writes the bodies of `agentfs-volume/src/phase.rs` and
`agentfs-engine/src/cache.rs`; `decide_start` stays until S3b deletes it.

```rust
// agentfs_volume::phase
pub enum PhaseEvent { Published { pod: Label, grant: TakeGrant }, Unpublished, Resumed, Read(Option<LineSummary>),
    Written(WriteOutcome), Judged(Judgment), Reached(bool), Failed(Blocked), LaidOut, PatchesRun, ViewOpened,
    ViewClosed, Built, ForkEnded, Saved, Evict }
pub enum Effect { Read, Take, Send, Judge, Confirm, Reach, FetchHistory, LayOut, Reopen, RunPatches, Stage,
    OpenView, Release, SaveFenced, CloseView, Remove }
pub struct Stepped { pub next: Option<Phase>, pub effects: Vec<Effect>, pub answer: Option<Answer> }
pub struct Refused { pub phase: Option<Box<Phase>>, pub event: Box<PhaseEvent> }
pub fn step(now: Option<&Phase>, event: PhaseEvent) -> Result<Stepped, Refused>;

// agentfs_engine::cache
pub enum CacheError { Io { path: PathBuf, source: io::Error }, Store(StoreError) }
pub struct CacheLock { /* agentfs_os::file_lock::FileLock on <root>/locks/<id> */ }
impl CacheDir {
    pub fn at(root: &Path, volume: VolumeId, node: Label) -> Self;
    pub fn read_phase(root: &Path, volume: VolumeId) -> Result<Option<PhaseRecord>, CacheError>; // no lock
    pub fn lock(&self) -> Result<CacheLock, CacheError>;
    pub fn try_lock(&self) -> Result<Option<CacheLock>, CacheError>;
    pub fn dir(&self) -> PathBuf;                       // <root>/caches/<id>/
    pub fn state(&self) -> PathBuf;                     // <dir>/state/
    pub fn kept(&self, remote: &RemoteName) -> PathBuf; // <dir>/remotes/<remote>.git
    pub fn remove(&self, lock: &CacheLock) -> Result<(), CacheError>; // only from Removing; phase.json last
}
impl PhaseStore for CacheDir { type Lock = CacheLock; }  // writes through agentfs_os::fsutil::write_json_atomic
```

Contract points: `step` implements section 5's table exactly and decides every pair (an impossible pair is
`Refused`, never a silent no-op). `Unpublished` answers per the NodeUnpublish table; `Published` while `Leaving`
answers `Unavailable` and changes nothing. `Resumed` with a pending emits `Judge`, with none `Confirm`; it never
emits `Take`, and a `LayingOut` with no take landed or pending settles. `Release` is emitted only after `Built` with
no fork live. `Removing` is entered only from `Settled` or `Fenced { view_open: false, saved: true }`. `Overtaken`
in `Leaving` emits `Reach`; `Reached(true)` with the journal built settles, anything else fences. Until S8, `Settled`
emits `Remove` at once. The store keeps `created` from the first write and stamps `changed` on each.

| Test | Mutation that turns it red |
|---|---|
| `every_pair_is_decided`: every phase kind against every event, each `Ok` or the expected `Refused` | a catch-all arm that answers unchanged |
| `unpublish_answer_is_the_table` | answer OK at `Serving`, or at `Fenced` unsaved |
| `laying_out_after_take_leaves` | settle a `LayingOut` whose take landed |
| `overtaken_unbuilt_leaving_fences` | settle on `Reached(true)` before `Built` |
| `settled_goes_to_removing` | stay `Settled` with no kept cache |
| `restart_never_takes` | emit `Take` on `Resumed` |
| `removing_only_from_settled_or_saved_fence` | remove a fence with its view open |
| `publish_while_leaving_waits` | start a lay-out from `Leaving` |
| `lock_outlives_cache` (engine) | remove the lock file with the cache |
| `record_removed_last` (engine) | remove `phase.json` first |
| `pending_survives_failpoint` (engine, `--features failpoints`, `state.json.before_rename`) | write the record in place |
| `created_is_kept` (engine) | stamp `created` on every write |

Run: `cargo clippy -p agentfs-volume -p agentfs-engine --all-targets -- -D warnings`;
`cargo nextest run -p agentfs-volume -p agentfs-engine --features agentfs-engine/failpoints`. Land:

```sh
git add -A -- crates/agentfs-volume crates/agentfs-engine \
 && git commit -m "feat(volume): the phase machine and the cache's phase record" -- \
    crates/agentfs-volume crates/agentfs-engine \
 && git push origin HEAD:claude/bold-hopper-72ixu2
```

### S9: the home protocol in the model

Owns `crates/agentfs-model` and `docs/target-architecture/rules-ledger.md`. Writes the bodies of
`agentfs-model/src/home.rs`, `home/check.rs` and `home/kube.rs`, and adds a test program `home` under the model's `tests/`. The model
shares no code with the service; it depends on nothing new.

```rust
// agentfs_model::home
pub struct NodeId(pub u8);
pub enum Action { Publish(NodeId), Record(NodeId), Build(NodeId), Attempt(NodeId), Apply(NodeId), Lose(NodeId),
    MirrorAttempt(NodeId, u8), Unpublish(NodeId), PluginRestart(NodeId), Crash(NodeId), PowerCut(NodeId),
    Die(NodeId), Return(NodeId), ForcedDetach(NodeId), OperatorWrite, ProducerPush, HomeDown, HomeUp }
impl HomeWorld { pub fn new(nodes: u8) -> io::Result<Self>; pub fn enabled(&self) -> Vec<Action>;
                 pub fn step(&mut self, action: &Action) -> Result<(), check::Violation>; }
// agentfs_model::home::check
pub enum Invariant { I1, I2, I3, I4, I5, I6, Liveness }
pub struct Violation { pub invariant: Invariant, pub detail: String }
pub fn check(world: &HomeWorld) -> Result<(), Violation>;
// agentfs_model::home::kube
impl Kube { pub fn attached(&self) -> Option<NodeId>; pub fn may_attach(&self, node: NodeId) -> bool;
            pub fn detached(&mut self, node: NodeId); pub fn force_detach(&mut self, node: NodeId, healthy: bool) -> bool; }
```

Contract points: pushes are the real `git` program to a local bare home, `Attempt` stopping before the receive
and `Apply` running it, so any action can run between; `Lose` drops a reply after `Apply`. Checks run after every
step, read from the home's refs and each node's record; liveness under a fair schedule with nodes and home up.

| Test | Mutation that turns it red |
|---|---|
| `tests/home.rs` scenarios: a planned move, a drain under a live writer, a forced detach and a return, a lost reply, a plugin restart, a producer patch | each mutant below |
| seeded random runs at the regression seeds | each mutant below |
| eleven planted bugs in `planted/corpus.toml`: lease the hold unchanged; feed a follower the built point; resume a take from the record; take a held line without a grant; mint a new pending while one is unresolved; unpublish OK at `Serving`; unpublish OK at `Fenced` before the save; remove a fence with its view open; save a divergence create-only; settle with line tips short of the cache's; settle an overtaken leaving cache whose journal is unbuilt | the planted bug itself, each red |
| `ledger`: a "Homes" section with Rule L, the one pending and the NodeUnpublish table as `approved` (2026-12-09, "Approved") and R1 as `owner`, each naming its tests | a rule naming a test that does not exist |

Run: `cargo clippy -p agentfs-model --all-targets -- -D warnings`; `cargo nextest run -p agentfs-model` (the
regression tier; the full sweep runs once, at the end of the milestone, by a manual `phase-1.yml`). Land:

```sh
git add -A -- crates/agentfs-model docs/target-architecture/rules-ledger.md \
 && git commit -m "test(model): the home protocol, its invariants and mutants" -- \
    crates/agentfs-model docs/target-architecture/rules-ledger.md \
 && git push origin HEAD:claude/bold-hopper-72ixu2
```

### S3a: the host of a cache, in the service

Runs alone, after S1b, S2 and S9. **Additive:** nothing but its own tests calls `HomeHost` until S3b, and the built
protocol (`Domains::start_from_home`, `Domains::stop_settled`, `HomeMirror`, `HomeRemote`, `decide_start`) stays live
and unchanged, so the CLI, the plugin and every e2e script keep working and the slice is green alone. The skeleton is
committed (`crates/agentfs-service/src/home_host.rs`, `todo!()` bodies, its `#![allow(..)]` removed by S3a), with
`PublishCap` and the new `ServiceError` variants.

**Owns:** `crates/agentfs-service` (`home_host.rs` and any private submodule under `home_host/`, each with its row;
`domains.rs` and `mirrors.rs` for a home the host leads; `error.rs`; `lib.rs`; `Cargo.toml`, `agentfs-test-home` as
a dev-dependency; a test program `home_host` in its `tests/`); `crates/agentfs-volume/src/phase.rs` and its tests;
`crates/agentfs-contracts/src/replication.rs` (`Prefix::fenced_line`); `crates/agentfs-replication/src/lease.rs`
(its private `fenced_line` goes); `crates/agentfs-engine/src/cache.rs` and its tests; `Cargo.lock`;
`docs/architecture.md` (the words "Interface only" of the rows `agentfs-test-home`, `phase.rs`, `lease.rs`,
`program.rs`, `cache.rs`, the model's `home.rs` and `home_host.rs`, each replaced by what the module does); this
page's S3a status row.

```rust
// agentfs_contracts::caps (committed with this page)
pub struct PublishCap(());                     // not Clone; minted beside the launcher's capability
impl PublishCap { pub fn mint(_: &Minter) -> Self; }
impl TakeGrant { pub fn attached(_: &PublishCap, pod: Label) -> Self; }   // was `&Minter`

// agentfs_contracts::replication
impl Prefix { pub fn fenced_line(&self, hold: &Label) -> RemoteRef; }    // `<prefix>fenced/<hold>/line`

// agentfs_engine::cache
impl CacheDir {
    pub fn fetched(&self) -> PathBuf;          // <dir>/fetch.git: a lay-out's fetches, before state/ exists
    pub fn history(&self) -> PathBuf;          // <dir>/state/history.git: the state area's repository
}
pub enum CacheError { /* as built */ LineUnread { message: String } }
/// A landed line's lay-out input, read from the commits in `objects`: each tip under the volume's prefix
/// (`Prefix::carried`, `Prefix::collision`), the root's owner from its trailer, the journal's floors from the
/// engine's own `Agentfs-Event` and `Agentfs-Open` trailers.
pub fn line_snapshot(objects: &Path, volume: &VolumeIdentity, value: &LineValue, tips: &Carried)
    -> Result<LineSnapshot, CacheError>;

// agentfs_service::home_host, re-exported (committed with this page; bodies are S3a's)
pub struct HomeVolume { pub identity: VolumeIdentity, pub home: RemoteName, pub includes: Vec<PathBuf>,
    pub exclude: Option<PathBuf>, pub attributes: Option<PathBuf>, pub push_grace: Duration }
pub struct PhaseAnswer { pub record: Option<PhaseRecord>, pub answer: Answer }
#[must_use] pub struct HomeTurn { pub answer: Option<PhaseAnswer>, pub work: Vec<HostWork>, pub ended: bool }
pub enum HostWork { RunPatches, OpenViews, CloseViews }
pub enum HomeEvent { PatchesRun, ViewOpened, ViewClosed, ForkEnded, Woke(HomeWoke) }
pub struct HomeWoke { /* private: a worker's result, a new built point, a retry due */ }
pub type HomeNotify = Arc<dyn Fn(HomeEvent) + Send + Sync>;
pub struct HomeHost { /* private; not Send: it holds the domains once staged */ }
impl HomeHost {
    pub fn open(cache: CacheDir, lock: CacheLock, volume: HomeVolume, settings: OperatorSettings,
                launcher: Launcher, publish: PublishCap, notify: HomeNotify) -> Result<(Self, HomeTurn), ServiceError>;
    pub fn publish(&mut self, pod: PodContext) -> Result<HomeTurn, ServiceError>;
    pub fn unpublish(&mut self) -> Result<HomeTurn, ServiceError>;
    pub fn on(&mut self, event: HomeEvent) -> Result<HomeTurn, ServiceError>;
    pub fn record(&self) -> Option<&PhaseRecord>;
    pub fn domains(&mut self) -> Option<&mut Domains>;
    pub fn abandon(self) -> std::io::Result<()>;
}
pub enum ServiceError { /* as built */ HomeProgram(BindError), CacheDir(CacheError),
    PhaseRefused(Box<Refused>), NoPod, HomeLocal(LocalFailure) }
```

Why this surface (the erratum of 2026-12-09): `open` takes the `Launcher`, so the host stages the domains itself and
the one `Minter` stays where `Launcher::new` put it (Clients); the grant of each Publish comes from the
`PublishCap` the composition root mints beside the launcher's, as it mints the `IntegratorCap`, so no second
`Minter::new` and no lending of Clients' minter. The plugin's two requests are named methods, each answered at
once; everything else arrives through `on`. `resume` is gone: `open` resumes from the record whenever there is
one, so no flag can disagree with it.

Contract points:

- **The caller's loop owns the order.** `open`, `publish`, `unpublish` and `on` each step the record's phase
  (`agentfs_volume::phase::step`), write the record, carry out the effects in order and return. Effects that talk
  to the home or the `git` program (Read, Take's and Stage's and Release's prepare, Send, Judge, Confirm, Reach,
  FetchHistory, SaveFenced) run on the host's worker thread (`tree-home`), which owns the `HomeLease<GitProgram>`;
  each result comes back as `HomeEvent::Woke` through `notify`, and the caller hands it to `on`. Only the loop's
  thread writes the record: a prepared line is recorded (`PhaseStore::record`) on it before the worker sends it.
  The answer to a Publish or an Unpublish is the step's, before any effect has run.
- **Effects, each to its event.** Read: `Read(LineSummary)`; a lease or remote failure `Failed(HomeUnreachable)`, a
  line of another volume or a refused take `Failed(Refused)` with a line naming it. Send: `Written`. Judge and
  Confirm: `Judged`. Reach: `Reached`. A `LocalFailure` (the cache's own objects) ends the call with
  `ServiceError::HomeLocal`: the host ends, and the next one resumes from the record. LayOut, on the loop's thread:
  any state area an earlier lay-out of this cache left is removed first (the phase is `LayingOut`, so nothing was
  served from it), the state area laid out at `cache::line_snapshot` of the landed take with the volume's rule files
  and includes, `fetch.git` removed, the home rebound with `history()` as its objects, the domains staged
  (`stage_anew` for the publishing pod), then `LaidOut` and `HostWork::RunPatches`. Stage and Release prepare from
  `BuiltRefs::carried()`. Release with a fork not dropped is `Failed(ForksLive)`. An effect that needs the volume's
  recording in a process that has not staged the domains (a restart) stages them first: for OpenView with
  `stage_for` the hold; for any other (Stage, Release, SaveFenced, CloseView, Reach) as they are, recording no
  `VolumeStaged`. OpenView opens the followers' gate at the landed point and is `HostWork::OpenViews`; CloseView is
  `HostWork::CloseViews`. Remove: the followers' last push within `push_grace`, the domains
  dropped, the worker stopped and joined, `CacheDir::remove`, then `ended`. `Reopen` is S8's: until then it is
  `PhaseRefused`.
- **Where the home's objects go.** The home is bound with `kept(home)` and, before a lay-out, `fetched()` as its
  objects (the line at depth 1, then full history, land there); once laid out, with `history()`.
- **The host's own wakes.** `Built`: a watch on `BuiltRefs::next` while `Serving` or `Fenced`; in `Leaving`, one
  wait for `BuiltRefs::built_all` started at `ViewClosed`, so the release carries every record appended before
  the views closed. A retry: the failed effect run again after `RetrySchedule::delay` of the launcher's schedule,
  the one timer (section 5: only a failing home backs off).
- **The caller's events.** `PatchesRun` and `ViewOpened` follow their work at once; `ViewClosed` follows
  `CloseViews` once every view has ended, the view host is stopped and Volume has released, so nothing outside the
  host holds the volume when Remove drops the domains. `ForkEnded` follows any call on `domains()` that may end a
  fork (a `fork_end`, a settle after a take); S3a makes the step keep it in `LayingOut` (it stays, as `Built`
  does), the one change to S2's table.
- **Followers trail the landed line.** The home is never one of the domains' mirrors. The other mirrors are offered
  only values at or before the last landed write's built point, and nothing once the cache is `Fenced` (the
  existing gate, `tree MirrorHeldBack`), fed by the host instead of the home's mirror.
- **Lines are for people.** The host prints a line per landed write, take, fence, refusal and wait; no test and no
  program waits on one: tests read the record and the home's refs.
- **Grants.** `publish` refuses a pod context with no uid (`NoPod`); otherwise it mints
  `TakeGrant::attached(&publish_cap, uid)` and steps `Published`. No grant is made anywhere else.
- **Abandon.** Nothing stepped, nothing written: the worker's stop (a push to a path home runs to its end, a network
  push is killed with its group), `Domains::abandon`. The line is never released by it.

| Test (the service's test program `home_host`, a `file://` `TestHome`, a test loop doing `HostWork`) | Mutation that turns it red |
|---|---|
| **the tracer**, `one_volume_from_publish_to_removal`: `publish` answers `Unavailable`; after `RunPatches` and `OpenViews`, `publish` answers `Ok`, `phase.json` is `Serving`, the home's `line` is a stage held by the pod whose tips are the cache's; `unpublish` answers `Aborted(Building)` with `CloseViews`; after `ViewClosed` the release lands, the turn is `ended`, the cache directory is gone with its lock file kept, and the line is released with every tip | answer `Unpublish` from the phase before the step |
| `stale_writer_refused_under_a_paused_push`: A serves; A's next stage paused in `pre-receive`; B, on another cache root, publishes, takes and serves; A's push released is refused, A is judged overtaken, fenced, and saves under `fenced/<A>/`; B's line is untouched | treat a send's `JudgeNext` as landed |
| `lost_reply_sent_again`: the client killed after the server applied a stage; the host judges it landed; one line value per write | prepare a new stage after `JudgeNext` instead of judging |
| `a_restart_resumes_its_pending`: a host abandoned with a stage pending; `open` judges it and serves; the home holds one take | step `Published` from the record at `open` |
| `fenced_unpublish_waits_for_save`: a fenced cache with its view open answers `Aborted` until `ViewClosed` and the save; then removed | remove the cache before `SaveFenced` lands |
| `publish_while_leaving_waits`: `Unavailable`, and the home is not read | lay out while leaving |
| `followers_see_only_landed`: a second remote gets nothing before the stage lands, the landed point after, nothing once fenced | feed a mirror the built point |
| `a_live_fork_holds_the_release`: after `ViewClosed` with a fork live the line is still the stage; `ForkEnded` after its end releases | prepare the release with a fork live |
| `a_failing_home_retries_on_its_schedule`: the home moved away, the stage fails; moved back, the retry lands it | drop the retry |
| `fork_ended_while_laying_out_stays` (volume, unit) | refuse it |
| `line_snapshot_reads_the_floors` (engine, unit): floors from the rows' events and the root's opens; a tip it lacks is `LineUnread` | ignore the clients' rows |

Run: `cargo clippy -p agentfs-contracts -p agentfs-volume -p agentfs-replication -p agentfs-engine
-p agentfs-service --all-targets -- -D warnings`; `cargo nextest run -p agentfs-contracts -p agentfs-volume
-p agentfs-replication -p agentfs-engine -p agentfs-service -p agentfs-repo`; `cargo test --doc -p
agentfs-contracts`. Land:

```sh
git add -A -- crates/agentfs-service crates/agentfs-volume crates/agentfs-contracts crates/agentfs-replication \
    crates/agentfs-engine Cargo.lock docs/architecture.md docs/target-architecture/future/remote-backed-rework.md \
 && git commit -m "feat(service): the host of a remote-backed volume's cache" -- \
    crates/agentfs-service crates/agentfs-volume crates/agentfs-contracts crates/agentfs-replication \
    crates/agentfs-engine Cargo.lock docs/architecture.md docs/target-architecture/future/remote-backed-rework.md \
 && git push origin HEAD:claude/bold-hopper-72ixu2
```

### S3b: the cutover

Runs alone, after S3a. Owns every file its change breaks: the host protocol and its two ends; `init_on_home` on the
lease; the home's telemetry; the deletion of the built protocol (`holder`, `HolderRecord`, the `Home` port, `Taken`,
`LinePushed`, `Outcome::{Held, Fenced, LineMoved}`, `Created`, `CreateError`, `Prefix::holder`, `HomeMirror`,
`HomeRemote`, `decide_start`, `StartFor`, `CacheFacts`, `StartDecision`, `StartBlocked`, `HomeStart`,
`Domains::start_from_home`, `Domains::stop_settled`, `beside`, `.laying-out`, `state.fetch`, `state.settled`, the
published record's `leaving`, the log-text waits, exit 69); the e2e scripts that read layout paths, host flags or the
plugin's lines (`ci/e2e-csi.sh`, `ci/e2e-csi-home.sh`, `ci/e2e-csi-move.sh`, `ci/e2e-csi-forks.sh`,
`ci/e2e-csi-fork-of-fork.sh`, `ci/e2e-csi-node-death.sh`, `ci/e2e-chart-server.sh`, `ci/e2e-hermes-kind.sh`,
`ci/e2e-alerts.sh`, `ci/lib.sh`); the alert rules (`deploy/alerts/agentfs.rules.yml`, its tests,
`deploy/alerts/prometheusrule.yaml` and the charts' copies, with `AgentfsHomeRefLocked` added); the tested doc rows
(`docs/architecture.md`, `docs/configuration.md`, `docs/telemetry.md`); `agentfs-test-home` as a dev-dependency of
`agentfs-cli`, so `Cargo.toml` files and `Cargo.lock`; this page's S3b status row. The handle form and the identity
record stay as they are (S4). The prose pages and runbooks go to the docs slice after S3b.

```rust
// agentfs_contracts::host
pub const HOST_PROTOCOL: u32 = 3;
pub struct Hello { pub v: u32, pub volume: VolumeName, pub id: VolumeId }  // shape unchanged; see below
pub enum Request { /* as built */ Publish { pod: PodContext }, Unpublish }  // name no resource
pub enum Reply { /* as built */ Phase { record: Option<PhaseRecord>, answer: Answer } }
pub enum RefusalKind { /* as built */ NotHome, NotServing }

// agentfs_service
pub fn init_on_home(state: &Path, spec: VolumeSpec, launcher: &Launcher, includes: &[PathBuf],
                    home: &RemoteName) -> Result<VolumeId, ServiceError>;   // HomeLease::create; adopted alike
pub enum ServiceError { /* as built */ HomeCreate(CreateRefused) }        // was CreateError
impl HomeHost { pub fn watch(&self) -> HomeWatch; }
impl HomeWatch { /* remote, unsettled_for, fenced_saves, stops_refused, forks_left, as built */
                 pub fn ref_locked(&self) -> u64; }
```

- **Hello.** A node-homed host writes it once its volume is staged, as built. A home host (`--home`) writes it once it
  holds the cache's lock and `HomeHost::open` has returned, before anything is laid out, so the plugin's `Publish`
  reaches it.
- **The CLI.** `agentfs host --home REMOTE --volume-id UUID --cache ROOT --volume NAME --launcher ID [--include FILE]...
  [--exclude FILE] [--attributes FILE] [--push-grace D] [pod flags]`: `--cache` is the root of `CacheDir::at`;
  `--staged-for` and `--leaving` go, and no `--resume` is added (the record decides). The composition root mints the
  `IntegratorCap`, the `PublishCap` and the `LaunchCap`, then the `Launcher`, from its one `Minter`. A home host
  answers `publish` and `unpublish` with `Reply::Phase`; it holds `open`, `reconcile` and `fork_*` until it serves
  (`HostWork::OpenViews`), then answers them in arrival order, and refuses them `NotServing` once its phase cannot
  serve (`Leaving`, `Fenced`, ended). A node-homed host refuses `publish` and `unpublish` `NotHome`. `HostWork` maps
  to the loop: `RunPatches` to `finish_integrations` and the patch queue's run on `domains()`; `OpenViews` to the
  view host started on `domains()`; `CloseViews` to every view closed and the drain. `ForkEnded` is fed after each
  `fork_end` reply and each settle after a take. End of input or a signal: `HomeHost::abandon`, exit 3 with a
  record, 0 without; the cache removed (`ended`): exit 0; the cache's lock held: exit 75. No line is ever released
  but by an `unpublish`.
- **The plugin.** A private `PublishEvent { pod }`, made only in NodePublish's handler, is what the supervisor sends
  a home host as `Publish`: `Ok` opens the view at the target as built, `Unavailable` answers `UNAVAILABLE` naming
  its wait. NodeUnpublish sends `Unpublish` and maps `Ok` to OK (the target and its record removed), `Aborted` to
  `ABORTED`. With no host running it reads `CacheDir::read_phase` and answers OK when `PhaseRecord::settled`, else
  starts a host and answers `ABORTED`. A host's exit with a record not settled is restarted on the backoff; at plugin
  start every `caches/<id>/phase.json` not settled gets a host; the replay opens recorded views and never sends
  `Publish`; the plugin's shutdown closes each channel and never sends `Unpublish`. `--cache` is the plugin's node
  state directory.
- **Telemetry.** `agentfs.home.unsettled_age`, `fenced_saves`, `stops_refused` (its `reason` now `forks_live`,
  `home_unreachable`, `refused`, from each `Leaving` wait) and `forks_left` are read from the host; new:
  `agentfs.home.ref_locked`, a counter of the home's writes refused by a stale ref lock (`AlarmLabel::RefLocked`),
  alert `AgentfsHomeRefLocked`.

| Test | Mutation that turns it red |
|---|---|
| **the tracer**, `home_host_from_publish_to_removal` (`agentfs-cli`'s `launcher_host`, the real binary, no FUSE): `Hello` before any `caches/<id>/state`; `publish` `Unavailable`, then `Ok`; `phase.json` `Serving`; `unpublish` `Aborted`, then `Ok`; the cache gone, exit 0, the home's line released | answer `Unpublish` OK at `Serving` |
| `the_tracer_through_the_plugin` (`csi_trees`, root and FUSE, CI's `ci/fuse-tests.sh`): NodePublish `UNAVAILABLE` then OK, a write recorded, NodeUnpublish `ABORTED` then OK, nothing left on the node | map `Aborted` to OK |
| `end_of_input_never_releases` (`launcher_host`): EOF at `Serving` exits 3, the record and the line held | treat end of input as an unpublish |
| `opens_wait_until_serving` (`launcher_host`): an `open` sent before the `publish` is answered once it serves | answer it `NotServing` while laying out |
| `unpublish_answer_maps` (supervisor harness): `Ok`, `Aborted`, `Unavailable` to OK, `ABORTED`, `UNAVAILABLE` | map `Aborted` to OK |
| `unpublish_without_a_host_reads_the_record` (supervisor harness): settled answers OK; `Serving` starts a host and answers `ABORTED` | answer OK with no host |
| `replay_never_publishes` (supervisor harness) | send `Publish` on a plugin restart's replay |
| `plugin_restart_keeps_line` (supervisor harness): the shutdown sends no `Unpublish` | send `Unpublish` at the shutdown |
| `a_node_homed_host_refuses_publish` (`launcher_host`) | serve a `Publish` on a node-homed host |
| `AgentfsHomeRefLocked` promtool test | drop the rule's label match |

Run: clippy and nextest for every package it changes (at least `agentfs-contracts`, `agentfs-volume`,
`agentfs-replication`, `agentfs-transport`, `agentfs-engine`, `agentfs-service`, `agentfs-cli`, `agentfs-csi`,
`agentfs-repo`), with the reference tests of AGENTS.md for `docs/configuration.md`. FUSE, kind, docker and the e2e
scripts run only on CI. Land as one commit:

```sh
git add -A -- Cargo.lock crates ci deploy charts docs/architecture.md docs/configuration.md docs/telemetry.md \
    docs/target-architecture/future/remote-backed-rework.md \
 && git commit -m "feat(csi): homes cut over to the host of a cache" -- \
    Cargo.lock crates ci deploy charts docs/architecture.md docs/configuration.md docs/telemetry.md \
    docs/target-architecture/future/remote-backed-rework.md \
 && git push origin HEAD:claude/bold-hopper-72ixu2
```

### Milestone 2: S4 to S11

**Rules for every milestone-2 slice.** The interfaces below marked "committed" are compiling skeletons in the
milestone's interface commit (`todo!()` bodies, an `#![allow(unused_variables, dead_code, ..)]` each slice removes,
and a `use <crate> as _;` line that names a pre-added dependency until its body uses it). That commit also made
every manifest change the concurrent slices need and every module row their new files need, so in each pair the
shared files have one owner:

| Pair | `Cargo.lock` | `docs/architecture.md`, `AGENTS.md` | `docs/configuration.md` | this page |
|---|---|---|---|---|
| S4 ∥ S6 | S4 (it drops `hmac` from `agentfs-csi`); S6 changes no dependency | S6 (its deleted and new transport modules); S4 adds no module | S4 | neither: the coordinator sets both status rows after the pair lands |
| S5 ∥ S7 | S7 (it moves `git2` and `russh` out of `agentfs-transport`); S5 changes no dependency | S7 (the moved modules); S5's rows are committed | S5 | neither |
| S8 ∥ S10 | neither: their dependencies are committed | neither: their rows are committed; no new module beyond them | S8 | neither |
| S11, alone | S11 | S11 | S11 | S11 |

A slice that finds it needs a shared file it does not own, a dependency, or a module beyond the committed ones
appends an erratum and stops. Files are owned whole: a slice stages only its owned paths, and two slices of a
pair never own one file. Format with `cargo fmt -p <crate>` on owned crates; a sibling's work in progress may fail
`cargo fmt --all --check` and a shared crate's build, which is retried, never edited. Library and human pages that
are not tested go to the docs slices: D2 after S5 (identity, logins, the server as a remote, rotation and
resolve runbooks), D3 after S7 (one transport, SSH, the two engines' remotes), D4 after S11 (the kept cache,
Hermes, and the deletion of this page with its behaviour moved into [remotes](../../remotes.md#homes),
[csi](../../csi.md#15-remote-backed-volumes) and the library pages).

### S4: the identity record and logins

Runs with S6. **Owns:** `crates/agentfs-contracts/src/identity.rs` (bodies, its unit tests in the file) and `volume.rs`;
`crates/agentfs-csi` but `src/evict.rs` and `tests/server_hook.rs`; `crates/agentfs-cli/src/launcher/mod.rs`
(`agentfs init --volume-id` for every volume); `Cargo.lock`; `charts/agentfs-csi/templates/{home-admission,
provisioner-admission,class-admission,node,controller}.yaml`, `values.yaml`, `README.md` and their `deploy/csi`
copies;
`ci/e2e-csi.sh`, `ci/e2e-csi-home.sh`, `ci/e2e-csi-move.sh`, `ci/e2e-csi-forks.sh`, `ci/e2e-csi-fork-of-fork.sh`,
`ci/e2e-csi-node-death.sh`, `ci/e2e-chart-server.sh`, `ci/csi-sanity.sh`, `ci/csi-sanity/`, `ci/k8s-csi/`,
`ci/hermes/k8s/csi/`, `ci/hermes/k8s/csi-driver/`, `ci/lib.sh`; `docs/configuration.md`.

```rust
// agentfs_contracts::identity (committed; bodies are S4's)
pub const IDENTITY_KEY: &str = "identity";
pub const IDENTITY_VERSION: u32 = 1;
pub const CLAIM_NAMESPACE: uuid::Uuid;                  // 6e0e9209-c0de-4306-914e-0c70348726c1, for good
pub fn claim_id(request_name: &str) -> VolumeId;         // UUIDv5(CLAIM_NAMESPACE, request name)
pub struct ClaimIdentity { pub version: u32, pub volume: VolumeIdentity, pub home: VolumeHome,
                           pub server_mirror: Option<ServerRepo> }
impl ClaimIdentity { pub fn to_context(&self) -> String; }   // the one text form, JSON, fields in a fixed order
pub enum IdentityError { Missing, Version { found: u32 }, Malformed { why: String },
    HandleNotId { handle: String, id: String }, Install(String), Path(String), Role(String), User(String) }
pub fn parse(handle: &str, context: &BTreeMap<String, String>) -> Result<ClaimIdentity, IdentityError>;
pub struct InstallId(String);                            // parse, as_str, Display: a DNS label (moved from server_home)
pub struct ServerPath { /* install, volume id */ }       // of, parse, install, volume, Display `<install>/<id>.git`
pub enum Role { Home, Plain }                            // as_str, parse
pub struct ServerRepo { /* path, role */ }               // new(path, role), install, path, role
pub enum LoginKind { Writer, Producer }                  // as_str
pub struct LoginUser { pub volume: VolumeId, pub kind: LoginKind, pub generation: u32 } // first, parse, next, Display

// agentfs_contracts::identity (new with S4)
pub const SERVER_REMOTE: &str = "agentfs-server";       // moved from agentfs_csi::server_home

// agentfs_contracts::volume
pub enum VolumeHome { Node, Remote(RemoteName), Server(ServerRepo) }
impl VolumeHome { pub fn remote(&self) -> Option<RemoteName>; }   // Server: SERVER_REMOTE

// agentfs_csi::params
pub struct VolumeParams { pub profile: String, pub identity: ClaimIdentity }   // was name and home
impl VolumeParams {
    pub fn from_create(request_name: &str, parameters: &HashMap<String, String>, install: Option<&InstallId>)
        -> Result<Self, ParamError>;                    // the id is claim_id(request_name) for every class
    pub fn from_context(handle: &str, context: &HashMap<String, String>) -> Result<Self, ParamError>; // was from_static
    pub fn to_context(&self) -> HashMap<String, String>;  // `profile` and `identity`, nothing else
}
pub enum ParamError { /* as built, less the home keys' */ Identity(IdentityError) }

// agentfs_csi::server_home
pub struct Login { pub username: String, pub password: String }   // as built
impl Login { pub fn generate(user: LoginUser) -> Result<Self, String>;   // 256 random bits, base64url
             pub fn user(&self) -> Result<LoginUser, IdentityError>; }
pub struct LoginHash(String);                            // `{SSHA}`; salt = SHA-256("agentfs login salt" ‖ password)[..8]
impl LoginHash { pub fn of(login: &Login) -> Self; pub fn as_str(&self) -> &str; }
pub fn htpasswd_line(user: &LoginUser, hash: &LoginHash) -> String;
pub struct VolumeLogins { pub writer: Login, pub producer: Login }
impl VolumeLogins {
    pub fn generate(volume: VolumeId) -> Result<Self, String>;     // generation 1 of each kind
    pub fn from_secret(data: &HashMap<String, String>) -> Option<Self>;  // username, password, producerUsername, producerPassword
    pub fn to_secret(&self) -> HashMap<String, String>;
    pub fn volume(&self) -> Result<VolumeId, IdentityError>;      // both users name one volume, each its own kind
}
pub struct EnsureRequest { pub install: String, pub path: String, pub role: String, pub volume: String,
                           pub volume_id: String, pub logins: Vec<EnsureLogin> }   // camelCase, deny_unknown_fields
pub struct EnsureLogin { pub user: String, pub hash: String }
pub enum EnsureResult { Created, Exists, OtherVolume { held: String }, LoginMismatch { user: String },
                        Unauthorized, Forbidden, BadRequest { why: String }, Failed { why: String } }
                                                         // 201, 200, 409, 409, 401, 403, 400, 500; no login crosses the network
pub struct RevokeRequest { pub install: String, pub path: String }
pub enum RevokeResult { Revoked, Absent, Unauthorized, Forbidden, BadRequest { why: String }, Failed { why: String } }
pub const REVOKE_PATH: &str = "/admin/v1/revoke";

// agentfs_csi::server_admin
impl Admin {
    pub fn ensure(&self, authorization: Option<&str>, body: &[u8]) -> EnsureResult;   // writes agentfs.volume,
                                                         // agentfs.volumeId, agentfs.role in the repository's config
    pub fn revoke(&self, authorization: Option<&str>, body: &[u8]) -> RevokeResult;   // the logins' files; the repository kept
}

// agentfs_csi::controller
#[tonic::async_trait]
pub trait ServerOps: Send + Sync {
    async fn ensure(&self, install: &Login, request: &EnsureRequest) -> Result<EnsureResult, Unreached>;
    async fn revoke(&self, install: &Login, request: &RevokeRequest) -> Result<RevokeResult, Unreached>;
    // Erratum 2026-12-09: no read-back. The start lock is held by the create and handed to `init`.
    type Start: Send + Sync;
    async fn hold_start(&self) -> Self::Start;
    /// A dry-run create of the Secret `agentfs-home-<pv>`: whether it exists, never read.
    async fn secret_exists(&self, pv: &str) -> Result<bool, Error>;
    /// The Secret `agentfs-home-<pv>` created with `logins`: the create's last write.
    async fn create_secret(&self, pv: &str, logins: &VolumeLogins) -> Result<Made, Error>;
    async fn init(&self, start: &Self::Start, identity: &ClaimIdentity, writer: &Login) -> Result<VolumeId, Error>;
}
pub async fn create_on_server<O: ServerOps>(ops: &O, install: &Login, identity: &ClaimIdentity, pv: &str)
    -> Result<(), Error>;
```

**Deleted:** `LoginKey`, `volume_login_input`, `install_login_input`, `verify_install`, the admin's key file
(`ServerRoot::key`), `ServerRepository`, `EnsureResult::{Unborn, Born}`, `HOME_ID_MARK`, `home_volume_id`,
`home_of_volume_id`, `holds_uuid`, `NAME_NEEDS_UUID`, `HomeParams`, the context keys `volume`, `volumeName`,
`homeRemote`, `volumeId` and `install` (`homeRemote` stays a class parameter), and `hmac` from `agentfs-csi`.

Contract points:

- **One parser.** Every node call, the attach step and DeleteVolume read the claim through
  `agentfs_contracts::identity::parse`; nothing else reads a context key but `profile`. The handle of every volume,
  node-homed included, is `claim_id(request name)`; a node-homed volume's directory is `volumes/<id>` and its
  `agentfs init` gets `--volume-id`.
- **Logins** (§7; erratum 2026-12-09). CreateVolume of a server-homed or server-mirrored claim, under the start
  lock: `ServerOps::secret_exists` (one that exists is a finished create: OK, nothing touched), then
  `VolumeLogins::generate`, then per repository `revoke` and `ensure` with each login's `LoginHash`, then `init`
  with the writer, then `ServerOps::create_secret` last (`AlreadyExists` is `INTERNAL`). A retry makes new logins. `LoginMismatch` (the server
  holds another hash for the user) is `FAILED_PRECONDITION`. The install login is random too: `server-setup` makes
  it once, stores its Secret, and gives the server its hash (`installs/<install>`).
- **NodePublish** refuses (`FAILED_PRECONDITION`) a Secret whose `username` is not the writer of the claim's
  volume id; it writes the writer login only. **DeleteVolume** sends `revoke` and keeps the repository.
- **Admission.** The CEL rules read the identity by `matches` on its pinned JSON form (the one writer orders the
  fields), never by parsing it; a test pins the form and checks the chart's patterns against it.

| Test | Mutation that turns it red |
|---|---|
| `claim_id_is_stable` (contracts): one request name, one id; another name, another id | make the id random |
| `identity_round_trips_every_home` (contracts): node, remote, server, with and without a server mirror | drop `serverMirror` from `to_context` |
| `the_identity_is_pinned` (contracts): the JSON of one record, byte for byte | reorder two fields |
| `parse_refuses_what_is_not_the_claim` (contracts): no key, version 2, a handle that is not the id | skip the handle check |
| `login_users_round_trip` (contracts): `<id>-writer.1`, `<id>-producer.7`; `.0`, another kind refused | accept generation 0 |
| `every_handle_is_the_volume_id` (`agentfs-csi` grpc): a node-homed and a remote-backed create answer `claim_id(name)`; the node-homed volume's directory is `volumes/<id>` | answer the PV name as the handle |
| `a_retried_create_keeps_its_id` (grpc): two CreateVolume calls of one name make one volume | derive the id from a random value |
| `a_recreated_claim_gets_a_new_repository` (controller unit, fake `ServerOps`): two request names, two paths | name the path by the volume name |
| `a_finished_create_is_not_redone` (controller unit): the probe finds the Secret; nothing else is called | go on past a found Secret |
| `a_retry_after_a_failed_init_makes_new_logins` (controller unit): the retry revokes, then ensures new hashes | skip the revoke, or reuse the first logins |
| `the_secret_is_the_last_write` (controller unit): no Secret after a failed init; a 409 on it is `INTERNAL` | create the Secret before `init` |
| `another_volumes_secret_is_refused` (grpc NodePublish) | skip the user's volume check |
| `ensure_mismatch_is_refused` (server_admin unit): a login file holding another hash for the user | overwrite the line |
| `revoke_keeps_the_repository` (server_admin unit) | remove the repository with its logins |
| `a_login_hash_is_stable_per_password` (server_home unit) | a random salt |
| `the_chart_reads_the_pinned_identity` (`tests/server_names.rs`): each CEL `matches` pattern against `to_context` of each home | change a pattern's home kind |

CI scripts: the e2e scripts above find a volume by its id (`volumes/<id>`, `caches/<id>`), name repositories
`<install>/<id>.git` and logins `<id>-writer.1`; a static PV in `ci/csi-sanity` and `deploy/csi/example` carries
`profile` and `identity`. No alert rule changes.

Run: `cargo clippy -p agentfs-contracts -p agentfs-csi -p agentfs-cli --all-targets -- -D warnings`;
`cargo nextest run -p agentfs-contracts -p agentfs-csi -p agentfs-repo`; `cargo nextest run -p agentfs-cli --bin
agentfs reference_tests plan_reads_only_env_vars`; `cargo nextest run -p agentfs-csi --bin agentfs-csi reference_tests`;
`cargo nextest run -p agentfs-core --test config_reference`; `bash -n` and `shellcheck` on each changed script. Land:

```sh
P="crates/agentfs-contracts/src/identity.rs crates/agentfs-contracts/src/volume.rs \
   crates/agentfs-csi/Cargo.toml crates/agentfs-csi/build.rs crates/agentfs-csi/src/attach.rs crates/agentfs-csi/src/controller.rs \
   crates/agentfs-csi/src/node.rs crates/agentfs-csi/src/params.rs crates/agentfs-csi/src/server_home.rs \
   crates/agentfs-csi/src/server_admin.rs crates/agentfs-csi/src/server_setup.rs crates/agentfs-csi/src/records.rs \
   crates/agentfs-csi/src/layout.rs crates/agentfs-csi/src/launcher.rs crates/agentfs-csi/src/supervisor.rs \
   crates/agentfs-csi/src/main.rs crates/agentfs-csi/src/kube.rs crates/agentfs-csi/tests/grpc.rs \
   crates/agentfs-csi/tests/supervisor.rs crates/agentfs-csi/tests/server_names.rs crates/agentfs-csi/tests/cli.rs \
   crates/agentfs-cli/src/launcher/mod.rs Cargo.lock charts/agentfs-csi/templates/home-admission.yaml \
   charts/agentfs-csi/templates/provisioner-admission.yaml charts/agentfs-csi/templates/class-admission.yaml \
   charts/agentfs-csi/templates/node.yaml charts/agentfs-csi/templates/controller.yaml charts/agentfs-csi/values.yaml \
   charts/agentfs-csi/README.md deploy/csi ci/e2e-csi.sh ci/e2e-csi-home.sh \
   ci/e2e-csi-move.sh ci/e2e-csi-forks.sh ci/e2e-csi-fork-of-fork.sh ci/e2e-csi-node-death.sh ci/e2e-chart-server.sh \
   ci/csi-sanity.sh ci/csi-sanity ci/k8s-csi ci/hermes/k8s/csi ci/hermes/k8s/csi-driver ci/lib.sh docs/configuration.md"
git add -A -- $P && git commit -m "feat(csi): one identity record and random logins per volume" -- $P \
 && git push origin HEAD:claude/bold-hopper-72ixu2
```

The chart's paths are named one by one: `templates/alerts.yaml` is S6's in this pair, so S4 never stages the
whole chart.

### S5: the chart's git server as a full remote

Runs with S7, after S4. **Owns:** `crates/agentfs-contracts/src/remote.rs` (`ProposedUpdate::parse`) and
`patches.rs` (`ProducerRights`); `crates/agentfs-replication/src/admit.rs` and
`crates/agentfs-patches/src/admit.rs`, each with its unit tests in the file; `crates/agentfs-service/src/hooks.rs`,
`src/lib.rs` and a test program `hooks` in its `tests/`; `crates/agentfs-cli/src/server_hook.rs`, `src/serve_git.rs`,
`src/main.rs` and a test program `server_hook` in its `tests/`; `crates/agentfs-csi/src/{server_admin,server_home,server_setup,controller,params,node,
main}.rs`, `tests/server_hook.rs` (deleted; replaced by `tests/server_git.rs`) and `tests/server_names.rs`;
`examples/docker/git-server/` (`hooks/update` deleted); `charts/agentfs-csi/{values.yaml,README.md,
templates/server.yaml,templates/storageclasses.yaml,templates/alerts.yaml}`; `deploy/alerts/` and its tests;
`ci/e2e-chart-server.sh`, `ci/alerts-prometheusrule.sh`, `.github/workflows/image.yml` (the git-server image's
build argument); `docs/configuration.md`, `docs/telemetry.md`.

```rust
// agentfs_contracts::remote (committed)
pub struct ProposedUpdate { pub name: String, pub old: Option<CommitId>, pub new: Option<CommitId> }
impl ProposedUpdate { pub fn parse(line: &str) -> Option<Self>; }
// agentfs_contracts::patches (committed)
pub struct ProducerRights { pub offer: bool, pub barrier: bool }

// agentfs_replication::admit (committed)
pub trait PushedObjects {
    fn read_line(&mut self, at: CommitId) -> Result<(LineValue, LineCommit), LineReadError>;
    fn reaches(&mut self, tip: CommitId, of: CommitId) -> Result<bool, LocalFailure>;
}
pub enum Refusal { Deletion { name }, Outside { name }, NotForward { name }, CollisionMoved { name },
    TipWithoutLine { name }, TipOffLine { name }, LineNotNext { name }, OtherVolume { name, found: VolumeId },
    NotALine { name, message }, Local(LocalFailure) }          // Display: the line git relays
pub fn home(volume: &VolumeIdentity, updates: &[ProposedUpdate], objects: &mut dyn PushedObjects) -> Result<(), Refusal>;
pub fn plain(volume: &VolumeIdentity, updates: &[ProposedUpdate], objects: &mut dyn PushedObjects) -> Result<(), Refusal>;

// agentfs_patches::admit (committed)
pub trait PatchReader { fn read_patch(&mut self, number: PatchNumber, tip: CommitId) -> Result<InboxPatch, String>; }
pub enum InboxRefusal { Deletion { name }, NotInbox { name }, Landed { number }, Unreadable { number, why },
    Unfit { number, unfit: Unfit }, NoOffer { number }, NoBarrier { number } }   // Display
pub fn inbox(prefix: &Prefix, updates: &[ProposedUpdate], rights: ProducerRights, row: &PatchesRow,
             reader: &mut dyn PatchReader) -> Result<(), InboxRefusal>;

// agentfs_service (committed; re-exported from the private module `hooks`)
pub struct HookRefusal(pub String);
pub fn server_pre_receive(git_dir: &Path, user: Option<&str>, input: &str) -> Result<(), HookRefusal>;
pub fn inbox_pre_receive(state: &Path, rights: ProducerRights, input: &str) -> Result<(), HookRefusal>;

// agentfs-cli (committed): `agentfs server-hook pre-receive`, server_hook::pre_receive(git_dir) -> Result<ExitCode>

// agentfs_csi::server_admin
pub enum AdminError { /* as built */ RotationPending { why: String }, NotResolvable { name: String } }
pub struct Rotated { pub user: LoginUser, pub removed: Vec<LoginUser> }
impl Admin {
    pub fn rotate_begin(&self, path: &ServerPath, kind: LoginKind) -> Result<Login, AdminError>;
    pub fn rotate_finish(&self, path: &ServerPath, kind: LoginKind) -> Result<Rotated, AdminError>;
    pub fn resolve(&self, path: &ServerPath, name: &str) -> Result<CommitId, AdminError>;
}
impl ServerRoot { pub fn clear_stale_locks(&self) -> Result<Vec<PathBuf>, AdminError>; }
// agentfs_csi::params: the class parameter `serverMirror: "true"` (a server-mirrored claim, `ClaimIdentity::server_mirror`)
```

Contract points:

- **The hook** (`server_pre_receive`): no user, a user that does not parse, or one of another volume than the
  repository's `agentfs.volumeId` is refused before any update is read; a writer's push goes to `admit::home` or
  `admit::plain` by `agentfs.role`; a producer's to `admit::inbox` with `ProducerRights { offer: true, barrier:
  false }`, the verdicts read from `rows/patches` at the home's `line` tips (a plain repository's own prefix).
  Objects are read with `git cat-file` in quarantine (E1). `homes.gitconfig` points `core.hooksPath` at a
  directory whose one `pre-receive` runs `agentfs server-hook pre-receive`; the git-server image copies the
  `agentfs` binary from the agentfs image named by its build argument `AGENTFS_IMAGE` and fails its build when
  `agentfs --version` fails. `serve-git`'s hook calls `inbox_pre_receive`: one judge, two adapters.
- **Admit by role** (§7): `home` takes each changed tip only in a push that moves `line` to a value whose
  `previous` is the old `line` and whose tips name that value; collisions created only; `fenced/<hold>/*`,
  `diverged/*` and `refs/heads/*` created or moved forward. `plain` takes the prefix's refs and `refs/heads/*`,
  created or moved forward. Neither deletes.
- **Acceptance** (F13, F14): two nginx locations per repository: `/git/<install>/<id>.git` with the writers'
  login file `<id>.writer`, no body bound, no `receive.maxInputSize`; `/inbox/<install>/<id>.git` with the
  producers' file `<id>.producer`, `client_max_body_size` and `receive.maxInputSize` from the chart's
  `server.producerMaxBytes`. `receive.fsckObjects` with `receive.fsck.<id>=ignore` for every message id of git
  but `hasDotgit`, from `examples/docker/git-server/fsck.gitconfig`, whose first line names the git release it
  was taken from (`ci/git-release`).
- **Start** (F15, Q1): `server-setup`, the init container, removes every `*.lock` under each repository's
  `refs/` and its `packed-refs.lock` before the server container starts, printing each.
- **Rotation, two steps** (§7): `agentfs-csi server-admin rotate begin --repository <install>/<id>.git --kind K`
  adds generation n+1's line to the login file and prints the new login's credentials file once; the operator
  puts it in the Secret and restarts the pod. `rotate finish` answers `RotationPending` (exit 75) until `line`
  is released or its last move's committer in the reflog (F16, `core.logAllRefUpdates=always`) is the new
  generation and no `fenced/*` is left, then removes the older lines. It waits on nothing: the operator runs it
  again. `server-admin resolve --repository .. --ref ..` deletes one `fenced/*` or `diverged/*` ref of the
  volume's prefix, printing its value; any other ref is `NotResolvable`.
- **Server mirror.** A class with `serverMirror: "true"` makes a plain repository beside the claim's home (any
  home but the server), with its own logins; NodePublish's per-volume settings file names it as the remote
  `agentfs-server`, a mirror with no published branch.
- **Disk.** `AgentfsGitServerDiskLow`: `kubelet_volume_stats_available_bytes /
  kubelet_volume_stats_capacity_bytes < 0.1` for 10 minutes on the server's claim (its PVC label), naming the
  runbook `home-server.md`.

| Test | Mutation that turns it red |
|---|---|
| `a_tip_without_line_is_refused` (replication, fakes) | admit a tip in a push that does not move `line` |
| `line_moves_only_to_its_next` (replication): a `line` whose `previous` is not the old value | skip the `previous` check |
| `nothing_is_deleted` (replication, both roles) | allow a deletion under `fenced/` |
| `a_collision_is_created_once` (replication) | admit a collision moved forward |
| `plain_takes_only_forward` (replication) | admit a non-fast-forward of the root |
| `inbox_refusals_are_serve_gits` (patches): every refusal of `serve-git`'s former judge | drop the barrier right's check |
| `no_user_is_refused`, `another_volumes_user_is_refused` (the service's test program `hooks`, real git) | read the volume from the user, not the repository |
| `a_producer_writes_only_the_inbox` (service): a producer's `line` push refused; its patch admitted | judge a producer by the role |
| `the_hook_is_the_binary` (the CLI's test program `server_hook`): a bare repository with the server's config refuses a writer's tip without `line` through the real `agentfs` | exit 0 on a refusal |
| `tree_history_names_land` (`agentfs-csi` `tests/server_git.rs`, F14): a `lines/` leaf of a `.gitattributes` and a directory `.gitattributes` land; `.git` refused | ignore `hasDotgit` too |
| `the_fsck_list_is_this_gits` (`server_git.rs`): the list's release is `ci/git-release` and `git --version` | edit the list's first line |
| `stale_locks_cleared_at_start` (server_admin unit, F15) | skip `packed-refs.lock` |
| `rotation_finishes_only_on_the_new_generation` (server_admin unit, real git, F16): pending while `line` was last moved by generation 1 and while a `fenced/*` remains; done after a release by generation 2 | finish at once |
| `resolve_takes_only_saves` (server_admin unit) | delete any ref named |
| `a_server_mirror_is_a_plain_follower` (controller unit) | make the mirror's repository a home |
| `AgentfsGitServerDiskLow` promtool test | drop the claim label match |
| `ci/e2e-chart-server.sh`: many under-limit blobs in one stage land; a producer's patch lands with the next stage; a planted ref lock is gone after a server restart; a rotation's finish waits for the pod's restart | (the script's own assertions) |

Run: `cargo clippy -p agentfs-contracts -p agentfs-replication -p agentfs-patches -p agentfs-service -p agentfs-cli
-p agentfs-csi --all-targets -- -D warnings`; `cargo nextest run -p agentfs-contracts -p agentfs-replication
-p agentfs-patches -p agentfs-service -p agentfs-csi -p agentfs-repo`; `cargo nextest run -p agentfs-cli --bin agentfs
fork_cmd:: reference_tests plan_reads_only_env_vars` and the CLI's new test program `server_hook`; the reference tests of `docs/configuration.md`; promtool for `deploy/alerts`; `bash -n` and `shellcheck` on the
changed scripts. Land:

```sh
P="crates/agentfs-contracts/src/remote.rs crates/agentfs-contracts/src/patches.rs crates/agentfs-replication/src/admit.rs \
   crates/agentfs-patches/src/admit.rs crates/agentfs-service/src/hooks.rs crates/agentfs-service/src/lib.rs \
   crates/agentfs-service/tests crates/agentfs-cli/src/server_hook.rs crates/agentfs-cli/src/serve_git.rs \
   crates/agentfs-cli/src/main.rs crates/agentfs-cli/tests crates/agentfs-csi/src crates/agentfs-csi/tests examples/docker/git-server \
   charts/agentfs-csi deploy/alerts ci/e2e-chart-server.sh ci/alerts-prometheusrule.sh .github/workflows/image.yml \
   docs/configuration.md docs/telemetry.md"
git add -A -- $P && git commit -m "feat(server): the chart's git server as a full remote" -- $P \
 && git push origin HEAD:claude/bold-hopper-72ixu2
```

### S6: one transport for tree remotes

Runs with S4. **Owns:** `crates/agentfs-transport` but `Cargo.toml`'s dependencies (`rustix` is committed; its
features table is S6's); `crates/agentfs-contracts/src/replication.rs` and `remote.rs`'s `LineObjects`;
`crates/agentfs-replication/src/{lib,mirror}.rs`, `mirror/tests.rs`, `lease/tests.rs` (fakes);
`crates/agentfs-test-home/src/{lib,ssh,tls}.rs`; `crates/agentfs-service/{Cargo.toml,src/mirrors.rs,
src/patches.rs,src/home_host.rs,src/home.rs,tests}`; `crates/agentfs-engine/src/operator_settings.rs`;
`crates/agentfs-cli/Cargo.toml` (features only); `Dockerfile` (`openssh-client`); `docs/architecture.md`,
`AGENTS.md`'s transport row, `docs/library/agentfs-transport.md`; `docs/telemetry.md`, `deploy/alerts/` and
`charts/agentfs-csi/templates/alerts.yaml` where a mirror's failure label value changes.

```rust
// agentfs_contracts::remote
pub trait LineObjects { /* as built */ fn owner(&mut self, commit: CommitId) -> Result<TipOwner, LocalFailure>; }
                                                         // its Agentfs-Volume-Id trailer; the commit fetched first
// agentfs_contracts::replication: the old port deleted
//   deleted: trait Remote (push, owner_of), RefPush, Rule, Applied, PushReport, RemoteError
//   kept: TipOwner (the lay-out's snapshot), PushFailureKind (the recording engine's, until M9)
pub enum Outcome { /* as built */ Failed { label: AlarmLabel, message: String, retry_in: Duration } } // was kind

// agentfs_replication
impl<R: Remote + LineObjects> Mirror<R> { /* new, wait, offer, finish, settle, stop_may_end, last, seen, remote: as built */ }

// agentfs_transport::program
pub enum BindError { /* as built */ NoSsh, SshFiles { remote: String, why: String } }  // Protocol: git:// and others only
pub fn check(spec: &RemoteSpec) -> Result<(), BindError>;   // was git_remote::check; the engine's settings call it
pub struct FetchedInbox { pub updated: Vec<(PatchNumber, CommitId)> }   // moved from git_remote
impl GitProgram {
    pub fn bind(spec: &RemoteSpec, kept: &Path, state: &Path, stop: Arc<PushStop>) -> Result<Self, BindError>; // + ssh
    pub fn fetch_inbox(&mut self, inbox: &Path, prefix: &Prefix, timeout: Duration) -> Result<FetchedInbox, RemoteFailure>;
}
// agentfs_transport::stop
pub enum ChildError { Cancelled, Io(std::io::Error) }
impl PushStop {
    /// `command` run in its own process group to its exit, reported by a waiting thread. Refused once cancelled;
    /// a cancel kills a running child's group unless `local` (a path remote's push runs to its end).
    pub fn run(&self, command: std::process::Command, local: bool) -> Result<std::process::Output, ChildError>;
}
// agentfs_test_home (committed): SshClient { new, key_file, passphrase_file, public }, TestHome::ssh, SshHome
//   { stalling, url, known_hosts_line, offered }; TestHome::https, HttpsHome { url, ca_file, logins_seen }
```

**Deleted:** `git_remote.rs`, `git_remote/fetch.rs`, `git_remote/tests.rs` (`GitRemote`, `StaleLocks`,
`clear_stale_locks`, `LockNotRemoved`), the service's `https` and `ssh` features and the CLI's forwarding of them,
every use of `remote_auth`, `ssh_transport` and `claim` outside `agentfs-core`.

Contract points:

- **SSH** (§6) through `GIT_SSH_COMMAND`: `ssh -F /dev/null -o UserKnownHostsFile=<agentfsKnownHosts>
  -o GlobalKnownHostsFile=/dev/null -o StrictHostKeyChecking=yes -o IdentitiesOnly=yes -o IdentityFile=<agentfsSshKey>
  -o IdentityAgent=<agentfsSshAgent or none> -o PasswordAuthentication=no -o KbdInteractiveAuthentication=no
  -o UpdateHostKeys=no -o ConnectTimeout=<s> -o ServerAliveInterval=<s> -o ServerAliveCountMax=<n>`, `HOME` an empty
  directory of the kept repository; a passphrase through `SSH_ASKPASS` (a wrapper that prints the file) with
  `SSH_ASKPASS_REQUIRE=force`; host certificates by the known_hosts file's own `@cert-authority` lines.
  `protocol.allow` gains `ssh`. `connection::check` keeps its rules.
- **Children** (§6): every git child goes through `PushStop::run`. A push not started when the stop cancels is
  `RemoteFailure::Cancelled`; a started network call is killed with its group (no `git-remote-https` or `ssh` is
  left); a path push runs to its end, so no ref lock is left. A stale lock found is `AlarmLabel::RefLocked`.
- **Mirrors on the new port.** An attempt lists the prefix and the published branch; for each carried ref: absent,
  created (a collision) or forwarded; equal, nothing; a value its history `reaches`, forwarded; else fetched at
  depth 1 and `owner`: another volume's is `HeldBy`, its own a divergence saved under `diverged/`, create or forward
  (F12). The push is not atomic; each ref's result is read by listing again, never from git's text. The tree side
  binds `GitProgram` with `kept` at `<state>/replication/<remote>.git` (node-homed) or `CacheDir::kept` (a cache).
- **The patch fetch** of the queue at mount goes through `GitProgram::fetch_inbox`, so an `https` home's
  `agentfsCAInfo` is read (today libgit2 refuses a private CA: `PatchFetchFailed: ... the SSL certificate is
  invalid`).

| Test | Mutation that turns it red |
|---|---|
| `ssh_host_key_checked_before_authentication` (transport, `SshHome`): a known_hosts naming another key is `UntrustedHost` and the server saw no key offered | `StrictHostKeyChecking=accept-new` |
| `ssh_reads_no_home_ssh` (transport): a `~/.ssh/config` whose `ProxyCommand` fails is never read | drop `-F /dev/null` and the empty `HOME` |
| `ssh_key_with_a_passphrase` (transport) | drop `SSH_ASKPASS_REQUIRE` |
| `a_stall_ends_the_call` (transport, `SshHome::stalling`) within the stall limit | drop `ServerAliveInterval` and `ConnectTimeout` |
| `a_push_not_started_is_cancelled` (transport) | spawn after a cancel |
| `a_path_push_runs_to_its_end_on_a_stop` (transport, `TestHome` paused in `pre-receive`): landed, no `.lock` left | kill local children too |
| `a_network_push_is_killed_with_its_group` (transport, `HttpHome` paused): no child of the call left | kill only the direct child |
| `a_mirror_reads_its_result_by_listing` (replication, fakes) | take a ref as landed from the push's report |
| `a_foreign_prefix_is_held_by` (replication, fakes) | judge a fetched tip's owner as ours |
| the replication mirror tests and the service's `tests/mirrors.rs`, ported to the new port with their mutations | each test's own |
| `a_mirror_over_ssh_lands` (service, `SshHome`) | drop `ssh` from `protocol.allow` |
| `a_patch_fetch_from_an_https_home_reads_its_ca` (service `tests/patches.rs`, `HttpsHome`): with `agentfsCAInfo` fetched, without it `PatchFetchFailed` | pass `sslCAInfo` only on pushes |
| image build: `ssh -V` in the runtime stage | drop `openssh-client` |

Run: `cargo clippy -p agentfs-contracts -p agentfs-replication -p agentfs-transport -p agentfs-test-home
-p agentfs-engine -p agentfs-service -p agentfs-cli --all-targets -- -D warnings`; `cargo nextest run
-p agentfs-contracts -p agentfs-replication -p agentfs-transport -p agentfs-test-home -p agentfs-service -p agentfs-repo`;
`cargo nextest run -p agentfs-engine --lib operator_settings` (the remote settings' check);
`ci/check-deps.sh`. Land:

```sh
P="crates/agentfs-transport crates/agentfs-contracts/src/replication.rs crates/agentfs-contracts/src/remote.rs \
   crates/agentfs-replication/src/lib.rs crates/agentfs-replication/src/mirror.rs crates/agentfs-replication/src/mirror \
   crates/agentfs-replication/src/lease crates/agentfs-test-home/src crates/agentfs-service/Cargo.toml \
   crates/agentfs-service/src/mirrors.rs crates/agentfs-service/src/patches.rs crates/agentfs-service/src/home_host.rs \
   crates/agentfs-service/src/home.rs crates/agentfs-service/tests crates/agentfs-engine/src/operator_settings.rs \
   crates/agentfs-cli/Cargo.toml Dockerfile docs/architecture.md AGENTS.md docs/library/agentfs-transport.md \
   docs/telemetry.md deploy/alerts charts/agentfs-csi/templates/alerts.yaml"
git add -A -- $P && git commit -m "feat(transport): one git program for every tree remote" -- $P \
 && git push origin HEAD:claude/bold-hopper-72ixu2
```

### S7: the recording engine keeps its own transport

Runs with S5, after S6. Q3 "A": the libgit2 and russh code moves into `agentfs-core`, unchanged in behaviour,
until M9 deletes it. **Owns:** `crates/agentfs-core`, `crates/agentfs-transport` (its `Cargo.toml` included),
`crates/agentfs-git/{Cargo.toml,src/lib.rs,src/setup.rs}`, `Cargo.lock`, `ci/check-deps.sh`, `docs/architecture.md`,
`AGENTS.md`'s transport, core and leaves rows, `docs/library/transport.md`, `docs/library/core.md`,
`docs/development.md`'s build settings and its `check-deps.sh` lines.

| From `agentfs_transport` | To `agentfs_core::remote` (a module of its own, `remote.rs` and `remote/`) |
|---|---|
| `remote_auth` (`AuthState`, `RemoteAuth`, `SshRemote`, `SshScope`) | `remote::auth` |
| `claim` (`Claim`, `claim`) | `remote::claim` |
| `ssh_transport` (`register`, `run_command`; its tests) | `remote::ssh`, behind core's `ssh` feature |
| `ssh_transport::test_server` (`TestServer`, `Mode`, `LfsAnswer`, `Fixture`, ...) | `remote::ssh::test_server`, `#[cfg(test)]` and `ssh`, unchanged: core's unit tests (`remote::ssh`, `lfs::ssh_auth`, `patch::fetch`) are its only users. Not `agentfs_test_home::ssh`, which has no host certificates, no `git-lfs-authenticate` and one fixed host key |
| `failure::classify` | `remote::failure::classify` |
| `proxy::git_options` | `remote::proxy::git_options` |
| `stop::PushStop::enter(local) -> Result<(), git2::Error>` | `remote::stop::enter(stop: &PushStop, local: bool) -> Result<(), git2::Error>`, mapping `Cancelled` to `git2::Error::from_str` of its message |
| `init` (libgit2 and the SSH transport, once) | `remote::init` |
| `connection::check_keyed`, `connection::check`, `connection::HTTPS`; `ConnectionError::{HttpsUnsupported, SshUnsupported}` | deleted from the transport: they read its `https` and `ssh` features, which go. Core's `config::validate_transport` runs `connection::check_rules`, then refuses by `remote::HTTPS` and `remote::SSH` with `ConfigError::{HttpsUnsupported, SshUnsupported}`, beside `LfsHttpsUnsupported`, whose check reads `remote::HTTPS` too |

```rust
// agentfs_core::remote
/// Whether this build pushes to `https://` remotes and LFS endpoints (core's `https` feature).
pub const HTTPS: bool = cfg!(feature = "https");
/// Whether this build pushes to `ssh://` and scp-like remotes (core's `ssh` feature).
pub const SSH: bool = cfg!(feature = "ssh");
pub fn init();
// agentfs_core::config::ConfigError, two variants added; their messages are byte-for-byte the transport's
// (`crates/agentfs-cli/tests/cli/cli_push.rs` pins the ssh one)
#[error("{key}: https remotes need agentfs built with the `https` cargo feature")] HttpsUnsupported { key: String },
#[error("{key}: ssh remotes need agentfs built with the `ssh` cargo feature")]     SshUnsupported { key: String },

// agentfs_transport::stop
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the push was cancelled at shutdown; nothing was sent")]
pub struct Cancelled;
impl PushStop { pub fn enter(&self, local: bool) -> Result<(), Cancelled>; }

// agentfs_git: `setup` behind a feature `libgit2` (default on), the timeouts outside it
pub mod git_cli;                                                   // no git2: the `git` program only
pub const SERVER_CONNECT_TIMEOUT_MS: std::ffi::c_int = 30_000;     // moved from setup.rs, unchanged
pub const SERVER_IO_TIMEOUT_MS: std::ffi::c_int = 300_000;         // the git program's stall limits too
#[cfg(feature = "libgit2")] pub fn init();                         // setup.rs, unchanged
```

```toml
# crates/agentfs-git/Cargo.toml
git2 = { version = "0.21.0", default-features = false, optional = true }
libgit2-sys = { version = "0.18.8", default-features = false, optional = true }
[features]
default = ["libgit2"]
libgit2 = ["dep:git2", "dep:libgit2-sys"]
# crates/agentfs-transport/Cargo.toml: no git2, russh or tokio among its dependencies; no [features]
agentfs-git = { version = "0.1.0", path = "../agentfs-git", default-features = false }
# crates/agentfs-core/Cargo.toml
https = ["git2/https", "ureq/native-tls"]
ssh = ["dep:russh"]          # russh as the transport had it; core's tokio already has rt, net, time, io-util
# dev: agentfs-transport without `test-util`; tokio with `process` for the test server
```

Stays in `agentfs-transport`, with no `git2`, `libgit2-sys`, `russh` or `tokio`: `program`, `connection::{check_rules,
ConnectionError}`, `credentials`, `known_hosts`, `remote_url`, `watched`, `failure::{redact_url, scrub_userinfo}`,
`proxy::{parse, for_remote, redact, git_uses_proxy, Refused, DEFAULT_PORT}`, `stop::{PushStop, PushPhase,
LOCAL_UPDATE_CAP, ChildError, Cancelled}`. Its `https`, `ssh` and `test-util` features go. Every other crate that uses
`agentfs-git` (core, the engine, the service, the CLI) keeps the default: libgit2's one setup stays one function.
Outside core nothing uses a moved item (checked on 5d6f39f), so no other crate's source changes; the core users to
repoint are `push.rs`, `patch/fetch.rs`, `fork/{start,receive,deliver}.rs`, `release.rs`,
`lfs/{ssh_auth,client,endpoint}.rs`, `config.rs`, `history.rs` and `service.rs`.

| Test | Mutation that turns it red |
|---|---|
| `ci/check-deps.sh`: `cargo tree -p agentfs-transport -e normal` holds no `git2`, `libgit2-sys`, `russh` or `tokio`; the binary's checks as before | take `agentfs-git` with its default features in the transport |
| `ci/check-deps.sh`: `cargo check --locked -p agentfs-transport --lib` (`ok   transport alone`), so `agentfs-git` builds without `libgit2` | `mod setup` outside `#[cfg(feature = "libgit2")]` |
| every moved test, in core, green with its old mutation; `agentfs-git`'s three setup tests unchanged | each test's own |
| `cargo nextest run -p agentfs-core --features ssh` over `remote::ssh::test_server` (`untrusted_hosts_never_see_the_key`) | skip `check_server_key`'s known_hosts match in `remote::ssh` |
| `cli_push::ssh_remotes_are_validated` (the CLI's `cli` tests), unchanged: a default build refuses an ssh remote with the transport's old message | `validate_transport` without the `remote::SSH` refusal |

Run: `cargo clippy -p agentfs-git -p agentfs-transport -p agentfs-core --all-targets -- -D warnings` (and `--features
ssh` on core where the container builds it); `cargo clippy -p agentfs-git --no-default-features -- -D warnings`;
`cargo nextest run -p agentfs-git -p agentfs-transport -p agentfs-core -p agentfs-repo`; `cargo nextest run -p
agentfs-cli --test cli cli_push::ssh_remotes_are_validated`; `ci/check-deps.sh`. Land:

```sh
P="crates/agentfs-core crates/agentfs-transport crates/agentfs-git/Cargo.toml crates/agentfs-git/src/lib.rs \
   crates/agentfs-git/src/setup.rs Cargo.lock ci/check-deps.sh docs/architecture.md AGENTS.md \
   docs/library/transport.md docs/library/core.md docs/development.md"
git add -A -- $P && git commit -m "refactor(core): the recording engine keeps its libgit2 transport" -- $P \
 && git push origin HEAD:claude/bold-hopper-72ixu2
```

### S8: the cache kept across moves

Runs with S10, after S5 and S7. **Owns:** `crates/agentfs-contracts/src/phase.rs` and `phase/tests.rs`;
`crates/agentfs-volume`; `crates/agentfs-engine/src/cache.rs` and its tests; `crates/agentfs-service/src/home_host.rs`,
`src/lib.rs`, `tests/home_host.rs`; `crates/agentfs-cli/src/evict_cmd.rs`, `src/main.rs`; `crates/agentfs-csi/src/
{evict,kube,main,node,supervisor}.rs`, `tests/supervisor.rs`; `charts/agentfs-csi/templates/rbac.yaml`,
`deploy/csi/rbac.yaml`; `ci/e2e-csi-home.sh`, `ci/e2e-csi-move.sh`, `ci/e2e-csi-node-death.sh`, `ci/e2e-csi.sh`;
`docs/configuration.md`.

```rust
// agentfs_contracts::phase
pub enum Phase { LayingOut { pod: Label, line: Option<LineValue>, pending: Option<LineValue>,
                             kept: Option<LineValue> },  // the settled line of the kept cache; serde default none
                 /* the others as built */ }
// agentfs_volume::phase
pub enum Effect { /* as built */ Keep }                 // the host ends, the cache kept, its record Settled

// agentfs_service (re-exported from home_host)
pub enum Evicted { Removed, Absent, NotSettled(Box<Phase>) }
pub fn evict(cache: &CacheDir, lock: CacheLock) -> Result<Evicted, ServiceError>;   // steps `Evict`, Writer::Evict

// agentfs-cli (committed): `agentfs evict --cache ROOT --volume-id UUID`, evict_cmd::evict(cache, volume)
// agentfs_csi::evict (committed): gone(cached, live) -> BTreeSet<VolumeId>; EvictWatch { new, run }
// agentfs_csi::kube
impl Kube { pub async fn list(&self, path: &str) -> Result<(Vec<Value>, String), KubeError>;   // items, resourceVersion
            pub async fn watch(&self, path: &str, from: &str)
                -> Result<impl Stream<Item = Result<WatchEvent, KubeError>>, KubeError>; }
pub enum WatchEvent { Added(Value), Modified(Value), Deleted(Value), Gone }   // Gone: 410, list again
```

Contract points: `settle` becomes `Settled { line }` with `Effect::Keep` (the domains dropped, the worker stopped and
joined, `ended`, nothing removed), so §5's "Until the kept cache (S8) exists" line goes. `Settled` + `Published`
lays out with `kept: Some(line)`; once the take lands, a take whose `previous` is `kept` emits `Reopen` (the state
area staged as it is, `fetch.git` never made), any other `LayOut` over the kept `state/history.git`, so a fetch
brings only the difference (D3). `Settled` + `Evict` is `Removing` + `Remove`, the record last. The plugin answers
NodeUnpublish of a settled cache OK with no host, as built; it starts no host for a settled record at its start.
The eviction watch lists this driver's PersistentVolumes, then watches from the list's `resourceVersion`, and runs
`agentfs evict` for each cache `gone`; a 410 lists again. RBAC: the node plugin's ClusterRole gains `list` and
`watch` on `persistentvolumes`.

| Test | Mutation that turns it red |
|---|---|
| `settled_keeps_the_cache` (volume): `Settled` emits `Keep`; `Evict` emits `Remove` | emit `Remove` at settle |
| `a_kept_cache_reopens_its_line` (volume) | emit `LayOut` when the take's previous is `kept` |
| `a_moved_line_lays_out_over_the_kept_history` (volume) | emit `Reopen` when the line moved |
| `every_pair_is_decided` (volume), extended to `Keep` and `kept` | a catch-all arm |
| `the_record_is_pinned` (contracts), with `kept` | (pinned form) |
| `the_same_line_reopens` (service `home_host`): serve, unpublish, settled with `state/` kept; publish again on the same root serves with no lay-out | lay out anew |
| `a_return_fetches_only_the_difference` (service, `HttpHome`): after another root served two stages, the fetch downloads only their objects | remove `state/` at settle |
| `evict_removes_only_a_settled_cache` (service) | evict a `Serving` record |
| `gone_is_what_no_volume_names` (csi unit) | evict every cache |
| `ci/e2e-csi-move.sh`: a claim deleted, its caches gone from both nodes; `ci/e2e-csi-home.sh` reads a settled cache kept after a move | (the scripts' assertions) |

Run: `cargo clippy -p agentfs-contracts -p agentfs-volume -p agentfs-engine -p agentfs-service -p agentfs-cli
-p agentfs-csi --all-targets -- -D warnings`; `cargo nextest run -p agentfs-contracts -p agentfs-volume -p agentfs-engine
-p agentfs-service -p agentfs-csi -p agentfs-repo --features agentfs-engine/failpoints`; the reference tests of
`docs/configuration.md`; `bash -n` and `shellcheck` on the changed scripts; helm lint is CI's. Land:

```sh
P="crates/agentfs-contracts/src/phase.rs crates/agentfs-contracts/src/phase crates/agentfs-volume \
   crates/agentfs-engine/src/cache.rs crates/agentfs-engine/src/cache crates/agentfs-service/src/home_host.rs \
   crates/agentfs-service/src/lib.rs crates/agentfs-service/tests/home_host.rs crates/agentfs-cli/src/evict_cmd.rs \
   crates/agentfs-cli/src/main.rs crates/agentfs-csi/src/evict.rs crates/agentfs-csi/src/kube.rs crates/agentfs-csi/src/main.rs \
   crates/agentfs-csi/src/node.rs crates/agentfs-csi/src/supervisor.rs crates/agentfs-csi/tests/supervisor.rs \
   charts/agentfs-csi/templates/rbac.yaml deploy/csi/rbac.yaml ci/e2e-csi-home.sh ci/e2e-csi-move.sh \
   ci/e2e-csi-node-death.sh ci/e2e-csi.sh docs/configuration.md"
git add -A -- $P && git commit -m "feat(csi): keep a settled cache until its volume is deleted" -- $P \
 && git push origin HEAD:claude/bold-hopper-72ixu2
```

### S10: the home traces replayed on the service

Runs after S8, alone. **Owns:** `crates/agentfs-model` (`src/home.rs`, `tests/home.rs`,
`planted/corpus.toml`); `crates/agentfs-conformance` (`src/home.rs`, `tests/home.rs`); `crates/agentfs-test-home/src/lib.rs`
(the held front). Re-cut 2026-12-09 from the S10 erratum: a power cut that lost nothing is replayed as a crash, and
the replay's home is reached through a front that holds each push and its reply, so a Lose is a real lost reply.

```rust
// agentfs_model::home
pub fn run(seed: u64, record: &mut dyn FnMut(&Action, &HomeWorld)) -> Result<(), check::Violation>;
                                                         // the random run of tests/home.rs, moved here, each step
                                                         // and each step of its fair finish handed to `record`
                                                         // with the world after it
pub const REGRESSION: &[u64];                            // moved from tests/home.rs
pub const STEPS: usize;                                  // moved from tests/home.rs
impl HomeWorld {
    pub fn line(&self) -> Option<(&'static str, Option<String>)>;  // the line's kind and hold
    pub fn lost(&self) -> u32;               // records the last step's PowerCut dropped unbuilt; 0 after any other step
    pub fn pod(&self) -> Option<&str>;       // the attachment's pod
    pub fn pending(&self, node: NodeId) -> bool;  // its record holds a pending write
    pub fn taken(&self, node: NodeId) -> bool;    // its lay-out has landed its take
    pub fn saved(&self, node: NodeId) -> bool;    // its fenced cache has saved what the home lacks
    pub fn flights(&self, node: NodeId) -> usize; // its pushes sent and not yet applied
    pub fn waiting(&self, node: NodeId) -> bool;  // its host awaits a push's reply
}
// agentfs_test_home (committed)
impl TestHome {
    pub fn held_front(&self, on_push: impl Fn(HeldPush) + Send + Sync + 'static) -> io::Result<HeldFront>;
}
pub struct HeldFront;                                    // url(); dropped, it stops as an HttpHome does
pub struct HeldPush;                                     // one receive-pack request, held unsent at the front
impl HeldPush {
    pub fn apply(&mut self) -> io::Result<()>;           // sent to the home, its answer read and held; once
    pub fn lose(&mut self);                              // the client's connection closed now; unapplied, the
                                                         // request still applies at `apply`, its answer dropped
    pub fn deliver(self) -> io::Result<()>;              // applied if not yet, the answer written, the connection closed
    pub fn updates(&self) -> Vec<RefUpdate>;             // the request's ref updates, in its order
}
pub struct RefUpdate { pub old: String, pub new: String, pub name: String }  // deletes(): `new` all zeros
// agentfs_conformance::home (committed)
pub enum Scope { Replayed, Outside(&'static str) }
pub fn scope(action: &Action, after: &HomeWorld) -> Scope;  // a PowerCut with after.lost() > 0 is
                                                         // Outside("power-loss job"); every other action Replayed
pub struct Disagreement { pub step: usize, pub action: Action, pub detail: String }
pub struct HomeReplay;                                   // new(nodes), step(action, after), agrees(world),
                                                         // finish(): no push held the model never showed;
                                                         // until_save_held(node), for the scenarios
pub struct Replayed { pub steps: usize, pub ended_at: Option<usize> }
pub fn replay_seed(seed: u64) -> Result<Replayed, Disagreement>;
```

**The power cut.** The model's PowerCut drops the records not built, then restarts the host as a Crash does
(`HomeWorld::step`): with every record built, the two steps are the same step. `lost()` says which it was, read on
the world after the step that `run` hands `record`. A PowerCut that lost nothing is replayed as a Crash; one that lost
records needs the page cache dropped, which one process cannot do, and ends that trace's replay, counted. Records
are made only while a node serves, so every power cut before a seed's first serving step lost nothing. Which
regression seeds reach a power cut that loses records moves with the model's generator; `home_regression_seeds_replay`
checks that each seed's replay reaches its first serving step before it ends.

**The held front.** The model's push is a Send at Attempt and an Apply later; Lose drops the host's wait, at once,
whether the push has applied or not (`host.waiting` or `host.reply`), and the push still applies at its Apply. On a
`file://` home the push's `receive-pack` is the client's child and holds its standard error, so the host hears
nothing until the hook lets it go (probed: a killed `git push` held in `pre-receive` keeps its caller's read of
standard error open until the release). So each node's host reaches the home through its own `HeldFront` over the
one `TestHome`, an HTTP front built on the same `git http-backend` runner as `TestHome::http`, and the front is the
network: a receive-pack request waits there unsent until `apply`; its answer waits until `deliver`; `lose` closes the
client's connection, which ends the host's `git push` at once (probed: an HTTP push whose connection closed while the
home held it returns at once; the home applied it on release). Fetches, the push's advertisement and a receive-pack
request whose body is a lone flush packet (git's probe before a large pack) are served at once. No `pre-receive` hook
is used, so no push passes a hook being re-armed.

Contract points:

- Each node is a cache root with its own `HomeHost`, driven by a loop that does its `HostWork` as the binary's host
  does: the patch queue run, the views opened and closed, and each take of its domains that landed or failed settled
  (`Domains::settle`, which ends a landed patch's fork) and fed to the host as `ForkEnded`. Each host, and each
  opening again, is minted its launcher and its `PublishCap` by the replay, its own composition root (`HomeHost::open`
  takes the capability by value).
- `step(action, after)` makes `action` and waits, on the hosts' wakes and the fronts' pushes, never a timer, until
  the real side shows what `after` shows or a deadline fails the step: an Attempt hands its node's held wakes to its
  host until the node's record shows `after`'s and the replay holds `after`'s flights of that node.
  `agrees(after)` then compares, and only compares.
- Every push reaching node `n`'s front is held; a step applies and delivers only what `after` shows. A push that moves
  the line (`HeldPush::updates`) is `n`'s flight once `after` has more flights of `n` than the replay holds; one the
  host sends first waits, unsent, until the model sends. Any other (a fenced save) is applied and delivered in the
  first step whose `after` shows each ref it writes (a deleted ref gone; refs the model does not keep show nothing).
  A push still held at a trace's end that the model never showed is a disagreement (`finish`).
- A send the client refused before it reached the front (`git` checks a lease on the advertisement, so a stage leased
  at a line already moved is never sent) stands for the model's flight when `after` has one more flight of `n` than
  the replay holds: the host's answer to it is held as a flight's is, Apply applies nothing (the model's push against
  the moved line is refused too), and the answer is handed to the host when the model's host takes its reply. A
  refused send the model did not make is the host's next wake. The replay tells a send's answer from the host's other
  wakes by its debug form, and a refused one from an answer of a push that reached the front by counting those.
- Apply applies `n`'s oldest flight. Its answer is delivered when the model's host takes its reply (`n`'s next
  Attempt); Lose loses `n`'s newest flight not yet lost, applied or not.
- PluginRestart, Crash and a PowerCut that lost nothing first lose every flight of that node, then drop the host and
  open it again on the same root: a plugin restart ends every host of the plugin, and the new plugin starts one per
  cache not settled. Die loses them, drops the host and marks the node dead; Return opens it again. A dropped host's
  pushes the model never counted (early sends, saves) are dropped unsent. ForcedDetach lets another node publish. A
  lost push still applies at its Apply.
- A lay-out not yet begun (the model's `LayingOut` with no take landed or pending) agrees with no record: the real
  Publish is made at the model's first Attempt of it, so the take reads the line the model reads.
- HomeDown and HomeUp move the home's directory away and back; MirrorAttempt feeds the host's followers (two more
  `TestHome`s); ProducerPush pushes an `inbox/<n>` with `git` straight to the home's path; OperatorWrite moves a tip
  with `TestHome::operator_write`.
- `agrees` compares the home's ref names, the line's kind and hold, and each node's phase name, a real `Settled` or
  no record both matching the model's settled or absent.

**The planted corpus:** `bytes_point_after`'s `find` is re-anchored on `world/points.rs` as it is since 4404c6a (the
`out_of_scope` trace call is gone):

```text
            } else {
                let due = self.groups.bytes_due(o.tree, g, bytes.len());
                self.point_if(due);
            }
        }
        if self.groups.write(id, at, bytes)
```

with its `replace` unchanged in meaning (the byte trigger read after the write).

| Test | Mutation that turns it red |
|---|---|
| `home_regression_seeds_replay` (conformance `tests/home.rs`): every seed of `REGRESSION` replays with no disagreement until its end or a power cut that lost records, and reaches at least one serving step before that | in `agentfs-service`, treat a send's `JudgeNext` as landed; or answer `Unpublish` OK at `Serving`; or send a stage without `line` (each once, then restored) |
| `the_scenarios_replay` (conformance): `tests/home.rs`'s six scenarios as traces, the lost reply among them, each ending with `finish` | as above |
| `a_send_refused_before_the_front_is_the_models_flight` (conformance): node 0 sends a stage leased at a line node 1's take has moved; the model's flight is the refused send, and node 0 is fenced at the Attempt after its Apply | hand a refused send's answer to the host at once |
| `a_fenced_save_waits_for_the_model_to_save` (conformance): the host's fenced save is held at the front until the model saves, then the cache settles | deliver a save at once |
| `a_save_is_shown_once_the_world_has_each_ref_it_writes` (conformance unit) | a save shown whatever the world has |
| `held_front_names_a_held_pushs_updates` (test-home unit) | `updates` that reads no command |
| `a_power_cut_is_replayed_only_when_it_lost_nothing` (conformance unit, on a model world stepped to each case) | answer `Replayed` for a power cut that lost records; or `Outside` for one that lost none |
| `held_front_*` (test-home unit): a push held unsent until `apply`; an answer held until `deliver`; `lose` before `apply` ends the client at once and the update still lands at `apply`; `lose` after `apply` ends the client with the update landed; a fetch served at once | `apply` a no-op; `lose` that keeps the connection; serve a receive-pack request at once |
| the model's `tests/home.rs`, on `home::run` | the model's mutants, as built |
| `planted/run.py --anchors-only` reports no stale anchor, and `--only bytes_point_after` turns red | the old anchor |

Run: `cargo clippy -p agentfs-model -p agentfs-test-home -p agentfs-conformance --all-targets -- -D warnings`;
`cargo nextest run -p agentfs-model -p agentfs-test-home -p agentfs-conformance` (the regression tier only); `cargo
nextest run -p agentfs-transport -p agentfs-service` (the test home's other users); `python3
crates/agentfs-model/planted/run.py --anchors-only --work <scratch>` and `--only bytes_point_after` (the `model-runs`
skill). Land:

```sh
P="crates/agentfs-model crates/agentfs-conformance crates/agentfs-test-home"
git add -A -- $P && git commit -m "test(conformance): the home traces replayed on the service" -- $P \
 && git push origin HEAD:claude/bold-hopper-72ixu2
```

### S11: acceptance, Hermes on a server-homed claim

Runs alone, last. **Owns:** `ci/e2e-hermes-kind.sh` (a mode `csi-home`), `ci/hermes/k8s/csi-home/`,
`ci/kind-cluster.sh` (two workers for this mode), `.github/workflows/hermes.yml` (a matrix row and its path
filters), the runbooks' steps the job runs (`docs/runbooks/home-*.md`), `Cargo.lock`, `docs/architecture.md`,
`docs/configuration.md` and this page's S11 row. No product code: a failure it finds is an erratum against the
slice that owns the code.

Done: upstream Hermes on a class with `homeRemote: agentfs-server`, the chart's server enabled, a scripted chat
loop writing its SQLite session store the whole time (the live writer), survives in order:

1. **A drain** of its node: NodeUnpublish answers `ABORTED` until the release lands (R1); the pod starts on the
   other worker; its database is its group's last point and passes `integrity_check`; every turn Hermes answered
   before the drain is in it.
2. **A plugin restart** on the serving node (the node plugin's pod deleted): Hermes keeps writing; the line stays
   held by its pod; the new plugin sends no `Publish` and no `Unpublish`; a new turn is recorded.
3. **A forced detach**: the serving worker stopped (`docker stop`), tainted `node.kubernetes.io/out-of-service`
   (F9); the pod starts on the other worker, which takes the line (`fenced/<old pod>/line` saved); Hermes serves
   its last recorded state; the worker started again, its cache fences, saves its tail under `fenced/` and is
   removed; `AgentfsHomeFencedSaves` would fire (its counter read from the host's metrics).

| Check | Mutation that turns it red (run once on a branch, not kept) |
|---|---|
| the job, three steps above | `phase::step` answering `Unpublish` OK at `Serving`; the plugin sending `Unpublish` at its shutdown |

Run: `bash -n` and `shellcheck` on the script; `cargo nextest run -p agentfs-repo` (workflow pins and path
filters); the job itself runs only on CI (`hermes.yml`). Land:

```sh
P="ci/e2e-hermes-kind.sh ci/hermes/k8s/csi-home ci/kind-cluster.sh .github/workflows/hermes.yml docs/runbooks \
   Cargo.lock docs/architecture.md docs/configuration.md docs/target-architecture/future/remote-backed-rework.md"
git add -A -- $P && git commit -m "test(ci): Hermes on a server-homed claim with a live writer" -- $P \
 && git push origin HEAD:claude/bold-hopper-72ixu2
```

## 14. Costs

- **A drain with a timeout, or a node gone six minutes before its pods stop,** is a node death: a forced take. A
  fenced pod's node drains once its copy is saved under `fenced/`.
- **One durable record write per push;** an unresolved pending holds back newer stages.
- **A child process per remote call;** the image gains `openssh-client`. Two transports until M9 (Q3).
- **GitHub's and GitLab's `atomic` is not checked;** the create probe decides.
- **The writer's pushes are unbounded:** a runaway workload can fill the server's disk; the alarm is the guard.
- **One server replica** (Q1): while it is down every server-homed start and planned stop waits (R1).
- **A rotation finishes** only once each server-homed pod has restarted or released.
- **CI:** about 15 more runner-minutes and 2 to 3 minutes of wall clock per push; the model's full sweep once, at the
  end of S9.

## New terms

| Term | Meaning | Existing term it could be |
|---|---|---|
| phase record | the durable phase of one cache on one node | `.laying-out`, `state.settled` |
| take grant | the right to take, from a Publish message or an operator's command | "forced move" |
| pending | the one line value a writer has sent and not resolved | none |
| follower | a push fed only landed values: a mirror, the published branch | "mirror" |
| repository role | home or plain, set when a repository is made | none |
| producer login | a login that may only add patches | none |
| login generation | the `.<n>` of a login's user; rotation adds the next | none |
| kept repository | `remotes/<name>.git`: line commits, borrowing `state/` | the home's work repository |
| alarm label | what a remote's answer says went wrong, for an alarm; never a verdict | `PushFailureKind` |
| publish capability | a host's right to turn the plugin's Publish requests into take grants, minted once by its composition root (`PublishCap`) | `LaunchCap`, `IntegratorCap` |
| host work | an effect of the phase machine that the host's caller carries out: the patch queue's run, the views' open and close (`HostWork`) | none |
