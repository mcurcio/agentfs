# M6 slice pages: patches, restore and revert on tree volumes

The frozen page of each M6 slice. The design is
`docs/target-architecture/future/m6-patches-restore-revert.md` (the design page below). The interfaces are
committed as compiling code with this file: every new item named here exists, with its doc comment, and each
body a slice writes is `unimplemented!("M6 slice <id>: ...")` under `#[expect(unused_variables, reason = "the
interface of M6 slice <id>; ...")]`. When the body lands, the `expect` stops being met and the compiler makes the
implementer delete it. No test reaches a stub today.

**Frozen means:** an implementer writes the bodies, the private fields and the private helpers. A public
signature, a public type's shape, an error variant or a file outside the slice's list changes only through an
erratum in `.claude/errata.md` and a re-cut: append the erratum and STOP.

## 0. What binds every slice

### Requirements, quoted (OWNER-GUIDANCE.md, 2026-12-04; all asked as general guidance)

| # | The owner's words | What it binds |
|---|---|---|
| Q1 | "ideally, patches are just a kind of a fork" | R18: a patch and a revert are each a keyed fork made at the commit it was written against (`patch/<n>/<tip>`, `revert/<C>`), holding one Apply step, landed by the ordinary fork rules |
| Q2 | restore and revert only on a stopped volume: "yes" | `restore`, `revert`, `patch apply` take the volume's lease (exit 75 while it is held) |
| Q3 | `patch submit` as the producer contract: "ok for now" | a patch is one commit in the volume's layout; a plain-tree push is not built |
| F53 | a fork sees its own commit: "ok" | slice F53 |
| Locks | a new fork never copies git lock files: "ok" | slice S1a (fork creation): an amendment of R17.4 |
| M6 | "No. Build m6" (manual, git-only recovery until M6) | every slice |
| Lib | "the library should provide the primitives and tools for the CLI and integrations to use" | every command is a thin call of an `agentfs-service` call |

Standing rules that bind too: principle 1 (recorded before the call returns), 7 (no rewrite; a loss stays in
history under `refs/collisions/*`), 9 (the queue applies only at mount, holding a patch that cannot land whole
and going on), and the design doc rule (the slice landing the last behaviour deletes the design page).

### New terms (all from the design page; none added here except the last three)

| Term | Means |
|---|---|
| integrator's change | a restore, a revert or a patch: one Apply step written for someone outside the mount |
| Apply step | one journal step writing every entry of a plan (`ApplyPlan`), one commit; its bytes come from git objects |
| launcher `integrator` | the launcher of every integrator's client and keyed fork (`IntegratorCap::LAUNCHER`) |
| root's line | the first-parent chain of `refs/heads/root` |
| Patches domain | the queue's order and verdicts, and its row on `refs/agentfs/patches` (crate `agentfs-patches`) |
| inbox | `<state>/inbox.git`, the patches fetched or pushed, outside `history.git` (`InboxRepo`) |
| plan | the entries an Apply step writes, made only by the engine's planners (`ApplyPlan`) |
| fork outcome | where a fork made for an integrator's change stands, read from history alone (`ForkOutcome`) |
| finishing integrations | at boot, what a kill left of an integrator's change finished from its key alone (`Domains::finish_integrations`) |

### Departures from the design page's sketch (each is in the notes returned with these pages)

1. **No `Inbox` port in contracts.** The inbox's reader needs the engine's layout and blobs to plan, so the
   adapter is the engine's `InboxRepo`; the pure decisions take `Vec<InboxPatch>` as plain values.
2. **`Outcome` is `ForkOutcome`**: `tree_actor` already has `Outcome` and `Verdict` (verify). It carries paths,
   not the referee's `Collision` (the service may not name the landing rules' rank). It is read through
   `(fork, base)`, because a dropped fork has no branch to read a key from.
3. **The integrator's capability is a parameter** (`by: &IntegratorCap`) of each call that writes as it, minted by
   the composition root beside its own `LaunchCap`, not a field of `Launcher`.
4. **`create_at(key, base, by, at)`**: `base` because `at` is the pod context everywhere; no upstream (always
   the root) and no settings (always automatic landing).
5. **`restore .`** is `RestoreScope::Whole`: `TreeName` refuses `.`.
6. **`Applied::Recorded { step: RecordNo }`**: the commit exists only once built; callers read it after a settle
   with `Recording::head_commit`.
7. **`ForkOutcome::Waiting { failing }`**: Apply recorded, the root's take of its entry not done.
8. **`finish_integrations` is added.** "A rerun rebinds" alone leaves a killed integrator client attached, and an
   attached client blocks the next drain (`DrainBlocked`).
9. **S2 is merged into S1a and S1b**: the restore plan is one engine function and S2's files are S1's. **S1 is
   split** at the engine | service and CLI seam, so the engine's work is green alone.
