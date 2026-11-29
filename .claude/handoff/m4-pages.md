# M4 slice pages: mirrors and the published name (frozen, code architect, 2026-11-29, review round 1)

Design frame: `docs/target-architecture/future/m4-published-name-gate.md` with the owner's answers of 2026-11-29
in `OWNER-GUIDANCE.md` ((c)+(A), key A, the rename requirement), `docs/target-architecture/domains/replication.md`
(its model; where this page departs, 0.3 says so), `one-engine.md`'s M4 row. Branch `claude/bold-hopper-72ixu2`.
The skeleton commits ("feat(replication): M4 skeleton crates" and this round's) hold the shared kernel's new values
and port, the domain crate and the transport crate as compiling code; each `unimplemented!` names the slice that
fills it. Signatures in agentfs-engine, agentfs-service, agentfs-core and agentfs-cli are frozen on these pages
only: they change existing code and land with their slice.

An implementer reads section 0 and its own slice. Frozen code wins over this page; a contradiction is an erratum
(append to `.claude/errata.md` and STOP), never a local edit. Siblings share the checkout: commit only your owned
paths, named in the commit (`git add -A -- <owned> && git commit -m '<msg>' -- <owned>`). A moved body is moved
byte for byte but its paths and visibility, with `git mv` where a whole file moves; the end verifier diffs them.

## 0. Shared

### 0.1 Requirements and guidance this milestone builds on

| Source | Words (the owner's) | Kind |
|---|---|---|
| OWNER-GUIDANCE 2026-11-29 | "When the published name changes, agentfs never deletes the branch under the old name on any remote" | requirement |
| OWNER-GUIDANCE 2026-11-29 | "C and a", then "1": (c) the root always under the prefix, plus `refs/heads/<name>` where a name is set; (A) the prefix is the volume's name, fixed at create, the major a level of it, the UUID in the remote tip's trailer says whose refs they are | guidance |
| OWNER-GUIDANCE 2026-11-29 | "A": a per-remote key beside `agentfsPush` | guidance |
| AGENTS.md, Principles 5, 6, 7 (the owner's priorities) | keep operating: a failed push alarms and is retried; any remote, or none, several volumes per repository; never rewrite or force, a divergence is saved | the owner's priorities (the brief names them binding) |
| OWNER-GUIDANCE 2026-10-17 | "Remotes can come and go. It's not a error to have zero remotes" | guidance |

### 0.2 New terms

| Term | Meaning | Why needed | Existing term it could be |
|---|---|---|---|
| prefix | `refs/agentfs/<volume>/v<major>/` and `refs/notes/agentfs/<volume>/v<major>/` on a remote | the owner's (A) | "namespace" (replication.md's `Namespace`); kept as the gate page's word |
| carried refs (`Carried`) | the refs a mirror sends, as built at one point: root head, collision refs, row tips, notes tips | the port's input | replication.md's "carried ref"; not "record", which is the journal's |
| published name / branch | `agentfsRootBranch`'s value / `refs/heads/<value>` on that remote | the owner's (c) | the recording engine's "branch"; kept apart because a tree volume's local branch is `root` |
| mirror | one remote's copy of one volume, and the domain object that decides it (`Mirror`) | git-model §4, the model's `mirror::Mirror` | replication.md's "replica" is one ref on one remote; a mirror holds all of them |
| attempt, offer | one or two pushes on one connection each / the driver handing the mirror a built point | replication.md's "attempt" | none |
| holder | the volume whose UUID a prefix's commit carries, when not this one | the owner's (A) | none |
| divergence save | this volume's value pushed under `diverged/...` when another writer moved one of its refs | replication.md, remotes.md | same |
| `RefPush` | one ref a push sends; never deletes | the port | the engine's `RefUpdate` is a local write that may delete: not reused |

### 0.3 Decisions (design choices, revisable)

| Item | Decision |
|---|---|
| Key spelling | `remote.<name>.agentfsRootBranch` (the owner's phrase "the name of the root branch", 2026-11-11). A short branch name, git's check-ref-format rules for `refs/heads/<value>`; refused: `HEAD`, a leading `-`, `refs/...`, `agentfs`, `agentfs/...` (the recording engine's `refs/heads/agentfs/<volume>` would meet it as a directory/file conflict). A bad value leaves that remote out (logged), never stops the volume |
| The major | `agentfs_contracts::replication::MAJOR = env!("CARGO_PKG_VERSION_MAJOR")`: `v0` while the version is 0.x (the gate page's pictures say `v1`) |
| Remote layout | `P = refs/agentfs/<volume>/v<MAJOR>/`, `N = refs/notes/agentfs/<volume>/v<MAJOR>/`. `P root`; `P collisions/<tree>/<loser>`; `P rows/volume`, `P rows/trees/fork/<n>`, `P rows/clients/<tree>`; `N verify`, `N verify-evidence`; saves `P diverged/root/<found>`, `P diverged/rows/<row path>/<found>`, `N diverged/verify/<found>`, `N diverged/verify-evidence/<found>` (`Prefix::diverged(CarriedRef, found)`); the plain branch `refs/heads/<published name>`. Fork lines are not carried; their losing commits go as collision refs |
| Rules | create-only for collision refs; create-or-fast-forward for every other ref. No type can say "delete" or "force" (0.5) |
| Identity | judged on every stopped ref of the prefix: the found commit's `Agentfs-Volume-Id` trailer (`Remote::owner_of`, memoized per commit). Another volume's UUID on any of them: `HeldBy` (the root's holder first), nothing sent. This volume's UUID or none: a divergence, saved. A commit on this volume's history is this volume's: a tree volume starts empty (`startFrom` is not built, docs/csi.md), so its store holds no other volume's commit |
| Divergence save | named from the ref and the found commit, so a restart or a retry finds the same name and nothing is persisted (no push-state file; departs from RP7's "pending name", 0.4). Every attempt tries the original ref first, so an operator's repair is seen at the next due attempt. A save fast-forwards with the value. The plain branch, collision refs and a save that itself diverged are only reported |
| Settlement | per remote, `root_held`: the prefix's root holds the carried root. The plain branch never counts |
| When attempts are due | `Mirror::offer` decides (domain): the first offer; after a failure, at the retry schedule's end only; after a cancel, at once; else when the carried root or collision refs changed since the last attempt (git-model §4: "a move of the root or a recorded collision makes a push due"); rows and notes go with the next attempt and the stop's last one. One thread per remote; built events while an attempt runs coalesce (the driver reads the newest point). Failure backoff `RetrySchedule::delay(failures)`, `DEFAULT` 60 s doubling to 15 min, the one home of the recording engine's `pushInterval` default and backoff cap. Divergence, refusal and `HeldBy` do not back off: the next due attempt retries. No spacing: `agentfs.pushInterval` stays not built (cost 0.4) |
| Stop | the recording engine's shutdown, reused (`docs/remotes.md` "At shutdown", `agentfs_core::service`): `Domains::stop_mirrors(grace)` builds every record appended, then gives each mirror not settled through it one last attempt (`Mirror::finish`), all within `grace` (`--push-grace`, default 5 s, `0s` skips it; S3 gives `mount` and `host` the flag). At the grace's end every attempt is cancelled (`PushStop::cancel`): one still negotiating sends nothing; a local or `file://` update past negotiation is waited for at most `LOCAL_UPDATE_CAP` (10 s) more, as exiting inside it leaves a ref lock; a network attempt still sending is left on its thread, which holds only its read-only handle and ends when its push returns, touching nothing of the volume. Bounds: `stop_mirrors` at most build + grace + 10 s; `Drop` without it is grace 0, at most 10 s; `abandon` cancels and waits only for a local update, at most 10 s, and never joins |
| What M4 emits (M5 adds alarms) | stderr lines from the service's driver when `Offered::changed`: `tree PushFailed: <remote>: <kind>: <message>; retry in <delay>`, `tree PushDiverged: <remote>: <ref> holds <found>; saved as <ref>` (or `; left as it is`), `tree PushRefused: <remote>: <ref>: <message>`, `tree PushHeldBy: <remote>: <ref> holds volume <uuid>'s history; nothing is pushed there`, `tree PushSettled: <remote>: held through <point>` (after any of the others clears); `final push: <remote>: <outcome>` per remote at the stop, as the recording engine prints. The launchers' `not built` log and gauge carry capability `alarms` on each mirrored remote's `remote.<name>.url` (S3). M5 replaces both with metrics and alerts |
| Which store a push reads | the transport opens `history.git` read-only, a fresh libgit2 handle per attempt, and pushes explicit `<oid>:<dst>` refspecs of the carried values; the carried values come from the built event's pointers (`History::snapshot`, one lock with the built point), never from the store's refs, which the copy after a built event can leave stale (`tree CopyStale`). Notes are not pointers: their tips are read from the store's refs |
| Owner reads | a commit the store holds: read there. A local or `file://` remote: the commit read in place, opened read-only. A smart remote: fetched alone, depth 1, into `<state>/replication/<remote>.git`, removed after; never into the volume's store; a stop cancels it (the transfer callback) |
| Which remotes are mirrored: one decision | `OperatorSettings::remotes()` (engine, the one home of tree volumes' operator keys) reads every `[remote "<name>"]` with a `url` and answers `Remotes { mirrored, left_out }`, calling the transport's `git_remote::check` on each, so every mirrored spec binds. `agentfsForkRemote = true`, a bad name, path, root branch or URL: left out with the key and why. `Domains::stage` mirrors `mirrored` (no second call to forget); `not_built()` reads the same answer (S3); the boot log prints `left_out` (S3). Read at boot; a change takes effect at the next boot (a design choice) |
| Credentials and views | `Domains::credentials_under(at)` (service: the one place holding both the specs and the volume) answers a mirrored remote's credential path under a mount point; the CLI's `Serving::open`, the one path both `mount` and `host` open a view through, refuses that view before mounting (S3). `mount` also asks it at boot for its `--view` mount points |

### 0.4 Where this departs from replication.md or the recording engine, with the cost

| Departure | M4 | Cost |
|---|---|---|
| `PushStateRepository`, audited; RP7's persisted pending name | none: every attempt judges from the remote's answer | one extra connection per due attempt while a ref is diverged; an owner read per boot per held remote (memo in memory) |
| `Replication` trait (`push`, `replace_diverged`, `fetch_start`, `line_tip`, `status`) | `Mirror::{wait, offer, finish}` plus `Domains::{mirrors, settle_mirrors, stop_mirrors, credentials_under}` | `replace_diverged`, `fetch_start`, `line_tip`, `RootAndForks`, spacing, limits, LFS, `CredentialChanged` stay unbuilt (kept on replication.md) |
| Remote set from a watched deployment config | read at boot from the operator settings | a new remote needs a restart |
| release waits for `settlement` (replication.md: "the final push within `--push-grace` goes") | the recording engine's final push within `--push-grace` kept for tree volumes; release does not wait for remotes | records appended in the last `grace` reach a remote only at a later start, or never if the state is lost; the stop is up to grace + 10 s longer (the CSI node plugin waits for a host's exit: unpublish and DeleteVolume take that much longer). Owner question 0.7 |
| `Endpoint::bind` in the domain | `RemoteSpec` holds credential paths and a URL without password or token; the transport binds (S2) | none |
| the claim under Replication | in agentfs-transport: only the service may depend on a domain crate and agentfs-core keeps using it | the domain trusts the port to judge each ref; S1's conformance tests pin it |
| a spacing between attempts (`pushInterval`) | none: one connection in flight per remote, back to back on a busy volume | each connection lists every ref of a shared remote (grows with volumes and collision refs); a forge's rate limit is met as `PushFailed` and backoff |
| push steps (`push_size::Step`, `agentfsMaxPushSize`) | none: one pack per push, built in the serving process | a first push of a large history holds its pack build in memory; `TooLarge` never arises |
| `lfs/ssh_auth.rs` moving with the SSH transport (the brief's list) | stays in agentfs-core: it is LFS's client of the SSH command runner (`ssh_transport::run_command`, which moves), and its types are `LfsError` and `endpoint::Direction`, LFS's | moving it drags the recording engine's LFS types into the transport or rewrites its error type; the orchestrator accepts or overrules this (an erratum then moves it in S2) |

Other costs: libgit2's local and `file://` transports update without compare-and-swap (`transports/local.c`,
`git_reference_create(..., force = old != 0)`), so a writer racing between the negotiation and the update there is
overwritten, as for the recording engine (docs/remotes.md "One branch per worktree"); smart HTTP and SSH compare, and
a lost race is that ref's `PushRefused` for one attempt, then a divergence. A host that refuses refs outside
`refs/heads/` refuses every prefix ref (`PushRefused`, `root_held` never true) while the plain branch updates; no forge
is tested. A push whose pack build spans a whole built batch may meet a pack the repack expired
(docs/trees.md "The repack"): `Local`, retried with a fresh handle. A crash inside a local update leaves
`<remote>/refs/...lock` (runbook row, S4).

### 0.5 Guarantees, strongest first

| Guarantee | Mechanism | Strength |
|---|---|---|
| No deletion, no force (the rename requirement; principle 7) | `RefPush.new: CommitId` (never optional), `Rule` has two arms; `GitRemote` builds refspecs in one private function, `"{new}:{dst}"` only, on an anonymous remote (no configured refspec applies) | compile time + one constructor + test |
| Only this volume's refs, of this major (RP5) | `RemoteRef` has a private field; only `Prefix` and `RemoteRef::published` build one; saves only of `CarriedRef` | construction |
| Every launcher mirrors what the settings say | `Domains::stage` starts the mirrors from `settings.remotes()`; `not_built()` reads the same answer | construction |
| Create or fast-forward, judged in the push's own connection (RP4) | the moved `claim` in libgit2's push negotiation; any failed claim aborts before anything is sent; smart servers compare and swap | test (smart HTTP and local); a cost on local remotes (0.4) |
| A remote never delays a save (RP6), and a stop is bounded | mirrors run on their own threads and read only built values; the stop's bounds in 0.3 | test |
| No credential in a view (principle 2) | `Serving::open` asks `credentials_under` before each view, `mount` also at boot | test (both launchers); a library caller mounting its own views asks it itself (docs/library/service.md) |

### 0.6 Not built in M4, said where it shows

Release waiting for remotes (0.7); `replace_diverged`; push size and blob limits, `agentfsPush`, fork remotes, LFS,
`pushInterval`, `forkRefs` (logged `not built ... (push)` or `(lfs)`); `agentfs push`, `status` on tree volumes
(refused today); alarms (M5).

### 0.7 For the owner (general guidance; the orchestrator asks it, nothing in S1 waits on it)

Background: when a tree volume stops, its last saves are built into history, and M4 then gives each remote one more
push for up to `--push-grace` (default 5 s), as the recording engine does. A remote that is slow or down at that
moment gets those last saves only when the volume next starts; if the volume's state is lost before that (an
emptyDir, a claim never served again), the remote never gets them. replication.md's target instead makes the release
wait until every remote holds the root. Question: should a tree volume's stop wait for its remotes, and for how
long (the push grace as today; until every remote holds the root, with a limit; or not at all)? Every answer fits
S1's frozen surface: `stop_mirrors(grace)` and `settle_mirrors` exist either way; only the default, and whether Volume
asks `settle_mirrors` before `VolumeReleased`, would change.

## 1. Slices

| Id | Title | depends_on | concurrent with | Goal (one line) |
|---|---|---|---|---|
| S1 | Tracer: a tree volume's carried refs on a shared remote | skeleton | none | through the library, two volumes mirror one remote (local and smart HTTP) under their prefixes, one also as `refs/heads/main`; held-by, divergence, rename, zero remotes, failure and stop all behave |
| S2 | The transports and credentials move into agentfs-transport | S1 | none (manifests, lockfile) | the recording engine's SSH, HTTP(S), proxy and credential code lives in agentfs-transport, core uses it, tree mirrors use it |
| S3 | The launchers say so | S2 | none | `mount` and `host` (so the sidecar, Docker and CSI) log, gauge, refuse credentials in views and push at stop; CI, deploy, charts and examples assert pushes arrive |
| S4 | Docs | S3 | none | the library and human docs describe M4 as built; the design pages it built are deleted and their links repointed |

Order: S1 is the tracer (the claim in negotiation against the tree store, the layout and the identity check are the
riskiest seam). S2 moves the package core imports before more importers arrive and changes manifests, so it runs
alone. S3 then S4: S4's pages and S3's `configuration.md` link to each other's new anchors, so S4 lands after S3 and
adds the links S3 could not (S3 links only to anchors that exist at its start). **CI between slices:** S1 leaves
remotes with credentials out (`BindError::NotBuilt`), so CI's authenticated git servers still see nothing; from S2's
push until S3 lands, the CI legs that assert "nothing reached the git server" are red. The milestone's gate is the
final SHA (the brief); no slice is judged by CI alone before then.

### End goals, each with its slice

| Goal | Slice |
|---|---|
| Mirrors on the tree model: due on built events, retried, never blocking a save | S1 |
| The publisher: the root's plain branch by `remote.<name>.agentfsRootBranch` | S1 (layout, parse), S3 (logged, documented in configuration.md) |
| Each volume's refs under its own prefix, with the major | S1 |
| A reused name or a re-created volume alarms naming the holder; nothing overwritten | S1 (line), M5 (alarm) |
| A rename never deletes or moves the old branch (requirement) | S1 (no deletion type; tests both ways), S3 (binary test across two boots) |
| Divergence saved; a diverged plain branch only alarms; settlement on the prefix's root | S1 |
| History a remote's reader can read: commits as recorded, line maps included | S1 (test reads `files/` and `lines/` from the remote), S4 (line-map page's answer) |
| Transports, credentials and the claim re-homed (moved) into agentfs-transport; core stays one crate and keeps pushing | S1 (claim, stop, failure kinds, backoff), S2 (the rest) |
| agentfs-replication (rank `domain`, `no_std`) and agentfs-transport (rank `transport`) | skeleton, S1 |
| Zero remotes is valid; remotes come and go (read at boot) | S1, S3 |
| Failures visible until M5 | S1 (stderr lines), S3 (`alarms` in the gauge and log) |
| Credentials never in a view | S1 (`credentials_under`), S3 (`Serving::open`, boot) |
| sidecar, Docker, CLI and CSI launchers | S1 (they mirror through `stage`), S3 (flags, logs, tests, CI) |
| The one-engine tracer: a refusing remote (the filesystem keeps working), then a push under a configured name | S3 (`ci/e2e-trees-tracer.sh`) |
| An upgraded recording volume's old branch on a remote (one-engine "Existing recording volumes") | S1 (test 5 is its behaviour), S4 (runbooks `upgrading-the-sidecar.md`, `moving.md`) |
| Technology choices, remotes, configuration, trees, git-model §4, replication.md, one-engine, crate-split, deleted pages, a transport library page | S3 (configuration.md), S4 (the rest) |
| agentfs-repo's checks green | every slice |
| Gate: ci, image and a short phase-1 run on the final SHA | the orchestrator, after S4 |

## 2. S1: the tracer

**Goal.** Through `agentfs-service`, a staged volume mirrors each remote its settings name: its carried refs under its
prefix, the root also under its published name; a second volume shares the remote. Local paths, `file://`, and
plain `http://` without credentials; credentials, SSH, HTTPS and proxies are S2's.

**Owned files.** `crates/agentfs-contracts/src/{replication.rs,name.rs,volume.rs,lib.rs}`;
`crates/agentfs-replication/**`; `crates/agentfs-transport/**`; `crates/agentfs-engine/{Cargo.toml,src/lib.rs,
src/built_refs.rs,src/operator_settings.rs}`, `crates/agentfs-engine/src/tree_actor/history/{built.rs,refs.rs,
message.rs}` and the re-exports in `tree_actor/mod.rs`; `crates/agentfs-service/{Cargo.toml,src/mirrors.rs,
src/domains.rs,src/launch.rs,src/error.rs,src/lib.rs,tests/mirrors.rs,tests/support/**}`; in agentfs-core every file that names a
moved item, at the cut: `src/{push.rs,push/claim.rs (git mv → transport),push/lease.rs (new: StartBranchMoved,
Recording, Stamp, LeaseClaim, lease_claim and their tests, cut from claim.rs),push/stop.rs (git mv → transport),
events.rs,config.rs,release.rs,service.rs,claims.rs,telemetry.rs,volume.rs,fork/{deliver,finish,receive,start,
tests}.rs,lfs/{mod,cache,client,client/tests,endpoint,pool,prune,ssh_auth}.rs,patch/{fetch,notify}.rs,
ssh_transport/tests.rs}`, `tests/it/patch_fetch.rs`, `Cargo.toml`; `crates/agentfs-cli/src/{main.rs,patch_cmd.rs}`
and `crates/agentfs-cli/tests/{launcher_mount.rs,launcher_host.rs}` (only if launchers now mirroring breaks them);
`crates/agentfs-csi/**` files that name a moved item; `docs/architecture.md` (module rows only); `Cargo.lock`.

**Frozen surface (committed in the skeleton, filled here).** `agentfs_contracts::replication`: `MAJOR`, `CommitId`
(`from_bytes`, `as_bytes`, `Display` 40 lower-case hex, `FromStr` → `NotACommitId`), `BuiltPoint(pub u64)`, `RowRef
{ Volume, Trees(ForkId), Clients(TreeId) }`, `CarriedRef { Root, Row(RowRef), Verify, Evidence }`, `Prefix { of,
volume, carried, collision, diverged }`, `RemoteRef { published, as_str }`, `Rule { CreateOnly, FastForward }`,
`RefPush { name, new, rule }`, `Applied { Created, FastForwarded { from }, UpToDate, Refused(String) }`, `PushReport
{ Sent(Vec<(RemoteRef, Applied)>), Stopped(Vec<(RemoteRef, CommitId)>) }`, `TipOwner { Volume(VolumeId), Unmarked
}`, `PushFailureKind` (moved from agentfs-core's `events.rs` with `as_str` and `Display`; variants and serde form
unchanged), `RemoteError { Failed { kind, message }, Cancelled }`, `Carried { at, root, collisions, rows, verify,
evidence }`, `RemoteSpec { name, push_url, published, files: CredentialFiles, proxy: Option<ProxySpec> }`,
`CredentialFiles` with `paths()`, `ProxySpec { url, key }`, `RetrySchedule { base, cap }` with `DEFAULT` and `delay`,
`Divergence`, `Outcome`, `PushSettled`, the port `Remote { push, owner_of }`.
`agentfs_contracts::name::{RemoteName, PublishedName}` (`parse`, `as_str`).
`agentfs_contracts::volume::VOLUME_ID_TRAILER = "Agentfs-Volume-Id"` (the engine's `message.rs` uses it).
`agentfs_replication::{Mirror, Wait, Woke, Offered}`: `Mirror::{new, wait, offer, finish, last, seen, remote}` as
their docs say. `agentfs_transport::{init, git_remote::{check, GitRemote, BindError}}`.

**Moved into agentfs-transport (bodies moved; core imports them; no re-export from core):**

```rust
// crates/agentfs-transport/src/claim.rs (git mv of core push/claim.rs, keeping Claim, claim and their tests)
pub enum Claim { Create, UpToDate, FastForward, Diverged }
impl Claim { pub fn is_ours(self) -> bool; pub fn holds_head(self) -> bool; }
pub fn claim(advertised: Option<git2::Oid>, head: git2::Oid, on_history: impl Fn(git2::Oid) -> bool) -> Claim;

// crates/agentfs-transport/src/stop.rs (git mv of core push/stop.rs; core's service.rs LOCAL_UPDATE_CAP moves here)
pub const LOCAL_UPDATE_CAP: std::time::Duration;   // 10 s, as today
pub enum PushPhase { Idle, Attempting, Updating, Finishing }   // and must_wait(), as today
pub struct PushStop(/* Mutex<State> */);
impl PushStop {
    pub fn begin_attempt(&self); pub fn end_attempt(&self); pub fn phase(&self) -> PushPhase;
    pub fn cancel(&self) -> PushPhase;
    pub fn enter(&self, local: bool) -> Result<(), git2::Error>;   // was pub(super)
    pub fn leave(&self);                                           // was pub(super)
    pub fn stopped_an_attempt(&self) -> bool;                      // was pub(super)
    pub fn cancelled(&self) -> bool;   // was #[cfg(test)] pub(crate): core's service tests use it across the crate
    pub fn cancels(&self) -> u64;      // likewise; the count is always kept (one u64 under the lock it already takes)
}

// crates/agentfs-transport/src/failure.rs (cut from core push.rs, bodies unchanged)
pub fn classify(err: &git2::Error, negotiated: bool) -> agentfs_contracts::replication::PushFailureKind;
pub fn redact_url(url: &str) -> String;
pub fn scrub_userinfo(message: &str, url: &str) -> String;   // was pub(crate): core's push, fork and patch fetch call it
```

`push::backoff` is deleted; its body is `RetrySchedule::delay`, and its callers use `RetrySchedule { base: interval,
cap: RetrySchedule::DEFAULT.cap }.delay(failures)`. `PUSH_BACKOFF_CAP` is deleted; core's `pushInterval` default is
`RetrySchedule::DEFAULT.base`. Call sites name `agentfs_contracts::replication::PushFailureKind` and
`agentfs_transport::{claim, stop, failure}` paths.

**New in agentfs-transport:**

```rust
// lib.rs: agentfs_git::init and (S2) the SSH transport's registration; idempotent; every caller opening a remote first.
pub fn init();
// git_remote.rs (skeleton): check, BindError { NotBuilt, Userinfo }, GitRemote::{bind, spec}, impl Remote
impl GitRemote {
    /// Cancels this remote's calls from another thread (`PushStop::cancel`'s rules); the driver's stop uses it.
    pub fn stop_handle(&self) -> std::sync::Arc<stop::PushStop>;
}
```

`check` (S1): `Userinfo` for a password in any URL or any user in an `http(s)` URL; `NotBuilt` for credentials, an
SSH URL or a proxy (S2 replaces this arm). `push`: one anonymous remote per call at `spec.push_url`; refspecs only
`"{new}:{dst}"`; in the push negotiation each push's old value is judged with `claim` (`FastForward`) or as
create-only (absent, or already `new`); `on_history(old)` is `old` is `new` or an ancestor of it in the store, false
for an object the store lacks; any failed claim aborts with `Stopped` listing every failed ref and its found commit,
nothing sent; otherwise `Sent` with each ref's `Applied` from the update-reference callback (no old value: `Created`;
a push absent from the negotiation: `UpToDate`). `PushStop::enter(local)` at the negotiation's end; errors through
`classify` and `scrub_userinfo`; a cancel before the negotiation ends: `RemoteError::Cancelled`. `owner_of` per 0.3.

**New in agentfs-engine** (`Cargo.toml` gains `agentfs-transport`, rank `transport` below `engine`):

```rust
// built_refs.rs: the refs Replication carries, at built points (docs/trees.md, "History trails the files")
pub struct BuiltRefs { /* History, Arc<(Mutex<bool>, Condvar)> cancel */ }
impl BuiltRefs {
    pub fn new(recording: &Recording) -> Self;
    /// The volume's bare repository, for the transport's read-only handle.
    pub fn store(&self) -> PathBuf;
    /// The carried refs at the current built point, from History's snapshot (the built event's pointers, one lock
    /// with the point); the notes tips from the store's refs. `StoreError::Damaged` for a point without a root.
    pub fn carried(&self) -> Result<Carried, StoreError>;
    /// Blocks until a built event moves the built point past `after`, then `carried()`. Never asks the builder to
    /// build. `StoreError::Stopped` once `cancel` was called or the volume stopped.
    pub fn next(&self, after: BuiltPoint) -> Result<Carried, StoreError>;
    /// Waits `at_most` or until `cancel` or the stop: `Stopped` then, `Ok(())` at the deadline.
    pub fn rest(&self, at_most: Duration) -> Result<(), StoreError>;
    /// The stop's: asks the builder to build every record appended before the call, waits for it, then `carried()`.
    pub fn built_all(&self) -> Result<Carried, StoreError>;
    /// Wakes every `next` and `rest` of this source with `Stopped`; idempotent.
    pub fn cancel(&self);
}
// operator_settings.rs
pub struct Remotes { pub mirrored: Vec<RemoteSpec>, pub left_out: Vec<LeftOut> }
pub struct LeftOut { pub remote: String, pub key: String, pub value: String, pub why: String }
impl OperatorSettings {
    /// Every `[remote "<name>"]` with a `url`, in name order: `pushurl` (else `url`), `agentfsRootBranch`, the five
    /// credential paths (absolute), `proxy` (else `http.proxy`; empty: none), then `agentfs_transport::git_remote::
    /// check`. `agentfsForkRemote = true`, a bad name, relative path, root branch or a refused check: left out.
    pub fn remotes(&self) -> Remotes;
}
```

`History` gains, `pub(in crate::tree_actor)` or narrower, the waits `BuiltRefs` needs (a built event past a point, a
deadline, a cancel that notifies its condvar, the last appended step); `refs.rs` gains `collision_of(name) ->
Option<(TreeId, Oid)>`.

**New in agentfs-service:**

```rust
// launch.rs
impl Launcher { #[must_use] pub fn with_retry(self, retry: RetrySchedule) -> Self; }   // default RetrySchedule::DEFAULT
// error.rs: ServiceError gains
    #[error("starting a mirror's thread: {0}")] MirrorThread(#[source] std::io::Error),
// mirrors.rs
pub struct MirrorStatus { pub remote: RemoteName, pub seen: Option<BuiltPoint>, pub last: Option<PushSettled> }
pub struct CredentialUnderView { pub remote: RemoteName, pub key: &'static str, pub path: PathBuf }
impl Domains {
    /// Each mirror's last offer and result, in remote name order; none for zero remotes.
    pub fn mirrors(&self) -> Vec<MirrorStatus>;
    /// Waits until history has built every record appended before the call and each mirror has been offered that
    /// point and is not mid-attempt, or `at_most` passes; answers `mirrors()`.
    pub fn settle_mirrors(&self, at_most: Duration) -> Vec<MirrorStatus>;
    /// The stop's last push and the mirrors' end, with the bounds of 0.3 "Stop"; prints `final push:` lines.
    /// Idempotent: a second call answers `mirrors()`.
    pub fn stop_mirrors(&mut self, grace: Duration) -> Vec<MirrorStatus>;
    /// A mirrored remote's credential path at or under `at` (both resolved), if any.
    pub fn credentials_under(&self, at: &Path) -> Option<CredentialUnderView>;
}
```

`Domains::stage` (signature unchanged) starts one mirror per `settings.remotes().mirrored`, each on a thread
`tree-mirror-<remote>` that only waits (`Mirror::wait` → `BuiltRefs::next` or `rest`) and offers, and prints a line
for each `Offered::changed`; zero remotes start no thread. `restore` for `end_fork` starts none. `Drop` runs
`stop_mirrors(Duration::ZERO)` unless it ran; `abandon` cancels every mirror and waits only for a local update (at
most `LOCAL_UPDATE_CAP`) before it forgets the domains.

**Acceptance (through the real artifact: `crates/agentfs-service/tests/mirrors.rs`, real volumes, real bare remotes,
assertions read with the `git` program; a test-only smart HTTP server, `git http-backend` behind `tiny_http` (as `agentfs serve-git` runs it),
in `crates/agentfs-service/tests/support/git_http.rs`, with hooks to stall `git-receive-pack` and to move a ref before
it; `tiny_http` a dev-dependency of the service).**

1. `two_volumes_share_one_remote`: `vol-a` (published `main`) and `vol-b` (none) write a file each; after
   `settle_mirrors`, `refs/agentfs/vol-a/v0/root` and `refs/heads/main` equal vol-a's root head; `refs/agentfs/vol-b/
   v0/root` equals vol-b's; no `refs/heads/*` but `main`; each prefix holds `rows/volume` and `rows/clients/root`;
   `git show refs/agentfs/vol-a/v0/root:files/<aa>/<bb>/<name>` is the file's bytes and the commit's tree holds
   `lines/` and `names/` (pushed as recorded). Run once on a local path and once over smart HTTP.
2. `a_reused_name_is_held_by_its_first_volume`: a second state area creates `vol-a` again (new UUID); its mirror ends
   `HeldBy { holder: <first UUID> }`, the remote's refs are byte for byte unchanged, the line names the UUID. Variant:
   the remote's root deleted by an operator, rows left: still `HeldBy`, nothing under `diverged/`.
3. `a_rename_leaves_the_old_branch`: stage with `main`, save, stop; stage with `trunk`, save: `trunk` is the new head,
   `main` the old head, unmoved after a third save; stage with `main` again: `main` fast-forwards (it is the published
   name again; renaming back publishes under it).
4. `a_moved_root_is_saved_not_overwritten`: an outside `git push --force` moves `P root` to an unrelated commit
   without trailers; the next due attempt leaves it, writes `P diverged/root/<found>` = the head, `root_held` false;
   the attempt after moves the save forward; restoring the remote's root to an ancestor makes the next attempt
   `root_held` true. A row moved the same way is saved as `P diverged/rows/volume/<found>`, apart from the root's.
5. `a_diverged_published_branch_only_alarms`: `refs/heads/main` moved by another writer (as an upgraded recording
   volume's old branch is): the prefix keeps advancing, `main` is untouched, no save is written for it.
6. `zero_remotes_is_a_volume`: no remote section: no thread, `mirrors()` empty; saves, unstage and release behave
   as before.
7. `a_failing_remote_never_delays_a_save`: a remote path that does not exist; saves complete while the mirror reports
   `Failed { kind: Unreachable, .. }` with growing `retry_in` (`with_retry(RetrySchedule { base: 50 ms, cap: 200 ms
   })`); once the bare repository exists the next retry is `Pushed`. A volume dropped while its mirror rests on a 1 h
   schedule drops within 5 s.
8. `a_stop_never_waits_on_a_stalled_network_push`: the HTTP server stalls `git-receive-pack`; `stop_mirrors(200 ms)`
   returns within 2 s, the drop then within 2 s more, the remote's refs unchanged; `abandon` likewise.
9. `the_stop_pushes_the_last_records`: a save, then `stop_mirrors(5 s)` at once: the remote's root and `rows/volume`
   hold the store's values after the drop (`VolumeReleased`'s row included).
10. `only_a_moved_root_or_collision_makes_an_attempt_due`: counted from the HTTP server's request log: a rows-only
    built event opens no connection; a save opens one.
11. `a_lost_race_on_a_smart_remote_is_refused_not_overwritten`: the HTTP server moves `P root` between the
    advertisement and `git-receive-pack`: the ref keeps the outside commit, the outcome lists it refused.
12. `a_collision_ref_is_pushed_create_only` and `notes_are_pushed_per_volume`, as their names say; a pre-created
    collision ref at another commit is left and reported.
13. Unit tests: `agentfs-replication` over a fake `Remote` (every arm of `offer`, `finish`, `wait`, the owner memo,
    the backoff reset, `changed`); `agentfs-transport` `git_remote` against bare repositories (a failed claim sends
    nothing; the refspec builder never emits `+` or an empty source; `check`'s cases); contracts' names and layout
    (`MAJOR == env!("CARGO_PKG_VERSION_MAJOR")`, check-ref-format cases, `agentfs/x` refused, every `diverged` name
    distinct per `CarriedRef`); `OperatorSettings::remotes` (fork remote, bad values, userinfo left out); `BuiltRefs::carried` answers the built
    pointers after `git update-ref` moved `refs/heads/root` in `history.git`.

**Mutation probes.** (a) the refspec becomes `+{new}:{dst}` → 4 fails. (b) `offer` treats every stopped found commit
as `Unmarked` → 2 fails. (c) the published ref built under the prefix → 1 fails. (d) `MAJOR` hard-coded `"1"` → 13.
(e) create-only judged as fast-forward → 12's pre-created ref moves. (f) `next` ignores `cancel` → 7 fails. (g) a
stopped push not aborted → 4 fails. (h) `stop_mirrors` joins every thread → 8 fails. (i) `offer` attempts on every
built event → 10 fails. (j) `stage` skips the mirrors → 1 fails. (k) `BuiltRefs::carried` reads the store's refs →
the engine unit test that moves `refs/heads/root` in `history.git` after a built event (`git update-ref`) sees the
moved value, not the built one.

**Local commands.** `cargo fmt --all --check`; `cargo clippy -p agentfs-contracts -p agentfs-replication -p
agentfs-transport -p agentfs-engine -p agentfs-service -p agentfs-core -p agentfs-cli -p agentfs-csi --all-targets
-- -D warnings`; `cargo nextest run -p agentfs-contracts -p agentfs-replication -p agentfs-transport -p
agentfs-service -p agentfs-repo`; `cargo nextest run -p agentfs-engine`; `cargo nextest run -p agentfs-core`;
`cargo nextest run -p agentfs-cli`. **CI only:** the full gate (0 of S1's tests need it).

## 3. S2: the transports and credentials move

**Goal.** The recording engine's remote machinery moves whole into agentfs-transport; agentfs-core keeps every push
behaviour and test green through it; `GitRemote` authenticates as core does, so tree mirrors reach HTTP(S) (with
`agentfsCredentials`), SSH (key or agent, host key checked first) and proxied remotes. `BindError::NotBuilt` goes.

**Owned files.** Moved with `git mv`, then their `crate::` paths fixed: `crates/agentfs-core/src/{remote_auth.rs,
ssh_transport.rs,ssh_transport/tests.rs,remote_url.rs,proxy.rs,credentials.rs,known_hosts.rs,watched.rs}` →
`crates/agentfs-transport/src/`. New `crates/agentfs-transport/src/connection.rs`. Edited:
`crates/agentfs-transport/{Cargo.toml,src/lib.rs,src/git_remote.rs}`; agentfs-core's `Cargo.toml`, `lib.rs`,
`config.rs`, `history.rs`, `push.rs`, `patch/fetch.rs`, `fork/*.rs`, `lfs/{endpoint,client,ssh_auth}.rs` and their
tests; `crates/agentfs-engine/src/operator_settings.rs` (credential and proxy fields only);
`crates/agentfs-cli/{Cargo.toml,src/main.rs}`; `crates/agentfs-service/Cargo.toml`; `ci/check-deps.sh` (if its
package lists move); `docs/architecture.md` (module rows); `Cargo.lock`.

**Frozen surface.**

```rust
// agentfs-transport/src/connection.rs: the transport's rules for one remote, their one home
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConnectionError {
    // agentfs-core's ConfigError::{SshOnly, SshPassword, SshUrl, SshCredentials, SshNoIdentity, SshKeyAndAgent,
    // SshPassphraseWithoutKey, SshNeeds, SshUnsupported}, moved with their fields and messages
}
/// `validate_transport`'s checks (moved from agentfs-core config.rs) on `spec`.
pub fn check(spec: &RemoteSpec) -> Result<(), ConnectionError>;
// remote_auth.rs
impl RemoteAuth { pub fn new(spec: &RemoteSpec) -> Self; /* the rest as today */ }
// proxy.rs: parse, redact, git_uses_proxy as today; agentfs-core's ProxySetting is deleted for RemoteSpec's ProxySpec
// git_remote.rs: git_remote::check = Userinfo, then connection::check
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BindError {
    #[error(transparent)] Connection(#[from] ConnectionError),
    #[error("remote {remote}: the URL carries a password or token; put it in agentfsCredentials")] Userinfo { remote: String },
}
```

agentfs-core: `ConfigError` loses the moved variants and gains `#[error(transparent)] Connection(#[from]
agentfs_transport::connection::ConnectionError)` (messages unchanged, so `config_reference` and the CLI's message tests
hold); `RemoteSettings` gains `pub fn spec(&self) -> RemoteSpec`, its `proxy` field becomes `Option<ProxySpec>`;
`history::init_git` calls `agentfs_transport::init`, which registers the SSH transport once. Features: transport `ssh
= ["dep:russh", <its runtime deps>]`, `https = ["git2/https"]`; core `ssh = ["agentfs-transport/ssh"]`, `https =
["git2/https", "ureq/native-tls", "agentfs-transport/https"]`; service `ssh`, `https` forward to transport; cli `ssh`,
`https` forward to core and service. The library crate `agentfs` keeps no features (check-deps: no TLS, no SSH in
what it links).

**Acceptance.** Every agentfs-core test passes unchanged in meaning (with `--features ssh` too); the moved
`ssh_transport` tests pass in agentfs-transport; new `git_remote` tests over the moved in-process SSH server: carried
refs pushed with a key; refused for an unknown host key before any key is offered (`UntrustedHost`, nothing sent);
`check` refuses each `ConnectionError` case; a credential is presented only to the push URL's host (the moved
`RemoteAuth::answer` tests).

**Mutation probes.** (a) `RemoteAuth::answer` drops the bound-host check → the moved wrong-host test fails. (b)
`check` skips `connection::check` → the SSH-without-known_hosts test fails. (c) the SSH scope is not entered around
`push` → the SSH push test fails as unreachable.

**Local commands.** `cargo fmt --all --check`; `cargo clippy -p agentfs-transport -p agentfs-core -p agentfs-engine -p
agentfs-service -p agentfs-cli --all-targets -- -D warnings` and again with `--features ssh` on the crates that have
it; `cargo nextest run -p agentfs-transport --features ssh`; `cargo nextest run -p agentfs-core --features ssh`;
`cargo nextest run -p agentfs-engine -p agentfs-service`; `cargo nextest run -p agentfs-core --test config_reference`;
`cargo nextest run -p agentfs-cli --bin agentfs reference_tests plan_reads_only_env_vars`; `ci/check-deps.sh`.
**CI only:** `--features https` (OpenSSL); CI legs asserting nothing reaches a git server go red until S3 (section 1).

## 4. S3: the launchers say so

**Goal.** Every launcher of a tree volume (`agentfs mount` and `agentfs host`, so the sidecar, the Docker examples,
the CLI and the CSI driver's hosts) logs and gauges its mirrors, refuses a credential in a view, and pushes at its
stop; every CI script, deploy example, chart and Docker example that said push is not built asserts it now arrives.

**Owned files.** `crates/agentfs-engine/src/operator_settings.rs` (classify, `not_built`, `BUILT_KEYS`),
`crates/agentfs-engine/src/telemetry/tests.rs`; `crates/agentfs-cli/src/launcher/{mod.rs,settings.rs,serving.rs,
host.rs,command.rs}` and the cli tests that assert the old lines (`tests/launcher_mount.rs`, `tests/launcher_host.rs`,
`tests/cli/deploy_examples.rs`); a new module `launcher_mirror` in the cli's test programs (per docs/development.md,
"Test programs"); `crates/agentfs-csi/src/{params.rs,lib.rs}` and `tests/grpc.rs` (texts); every file under `ci/`,
`deploy/`, `charts/`, `examples/` and `.github/workflows/` that says tree volumes push nothing or asserts it: at the
cut `ci/{e2e-docker,e2e-kind,e2e-csi,e2e-csi-forks,e2e-chart-server,e2e-trees-tracer,e2e-telemetry,e2e-alerts,
e2e-hermes-kind,csi-sanity}.sh`, `ci/hermes/**`, `ci/k8s/{kustomization.yaml,config/config}`,
`ci/k8s-csi/driver/profiles/ci.config`, `ci/k8s-csi/forks/driver/profiles/cifork.config`,
`deploy/{sidecar/config/config,csi/profiles/example.config,examples/hermes/config,examples/hermes/README.md}`,
`charts/agentfs-csi/{templates/NOTES.txt,ci/server.yaml,README.md (helm-docs, regenerated)}`,
`examples/docker/{config/remote,compose.yaml,compose.remote.yaml}`, `.github/workflows/f8.yml` (comments);
`docs/configuration.md` (the whole file: its tree-volumes table is checked).

**Frozen surface.**

```rust
// agentfs-engine operator_settings.rs
pub enum Capability { Push, Patches, Lfs, Alarms, Other }   // Alarms new: as_str "alarms"; meaning:
// "pushes run; a failed, diverged or refused push is logged on stderr (tree Push... lines), never alarmed"
impl OperatorSettings {
    /// As today, but each `remote.<n>.url` is judged by `remotes()`: a mirrored remote's → Alarms, a left-out
    /// remote's → Push. Every other key by the private `classify`: pushurl, agentfscredentials, agentfssshkey,
    /// agentfssshkeypassphrase, agentfssshagent, agentfsknownhosts, proxy, agentfsrootbranch, http.proxy → built;
    /// agentfsmaxblobsize, agentfsmaxpushsize, agentfspush, agentfsforkremote, agentfs.pushinterval,
    /// agentfs.forkrefs → Push; the LFS keys as today; any other remote.<n>.<key> (fetch, push, mirror, ...) → Other.
    pub fn not_built(&self) -> Vec<NotBuilt>;
}
/// The keys a mirrored remote's section is built for, lower-cased (`remote.<n>.` stripped), and `http.proxy`.
pub const BUILT_KEYS: &[&str];
// agentfs-cli launcher/settings.rs
pub(super) struct BootSettings { pub not_built: Vec<NotBuilt>, pub settings: OperatorSettings, pub left_out: Vec<LeftOut> }
```

`at_boot` logs each `left_out` as `warning: remote <name> is left out: <key> = "<value>": <why>`. `Serving::open`
refuses a view at a mount point `Domains::credentials_under` answers for (`mount`: exit 1 before serving, naming the
remote, key and path; `host`: the open request refused as `RefusalKind::MountFailed`, its message naming them; no new wire kind). `mount` and `host` gain
`--push-grace DURATION` (default `5s`, as `run` and `serve-history`), and `Serving::finish` calls
`domains.stop_mirrors(push_grace)` before the domains drop. CSI: `ON_DELETE_NOT_BUILT` no longer says "pushed nowhere";
`lib.rs`'s "Nothing here talks to a remote" goes.

**Acceptance.** `launcher_mirror` through the binary (no FUSE: `agentfs host`, or `mount` where the tests already run
it): a local bare remote with `agentfsRootBranch = main` gets the prefix and `main`; the boot logs `not built:
remote.origin.url (alarms): ...`; a second boot with `trunk` leaves `main`; a credential path under the mount point
refuses the boot, and a host's open there is refused; a remote with a bad `agentfsRootBranch` is left out (its line,
and its url logged `(push)`) and the volume serves; a stop prints `final push: origin: ...` and the remote holds the
last save. An engine test: every `BUILT_KEYS` key has a row in configuration.md's tree-volumes table, and every row
there is a `BUILT_KEYS` key or `remote.<name>.url` (whose row says pushes run and failures are logged, `alarms`).
CI scripts assert pushes arrive (`git ls-remote` shows `refs/agentfs/<volume>/v0/root`, and `refs/heads/<name>` where
a profile sets one) where they asserted "nothing reached the git server", and the `(alarms)` line where they asserted
`(push)`. `ci/e2e-trees-tracer.sh` gains the one-engine tracer's two M4 steps: a remote that refuses (unreachable URL)
while the workload's writes succeed and `tree PushFailed` is logged; then a remote with `agentfsRootBranch` whose
`git ls-remote` shows the prefix and the branch.

**Mutation probes.** (a) `not_built` keeps `remote.<n>.url` as `Push` for a mirrored remote → the log assertion
fails. (b) `Serving::open` skips `credentials_under` → the host refusal test passes the open. (c) `Serving::finish`
skips `stop_mirrors` → the last-save test fails.

**Local commands.** `cargo fmt --all --check`; `cargo clippy -p agentfs-engine -p agentfs-cli -p agentfs-csi
--all-targets -- -D warnings`; `cargo nextest run -p agentfs-engine`; `cargo nextest run -p agentfs-cli`; `cargo
nextest run -p agentfs-cli --bin agentfs reference_tests plan_reads_only_env_vars`; `cargo nextest run -p agentfs-csi`;
`cargo nextest run -p agentfs-core --test config_reference`; `cargo nextest run -p agentfs-repo`; `bash -n` on each
edited script; helm-docs for the chart README where installed (else CI's `helm.yml` judges it). **CI only:** FUSE
mounts, docker (compose-remote over HTTP with credentials), kind sidecar, CSI on kind, the chart's git server (f8),
Hermes (hermes.yml), alerts (alerts.yml), helm.

## 5. S4: docs

**Goal.** A reader of the library and human docs finds M4 described as built, in the present tense; the design pages
it built are gone.

**Owned files.** `docs/remotes.md` (a section for tree volumes: layout, the key, rename and renaming back, held-by,
divergence and its save names, settlement, when attempts run, the stop and `--push-grace`, the log lines, the costs
of 0.4; the recording engine's sections kept, marked as its); `docs/trees.md` (operator settings, replication);
`docs/architecture.md` (Crates, "Technology choices": the transports reused and why, the moved modules' history,
Data flow "The push loop" for tree volumes; not the module rows); `docs/library/{domains,service,engine,core,agentfs}.md`
and a new `docs/library/transport.md` (agentfs-transport's API: `GitRemote`, `check`, the claim, `PushStop`, the
failure kinds), listed in `docs/README.md` and `docs/SUMMARY.md`; `docs/target-architecture/git-model.md` §4 rows (root,
collisions, rows, notes) and its paragraph on the major; `docs/target-architecture/domains/replication.md` (keep only
its unbuilt parts, 0.6); `docs/target-architecture/future/{one-engine,crate-split,line-map-and-renames,module-cut}.md`;
`docs/target-architecture/{README,rules-ledger,system}.md` (links); delete `docs/target-architecture/future/
root-branch-name.md` and `docs/target-architecture/future/m4-published-name-gate.md`; `docs/runbooks/{divergence,
stuck-pushes,upgrading-the-sidecar,moving}.md` (tree-volume rows: held by another volume, a diverged prefix ref, a
diverged plain branch, an upgraded volume's old branch on the remote, a host refusing refs outside `refs/heads/`, a
ref lock left by a crash inside a local update); `docs/{csi,telemetry,supported-configurations,deployment,docker,
helm}.md` wherever they say tree volumes push nothing; `docs/configuration.md` (links to S4's new anchors only);
`AGENTS.md` (Layout rows for the two crates, the `f8.yml` row); `README.md` where it says push is not built;
`crates/agentfs-model/src/mirror.rs` (its comment link, if replication.md goes).

**Acceptance.** `cargo nextest run -p agentfs-repo` green (links, anchors, crate paths, cargo commands, ranks, one
path per item); `cargo nextest run -p agentfs-model --test ledger` green (load the `model-verification` skill first);
mdbook builds in docs.yml (CI). `git grep -n -I -i -E "push(es)? (is )?not built|pushes nothing|pushed nowhere|no
remote yet"` finds no page saying tree volumes push nothing.

**Mutation probe.** Leave one link to `root-branch-name.md` → agentfs-repo's link check fails.

**Local commands.** `cargo nextest run -p agentfs-repo`; `cargo nextest run -p agentfs-model --test ledger`. **CI
only:** `docs.yml` (mdbook, README Docker quick start).

## 6. Review dispositions (round 1)

| # | Finding | Disposition |
|---|---|---|
| 1 | S1 misses moved items' consumers; `PushStop`'s test hooks | Accepted: S1 owns every file naming a moved item (listed); `enter`, `leave`, `stopped_an_attempt`, `cancelled`, `cancels` frozen `pub`, the count always kept; `PushFailureKind`'s `Display` moved with it (skeleton) |
| 2 | Stop joins mirrors without bound | Accepted: the recording engine's shutdown reused; network attempts never joined; local update ≤ 10 s; bounds stated for `stop_mirrors`, `Drop`, `abandon`; test 8 |
| 3 | The last records never reach a remote | Partly accepted: the final push within `--push-grace` (prior art, test 9) delivers them when the remote answers; whether release should wait for remotes is put to the owner (0.7), answer-neutral to S1's surface |
| 4 | Credential check misses `host` and library callers | Accepted: `Domains::credentials_under` (service), asked by `Serving::open` for both launchers; library callers documented (0.5) |
| 5 | No CAS on local remotes; no smart-protocol test | Accepted: cost stated (0.4); S1 runs tests 1, 8, 10, 11 over a smart HTTP server; RP4 graded test on smart HTTP, cost on local |
| 6 | Identity only on a stopped root | Accepted for a deleted root with rows left (identity on every stopped found commit; test 2 variant). Refuted for an on-history commit of another volume: tree volumes start empty (`startFrom` not built, docs/csi.md), so the store holds none |
| 7 | An attempt at every built event | Accepted: due only on a root or collision change (git-model §4), decided by `Mirror::offer`; test 10. Spacing stays unbuilt, its cost stated |
| 8 | `diverged/<found>` loses the ref | Accepted: `Prefix::diverged(CarriedRef, found)`; notes saves under `refs/notes/...` (skeleton) |
| 9 | Unowned files saying push is not built | Accepted: assigned to S3 (ci, deploy, charts, examples, workflows) and S4 (docs, AGENTS.md, README) |
| 10 | S3 and S4 in parallel cross-link | Accepted: S4 depends on S3 |
| 11 | Two one-engine goals unowned | Accepted: the tracer's steps in S3's `e2e-trees-tracer.sh`; the upgraded volume's old branch in S1 test 5 and S4's runbooks |
| 12 | Four places decide the mirrored set; mirroring optional | Accepted: `OperatorSettings::remotes()` decides (with the transport's `check`), `stage` mirrors it, `not_built` reads it |
| 13 | Domain state machine in the composition root | Accepted: `Mirror::{wait, offer, finish}` and `Offered::changed` in the domain; the service thread only waits and offers (skeleton) |
| 14 | Records read from possibly stale store refs | Accepted: `BuiltRefs::carried` reads History's snapshot pointers; notes from the store, stated |
| 15 | Userinfo in `push_url` | Accepted: `check` refuses a password or an `http(s)` user (`BindError::Userinfo`, skeleton) |
| 16 | Second push `Stopped`; `Failed` promise | Accepted: a stopped second push is `Failed (NonFastForward)`, retried; `RemoteError::Failed` doc corrected (skeleton) |
| 17 | Misattributed quotes | Accepted: "read at boot" is a design choice; R1 cited as AGENTS.md's principles |
| 18 | `lfs/ssh_auth.rs`; moves not `git mv`; `RetrySchedule::DEFAULT` duplicate | Accepted: `git mv` for whole files, byte-identical cuts, `DEFAULT` the one home (core's cap and default derive from it). `ssh_auth.rs` stays in core, argued in 0.4, flagged for the orchestrator to accept or overrule |
| 19 | `BUILT_KEYS` test contradicts `url` | Accepted: the test admits `remote.<name>.url` as the one non-`BUILT_KEYS` row |
| 20 | Hosts refusing refs outside `refs/heads/` | Accepted as a cost (0.4) and a runbook row (S4); not testable without a forge |
| 21 | Renaming back moves the old branch | Refuted as a breach: the requirement forbids deleting the old branch; a name published again is the published branch, fast-forwarded. Documented (S4), tested (test 3) |
| 22 | Glossary clashes; no new-terms table | Accepted: `Record` → `Carried`, `RefUpdate` → `RefPush` (skeleton); table 0.2 |
| 23 | No library page for agentfs-transport | Accepted: `docs/library/transport.md` in S4 |
| 24 | Owner read cost | Accepted: local remotes read in place (no fetch); smart remotes depth 1; cost stated |
| S | Suspicions | Repack expiry and first-push memory: costs stated (0.4). CAS race as `Refused`: stated, test 11. `cli_lock.rs`: refuted, it drives the recording engine (`agentfs_core::volume`), untouched. A crash's ref lock: runbook row (S4) |
