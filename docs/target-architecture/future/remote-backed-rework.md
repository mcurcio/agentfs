# Remote-backed volumes, reworked around one lease

**Design of the rework of remote-backed volumes (a volume whose history lives on a git remote, its home, while a
node holds only a cache of it). Nothing here is built: every slice's status is "not built". The commit that lands
the last slice deletes this page and moves the behaviour into [remotes](../../remotes.md#homes),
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
    kind: LineKind,               // Create | Take | Stage | Release
    hold: Option<Label>,          // the pod uid holding; none only at create
    state: LineState,             // Held | Released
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
| `LayingOut` | unpublished after a take landed or while one is pending | `Leaving` |
| `Serving` | Unpublish | `Leaving` |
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
- **Logins** are random 256-bit tokens. The provisioner writes the Secret first (on `AlreadyExists` it reads it and
  checks its volume), then `ensure` gives the server the hash; a different hash is `LoginMismatch`. Each volume has a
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
  state/                         the state area: every fetch lands here; its objects are never pruned
  remotes/<name>.git             line commits only, borrowing state/'s objects; refs keep/line, keep/pending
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
| Pausing home | `pre-receive` waits on a FIFO (D1); a client killed mid-push (F10) | the test crate `agentfs-test-home` |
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
S9**; S3; **S4 ∥ S6**; **S5 ∥ S7 ∥ S8 ∥ S10**; S11. S3 crosses four packages, the tracer's exception: the new
requests and their consumers are one compile unit. A docs slice per milestone (after S3, S5, S7, S11) carries the
prose pages and runbooks. Slices S1a, S1b, S2, S9 and S3 have frozen pages below; the others get theirs when they
are cut.

| Slice | Owns | Done when | Status |
|---|---|---|---|
| **S1a shared types** | `agentfs-contracts` (`remote`, `phase`, `replication::line`, `caps`); the skeletons of S1b's, S2's and S9's modules and the test crate `agentfs-test-home`; their rows in `docs/architecture.md`; `Cargo.toml`, `Cargo.lock` | the codec round-trips; a take's parents are its `previous`; `PhaseRecord::settled` follows the table; no grant without a `Minter`; the workspace is green | not built |
| **S1b lease on real git** | `crates/agentfs-replication`, `crates/agentfs-transport`, `agentfs-test-home` | Rule L, the one pending, overtaken by content, divergence, take from depth 1, create needs `atomic`, redirects and login scope, each proved on real git with its mutation | not built |
| **S2 phase machine** | `crates/agentfs-volume`, `crates/agentfs-engine` | `step` decides every pair; the NodeUnpublish table; the record on disk survives a failpoint; the lock outlives the cache | not built |
| **S9 model** | `crates/agentfs-model`, the rules ledger | I1 to I6 and liveness checked each step; the eleven mutants planted and red; the ledger green | not built |
| **S3 tracer: the cutover** | contracts' host messages, `agentfs-service`, `agentfs-cli`'s host, `agentfs-csi`'s node side, the deletion of the built protocol, and every CI script, alert rule and manifest that breaks | one remote-backed volume on a `file://` home through the real plugin: Publish, take, stage, `phase.json`, NodeUnpublish `Aborted`, release, OK; a stale writer refused under a paused push; a lost reply sent again | not built |
| **S4 identity and logins** | contracts' `identity`, `VolumeHome::Server`; the CSI controller, attach, parameters and server admin; admission manifests; their e2e lines; `uuid`'s `v5` | one parser; a retried create keeps its id; a re-created claim gets a new repository; another volume's Secret refused; `ensure` mismatch; `revoke` keeps the repository | not built |
| **S5 the server as a full remote** | `admit` in replication and patches; `server-hook`, `serve-git`; server admin's generations; the git-server image; the fsck list; the chart; `AgentfsGitServerDiskLow` | the hook refuses a tip without `line`, deletion, no user; producer only to the inbox; the writer unbounded; tree history's names land; `.git` refused; a lock removed at start; rotation's finish waits | not built |
| **S6 one transport for tree remotes** | SSH and fetch in `GitProgram`; libgit2's tree remotes deleted; the mirror domain onto the new port; the image's `openssh-client` | host key checked before authentication; no `~/.ssh`; passphrase; stall; a path push runs to its end on a stop | not built |
| **S7 the recording engine keeps its own** | `agentfs-core` takes `remote_auth`, `claim`, the SSH transport, `failure`, `proxy` and the libgit2 half of `stop` (Q3) | `agentfs-transport` reaches no `git2` and no `russh` | not built |
| **S8 cache kept across moves (may be cut)** | the kept cache, the service's reopen, the eviction watch and its RBAC | only the difference is fetched; the same line reopens; eviction removes the record last | not built |
| **S10 conformance** | `agentfs-conformance`'s home replay | the model's regression seeds replayed on the service and `TestHome` | not built |
| **S11 acceptance** | the Hermes job, workflows, runbooks' markers | Hermes on a server-homed class with a live writer survives a drain, a plugin restart and a forced detach | not built |

**Deleted by the rework:** `holder` and `HolderRecord`; the `Home` port, `Taken`, `LinePushed`, `Outcome::{Held,
Fenced, LineMoved}`; `HomeMirror`; `HomeRemote` and its `extraHeader`; libgit2 remotes and russh on the tree side;
`decide_start` and `StartBlocked`; the `.laying-out` marker and `state.settled`; the log-text waits; the `.home-`
handle form; derived logins and the admin key; the shell `update` hook. **Migration: none**: the feature is
unreleased, and test clusters re-create their volumes.

## 13. Costs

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