10. **A held patch holds nothing but a barrier** (the design page's own table); no "same files" wait.
11. **An `Unchanged` Apply on a patch's fork** can only mean the tip differs from its parent nowhere: `Skipped`.
12. **`PatchRun::next` is `next_action`** (clippy: `should_implement_trait`).
13. **A fork whose start holds lock files** gets one agentfs commit on its branch removing them (the owner's
    lock rule), so its branch is the start commit or that commit's child.
14. **`patch status` reads the built row with no lock** (`patch_store::read_built`).
15. **`agentfs_core::restore` (library) stays** until M9 removes the recording engine; only its commands go.

### Slice order and why

```text
            skeleton (this commit)
            /                    \
        S1a engine             S3a Patches domain (pure; beside S1a)
       /    |     \                    |
   S1b    S3b     F53                  |
 (svc+cli) (engine+transport) (referee+model)
       \    |                          |
        S3c service+cli patches  <-----+
            |
        S4 serve-git
            |
        S5 databases (last: deletes the design page)
```

Package depth first: the engine (S1a) is what the service and CLI import, so it lands first; the tracer is the
first end-to-end path (S1b: `revert` and `restore`), which every later service call reuses (`integrate`).
S3a is pure and imports only contracts, so it runs beside S1a. In wave 2, S1b, S3b and F53 touch disjoint files
but share a compile closure (the engine and the referee are below the service): **each runs in its own worktree**
and lands on the branch by merge; run them in one checkout only in sequence. S3c needs S1b's `integrate`, S3a's
run and S3b's adapters. S4 needs S3c's inbox and row. S5 changes what S1b's plans refuse and closes the docs.

### Gates every slice runs (plus its own, on its page)

```sh
. ~/.devenv 2>/dev/null
cargo fmt --all --check
cargo nextest run -p agentfs-repo
```

Long runs go through `/root/.claude/plugins/cache/mcurcio-skills/workflow/c42ecd7773b3/scripts/verify-quiet.sh`.
Model runs follow the `model-runs` skill (regression tier only; never the full sweep in a slice). FUSE, docker,
kind and root tests are CI's: list them as NOT RUN.

---

## S1a: the engine's integrator's change (create_at, Apply, plans, outcome; the lock rule; R18)

**Delivers.** A keyed fork of the root made at a commit of the root's line; the Apply step; restore plans of
every entry kind but groups (S2's directories, links and keyed entries included); revert plans; a fork's outcome
from history; the owner's lock rule at every fork's start; R18 in the ledger and its model scenario.

**Deps:** the skeleton.

**Owned files**
- `crates/agentfs-trees/src/service.rs` (`TreesService::create_at` body, its tests)
- `crates/agentfs-engine/src/store.rs` (`on_line`, `create_at` bodies)
- `crates/agentfs-engine/src/session.rs` (`SessionGuard::apply` body)
- `crates/agentfs-engine/src/tree_actor/apply.rs` (bodies; the private field naming the plan's store)
- `crates/agentfs-engine/src/tree_actor/mod.rs`, `tree_actor/call_path.rs` (fork at a commit, the Apply's step
  under the lock), `tree_actor/journal/mod.rs`, `tree_actor/journal/fold.rs` (`Change::Apply`; `Change::Fork`
  gains its start), `tree_actor/tree.rs`, `tree_actor/history/builder.rs`, `tree_actor/history/message.rs`
  (`Restore by <writer>`, the `Agentfs-Source` trailer), `tree_actor/history/take.rs` (the start read as a take
  reads), `tree_actor/history/built.rs` (the root's line, `resolve`)
- `crates/agentfs-engine/tests/it/tree_apply.rs` (new) and `tests/it/main.rs` (its `mod` line)
- `crates/agentfs-model/src/**` (a new fork copies no `Never` file), `crates/agentfs-model/tests/scenarios.rs`
  (R18's scenario), `crates/agentfs-model/tests/regression-seeds.txt` only if the digest moves
- `docs/target-architecture/rules-ledger.md` (R18; the R17.4 amendment), `docs/target-architecture/git-model.md`
  (§7's unit-judged-whole table: an Apply step; R17.4's fork start), `crates/agentfs-model/MODEL.md`
- `docs/trees.md` (forks made at a commit, the lock rule, the Apply step), `docs/library/engine.md`,
  `docs/library/domains.md` (`create_at`, `IntegratorCap`, `NotOnLine`)

**Frozen signatures** (all in the skeleton; quoted where load-bearing)

```rust
// agentfs-contracts::trees
pub enum TreeError { /* ... */ NotOnLine(CommitId) }
fn create_at(&mut self, key: ForkKey, base: CommitId, by: &IntegratorCap, at: &PodContext)
    -> Result<ForkId, TreeError>;                                  // trait Trees
// agentfs-contracts::ports::ForkStore
fn on_line(&self, commit: CommitId) -> Result<bool, StoreError>;
fn create_at(&mut self, key: ForkKey, base: CommitId, created_by: &LauncherId, at: &PodContext)
    -> Result<Audited<ForkFacts>, StoreError>;
// agentfs-contracts::apply: ObjectId, ApplyEntry {File, Dir, Remove, Group}, RestoreScope, Source
// agentfs-engine::tree_actor (re-exported): ApplyPlan, PlanRefusal, PlanError, Applied, ForkOutcome
impl Recording {
    pub fn resolve(&self, rev: &str) -> Result<CommitId, PlanError>;
    pub fn head_commit(&self, tree: TreeId) -> Result<CommitId, Error>;
    pub fn plan_restore(&self, tree: TreeId, scope: &RestoreScope, from: CommitId) -> Result<ApplyPlan, PlanError>;
    pub fn plan_revert(&self, commit: CommitId) -> Result<ApplyPlan, PlanError>;
    pub fn outcome(&self, fork: TreeId, base: CommitId) -> Result<ForkOutcome, Error>;
}
impl SessionGuard<'_> {
    pub fn apply(&mut self, plan: &ApplyPlan, source: &Source) -> Result<PathStep<Applied>>;
}
```

**Invariants**
- `create_at`: one journal step (the fork, its row, its key, `created_by = integrator`), made durable before it
  returns, exactly as `create` writes one. `on_line(base)` false: `NotOnLine(base)`, nothing written, no fork
  number taken (check it before the step). A second call under a held open key returns that fork, writing nothing,
  whatever `base`; an ended key is `Ended`.
- The fork's start is read as a take reads: its saved shape is `base`'s tree (the engine's snapshot of a commit),
  with the same object numbers and line versions a take of `base` would give. An engine test checks that a fork
  made at `B` and saved shows the same snapshot and collisions as a fork made when the head was `B` whose sync was
  not taken before its save (R18's equivalence).
- **The lock rule, every fork:** no path the referee classifies `Crossing::Never` as a lock (`*.lock` in a git
  directory) or a temporary object is in a new fork's shape. If the start commit holds one, the fork's branch gets
  one agentfs commit removing it, made by the create step itself;
  otherwise the branch is the start commit.
- `apply`: the whole plan is one journal record (pieces of at most 16 MiB, as a take's) and one commit, or
  nothing. A file there keeps its object and identity (a save); a missing one is created with a new object. Every
  entry already as planned: `Applied::Unchanged`, nothing appended. The commit's subject is `Restore by <writer>`
  for `Source::Restore` and the Apply's author is the patch's author for `Source::Patch`; the trailer is
  `Agentfs-Source: restore <commit> <path|.>`, `revert <commit>` or `patch <n> <tip>`. An `ApplyEntry::Group`
  is refused (`PlanRefusal::GroupMember`) until S5.
- Plans are deterministic and ordered as `ApplyEntry` says. A restore against `tree` as saved now: removes of
  entries the head holds in scope that `from` lacks, then dirs, then files. Keyed entries and nested `.git`
  contents restore like any entry (a restore is a client's write, outside the crossing rules: `restore .` removes
  objects a nested repository gained after C).
- `outcome` reads history only: the fork's commits by `Agentfs-Tree`, the root's line since `base`, the root's
  queue, `refs/collisions/root/*`. It answers the same after the fork dropped.

**Errors.** `PlanRefusal::{UnknownCommit, NotOnLine, RootCommit, NothingAt, Untracked, GroupMember,
NestedObjects, RevertsNothing}`; `TreeError::NotOnLine`; the engine's `Error` otherwise.

**Acceptance** (in `tests/it/tree_apply.rs` unless named)
- `a_fork_made_at_an_old_commit_keeps_the_agents_later_line`: revert of C (two files) after the agent changed
  another line of one: the Apply on `create_at(revert/<C>, C)` lands, both of C's lines reverted, the agent's line
  kept.
- `a_revert_after_cs_line_changed_again_loses_whole`: neither file changes; `outcome` is `Lost` naming the path;
  the loss is under `refs/collisions/root/<kept>`.
- `outcome_answers_after_the_fork_dropped`.
- `create_at_off_the_line_writes_nothing` (a fork's own commit; no fork number taken).
- `a_new_fork_copies_no_lock_file` (both `create` and `create_at`, a start holding `.git/index.lock`).
- `restore_whole_equals_the_commit_read_by_git` (a directory, a link, a keyed entry, a nested `.git`; compared
  with `git ls-tree -r` of C's layout) and `restore_removes_entries_the_commit_lacks`.
- `an_apply_already_matching_records_nothing`; `each_refusal_records_nothing` (every `PlanRefusal` variant).
- agentfs-trees: `create_at_twice_returns_the_open_fork`, `create_at_off_the_line_is_refused`.
- model: `r18_a_change_made_at_an_old_base_keeps_the_agents_lines` (scenarios.rs); the ledger test passes with R18.

**Mutation probes** (each must fail a named test)
- Make the fork at the head instead of `base`: `a_fork_made_at_an_old_commit_keeps_the_agents_later_line` fails.
- Write one step per entry: `a_revert_after_cs_line_changed_again_loses_whole` sees one file reverted.
- Drop the removes of entries C lacks: `restore_whole_equals_the_commit_read_by_git` fails.
- Copy `Never` files at a fork's start: `a_new_fork_copies_no_lock_file` fails.

**Gates**
```sh
cargo clippy -p agentfs-contracts -p agentfs-trees -p agentfs-engine -p agentfs-model -p agentfs-service -p agentfs-cli -p agentfs-conformance --all-targets -- -D warnings
cargo nextest run -p agentfs-contracts -p agentfs-trees -p agentfs-engine
cargo nextest run -p agentfs-engine --features failpoints --test it tree_apply::
cargo nextest run -p agentfs-model
cargo nextest run -p agentfs-model --test ledger
cargo nextest run -p agentfs-repo
```

---

## S1b: the tracer end to end (service integrate, restore, revert; the commands on tree volumes)

**Delivers.** `Domains::open`, `integrate`, `take_until_quiet`, `finish_integrations`, `resolve`,
`plan_restore`, `restore`, `plan_revert`, `revert`, `revert_key`; `agentfs restore` and `agentfs revert` on tree
volumes only; the recording engine's restore and revert commands and serving removed; boot finishes
integrations in `mount` and `host`.

**Deps:** S1a.

**Owned files**
- `crates/agentfs-service/src/{domains.rs, integrate.rs, recover.rs, takes.rs, launch.rs, error.rs, lib.rs}`,
  `crates/agentfs-service/tests/recover.rs` (new)
- `crates/agentfs-cli/src/{recovery.rs, main.rs, control.rs, serve_history.rs, push_now.rs, reference_tests.rs}`,
  `crates/agentfs-cli/src/launcher/{mod.rs, command.rs, host.rs, serving.rs}`,
  `crates/agentfs-cli/tests/cli/cli_restore.rs` (rewritten on tree volumes)
- `ci/e2e-trees-tracer.sh` (a revert and a restore through a mount's stop and restart)
- `docs/runbooks/recovery-and-undo.md` (tree volumes: stop, restore or revert, start), `docs/user-guide.md`
  (Built: restore, revert), `docs/library/service.md`, `docs/library/filesystem.md`, `docs/configuration.md`
  (`--writer`, `--dry-run`; `--force` gone), `docs/architecture.md` ("Restores and reverts"; the service and cli
  rows)

**Frozen signatures**: `crates/agentfs-service/src/{integrate.rs, recover.rs}` and `Domains::open` as committed:

```rust
pub fn revert_key(commit: CommitId) -> ForkKey;                    // "revert/<40 hex>"
impl Domains {
    pub fn open(state: &Path, launcher: Launcher) -> Result<Self, ServiceError>;
    pub fn integrate(&mut self, by: &IntegratorCap, writer: &ClientLabel, key: ForkKey, base: CommitId,
        plan: &ApplyPlan, source: &Source) -> Result<Integrated, IntegrateError>;
    pub fn take_until_quiet(&mut self) -> Result<(), TakeFailing>;
    pub fn finish_integrations(&mut self, by: &IntegratorCap) -> Result<Vec<(ForkKey, Integrated)>, IntegrateError>;
    pub fn resolve(&self, rev: &str) -> Result<CommitId, RecoverError>;
    pub fn plan_restore(&self, scope: &RestoreScope, from: CommitId) -> Result<ApplyPlan, RecoverError>;
    pub fn restore(&mut self, by: &IntegratorCap, writer: &ClientLabel, scope: &RestoreScope, from: CommitId)
        -> Result<Restored, RecoverError>;
    pub fn plan_revert(&self, commit: CommitId) -> Result<ApplyPlan, RecoverError>;
    pub fn revert(&mut self, by: &IntegratorCap, writer: &ClientLabel, commit: CommitId)
        -> Result<Integrated, RecoverError>;
}
pub enum Integrated { Landed { at }, Lost { kept, paths }, Waiting { failing }, Unchanged }
pub enum Restored { Recorded { commit, plan }, AlreadyMatches }
pub struct TakeFailing { pub tree: TreeId, pub entry: String, pub reason: String }
pub enum IntegrateError { NotOnLine, TakeFailing, Trees, Client, Engine }
pub enum RecoverError { Refused(PlanRefusal), TakeFailing, Integrate, Client, Engine }
```

**Invariants**
- `open`: the state area's lock held for the domains' life (`ServiceError::Volume(Busy)` maps to exit 75);
  recovery, then Trees and Clients restored as the launcher; no Volume stage, no take worker, no mirror.
- `integrate`: `create_at(key, base, by.launch())`; `NotOnLine` maps to `IntegrateError::NotOnLine`. An open fork:
  attach or rebind its one writer client (launcher `integrator`, label `writer`), and write the Apply only if the
  fork's head is still `base` (else its Apply is already there); end the key; `take_until_quiet`; detach; read
  `Recording::outcome(fork, base)`. An ended key: read the outcome, write nothing. `Unchanged` when the Apply
  recorded nothing and the fork holds no Apply.
- `take_until_quiet`: event-driven, never a timer. With no take worker (`open`): `Recording::progress` until
  `Waiting` or nothing queued; a take that fails twice for one entry is `TakeFailing` naming it. With a worker
  (staged): wait on its `TakeEvent`s until it reports the queue quiet or failing.
- `restore`: `take_until_quiet` first; a `TakeFailing` is reported on stderr and the restore goes on (entries
  behind it are judged against it). Attach an integrator client on the root, `apply` at the head, end the client,
  settle, `head_commit(root)`. `AlreadyMatches` for an empty plan, nothing recorded (no attach either).
- `revert`: `take_until_quiet` (a `TakeFailing` refuses it), `plan_revert`, `integrate(revert_key(C), C, ...)`.
- `finish_integrations`: integrator clients left attached are ended; each open `revert/<C>` fork is finished as
  `integrate` would with its recorded Apply; `patch/` forks are left to the patch run (S3c). Called by `mount` and
  `host` after restore of forks and clients, before binding any view; its failures are logged, never fail a boot.
- CLI: `agentfs --state S restore PATH|. COMMIT [--writer L] [--dry-run]` and `revert COMMIT [--writer L]
  [--dry-run]`, `--writer` defaulting to `operator`. Output lines `  write P`, `  remove P`, then
  `restored N path(s), removed M: commit <oid>`; revert's lost line `revert lost: <path> changed again since <C>;
  restore it from <C>^ to undo it anyway`; waiting `recorded; it is decided at the next start`. Exit 0 / 1 / 2
  (usage) / 75 (held). A recording state area is refused (1), naming docs/runbooks/upgrading-the-sidecar.md.
  `--launcher integrator` is refused for `mount` and `host` (reserved).
- The recording engine's restore and revert paths go: `recovery.rs`'s recording code, `control.rs`'s restore op,
  the restore serving in `serve_history.rs` and `push_now.rs`; `agentfs_core::restore` stays (library, M9).

**Acceptance**
- service `recover::a_revert_killed_after_its_apply_finishes_once` (failpoints: kill after the Apply; rerun prints
  the landing and records nothing more).
- service `recover::a_restore_with_a_queued_fork_save_ahead_writes_c_at_path`.
- service `recover::finish_integrations_ends_a_left_integrator_client` (then `unstage` drains).
- cli `cli_restore::restore_and_revert_on_a_tree_volume`, `::exit_75_while_the_volume_is_held`,
  `::a_recording_area_is_refused`, `::dry_run_records_nothing`.
- `ci/e2e-trees-tracer.sh` (CI only: FUSE).

**Mutation probes**
- Write the Apply even when the fork's head moved past `base`: `a_revert_killed_after_its_apply_finishes_once`
  sees two Apply commits.
- Skip `finish_integrations` at boot: `finish_integrations_ends_a_left_integrator_client` fails on the drain.

**Gates**
```sh
cargo clippy -p agentfs-service -p agentfs-cli --all-targets -- -D warnings
cargo nextest run -p agentfs-service --features failpoints
cargo nextest run -p agentfs-cli --test cli cli_restore::
cargo nextest run -p agentfs-cli --bin agentfs reference_tests plan_reads_only_env_vars
cargo nextest run -p agentfs-core --test config_reference
cargo nextest run -p agentfs-csi --bin agentfs-csi reference_tests
cargo nextest run -p agentfs-repo
```

---

## F53: a fork sees its own commit (finding 53)

**Delivers.** Where a fork made a new name in a `.git` at a lock whose move has not landed, and its upstream made
the same name meanwhile, a sync keeps the fork's own file (its own bytes) until its rename lands, as it already
does where the path is free. The model's `own_name` steering goes.

**Deps:** S1a (both edit the ledger, git-model.md, MODEL.md and the model). Own worktree if run beside S1b or S3b.

**Owned files**
- `crates/agentfs-referee/src/{lib.rs, crossing.rs, names.rs}` (the sync's kept files) and their tests
- `crates/agentfs-model/src/referee/**`, `crates/agentfs-model/src/world.rs`, `crates/agentfs-model/src/world/**`
  (`World::crossing_sync` covers the clash), `crates/agentfs-model/tests/interleavings.rs` (remove `own_name`),
  `crates/agentfs-model/tests/regression-seeds.txt` and the digest if the generator moves
- `docs/target-architecture/rules-ledger.md` (the R17.4 amendment's second half, quoting the owner's "ok" of
  2026-12-04), `docs/target-architecture/git-model.md` (§7's crossing paragraph: finding 53 decided),
  `crates/agentfs-model/MODEL.md` (finding 53 closed), `docs/trees.md` (the nested repositories section)

**Frozen signatures:** none new; `agentfs_referee::sync`'s signature is unchanged.

**Acceptance**: the nested generator without `own_name` passes the regression tier; a scenario
`f53_a_forks_own_ref_shows_its_own_bytes_until_its_rename_lands`; the engine's `tree_actor::` nested tests and the
conformance replay (`cargo nextest run -p agentfs-conformance`) agree.

**Mutation probe**: show the upstream's version on a clash: the F53 scenario fails.

**Gates**
```sh
cargo clippy -p agentfs-referee -p agentfs-model -p agentfs-engine -p agentfs-conformance --all-targets -- -D warnings
cargo nextest run -p agentfs-referee -p agentfs-model
cargo nextest run -p agentfs-model --test ledger
cargo nextest run -p agentfs-engine --test it tree_actor::
cargo nextest run -p agentfs-conformance
cargo nextest run -p agentfs-repo
```

---

## S3a: the Patches domain (pure)

**Delivers.** The bodies of `crates/agentfs-patches`: the queue's order and verdicts, no I/O.

**Deps:** the skeleton. Runs beside S1a.

**Owned files:** `crates/agentfs-patches/src/{lib.rs, run.rs}` and its `#[cfg(test)]` modules only.

**Frozen signatures** (`run.rs`)

```rust
pub fn fork_key(number: PatchNumber, tip: CommitId) -> ForkKey;   // "patch/<10 digits>/<40 hex>"
pub struct Take { pub number, pub tip, pub base: CommitId, pub key: ForkKey, pub author: PatchAuthor }
pub enum Next { Take(Take), Decide { number, tip, verdict: Verdict }, Stop(QueueStop), Done }
impl PatchRun {
    pub fn new(row: PatchesRow, inbox: Vec<InboxPatch>, accept: PatchAccept) -> Self;
    pub fn next_action(&mut self) -> Next;
    pub fn judged(&mut self, number: PatchNumber, tip: CommitId, verdict: Verdict) -> (PatchesRow, PatchesEvent);
    pub fn stopped(&mut self, stop: QueueStop) -> Option<(PatchesRow, PatchesEvent)>;
    pub fn row(&self) -> &PatchesRow;
}
```

**Order rules of `next_action`** (each number once per run, ascending from `PatchNumber::FIRST`)
1. A number missing while a later one is queued: `Stop(Gap)`; nothing past it is looked at.
2. A record for the same tip whose verdict is final (`Landed`, `Held` other than `NotJudged`, `Duplicate`,
   `Skipped`): pass over it, no event. A landed number whose ref moved: pass over it (status names it).
3. A tip equal to an earlier number's tip: `Decide(Duplicate { of })`.
4. A held barrier with no later final verdict holds every later patch: `Decide(Waiting { behind })`.
5. `unfit`: `Decide(Held { MergeCommit | TooLarge | Unsupported })` with the paths.
6. `empty`: `Decide(Skipped)`.
7. `accept` not `CleanMerge`: `Decide(Held { NotJudged })`.
8. Otherwise `Take` with `fork_key(number, tip)` and `base`.

`judged` replaces only that number's record, never shrinks the row, and clears `stopped`. `stopped` returns
`None` when the row already holds that stop. The service maps a `Take`'s `Integrated` to a verdict:
`Landed{at}`, `Lost` is `Held{Conflict, paths}`, `NotOnLine` is `Held{ParentNotInHistory}`, `Unchanged` is
`Skipped`, `Waiting` and errors are `Stop(Failed)`.

**Acceptance** (unit tests in `run.rs`): one per rule above, plus `a_replaced_held_tip_is_taken_again`,
`a_second_run_over_the_same_row_decides_nothing`, `not_judged_is_judged_again_every_run`.

**Mutation probes**: judge a held tip again: `a_second_run_over_the_same_row_decides_nothing` fails. Let a held
non-barrier patch hold the next: the rule-4 test fails.

**Gates**
```sh
cargo clippy -p agentfs-patches --all-targets -- -D warnings
cargo nextest run -p agentfs-patches
cargo nextest run -p agentfs-repo
```

---

## S3b: the engine's and transport's patch adapters

**Delivers.** `Chain::Patches` (the row's chain on `refs/agentfs/patches`, carried to remotes as
`RowRef::Patches`), `PatchStore for TreeStore`, `read_built`, `InboxRepo`, `layout`, `OperatorSettings::patches`,
`GitRemote::fetch_inbox`, and the inbox case of `ApplyPlan`.

**Deps:** S1a.

**Owned files**
- `crates/agentfs-engine/src/{patch_store.rs, inbox.rs, layout.rs, built_refs.rs}`,
  `crates/agentfs-engine/src/operator_settings.rs` (`patches()` only; the not-built table is S3c's),
  `crates/agentfs-engine/src/tree_actor/{rows.rs, history/refs.rs, history/format.rs, apply.rs}`
- `crates/agentfs-engine/tests/it/tree_patches.rs` (new), `tests/it/main.rs` (its `mod` line)
- `crates/agentfs-transport/src/git_remote/fetch.rs` (with its `#[cfg(test)]` module, over a local `file://` remote)
- `docs/library/engine.md`, `docs/library/transport.md`

**Frozen signatures**: as committed in `patch_store.rs`, `inbox.rs`, `layout.rs`, `fetch.rs`,
`operator_settings.rs` (`PatchSettings`, `patches()`), contracts `ports::PatchStore`,
`replication::{RowRef::Patches, Prefix::inbox, Prefix::inbox_refs}`.

**Invariants**
- `layout::file_entry` is the one home of `files/<aa>/<bb>/<path>`'s spelling outside history's `format.rs`, and
  agrees with it (a test compares both); keyed paths are `KeyedPath`.
- `InboxRepo::ensure` makes `<state>/inbox.git` (bare), borrowing `history.git`'s objects as an alternate;
  `patches()` reads `refs/agentfs/<volume>/v0/inbox/<n>` (non-numbers ignored) into `InboxPatch` with `unfit`
  read from the commit alone (merge, more than `MAX_PATCH_PATHS`, an entry outside `files/` and `dirs/` or keyed).
- `InboxRepo::plan`: the tip's entries that differ from its parent, as `ApplyEntry`s; a group member or an
  untracked path is `PlanRefusal::{GroupMember, Untracked}` (the service holds it `Unsupported`).
- `PatchStore::record`: one journal step of the row (audit stamps by the store), durable before it returns.
  `read_built` reads the built row from `history.git` with no lock; `None` before any run.
- `fetch_inbox`: fetches `inbox/*` within `timeout`, never writes `history.git`; `updated` names refs that moved.
- `patches()`: `agentfs.patchRemote` (a remote name or `none`; unset with one remote means it), 
  `agentfs.patchFetchTimeout` (default 30s, `0`/`off` skips), `agentfs.patchAccept` (default `cleanMerge`).

**Acceptance**: `tree_patches::the_row_survives_a_restart_and_is_carried_to_a_remote`,
`::an_inbox_patch_plans_only_what_differs_from_its_parent`, `::unfit_patches_are_read_from_the_commit_alone`,
`::layout_agrees_with_history_format`; transport `git_remote::fetch::tests::fetches_inbox_refs_into_the_inbox_only`.

**Mutation probe**: read `unfit` paths against the head instead of the parent: the plan test fails.

**Gates**
```sh
cargo clippy -p agentfs-engine -p agentfs-transport -p agentfs-service -p agentfs-cli --all-targets -- -D warnings
cargo nextest run -p agentfs-engine --test it tree_patches::
cargo nextest run -p agentfs-engine -p agentfs-transport
cargo nextest run -p agentfs-repo
```

---

## S3c: the queue at mount and the patch commands on tree volumes

**Delivers.** `Domains::run_patches`; the boot run in `mount` and `host`; `agentfs patch apply`, `status` and
`submit` on tree volumes; patch keys built (`patchRemote`, `patchFetchTimeout`, `patchAccept = cleanMerge`),
the rest reported not built, a `merge=` attribute logged as not built; the recording engine's patch commands and
serving moved out.

**Deps:** S1b, S3a, S3b.

**Owned files**
- `crates/agentfs-service/{Cargo.toml, src/patches.rs, src/lib.rs, tests/patches.rs}` (depends on
  `agentfs-patches`), `Cargo.lock`
- `crates/agentfs-engine/src/operator_settings.rs` (the not-built table narrowed)
- `crates/agentfs-cli/src/{patch_cmd.rs, recording_patches.rs (new: the recording engine's leftovers), main.rs,
  control.rs (Op::Apply gone), reference_tests.rs}`, `crates/agentfs-cli/src/launcher/{serving.rs, host.rs}`,
  `crates/agentfs-cli/tests/cli/cli_patch.rs`
- `ci/hermes/lib.sh`, `ci/e2e-telemetry.sh`
- `docs/patches.md`, `docs/runbooks/patch-queue.md`, `docs/configuration.md`, `README.md`, `docs/user-guide.md`,
  `docs/library/service.md`, `docs/library/domains.md` (the Patches domain), `docs/library/agentfs.md`,
  `docs/architecture.md` (patches, service and cli rows; the "S3a/S3b writes" notes removed),
  `docs/telemetry.md` (`tree PatchHeld`, `tree PatchBlocked`, `tree PatchFetchFailed`,
  `agentfs.patch.{queue_depth,held,blocked}`)

**Frozen signatures**: `Fetch`, `QueueRun`, `QueueRun::held_or_stopped`, `Domains::run_patches(&mut self, by:
&IntegratorCap, state: &Path, settings: &PatchSettings) -> Result<QueueRun, ServiceError>`.

**Invariants**
- A run: fetch (failure: `Fetch::Failed`, line `tree PatchFetchFailed`, go on), `take_until_quiet` (failing:
  stop `Failed`), finish open `patch/` forks, then `PatchRun::next_action` until `Done` or `Stop`; each `Take` is
  `integrate` with the inbox's plan and `Source::Patch`; each verdict is recorded by `PatchStore::record` before
  the next patch. The boot run never fails a boot.
- `patch submit --volume V [--on REV] (--put P=F | --delete P)... | TIP [--barrier] [--replace N | --skip N]`
  builds the commit with `layout` on the published head and pushes `inbox/<n>`, leased; prints `queued <n>`.
- `patch status [--json]` reads `read_built`, no lock.

**Acceptance** (cli_patch and service patches): a submitted patch keeps the agent's edit and lands; a conflicting
one is held and the next lands; a gap stops; a second mount with the same inbox records nothing; a kill mid-run
(failpoints) converges on one change per patch; a mount after a kill with a view open lands a queued patch;
`--replace` of a held patch lands.

**Mutation probes**: judge a held patch again: the second-mount test records a commit. Defer on a crash-left
client: the kill test lands nothing.

**Gates**
```sh
cargo clippy -p agentfs-engine -p agentfs-service -p agentfs-cli --all-targets -- -D warnings
cargo nextest run -p agentfs-service --features failpoints
cargo nextest run -p agentfs-cli --test cli cli_patch::
cargo nextest run -p agentfs-cli --bin agentfs reference_tests plan_reads_only_env_vars
cargo nextest run -p agentfs-cli --bin agentfs fork_cmd::
cargo nextest run -p agentfs-core --test config_reference
cargo nextest run -p agentfs-csi --bin agentfs-csi reference_tests
cargo nextest run -p agentfs-repo
```

---

## S4: serve-git on tree volumes

**Delivers.** `agentfs --state S serve-git --listen HOST:PORT` beside a served volume: fetches from
`history.git` showing only the root's branch and `refs/agentfs/patches`; pushes into `<state>/inbox.git`, whose
`pre-receive` admits, by an `[agentfsPusher]` with `offer` (and `barrier` for a barrier tip), a create of
`inbox/<n>` whose tip reads as a patch (`InboxRepo::patches`'s reader, `unfit` none), and an update of one not yet
landed. It refuses to start while `agentfs.patchRemote` names a remote. `Op::Judge` and `serve_judge` go.

**Deps:** S3c.

**Owned files:** `crates/agentfs-cli/src/{serve_git.rs, main.rs, control.rs, recording_patches.rs,
reference_tests.rs}`, `crates/agentfs-cli/tests/cli/{cli_serve_git.rs, serve_git_edges.rs}`, `docs/patches.md`,
`docs/configuration.md` (`--listen`), `docs/user-guide.md`.

**Frozen signatures:** none new in the library (the hook reads `InboxRepo` and `layout`).

**Acceptance**: a hand-built commit in the volume layout pushed with plain git, and `patch submit`, both land at the
next mount; a push by a pusher without `offer` is refused whole.

**Mutation probe**: admit before the tip is read as a patch: a merge commit is admitted.

**Gates**
```sh
cargo clippy -p agentfs-cli --all-targets -- -D warnings
cargo nextest run -p agentfs-cli --test cli cli_serve_git:: serve_git_edges::
cargo nextest run -p agentfs-cli --bin agentfs reference_tests plan_reads_only_env_vars
cargo nextest run -p agentfs-core --test config_reference
cargo nextest run -p agentfs-csi --bin agentfs-csi reference_tests
cargo nextest run -p agentfs-repo
```

---

## S5: databases restored or reverted whole at a point (closes M6)

**Delivers.** `ApplyEntry::Group { group, point }` planned and applied: a database group restored or reverted
whole at a point of the tree's line, every member as that point holds it, members it lacks removed; the
`GroupMember` refusal goes. Last behaviour of M6: deletes the design page and its rows.

**Deps:** S1b, S4, F53.

**Owned files**
- `crates/agentfs-engine/src/tree_actor/{apply.rs, mod.rs, groups.rs, points.rs, journal/mod.rs,
  history/builder.rs}`, `crates/agentfs-engine/tests/it/tree_apply.rs`
- `crates/agentfs-service/src/recover.rs`, `crates/agentfs-service/tests/recover.rs`
- `docs/runbooks/recovery-and-undo.md` (databases), `docs/trees.md` (members and points), `docs/library/engine.md`,
  `docs/user-guide.md`, `docs/architecture.md` (the M6 notes removed)
- deletes `docs/target-architecture/future/m6-patches-restore-revert.md` and its rows in `docs/README.md`,
  `docs/SUMMARY.md`, `docs/target-architecture/README.md`; updates `docs/target-architecture/future/one-engine.md`
  (M6 built); every code comment naming the design page renamed to its new home

**Frozen signatures:** no new public item: `ApplyEntry::Group` exists; `PlanRefusal::GroupMember` is removed
(the variant list's only change, by this page).

**Acceptance**: `tree_apply::a_group_restored_to_a_point_passes_integrity_check` (SQLite `state.db` restored to an
earlier point passes `PRAGMA integrity_check`); `::a_group_revert_is_judged_whole`; upstream Hermes' `state.db`
in `ci/e2e-hermes.sh` (CI only).

**Mutation probe**: write the members as files: the point test fails.

**Gates**
```sh
cargo clippy -p agentfs-engine -p agentfs-service -p agentfs-cli --all-targets -- -D warnings
cargo nextest run -p agentfs-engine --test it tree_apply:: tree_groups::
cargo nextest run -p agentfs-service --features failpoints
cargo nextest run -p agentfs-repo
```

At the end of M6 (not in a slice): one full model sweep (`AGENTFS_MODEL_SWEEP=1`, the `model-runs` skill) for
R18 and F53, and the ci, image, phase-1 and hermes workflows green on the final SHA.
