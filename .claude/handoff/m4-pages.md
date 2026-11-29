# M4 slice pages: mirrors and the published name (frozen, code architect, 2026-11-29)

Design frame: `docs/target-architecture/future/m4-published-name-gate.md` with the owner's answers of 2026-11-29
in `OWNER-GUIDANCE.md` ((c)+(A), key A, the rename requirement), `docs/target-architecture/domains/replication.md`
(its model; where this page departs, section 0.3 says so), `one-engine.md`'s M4 row. Branch
`claude/bold-hopper-72ixu2`. The skeleton commit ("feat(replication): M4 skeleton crates") holds the shared kernel's
new values and port, the domain crate and the transport crate as compiling code; what it leaves `unimplemented!`
says which slice fills it. Signatures in agentfs-engine, agentfs-service, agentfs-core and agentfs-cli are frozen on
these pages only: they change existing code and land with their slice.

An implementer reads section 0 and its own slice. Frozen code wins over this page; a contradiction is an erratum
(append to `.claude/errata.md` and STOP), never a local edit. Siblings share the checkout: commit only your owned
paths, named in the commit (`git add -A -- <owned> && git commit -m '<msg>' -- <owned>`).

## 0. Shared

### 0.1 Requirements and guidance this milestone builds on

| Source | Words (the owner's) | Kind |
|---|---|---|
| OWNER-GUIDANCE 2026-11-29 | "When the published name changes, agentfs never deletes the branch under the old name on any remote" | requirement |
| OWNER-GUIDANCE 2026-11-29 | "C and a", then "1": (c) the root always under the prefix, plus `refs/heads/<name>` where a name is set; (A) the prefix is the volume's name, fixed at create, the major a level of it, the UUID in the remote tip's trailer says whose refs they are | guidance |
| OWNER-GUIDANCE 2026-11-29 | "A": a per-remote key beside `agentfsPush` | guidance |
| the M4 request, 2026-11-29 | principles 5, 6 and 7 bind | requirement (R1 of the gate page) |
| 2026-10-17 | "Remotes can come and go. It's not a error to have zero remotes" | guidance |

### 0.2 Decisions (design choices, revisable)

| Item | Decision |
|---|---|
| Key spelling | `remote.<name>.agentfsRootBranch` (the owner's "the name of the root branch", 2026-11-11). Value: a short branch name; git's check-ref-format rules for `refs/heads/<value>`; refused: `HEAD`, a leading `-`, `refs/...`, `agentfs` and `agentfs/...` (the recording engine's `refs/heads/agentfs/<volume>` would meet it as a directory/file conflict). A bad value leaves that remote out (logged), never stops the volume |
| The major | `agentfs_contracts::replication::MAJOR = env!("CARGO_PKG_VERSION_MAJOR")`: `v0` while the version is 0.x (the gate page's pictures say `v1`) |
| Remote layout | `P = refs/agentfs/<volume>/v<MAJOR>/`, `N = refs/notes/agentfs/<volume>/v<MAJOR>/`. Root `P root`; collision `P collisions/<tree>/<loser>`; rows `P rows/volume`, `P rows/trees/fork/<n>`, `P rows/clients/<tree>`; notes `N verify`, `N verify-evidence`; a divergence save `P diverged/<found>`; the plain branch `refs/heads/<published name>`. Fork lines are not carried (replication.md's `Root`); their losing commits go as collision refs |
| Rules | create-only for collision refs; create-or-fast-forward for every other ref. No type can say "delete" or "force" (section 0.4) |
| Identity | judged only when the prefix's root ref is not on this volume's history: the remote commit's `Agentfs-Volume-Id` trailer. Another volume's UUID: `HeldBy`, nothing is sent to that remote. This volume's UUID or no trailer: a divergence, saved |
| Divergence save | `P diverged/<found>`, where `found` is the commit the remote held: named from what the remote reports, so a restart or a retry finds the same name and nothing is persisted (no push-state file; departs from RP7's "pending name", 0.3). Every attempt tries the original ref first, so an operator's repair is seen at once. A save follows the head fast-forward. The plain branch and create-only refs are never saved, only reported |
| Settlement | per remote, `root_held`: the prefix's root ref holds the record's root. The plain branch never counts |
| When attempts run | one thread per remote; an attempt at start, then one at each built event after the last attempted point (events while one runs coalesce). No spacing (`agentfs.pushInterval` stays not built). A connection-level failure waits `RetrySchedule::delay(failures)`, default base 60 s doubling to 15 min (the recording engine's `pushInterval` default and `PUSH_BACKOFF_CAP`). Divergence, refusal and `HeldBy` do not back off: the next built event retries |
| Stop | mirrors are cancelled and joined before the volume's store drops: an attempt that has not finished negotiating sends nothing; a local push past it is waited for (the moved `PushStop`). No final push; what the last built events made reaches the remote at the next start. Release does not wait for remotes (0.5) |
| What M4 emits (M5 adds alarms) | stderr lines from the driver, on a change of a remote's result only: `tree PushFailed: <remote>: <kind>: <message>; retry in <delay>`, `tree PushDiverged: <remote>: <ref> holds <found>; saved as <ref>` (or `; left as it is` for the plain branch and create-only refs), `tree PushRefused: <remote>: <ref>: <message>`, `tree PushHeldBy: <remote>: <prefix> holds volume <uuid>'s history; nothing is pushed there`, `tree PushSettled: <remote>: held through <point>` (after any of the others clears). The launchers' `not built` log and gauge gain capability `alarms` on each `remote.<name>.url` (S3). M5 replaces both with metrics and alerts |
| Which store a push reads | the transport opens `history.git` read-only, a fresh libgit2 handle per attempt, and pushes explicit `<oid>:<dst>` refspecs of the built point's values (objects are installed before the built point moves) |
| Owner reads | the remote's commit, when absent from the store, is fetched alone (depth 1 where the transport allows, else that one ref) into `<state>/replication/<remote>.git`, removed after; never into the volume's store |
| Remote settings source | `<state>/config` (with includes), read at boot by `OperatorSettings::remotes` (engine, the one home of tree volumes' operator keys); a change takes effect at the next boot. A section with `agentfsForkRemote = true` is never mirrored |

### 0.3 Where this departs from replication.md, with the cost

| replication.md | M4 | Cost |
|---|---|---|
| `PushStateRepository`, audited; RP7's persisted pending name | none: every attempt judges from the remote's answer; save names derive from it | one extra connection per attempt while a ref is diverged |
| `Replication` trait (`push`, `replace_diverged`, `fetch_start`, `line_tip`, `status`) | `Mirror::attempt` plus the service's `Domains::{mirror, mirrors, settle_mirrors}` | `replace_diverged`, `fetch_start`, `line_tip`, `RootAndForks`, spacing, limits, LFS, `CredentialChanged` stay unbuilt (kept on replication.md) |
| Remote set from a watched deployment config | read at boot from the operator settings | a new remote needs a restart (owner: "read at boot") |
| `Endpoint::bind` in the domain | `RemoteSpec` holds credential *paths* only; the transport binds (S2) | none: no secret byte enters the domain or contracts |
| the claim under Replication | in agentfs-transport: only the service may depend on a domain crate (`only_the_service_composes_the_domains`) and agentfs-core must keep using it | the domain trusts the port to judge each ref; a conformance test pins it (S1) |

### 0.4 Guarantees, strongest first

| Guarantee | Mechanism | Strength |
|---|---|---|
| No deletion, no force (the rename requirement; principle 7) | `RefUpdate.new: CommitId` (never optional), `Rule` has two arms; `GitRemote` builds refspecs in one private function, `"{new}:{dst}"` only | compile time + one constructor + test |
| Only this volume's refs, of this major (RP5) | `RemoteRef` has a private field; only `Prefix` and `RemoteRef::published` build one | construction |
| Create or fast-forward, judged in the push's own connection (RP4) | the moved `claim` runs in libgit2's push negotiation; any failed claim aborts the push before anything is sent | test |
| A remote never delays a save (RP6) | mirrors run on their own threads and read only built points | test |
| No credential in a view (principle 2) | the launcher refuses a remote whose credential paths are under a view (S3) | boot |

### 0.5 Not built in M4, said where it shows

Release waiting for remotes (an owner question, general guidance: should a stop wait for remotes, and how long?);
`replace_diverged`; push size and blob limits, `agentfsPush`, fork remotes, LFS, `pushInterval`, `forkRefs` (logged
`not built ... (push)` or `(lfs)`); `agentfs push`, `status` on tree volumes (refused today); alarms (M5).

## 1. Slices

| Id | Title | depends_on | concurrent with | Goal (one line) |
|---|---|---|---|---|
| S1 | Tracer: a tree volume's record on a shared local remote | skeleton | none | through the library, two volumes mirror one bare remote under their prefixes, one also as `refs/heads/main`; held-by, divergence, rename, zero remotes, failure and stop all behave |
| S2 | The transports and credentials move into agentfs-transport | S1 | none (it changes manifests and the lockfile) | the recording engine's SSH, HTTP(S), proxy and credential code lives in agentfs-transport, core uses it, and tree mirrors use it |
| S3 | The launchers mirror | S2 | S4 (separate worktree) | `agentfs mount` and `agentfs host` (so the sidecar, Docker and CSI) start mirrors from the operator settings; keys, logs, gauge, CI and deploy examples say so |
| S4 | Docs | S2 | S3 (separate worktree) | the library and human docs describe M4 as built; the design pages it built are deleted and their links repointed |

Order: S1 is the tracer (the claim in negotiation against the tree store, the layout and the identity check are the
riskiest seam). S2 moves the package core imports before more importers arrive and changes manifests, so it runs
alone. S3 and S4 have disjoint files; each runs in its own worktree (own target directory).

### End goals, each with its slice

| Goal | Slice |
|---|---|
| Mirrors on the tree model: attempts started by built events, retried, never blocking a save | S1 (driver), S3 (launchers start them) |
| The publisher: the root's plain branch by `remote.<name>.agentfsRootBranch` | S1 (layout, parse), S3 (key built, logged, documented) |
| Each volume's refs under its own prefix, with the major | S1 |
| A reused name or a re-created volume alarms naming the holder; nothing overwritten | S1 |
| A rename never deletes or moves the old branch (requirement) | S1 (no deletion type; test), S3 (binary test across two boots) |
| Divergence saved; a diverged plain branch only alarms; settlement on the prefix's root | S1 |
| History a remote's reader can read: commits as recorded, line maps included | S1 (test reads `files/` and `lines/` from the remote), S4 (line-map page's answer) |
| Transports, credentials and the claim re-homed (moved) into agentfs-transport; core stays one crate and keeps pushing | S1 (claim, stop, failure kinds, backoff), S2 (the rest) |
| agentfs-replication (rank `domain`, `no_std`) and agentfs-transport (rank `transport`) | skeleton, S1 |
| Zero remotes is valid; remotes come and go (read at boot) | S1 (`mirror(&[])`), S3 |
| Failures visible until M5 | S1 (stderr lines), S3 (`alarms` capability in the gauge and log) |
| Credentials never in a view | S3 |
| sidecar, Docker, CLI and CSI launchers | S3 |
| Technology choices, remotes, configuration, trees, git-model §4, replication.md, one-engine, crate-split, deleted pages | S3 (configuration.md only), S4 (the rest) |
| agentfs-repo's checks green | every slice |
| Gate: ci, image and a short phase-1 run on the final SHA | the orchestrator, after S4 |

## 2. S1: the tracer

**Goal.** Through `agentfs-service`, a staged volume mirrors each given remote: its record under its prefix, the
root also under its published name; a second volume shares the remote. Local and `file://` remotes, and plain
`http://` without credentials; credentials, SSH, HTTPS and proxies are S2's.

**Owned files.** `crates/agentfs-contracts/src/{replication.rs,name.rs,volume.rs,lib.rs}`;
`crates/agentfs-replication/**`; `crates/agentfs-transport/**`; `crates/agentfs-engine/src/{record_source.rs,lib.rs,
operator_settings.rs}`, `crates/agentfs-engine/src/tree_actor/history/{built.rs,refs.rs,message.rs}` (and the
re-exports in `tree_actor/mod.rs`); `crates/agentfs-service/src/{mirrors.rs,domains.rs,error.rs,lib.rs}`,
`crates/agentfs-service/tests/mirrors.rs`, `crates/agentfs-service/Cargo.toml`; in agentfs-core the files whose
imports change for the moved items (`src/push.rs`, `src/push/claim.rs` (keeps `start_branch_moved`, `lease_claim`),
`src/push/stop.rs` (deleted), `src/events.rs`, `src/release.rs`, `src/service.rs`, `src/fork/*.rs`, `src/lfs/*.rs`,
`src/patch/*.rs`, `src/telemetry.rs`, `src/claims.rs`, `Cargo.toml`), the call sites in agentfs-cli and agentfs-csi
that name `PushFailureKind`; `docs/architecture.md` (module rows only); `Cargo.lock`.

**Frozen surface (committed in the skeleton, filled here).** `agentfs_contracts::replication`: `MAJOR`, `CommitId`
(`from_bytes`, `as_bytes`, `Display` 40 lower-case hex, `FromStr` → `NotACommitId`), `BuiltPoint(pub u64)`,
`RowRef { Volume, Trees(ForkId), Clients(TreeId) }`, `Prefix { of, volume, root, collision, row, verify, evidence,
diverged }`, `RemoteRef { published, as_str }`, `Rule { CreateOnly, FastForward }`, `RefUpdate { name, new, rule }`,
`Applied { Created, FastForwarded { from }, UpToDate, Refused(String) }`, `PushReport { Sent(Vec<(RemoteRef,
Applied)>), Stopped(Vec<(RemoteRef, CommitId)>) }`, `TipOwner { Volume(VolumeId), Unmarked }`, `PushFailureKind`
(moved from agentfs-core's `events.rs`, variants and serde form unchanged), `RemoteError { Failed { kind, message },
Cancelled }`, `Record`, `RemoteSpec { name, push_url, published, files: CredentialFiles, proxy: Option<ProxySpec> }`,
`CredentialFiles { credentials, ssh_key, ssh_key_passphrase, ssh_agent, known_hosts }` with `paths()`, `ProxySpec {
url, key }`, `RetrySchedule { base, cap }` with `DEFAULT` and `delay`, `Divergence`, `Outcome`, `PushSettled`, the
port `Remote { push, owner_of }`. `agentfs_contracts::name::{RemoteName, PublishedName}` (`parse`, `as_str`).
`agentfs_contracts::volume::VOLUME_ID_TRAILER = "Agentfs-Volume-Id"` (engine's `message.rs` uses it).
`agentfs_replication::Mirror<R: Remote>` with `new`, `attempt`, `last`, `remote`.
`agentfs_transport::{init, git_remote::{GitRemote, BindError}}`.

**Moved into agentfs-transport in S1 (bodies moved, not rewritten; core imports them):**

```rust
// crates/agentfs-transport/src/claim.rs   (from agentfs-core push/claim.rs: Claim and claim only)
pub enum Claim { Create, UpToDate, FastForward, Diverged }
impl Claim { pub fn is_ours(self) -> bool; pub fn holds_head(self) -> bool; }
pub fn claim(advertised: Option<git2::Oid>, head: git2::Oid, on_history: impl Fn(git2::Oid) -> bool) -> Claim;
// crates/agentfs-transport/src/stop.rs    (agentfs-core push/stop.rs, whole)
pub enum PushPhase { Idle, Attempting, Updating, /* as today */ }
pub struct PushStop { /* as today */ }
// crates/agentfs-transport/src/failure.rs (from agentfs-core push.rs)
pub fn classify(err: &git2::Error, negotiated: bool) -> agentfs_contracts::replication::PushFailureKind;
pub fn redact_url(url: &str) -> String;
pub fn scrub_userinfo(message: &str, url: &str) -> String;   // pub: core's push and patch fetch call it
```

`agentfs-core`'s `push::backoff` is deleted; its callers use `RetrySchedule { base, cap }.delay(failures)` (the body
moves there). `crate::events::PushFailureKind` call sites name `agentfs_contracts::replication::PushFailureKind`.
No re-export from core (one path per item).

**New in agentfs-transport:**

```rust
// lib.rs
/// The process's libgit2 setup for remotes: `agentfs_git::init`, and (S2) the SSH transport's registration.
/// Every caller that opens a remote calls it first; idempotent.
pub fn init();

// git_remote.rs
#[derive(Debug, thiserror::Error)]
pub enum BindError {
    /// S1 only, removed by S2: the spec names credentials, an SSH URL or a proxy.
    #[error("remote {remote}: {what} is not built yet")]
    NotBuilt { remote: String, what: &'static str },
}
pub struct GitRemote { /* store: PathBuf, scratch: PathBuf, spec: RemoteSpec, stop: Arc<PushStop> */ }
impl GitRemote {
    /// A remote over `spec`, pushing from the bare repository `store` (opened read-only at each call), reading
    /// foreign commits into `scratch/<remote>.git` (created and removed by `owner_of`).
    pub fn bind(store: &Path, scratch: &Path, spec: &RemoteSpec) -> Result<Self, BindError>;
    /// Cancels this remote's calls from another thread (`PushStop::cancel`'s rules).
    pub fn stop_handle(&self) -> Arc<PushStop>;
}
impl Remote for GitRemote { /* as the port's docs say */ }
```

`push`: one anonymous remote per call at `spec.push_url`; refspecs only `"{new}:{dst}"` from the updates; in the
push negotiation each update's old value is judged with `claim` (`Rule::FastForward`) or as create-only (absent, or
already `new`); `on_history(old)` is `old` is `new` or an ancestor of it in the store, false for an object the store
lacks; any failed claim aborts with `PushReport::Stopped` listing every failed ref and its found commit, nothing sent;
otherwise `Sent` with each ref's `Applied` from the update-reference callback (no old value: `Created`; an update
absent from the negotiation: `UpToDate`). Errors: `classify` and `scrub_userinfo`; a cancel before the negotiation
ends: `RemoteError::Cancelled`.

**New in agentfs-engine:**

```rust
// record_source.rs: the record Replication publishes, at built points (docs/trees.md, "History trails the files")
pub struct RecordSource { /* History, cancel flag */ }
impl RecordSource {
    pub fn new(recording: &Recording) -> Self;
    /// The volume's bare repository, for the transport's read-only handle.
    pub fn store(&self) -> PathBuf;
    /// The record at the current built point: the root's head, every collision ref, every row chain, the two notes
    /// refs' tips (read from the store). `Damaged` for a built point without a root.
    pub fn record(&self) -> Result<Record, StoreError>;
    /// Blocks until a built event moves the built point past `after`, then `record()`. Never asks the builder to
    /// build. `Stopped` once `cancel` was called or the volume stopped.
    pub fn next(&self, after: BuiltPoint) -> Result<Record, StoreError>;
    /// Waits `at_most` (the retry schedule) or until `cancel`/the stop: `Stopped` then, `Ok(())` at the deadline.
    pub fn rest(&self, at_most: Duration) -> Result<(), StoreError>;
    /// Wakes every `next` and `rest` of this source with `Stopped`; idempotent.
    pub fn cancel(&self);
}
// operator_settings.rs
impl OperatorSettings {
    /// Every `[remote "<name>"]` section with a `url` but those with `agentfsForkRemote = true`, in name order:
    /// `pushurl` (else `url`), `agentfsRootBranch`, the five credential paths (absolute), `proxy` (else
    /// `http.proxy`; empty: none). A bad name, relative path or root branch is `SettingsError::BadValue` for that
    /// section only. No transport rule is checked here (S2's `Connection::check`).
    pub fn remotes(&self) -> Vec<Result<RemoteSpec, SettingsError>>;
}
```

`History` gains, `pub(in crate::tree_actor)` or narrower, the waits `RecordSource` needs (a built event past a point,
a deadline, a cancel that notifies its condvar); `refs.rs` gains `collision_of(name) -> Option<(TreeId, Oid)>`.

**New in agentfs-service** (`mirrors.rs`, methods on `Domains`):

```rust
pub struct MirrorRefusal { pub remote: RemoteName, pub why: String }
pub struct MirrorStatus { pub remote: RemoteName, pub last: Option<PushSettled> }
impl Domains {
    /// One mirror per spec, each on its own thread: `GitRemote::bind`, then `Mirror` over it, attempting at once and
    /// at each built event after its last attempt; a refused bind is answered, not fatal. `&[]`: none, nothing runs.
    /// Errors: `ServiceError::NotStaged` (an `end_fork` composition), `ServiceError::MirrorsStarted` (a second call).
    pub fn mirror(&mut self, remotes: &[RemoteSpec], retry: RetrySchedule) -> Result<Vec<MirrorRefusal>, ServiceError>;
    /// Each mirror's last result, in remote name order.
    pub fn mirrors(&self) -> Vec<MirrorStatus>;
    /// Waits until history has built every record appended before the call and each mirror has ended an attempt at
    /// or past that built point, or `at_most` passes; answers `mirrors()`.
    pub fn settle_mirrors(&self, at_most: Duration) -> Vec<MirrorStatus>;
}
```

Invariant: `Domains` cancels and joins its mirrors before any of the volume's handles drop (`Drop` and `abandon`).
Each worker logs per 0.2 and keeps its last `PushSettled` under a lock with a condvar.

**Acceptance (through the real artifact: `crates/agentfs-service/tests/mirrors.rs`, real volumes, real bare
remotes, assertions read with the `git` program).**

1. `two_volumes_share_one_remote`: `vol-a` (published `main`) and `vol-b` (none) write a file each; after
   `settle_mirrors`, `refs/agentfs/vol-a/v0/root` and `refs/heads/main` equal vol-a's root head; `refs/agentfs/vol-b/
   v0/root` equals vol-b's; no `refs/heads/*` but `main`; each prefix holds `rows/volume` and `rows/clients/root`;
   `git show <remote> refs/agentfs/vol-a/v0/root:files/<aa>/<bb>/<name>` is the file's bytes and the commit's tree
   holds `lines/` and `names/` (pushed as recorded).
2. `a_reused_name_is_held_by_its_first_volume`: a second state area creates `vol-a` again (new UUID); its mirror
   ends `HeldBy { holder: <first UUID> }`, the remote's refs are byte-for-byte unchanged (no `diverged/`, no `main`
   move), and the line `tree PushHeldBy` names the UUID.
3. `a_rename_leaves_the_old_branch`: stage with `main`, save, stop; stage with `trunk`, save; `trunk` is the new head,
   `main` the old head, unmoved after a third save.
4. `a_moved_root_is_saved_not_overwritten`: an outside `git push --force` moves `refs/agentfs/vol-a/v0/root` to an
   unrelated commit without trailers; the next save leaves it, writes `refs/agentfs/vol-a/v0/diverged/<found>` = the
   head, outcome lists the divergence with `saved_as`, `root_held` false; the save after moves `diverged/<found>`
   forward; restoring the remote's root to an ancestor makes the next attempt `root_held` true.
5. `a_diverged_published_branch_only_alarms`: `refs/heads/main` moved by another writer: the prefix keeps advancing,
   `main` is untouched, no `diverged/` ref is written for it.
6. `zero_remotes_is_a_volume`: `mirror(&[], ..)` answers no refusal; saves, unstage and release behave as without it.
7. `a_failing_remote_never_delays_a_save`: a remote path that does not exist; saves complete while the mirror reports
   `Failed { kind: Unreachable, .. }` with growing `retry_in` (`RetrySchedule { base: 50 ms, cap: 200 ms }`); once the
   bare repository is created the next retry is `Pushed`. A volume dropped while its mirror rests on a 1 h schedule
   drops within 5 s.
8. `a_collision_ref_is_pushed_create_only`: a fork's landing that collides makes `refs/collisions/...`; the remote
   holds `refs/agentfs/<v>/v0/collisions/<tree>/<loser>`; one pre-created there at another commit is left and reported.
9. `notes_are_pushed_per_volume`: an operator's `git notes --ref=agentfs-verify add` in `history.git`: the remote
   holds `refs/notes/agentfs/<v>/v0/verify`; the other volume's notes ref is not touched.
10. Unit tests: `agentfs-replication` over a fake `Remote` (every arm of `attempt`, the owner memo, backoff reset);
    `agentfs-transport` `git_remote` against bare repositories (a failed claim sends nothing: the remote's refs and
    objects are unchanged; the refspec builder never emits `+` or an empty source); contracts' names and layout
    (`MAJOR == env!("CARGO_PKG_VERSION_MAJOR")`, check-ref-format cases, `agentfs/x` refused).

**Mutation probes.** (a) `GitRemote`'s refspec becomes `+{new}:{dst}` → 4 fails (root overwritten). (b) `attempt`
treats every root divergence as `Unmarked` → 2 fails (`diverged/` written under the first volume's prefix). (c) the
published ref is built under the prefix → 1 fails. (d) `MAJOR` hard-coded `"1"` → 10 fails. (e) the negotiation
judges create-only refs as fast-forward → 8's pre-created ref is moved. (f) the worker waits on a 1 s poll instead of
`RecordSource::next` → 7's drop-within-5 s and 1's settle within its bound still pass, so add: (f') `next` ignores
`cancel` → 7 fails. (g) a stopped push is not aborted (claims logged only) → 4 fails.

**Local commands.** `cargo fmt --all --check`; `cargo clippy -p agentfs-contracts -p agentfs-replication -p
agentfs-transport -p agentfs-engine -p agentfs-service -p agentfs-core -p agentfs-cli -p agentfs-csi --all-targets
-- -D warnings`; `cargo nextest run -p agentfs-contracts -p agentfs-replication -p agentfs-transport -p
agentfs-service -p agentfs-repo`; `cargo nextest run -p agentfs-engine`; `cargo nextest run -p agentfs-core`.
**CI only:** nothing new; the full gate.

## 3. S2: the transports and credentials move

**Goal.** The recording engine's remote machinery moves whole into agentfs-transport; agentfs-core keeps every push
behaviour and test green through it; `GitRemote` authenticates as core does, so tree mirrors reach HTTP(S) (with
`agentfsCredentials`), SSH (key or agent, host key checked first) and proxied remotes. `BindError::NotBuilt` goes.

**Owned files.** Moved with `git mv` (history kept), then their `crate::` paths fixed: `crates/agentfs-core/src/
{remote_auth.rs,ssh_transport.rs,ssh_transport/tests.rs,remote_url.rs,proxy.rs,credentials.rs,known_hosts.rs,
watched.rs}` → `crates/agentfs-transport/src/`. New `crates/agentfs-transport/src/connection.rs`. Edited:
`crates/agentfs-transport/{Cargo.toml,src/lib.rs,src/git_remote.rs}`; agentfs-core's `Cargo.toml`, `lib.rs`,
`config.rs`, `history.rs`, `push.rs`, `patch/fetch.rs`, `fork/*.rs`, `lfs/{endpoint,client,ssh_auth}.rs` and their
tests; `crates/agentfs-cli/{Cargo.toml,src/main.rs}`; `crates/agentfs-service/Cargo.toml`; `ci/check-deps.sh` (if
its package lists move); `docs/architecture.md` (module rows); `Cargo.lock`. `lfs/ssh_auth.rs` stays in core (LFS is
not built on tree volumes); the SSH command runner it calls moves with `ssh_transport.rs`.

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
// proxy.rs: parse, redact, git_uses_proxy as today; agentfs-core's ProxySetting is deleted: RemoteSpec's ProxySpec
// git_remote.rs
#[derive(Debug, thiserror::Error)]
pub enum BindError { #[error(transparent)] Connection(#[from] ConnectionError) }   // NotBuilt removed
```

agentfs-core: `ConfigError` loses the moved variants and gains `#[error(transparent)] Connection(#[from]
agentfs_transport::connection::ConnectionError)` (messages unchanged, so `config_reference` and the CLI's message
tests hold); `RemoteSettings` gains `pub fn spec(&self) -> RemoteSpec` and its `proxy` field becomes
`Option<ProxySpec>`; `history::init_git` calls `agentfs_transport::init`, which registers the SSH transport once.
Features: transport `ssh = ["dep:russh", <its runtime deps>]`, `https = ["git2/https"]`; core `ssh =
["agentfs-transport/ssh"]`, `https = ["git2/https", "ureq/native-tls", "agentfs-transport/https"]`; service `ssh`,
`https` forward to transport; cli `ssh`, `https` forward to core and service. The library crate `agentfs` keeps no
features (check-deps: no TLS, no SSH in what it links).

**Acceptance.** Every agentfs-core test passes unchanged in meaning (with `--features ssh` too); the moved
`ssh_transport` tests pass in agentfs-transport; new `git_remote` tests over the moved in-process SSH server: a tree
record pushed with a key, refused for an unknown host key before any key is offered (`UntrustedHost`, nothing
sent); `bind` refuses each `ConnectionError` case; an HTTP credential is presented only to the push URL's host (the
moved `RemoteAuth::answer` tests).

**Mutation probes.** (a) `RemoteAuth::answer` drops the bound-host check → the moved wrong-host test fails. (b)
`GitRemote::bind` skips `check` → the SSH-without-known_hosts bind test fails. (c) the SSH scope is not entered
around `push` → the SSH push test fails as unreachable.

**Local commands.** `cargo fmt --all --check`; `cargo clippy -p agentfs-transport -p agentfs-core -p agentfs-service
-p agentfs-cli --all-targets -- -D warnings` and again with `--features ssh`; `cargo nextest run -p
agentfs-transport --features ssh`; `cargo nextest run -p agentfs-core --features ssh`; `cargo nextest run -p
agentfs-core --test config_reference`; `cargo nextest run -p agentfs-cli --bin agentfs reference_tests
plan_reads_only_env_vars`; `ci/check-deps.sh`. **CI only:** `--features https` (OpenSSL), the image's HTTPS pushes.

## 4. S3: the launchers mirror

**Goal.** Every launcher of a tree volume mirrors its remotes: `agentfs mount` and `agentfs host` (so the sidecar,
the Docker examples, the CLI and the CSI driver's hosts).

**Owned files.** `crates/agentfs-engine/src/operator_settings.rs` (classify only), `crates/agentfs-engine/src/
telemetry/tests.rs`; `crates/agentfs-cli/src/launcher/{settings.rs,serving.rs,host.rs}` and the cli tests that assert
the old lines (`tests/launcher_mount.rs`, `tests/launcher_host.rs`, `tests/cli/deploy_examples.rs`); a new test module `launcher_mirror` in the cli's test programs (placed per docs/development.md, "Test programs"); `crates/agentfs-csi/src/{params.rs,lib.rs}` (texts); `ci/e2e-docker.sh`,
`ci/e2e-kind.sh`, `ci/e2e-csi.sh`, `ci/e2e-csi-forks.sh`, `ci/e2e-chart-server.sh`, `ci/e2e-trees-tracer.sh`,
`ci/e2e-telemetry.sh`, `ci/e2e-alerts.sh`, `ci/e2e-hermes-kind.sh`, `ci/hermes/**`; `deploy/**` comments and example
configs that say push is not built; `docs/configuration.md` (the whole file: its tree-volumes table is checked).

**Frozen surface.**

```rust
// agentfs-engine operator_settings.rs
pub enum Capability { Push, Patches, Lfs, Alarms, Other }   // Alarms new: as_str "alarms"; meaning:
// "pushes run; a failed, diverged or refused push is logged on stderr (tree Push... lines), never alarmed"
// classify: remote.<n>.url → Alarms; pushurl, agentfscredentials, agentfssshkey, agentfssshkeypassphrase,
// agentfssshagent, agentfsknownhosts, proxy, agentfsrootbranch, http.proxy → None (built);
// agentfsmaxblobsize, agentfsmaxpushsize, agentfspush, agentfsforkremote, agentfs.pushinterval,
// agentfs.forkrefs → Push; the LFS keys as today; any other remote.<n>.<key> (fetch, push, mirror, ...) → Other.
/// The keys `classify` calls built, lower-cased, for the documentation test.
pub const BUILT_KEYS: &[&str];
// agentfs-cli launcher/settings.rs
pub(super) struct BootSettings { pub not_built: Vec<NotBuilt>, pub settings: OperatorSettings, pub remotes: Vec<RemoteSpec> }
```

`at_boot` refuses (exit 1, before staging) a remote whose `CredentialFiles::paths()` lie under a view's mount point,
as for includes; logs each `Err` of `remotes()` as `warning: operator settings: <key> = "<value>": <expected>;
remote <name> is left out`. `mount` and `host` call `domains.mirror(&boot.remotes, RetrySchedule::DEFAULT)` right
after `stage`, logging each refusal `warning: remote <name>: <why>; it is left out`. CSI: `ON_DELETE_NOT_BUILT` no
longer says "pushed nowhere"; `lib.rs`'s "Nothing here talks to a remote" goes.

**Acceptance.** `launcher_mirror` through the binary (no FUSE: `agentfs host` or `mount` where the tests already
run them): a local bare remote with `agentfsRootBranch = main` gets the prefix and `main`; the boot logs `not built:
remote.origin.url (alarms): ...`; a second boot with `trunk` leaves `main`; a credential path under the mount point
refuses the boot; a remote with a bad `agentfsRootBranch` is left out and the volume serves. An engine test: every
`BUILT_KEYS` key has a row in configuration.md's tree-volumes table and every row there is built. CI scripts assert
pushes arrive (`git ls-remote` shows `refs/agentfs/<volume>/v0/root`, and `refs/heads/<name>` where a profile sets
one) where they asserted "nothing reached the git server", and the `(alarms)` line where they asserted `(push)`.

**Mutation probes.** (a) `mount` skips `mirror` → the launcher test's remote stays empty. (b) `classify` keeps
`remote.<n>.url` as `Push` → the log assertion fails. (c) the under-a-view check skips credential paths → the refusal
test passes the boot.

**Local commands.** `cargo fmt --all --check`; `cargo clippy -p agentfs-engine -p agentfs-cli -p agentfs-csi
--all-targets -- -D warnings`; `cargo nextest run -p agentfs-engine`; `cargo nextest run -p agentfs-cli`; `cargo
nextest run -p agentfs-cli --bin agentfs reference_tests plan_reads_only_env_vars`; `cargo nextest run -p
agentfs-csi --bin agentfs-csi reference_tests`; `cargo nextest run -p agentfs-core --test config_reference`.
**CI only:** FUSE mounts, docker (compose-remote over HTTP with credentials), kind sidecar, CSI on kind, the chart's
git server (f8), Hermes (hermes.yml), alerts (alerts.yml).

## 5. S4: docs

**Goal.** A reader of the library and human docs finds M4 described as built, in the present tense; the design pages
it built are gone.

**Owned files.** `docs/remotes.md` (tree volumes: layout, the key, rename, held-by, divergence, settlement, attempts,
stop, log lines; the recording engine's sections kept, marked as its); `docs/trees.md` (operator settings,
replication); `docs/architecture.md` (Crates, "Technology choices": the transports reused and why, the moved modules'
history, Data flow "The push loop" for tree volumes; not the module rows); `docs/library/{domains,service,engine,
core,agentfs}.md`; `docs/target-architecture/git-model.md` §4 rows (root, collisions, rows, notes) and its paragraph on
the major; `docs/target-architecture/domains/replication.md` (keep only the unbuilt parts of 0.5);
`docs/target-architecture/future/{one-engine,crate-split,line-map-and-renames,module-cut}.md`;
`docs/target-architecture/{README,rules-ledger,system}.md` and `docs/SUMMARY.md` (links); delete
`docs/target-architecture/future/root-branch-name.md` and `docs/target-architecture/future/m4-published-name-gate.md`;
`docs/runbooks/{divergence,stuck-pushes}.md` (tree-volume sections: held by another volume, a diverged prefix ref, a
diverged plain branch, a refused branch on a protected forge branch); `docs/csi.md` (credentials are read; the chart
server is pushed to); `docs/telemetry.md` (`alarms`); `docs/supported-configurations.md`; `docs/deployment.md` where
it says push is not built; `AGENTS.md` Layout rows for the two crates; `README.md` if it says push is not built;
`crates/agentfs-model/src/mirror.rs` comment link to replication.md if the page goes.

**Acceptance.** `cargo nextest run -p agentfs-repo` green (links, anchors, crate paths, cargo commands, ranks);
`cargo nextest run -p agentfs-model --test ledger` green (git-model.md and the ledger edited; load the
`model-verification` skill first); mdbook builds in docs.yml (CI). No page says tree volumes push nothing.

**Mutation probe.** Leave one link to `root-branch-name.md` → agentfs-repo's link check fails.

**Local commands.** `cargo nextest run -p agentfs-repo`; `cargo nextest run -p agentfs-model --test ledger`.
**CI only:** `docs.yml` (mdbook, README Docker quick start).
