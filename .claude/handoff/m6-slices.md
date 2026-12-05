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

**Re-cut of 2026-12-05.** S1a (cee0890, 09ca0a8) and S3a (b1aef34) landed; S1b, S3b and F53 stopped, each with an
erratum (`.claude/errata.md`, the three M6 entries of 2026-12-04 and 2026-12-05). Every point of those errata is
answered on the pages below; the table at the end of section 0 says where. The landed pages are in git history
(`git show 66857dd:.claude/handoff/m6-slices.md`); their code is the reference now.

## 0. What binds every slice

### Requirements, quoted (OWNER-GUIDANCE.md, 2026-12-04; all asked as general guidance)

| # | The owner's words | What it binds |
|---|---|---|
| Q1 | "ideally, patches are just a kind of a fork" | R18: a patch and a revert are each a keyed fork made at the commit it was written against (`patch/<n>/<tip>`, `revert/<C>`), holding one Apply step, landed by the ordinary fork rules |
| Q2 | restore and revert only on a stopped volume: "yes" | `restore`, `revert`, `patch apply` take the volume's lease (exit 75 while it is held) |
| Q3 | `patch submit` as the producer contract: "ok for now" | a patch is one commit in the volume's layout; a plain-tree push is not built |
| F53 | a fork sees its own commit: "ok" | slice F53 |
| Locks | a new fork never copies git lock files: "ok" | S1a (built); F53 makes the conformance oracle say it too |
| M6 | "No. Build m6" (manual, git-only recovery until M6) | every slice |
| Lib | "the library should provide the primitives and tools for the CLI and integrations to use" | every command is a thin call of an `agentfs-service` call |

Standing rules that bind too: principle 1 (recorded before the call returns), 7 (no rewrite; a loss stays in
history under `refs/collisions/*`), 9 (the queue applies only at mount, holding a patch that cannot land whole
and going on), and the design doc rule (the slice landing the last behaviour deletes the design page).

**Design rules with no owner quote (revisable):** Clients' C2 as amended here (the integrator launcher may attach a
read-write client on the root as well as on the forks it created; every other `ForksItCreates` launcher still may
not). It follows from Q2 (a restore writes the root of a stopped volume as the integrator); it is not the owner's.

### New terms (all from the design page; none added here except the last four)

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
| `LaunchScope::Integrator` | the integrator's scope: the forks it creates and a client on the root. Could be `ForksItCreates` plus a name check; a scope is a construction-time guarantee, a name is a convention |
| queue counts | how the queue stands after a run, what the patch gauges read (`QueueCounts`) |

### Departures from the design page's sketch (each is in the notes returned with these pages)

1. **No `Inbox` port in contracts.** The inbox's reader needs the engine's layout and blobs to plan, so the
   adapter is the engine's `InboxRepo`; the pure decisions take `Vec<InboxPatch>` as plain values.
2. **`Outcome` is `ForkOutcome`**: `tree_actor` already has `Outcome` and `Verdict`. It carries paths, not the
   referee's `Collision`. It is read through `(fork, base)`, because a dropped fork has no branch to read a key from.
3. **The integrator's capability is a parameter** (`by: &IntegratorCap`) of each call that writes as it, minted by
   the composition root beside its own `LaunchCap`, not a field of `Launcher`.
4. **`create_at(key, base, by, at)`**: `base` because `at` is the pod context everywhere.
5. **`restore .`** is `RestoreScope::Whole`: `TreeName` refuses `.`.
6. **`Applied::Recorded { step: RecordNo }`**: callers read the commit after a settle with `Recording::head_commit`.
7. **`ForkOutcome::Waiting { failing }`**: Apply recorded, the root's take of its entry not done.
8. **`finish_integrations` is added.** A killed integrator client left attached blocks the next drain.
9. **S2 is merged into S1a and S1b.**
10. **A held patch holds nothing but a barrier.**
11. **An `Unchanged` Apply on a patch's fork** can only mean the tip differs from its parent nowhere: `Skipped`.
12. **`PatchRun::next` is `next_action`** (clippy: `should_implement_trait`).
13. **A fork whose start holds lock files** gets one agentfs commit on its branch removing them, so its branch is
    the start commit or that commit's child. **So "the fork's head is still `base`" never says whether its Apply
    was written: `Recording::outcome(fork, base) == Unwritten` does** (S1b erratum).
14. **`patch status` reads the built row with no lock** (`patch_store::read_built`).
15. **`agentfs_core::restore` (library) stays** until M9 removes the recording engine; only its commands go.
16. **New in the re-cut: `LaunchScope::Integrator`** (committed). C2 is amended in the Clients domain, not worked
    around (S1b erratum).
17. **New: `impl PatchStore for TreeStore` lives in `store.rs`** beside Volume's, Trees' and Clients' row adapters
    (committed as a stub there); `patch_store.rs` keeps `read_built` only. The stamps and the row step stay private
    to `store.rs` (S3b erratum: no visibility change needed).
18. **New: the integrator's work at boot runs beside the take worker.** `take_until_quiet` drives
    `Recording::progress` itself, staged or not (the engine makes takes one at a time per volume). R18 holds at boot
    because nothing can land in the root between a quiet queue and the fork's Apply (no client is bound before the
    run). If integrations ever run beside writers (live landing, deferred), `create_at` and the Apply must become one
    step: the maintenance risk is named in S1b.
19. **New: S1b is split** at the library | CLI seam: S1b is the service (and C2), S1c the commands, the boot hook
    and the recording engine's restore and revert removed. Each is green alone; the CLI half alone touches some
    thirty files.
20. **New: the patch gauges have a code home**: `QueueCounts` (contracts), `agentfs_patches::counts`,
    `agentfs_engine::telemetry::observe_patches`, `QueueRun::counts` (all committed as stubs); the old S3c page
    listed only their docs.
21. **New: `InboxRepo::read_patch`** (committed), the one reader of a tip as a patch, which `patches()` and S4's
    `pre-receive` both run.
22. **New: the phase-1 red is the conformance oracle, not the mount.** CI's `phase 1 mounted conformance` job
    failed at its `phase1-replay library` step (reproduced locally): the harness's own oracle
    (`crates/agentfs-conformance/src/invariants.rs`, `RecordedCall::Fork`) copies the root's names into a new fork,
    lock files included, while the library (rightly, S1a) leaves them out. The r17_4 trace is not mountable (its
    fork is made after client calls), so the mounted replay never runs it. The fix is F53's (same closure).

### Slice order and why

```text
   S1a, S3a: landed
        |
        F53   model + conformance oracle (fixes CI's phase-1 red first)
        |
        S1b   clients C2 + service: integrate, restore, revert, take_until_quiet, finish_integrations
        |
        S1c   cli: restore and revert on tree volumes; boot finishes integrations; recording commands gone
        |
        S3b   engine + transport: Patches row, inbox, layout, fetch
        |
        S3c   service + cli: the queue at mount, patch apply|status|submit, gauges
        |
        S4    cli: serve-git on tree volumes
        |
        S5    engine + service: databases whole at a point; deletes the design page
```

**One lane, no waves.** The run shares one checkout, and each slice shares a compile closure or a file with every
slice it could run beside: F53 builds `agentfs-conformance`, which needs `agentfs-contracts` and the engine (S1b
edits contracts, S3b and S5 the engine); S1b, S3c and S5 edit the service; S1c, S3c and S4 edit the CLI and its test
files, which every clippy of S1b and S3b builds; F53, S1c, S3c and S5 each edit `docs/trees.md`. The one disjoint
pair, F53 and S4, is ordered by S4's own deps. So each slice runs alone, after the one above it lands.

- **F53 first**: its code is proven (worktree and `wip/m6-F53`), and it turns CI's phase-1 job green, which every
  later slice needs as its referee.
- **Tracer next** (S1b, S1c): `revert` and `restore` end to end; `integrate`, which the patch run reuses.
- **Package depth before importers**: S3b (engine, transport) before S3c (service, CLI); S4 after S3c (it reads
  S3b's inbox through S3c's commands); S5 last (it changes what S1b's plans refuse, and closes the docs).

### Gates every slice runs (plus its own, on its page)

```sh
. ~/.devenv 2>/dev/null
cargo fmt --all --check
cargo nextest run -p agentfs-repo
```

Long runs go through `/root/.claude/plugins/cache/mcurcio-skills/workflow/c42ecd7773b3/scripts/verify-quiet.sh`.
Model runs follow the `model-runs` skill (regression tier only; never the full sweep in a slice). FUSE, docker,
kind and root tests are CI's: list them as NOT RUN. Each slice removes the words "M6 slice <id>" from the doc
comments of the items it fills, in its own files.

### Where each erratum point is answered

| Erratum point | Answer |
|---|---|
| S1b: C2 refuses the integrator's client on the root | `LaunchScope::Integrator` (committed); S1b owns `caps.rs` (`IntegratorCap::mint`), `agentfs-clients/src/service.rs` (`check_tree`), docs/library/domains.md C2 |
| S1b: "head is still `base`" is wrong after the lock rule | departure 13; S1b's invariants and probe use `outcome(fork, base) == Unwritten`; the committed doc of `Domains::integrate` and the design page say so (this commit) |
| S1b: `take_until_quiet` doc vs page | one rule, in the committed doc (this commit) and on S1b's page: settle, `progress` until `Empty` or `Waiting`, `TakeFailing` only for a failing root entry |
| S1b, S3b: siblings in one checkout | one lane (above) |
| S3b: `PatchStore for TreeStore` needs `store.rs` | the stub moved into `store.rs` (this commit); S3b owns `store.rs` for that impl's body only |
| S3b: docs/architecture.md "S3b writes its body" | S3b owns docs/architecture.md (its rows); this commit fixed the `store.rs` and `patch_store.rs` rows |
| F53: `check.rs`, `scenarios.rs` not owned | F53 owns both |
| F53: the rule is "while any version is undecided" | F53's page states it so |
| CI phase-1 red on `r17_4_a_new_fork_holds_no_lock.trace` | departure 22; F53 owns `invariants.rs` |

---

## F53: a fork sees its own commit (finding 53), and the oracle's new fork holds no lock

**Delivers.** (1) The model's rule: a sync keeps the fork's own file, its own bytes at its own name, **while any
version of it is undecided** (its rename into place or a later save), even where the upstream made the same name;
the upstream's file there is hidden from the fork while they clash. The library already does this (R17.1 keeps a
whole file's undecided version; R16.2's `kept_groups` keeps its name); only the model and its checker change. The
nested generator's `own_name` steering and its "only the root makes the index" steering go. (2) The conformance
harness's oracle states R17.4's amendment: a new fork holds none of the root's files at a path that never crosses.
That is CI's phase-1 red since S1a.

**Deps:** S1a (landed). First in the lane.

**Start from the proven work, do not redo it.** The tested `world.rs`, `check.rs` and `interleavings.rs` are in the
worktree `/tmp/claude-0/-home-user/96c198c0-df3d-58be-9194-5ef3b2794389/scratchpad/f53` (based on 09ca0a8; no file
it touches has changed since), and `world.rs` with `interleavings.rs` on `origin/wip/m6-F53` at 7f238f4. If the
worktree is gone, take those two from the branch and the `check.rs` change from the F53 erratum, quoted whole in
`.claude/errata.md`. Then move the scenario to `tests/scenarios.rs` beside the R17 scenarios.

**Owned files**
- `crates/agentfs-conformance/src/invariants.rs` (`RecordedCall::Fork`: the root's names less each path
  `nested::crossing` judges `Crossing::Never` against the root's head; a unit test beside the module's tests)
- `crates/agentfs-model/src/check.rs` (`sync_crosses` through `keeps_its_own`; `syncs_deliver`'s kept names),
  `crates/agentfs-model/src/world.rs`, `crates/agentfs-model/src/world/**`
- `crates/agentfs-model/tests/interleavings.rs` (the steering gone), `crates/agentfs-model/tests/scenarios.rs` (the
  F53 scenario), `crates/agentfs-model/tests/regression-seeds.txt` (the nested line, re-measured)
- `docs/target-architecture/rules-ledger.md` (R17.4: the second half, quoting the owner's "ok" of 2026-12-04 to "a
  fork sees its own commit"; the F53 scenario in its tests), `docs/target-architecture/git-model.md` (§7's crossing
  paragraph: finding 53 decided), `crates/agentfs-model/MODEL.md` (rule 17's row; finding 53 closed; the
  representation note below), `docs/trees.md` ("Nested repositories" only)

**Not owned, not changed:** `crates/agentfs-referee/**` (the library needs no change), the engine.

**Frozen signatures:** none. The private `keeps_its_own(w, up, ours, p)` in `check.rs` is the one copy of the
checker's keep test; `World::crossing_sync` is the model's.

**The model's representation of a left-out lock (S1a's choice, judged here).** The model's files are fixed slots;
"the fork never had file `g`" is spelled as `g`'s root record, unborn (`Content::root`, `State::Gone`). S1a's
`one_writer` excuse (a one-parent `Sync` commit by `agentfs` adding exactly that unborn root record of an
`UNBORN` path) and `crossing_sync`'s clause (a file the fork holds unborn shows the upstream's once it is where it
crosses) are that spelling of absence, the same as a new file the upstream made reaching a fork that never had it.
Neither changes what a tree shows or keeps beyond the ledger's R17.4 amendment ("the fork shows such a file only
once it is renamed where it crosses"). F53 records it: MODEL.md rule 17's row moves "the left-out lock held unborn"
from *choice* to the representation, saying what the excuse covers and nothing wider; the ledger row needs no new
owner question.

**Invariants**
- The model keeps the fork's file while any record of it (name or line) is undecided, not only its name; the
  checker's `sync_crosses` and `syncs_deliver` say the same through `keeps_its_own`.
- A file the fork never had, which the lock clause would show, stays hidden while a kept file holds its path.
- The oracle's new fork: exactly the paths the library's new fork holds (S1a's lock rule), compared at the fork's
  first `bytes_match_harness`.

**Acceptance**
- model: `f53_a_forks_own_ref_shows_its_own_bytes_until_its_rename_lands` (scenarios.rs) passes; the nested
  generator without its steering passes the regression tier; `cargo nextest run -p agentfs-model --test ledger`.
- replay: every regression trace replays on a fresh model and on the library with 0 mismatched, the r17_4 trace
  and nested seeds 21, 46 and 62 among them.
- conformance: a unit test in `invariants.rs`, `a_new_fork_in_the_oracle_holds_no_lock`.

**Mutation probes** (each must fail a named check)
- Put the `shown` test back in `crossing_sync`: the F53 scenario fails (`no_silent_loss: line c1.2 of g left T1`).
- Keep only the name's record in `keeps_its_own`: the library replay of nested seed 62 mismatches.
- Copy the root's names whole at the oracle's fork: the library replay of `r17_4_a_new_fork_holds_no_lock.trace`
  mismatches at call 9 (the red CI shows today).

**Gates**
```sh
cargo clippy -p agentfs-model -p agentfs-conformance --all-targets -- -D warnings
cargo nextest run -p agentfs-model -p agentfs-conformance
cargo nextest run -p agentfs-model --test ledger
ci/regression-seeds.py --only nested        # re-measure the nested line; update regression-seeds.txt
T=$(mktemp -d)
AGENTFS_MODEL_TRACE_DIR=$T cargo nextest run -p agentfs-model --test scenarios --test interleavings
cargo build -p agentfs-conformance --bin phase1-replay
target/debug/phase1-replay model "$T" --min-scenarios 103 --min-seeds 25
target/debug/phase1-replay library "$T" --min-scenarios 103 --min-seeds 25
cargo nextest run -p agentfs-repo
```
Reproduce today's red first: `AGENTFS_MODEL_TRACE_DIR=$T cargo nextest run -p agentfs-model --test scenarios
r17_4_a_new_fork_holds_no_lock`, then `phase1-replay library "$T" --min-scenarios 0 --min-seeds 0` prints the
call-9 mismatch. NOT RUN locally: the mounted replay (`ci/e2e-tree-replay.sh`, FUSE): CI's phase-1 job.

---

## S1b: the library's tracer (C2 amended; integrate, restore, revert)

**Delivers.** Clients' C2 amended for the integrator; `Domains::open`, `integrate`, `take_until_quiet`,
`finish_integrations`, `resolve`, `plan_restore`, `restore`, `plan_revert`, `revert`, `revert_key`; their tests.
No CLI change: the binary still runs the recording engine's `restore` and `revert` until S1c.

**Deps:** F53 (the lane; and CI's phase-1 job green as the referee).

**Owned files**
- `crates/agentfs-contracts/src/caps.rs` (`IntegratorCap::mint` takes `LaunchScope::Integrator`; the
  `LaunchScope` and `IntegratorCap` docs)
- `crates/agentfs-clients/src/service.rs` (`check_tree`; its tests)
- `crates/agentfs-failpoints/src/lib.rs` (two names in `POINTS`: `service.integrate_attached`,
  `service.integrate_applied`)
- `crates/agentfs-service/Cargo.toml` (`agentfs-failpoints`, and `failpoints = ["agentfs-engine/failpoints",
  "agentfs-failpoints/failpoints"]`), `Cargo.lock`
- `crates/agentfs-service/src/{domains.rs, integrate.rs, recover.rs, takes.rs, error.rs, lib.rs}`,
  `crates/agentfs-service/tests/recover.rs` (new), `crates/agentfs-service/tests/support/**`
- `docs/library/domains.md` (C2's row; `LaunchScope::Integrator`), `docs/library/service.md` (the calls, "Restores
  and reverts"), `docs/architecture.md` (the service's rows: `integrate.rs`, `recover.rs`, `takes.rs`),
  `docs/target-architecture/system.md` (the `LaunchCap` row's scopes)

**Frozen signatures** (as committed; quoted where load-bearing)

```rust
// agentfs-contracts::caps
pub enum LaunchScope { Root, ForksItCreates, Integrator }
impl IntegratorCap { pub fn mint(minter: &Minter) -> Self; pub fn launch(&self) -> &LaunchCap; }
// agentfs-service
pub fn revert_key(commit: CommitId) -> ForkKey;                    // "revert/<40 hex>", the format's one home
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
pub enum IntegrateError { NotOnLine(CommitId), TakeFailing, Trees, Client, Engine }
pub enum RecoverError { Refused(PlanRefusal), TakeFailing, Integrate, Client, Engine }
```

**Invariants**
- **C2, amended:** `check_tree` lets a `LaunchScope::Integrator` launcher attach on the root and on the forks it
  created; a `ForksItCreates` launcher still reaches only the forks it created, never the root; `Root` reaches
  every tree. Trees' `end` and Volume's `stage` and `unstage` already read `Integrator` right (`== Root` checks).
- `open`: the state area opened (`TreeStateArea::open`) and held for the domains' life, as `end_fork` holds it
  (`ServiceError::Volume(Busy)` while another holds it); recovery; Trees and Clients restored as the launcher; no
  Volume, no take worker, no mirror. `Domains::stage` is unchanged.
- `take_until_quiet` (one rule, the committed doc): `Recording::settle`, then `Recording::progress` until `Empty` or
  `Waiting`, [`Domains::settle`] after each `Landed`; it drives the takes itself, staged or not; never a timer.
  `Failed` while a root entry is failing (`TakeFailures::failing`, the root's) is `TakeFailing` naming it; a fork's
  failing sync alone is no error. It never waits for `Empty` (a held root entry would hang it).
- `integrate`, in order: `take_until_quiet` (a `TakeFailing` is `IntegrateError::TakeFailing`, nothing recorded);
  `Trees::keyed(key)`: an ended or dropped fork answers `outcome(fork, base)` after `take_until_quiet`, writing
  nothing (`Unwritten` there is `Unchanged`); otherwise `create_at(key, base, by)` (`NotOnLine`). **While
  `outcome(fork, base)` is `Unwritten`** the one writer writes the Apply: the integrator's client attached to the
  fork (C4: at most one), rebound, whatever its label, else a new read-write client labelled `writer`, attached as
  `by.launch()`. `apply` through the session (`PathStep::WaitFor` retried as views retry it,
  `Sessions::lock_retrying`). `agentfs_failpoints::hit("service.integrate_attached")` after the attach or rebind
  and before the Apply, `hit("service.integrate_applied")` after `Applied::Recorded`, each mapped through
  `tree_actor::Error::Io`. Then detach as `by.launch()`, `end_keyed` as `by.launch()`,
  `take_until_quiet` (a `TakeFailing` now is `Waiting { failing: true }`, not an error), `outcome(fork, base)`.
- An integrator's fork's writer ends only in `integrate`, after its Apply step returned. So an open fork whose
  outcome is `Unwritten` never has an ended writer; a `ClientError::ForkTaken` there is returned as
  `IntegrateError::Client`, never read as `Unchanged`.
- **R18 beside the take worker** (boot runs this on staged domains): after `take_until_quiet` nothing can land in
  the root before the fork's Apply (no client is bound at boot; a fork's sync is queued only by a later root step),
  so the Apply is made at `base`. A test proves it with the worker running.
- `restore`: `finish_integrations`; `take_until_quiet` (a `TakeFailing` is written to stderr as `tree TakeFailing:
  tree=<t> entry=<e>: <reason>; the restore goes on` and the restore goes on); `plan_restore` against the root as it
  now is; an empty plan is `AlreadyMatches` with no attach; else a read-write client on the root as `by.launch()`
  labelled `writer` (C2 amended), its Apply, detach, `Recording::settle`, `head_commit(root)`. `Applied::Unchanged`
  is `AlreadyMatches`.
- `revert`: `finish_integrations`; `take_until_quiet` (a `TakeFailing` refuses it: `RecoverError::TakeFailing`);
  `plan_revert(commit)` (its refusals); `integrate(revert_key(commit), commit, plan, Source::Revert { commit })`.
- `resolve`: `Recording::resolve`, then the root's line (`ForkStore::on_line` over the domains' store):
  `UnknownCommit`, `NotOnLine`.
- `finish_integrations` (the committed doc): each open `revert/<C>` fork finished as `revert C` would, when it holds
  its Apply or an integrator's client is attached; one with no Apply and no client left open for the next `revert
  C`; then each integrator's client on the root ended (detach as `by.launch()`); `patch/` forks left to the patch
  run (S3c). It never ends a fork's integrator client before finishing that fork.

**Acceptance** (`crates/agentfs-service/tests/recover.rs` unless named; content written through `Domains::stage`
and a bound client's session, then `Domains::open`)
- `a_revert_lands_and_keeps_the_agents_later_line`; `a_revert_of_a_rewritten_line_is_lost_whole_and_kept`.
- `a_revert_interrupted_after_its_apply_finishes_once` (failpoints: `configure("service.integrate_applied=error")`,
  the revert fails, the domains dropped (a drop
  ends no client and no fork: what a kill leaves, with the lease freed in-process; `abandon` keeps it held), reopen,
  revert again: `Landed`, and exactly one commit carries `Agentfs-Source:
  revert <C>`).
- `a_second_revert_answers_the_first_outcome_and_records_nothing`.
- `a_revert_interrupted_before_its_apply_is_finished_by_finish_integrations` (failpoints:
  `service.integrate_attached=error`, the domains dropped, reopen: `finish_integrations` rebinds the attached client, writes
  the Apply once and answers `Landed`).
- `an_unwritten_revert_fork_with_no_client_is_left_for_the_next_revert`.
- `a_restore_with_a_queued_fork_save_ahead_writes_c_at_path`; `a_restore_already_matching_attaches_nothing`.
- `finish_integrations_ends_a_left_integrator_client` (then `unstage` releases, no `DrainBlocked`).
- `integrate_on_a_staged_volume_keeps_the_agents_line` (the take worker running).
- `a_failing_root_take_refuses_a_revert_and_not_a_restore` (failpoints: `tree.take_apply=error`).
- `take_until_quiet_returns_while_a_root_entry_waits` (a fork's point of a database group queued while the root
  holds a member open: R16.3, `Progress::Waiting`; returns, never hangs).
- clients: `the_integrator_attaches_on_the_root_and_its_own_forks_only`,
  `a_forks_launcher_still_may_not_attach_on_the_root`.

**Mutation probes**
- Write the Apply whatever `outcome` says: `a_revert_interrupted_after_its_apply_finishes_once` sees two Apply
  commits.
- Let every `ForksItCreates` launcher attach on the root: `a_forks_launcher_still_may_not_attach_on_the_root` fails.
- Wait for `Empty` in `take_until_quiet`: `take_until_quiet_returns_while_a_root_entry_waits` times out.
- End every integrator client before finishing revert forks:
  `a_revert_interrupted_before_its_apply_is_finished_by_finish_integrations` gets `ForkTaken`.

**Gates**
```sh
cargo clippy -p agentfs-contracts -p agentfs-clients -p agentfs-trees -p agentfs-volume -p agentfs-engine -p agentfs-service -p agentfs-cli --all-targets -- -D warnings
cargo nextest run -p agentfs-contracts -p agentfs-clients -p agentfs-trees -p agentfs-volume -p agentfs-failpoints
cargo nextest run -p agentfs-service --features failpoints
cargo nextest run -p agentfs-repo           # every_hit_is_listed: POINTS equals the hit calls
```

**Maintenance risk.** R18 at boot rests on quiescence, not on one step: a future caller of `integrate` beside bound
writers (live landing) must first make `create_at` and the Apply one journal step, or a take of a root step queued
between them syncs the fork to the head and the Apply overwrites the agent's lines.

---

## S1c: restore and revert on tree volumes (the commands; boot; the recording engine's commands gone)

**Delivers.** `agentfs restore` and `agentfs revert` on tree volumes only, each a thin call of S1b's service;
`mount` and `host` finish integrations at boot; `--launcher integrator` refused; the recording engine's restore and
revert commands and serving removed (its `agentfs_core::restore` library stays until M9).

**Deps:** S1b.

**Owned files**
- `crates/agentfs-cli/src/{main.rs, recovery.rs, control.rs, serve_history.rs, push_now.rs, front.rs, lfs_cmd.rs,
  reference_tests.rs}`, `crates/agentfs-cli/src/launcher/{mod.rs, command.rs, host.rs, serving.rs}`
- `crates/agentfs-cli/tests/cli/{cli_restore.rs (rewritten on tree volumes), cli_history.rs (its live restore and
  revert test goes), cli_lfs.rs (its restore tests go: the recording engine's LFS restore has no command),
  cli_fork.rs (the `restore` and `revert` rows of the finished-fork test go), cli_mount.rs (`restore` and `revert`
  leave the recording commands refused on a tree area), main.rs}`
- `ci/e2e-trees-tracer.sh` (a revert and a restore between a mount's stop and its restart, outside the timed
  figures)
- Docs: `docs/runbooks/recovery-and-undo.md` (tree volumes: stop, restore or revert, start), `docs/user-guide.md`,
  `docs/library/filesystem.md`, `docs/configuration.md` (`--writer`, `--dry-run`; `--force` gone),
  `docs/architecture.md` (the cli rows), `docs/operator-guide.md`, `README.md`, `docs/deployment.md`,
  `docs/docker.md`, `docs/development.md`, `docs/forks.md`, `docs/guarantees.md`, `docs/recording.md`,
  `docs/supported-configurations.md`, `docs/telemetry.md`, `docs/trees.md` ("Limits" only),
  `docs/runbooks/nested-repositories.md`, `docs/library/core.md` (only where it says a command uses its restore)

**Frozen signatures:** none new in the library. The commands:
`agentfs --state S restore PATH|. COMMIT [--writer L] [--dry-run]`, `agentfs --state S revert COMMIT [--writer L]
[--dry-run]`, `--writer` defaulting to `operator`.

**Invariants**
- The composition root (`recovery.rs`) mints the `cli` launcher's `LaunchCap` (`Root`) and an `IntegratorCap`
  beside it, then `Domains::open`. `--dry-run` opens too (exit 75 while held), prints the plan and records nothing;
  for `revert` it cannot say whether the change lands.
- Output: `  write P`, `  remove P`, then `restored N path(s), removed M: commit <oid>`; `already matches: nothing to
  do`; revert's `already reverted at <oid>` on a second revert, `revert lost: <path> changed again since <C>;
  restore it from <C>^ to undo it anyway`, and `recorded; it is decided at the next start` for `Waiting`. Exit 0
  (recorded, landed, already), 1 (refused, failed, lost, waiting), 2 (usage; `--force` is now an unknown flag), 75
  (held). A recording state area is refused (1), naming docs/runbooks/upgrading-the-sidecar.md.
- `mount` and `host` call `Domains::finish_integrations` after the stage and the restore of forks and clients,
  before binding any view; a failure is the line `tree IntegrationFailed: <error>` and never fails a boot.
- `--launcher integrator` is refused by `mount` and `host` (exit 2), naming the reserved launcher.
- Gone: `recovery.rs`'s recording-engine paths, `control.rs`'s `restore` and `revert` ops, the restore serving in
  `serve_history.rs` and `push_now.rs`; `front.rs`'s and `lfs_cmd.rs`'s words for them.

**Acceptance** (the CLI tests write the tree through the library between commands, as `tests/cli` may)
- `cli_restore::restore_and_revert_on_a_tree_volume`, `::a_second_revert_says_already_reverted`,
  `::exit_75_while_the_volume_is_held`, `::a_recording_area_is_refused`, `::dry_run_records_nothing`,
  `::force_is_an_unknown_flag`.
- `cli_restore::a_killed_revert_finishes_at_the_next_run` (`AGENTFS_FAILPOINTS=service.integrate_applied=kill`,
  then a rerun lands it once).
- `cli_mount::mount_finishes_a_left_integration_before_binding` (a revert killed after its Apply; the next `mount`
  boot lands it, no `DrainBlocked` at its stop): CI (FUSE).
- `ci/e2e-trees-tracer.sh`: CI (FUSE).

**Mutation probes**
- Skip `finish_integrations` at boot: `mount_finishes_a_left_integration_before_binding` fails (CI).
- Map `Busy` to exit 1: `exit_75_while_the_volume_is_held` fails.

**Gates**
```sh
cargo clippy -p agentfs-cli --all-targets -- -D warnings
cargo nextest run -p agentfs-cli --features failpoints --test cli cli_restore:: cli_history:: cli_lfs:: cli_fork:: cli_mount::
cargo nextest run -p agentfs-cli --bin agentfs
cargo nextest run -p agentfs-core --test config_reference
cargo nextest run -p agentfs-csi --bin agentfs-csi reference_tests
cargo nextest run -p agentfs-cli --bin agentfs fork_cmd::
cargo nextest run -p agentfs-repo
```
NOT RUN locally: FUSE tests in `cli_mount`, `ci/e2e-trees-tracer.sh` (image.yml).

---

## S3b: the engine's and transport's patch adapters

**Delivers.** `Chain::Patches` and `RowDomain::Patches` (the row's chain on `refs/agentfs/patches`, carried to
remotes as `RowRef::Patches`), `impl PatchStore for TreeStore`, `read_built`, `InboxRepo` (with `read_patch`),
`layout`, `OperatorSettings::patches`, `GitRemote::fetch_inbox`, and the inbox's `ApplyPlan`.

**Deps:** S1c.

**Owned files**
- `crates/agentfs-engine/src/store.rs` (the body of `impl PatchStore for TreeStore` only: it reuses `write_row`,
  `load`, the stamps; nothing else in the file changes)
- `crates/agentfs-engine/src/{patch_store.rs, inbox.rs, layout.rs, built_refs.rs}`,
  `crates/agentfs-engine/src/operator_settings.rs` (`patches()` only; the not-built table is S3c's),
  `crates/agentfs-engine/src/tree_actor/{rows.rs, history/refs.rs, history/format.rs, apply.rs}` (`apply.rs`: a
  `pub(crate)` constructor of `ApplyPlan` and the planner pieces the inbox reuses)
- `crates/agentfs-engine/tests/it/tree_patches.rs` (new), `crates/agentfs-engine/tests/it/main.rs` (its `mod` line)
- `crates/agentfs-transport/src/git_remote/fetch.rs` (with its `#[cfg(test)]` module, over a local `file://`
  remote)
- `docs/library/engine.md`, `docs/library/transport.md`, `docs/architecture.md` (the rows of `fetch.rs`,
  `layout.rs`, `inbox.rs`, `patch_store.rs`, `store.rs`: "M6 slice S3b writes its body" goes)

**Frozen signatures** (as committed in `store.rs`, `patch_store.rs`, `inbox.rs`, `layout.rs`, `fetch.rs`,
`operator_settings.rs`; contracts `ports::PatchStore`, `replication::{RowRef::Patches, Prefix::inbox,
Prefix::inbox_refs}`)

```rust
impl PatchStore for TreeStore {                                       // in store.rs
    fn load(&self) -> Result<Option<Audited<PatchesRow>>, StoreError>;
    fn record(&mut self, row: PatchesRow, event: &PatchesEvent, by: &Principal, at: &PodContext)
        -> Result<Audited<PatchesRow>, StoreError>;
}
pub fn read_built(state: &Path) -> Result<Option<Audited<PatchesRow>>, StoreError>;   // patch_store.rs
impl InboxRepo {
    pub fn ensure(state: &Path, prefix: &Prefix) -> Result<Self, InboxError>;
    pub fn open(state: &Path, prefix: &Prefix) -> Result<Option<Self>, InboxError>;
    pub fn patches(&self) -> Result<Vec<InboxPatch>, InboxError>;
    pub fn read_patch(&self, number: PatchNumber, tip: CommitId) -> Result<InboxPatch, InboxError>;
    pub fn plan(&self, patch: &InboxPatch, recording: &Recording) -> Result<ApplyPlan, PlanError>;
}
pub fn file_entry(path: &TreeName) -> Result<String, KeyedPath>;      // layout.rs, with file_mode, dir_entry, dir_record
impl OperatorSettings { pub fn patches(&self) -> Result<PatchSettings, SettingsError>; }
impl GitRemote { pub fn fetch_inbox(...) -> ...; }                    // as committed in fetch.rs
```

**Invariants**
- `PatchStore::record`: one journal step of the row alone on `Chain::Patches`, stamped by `write_row` (the stamps'
  one home), durable before it returns; event kinds `PatchJudged`, `QueueStopped`. `load` reads the actor's saved
  row (`RowDomain::Patches`), never git.
- `read_built` reads the built row from `history.git` at `refs/agentfs/patches` with no lock; `None` before any run.
- `layout::file_entry` is the one home of `files/<aa>/<bb>/<path>`'s spelling outside history's `format.rs`, and
  agrees with it (a test compares both); keyed paths are `KeyedPath`.
- `InboxRepo::ensure` makes `<state>/inbox.git` (bare), borrowing `history.git`'s objects as an alternate;
  `patches()` reads `refs/agentfs/<volume>/v0/inbox/<n>` (non-numbers ignored) through `read_patch`, with `unfit`
  read from the commit alone (merge, more than `MAX_PATCH_PATHS`, an entry outside `files/` and `dirs/` or keyed).
- `InboxRepo::plan`: the tip's entries that differ from its parent, as `ApplyEntry`s; a group member or an
  untracked path is `PlanRefusal::{GroupMember, Untracked}` (the service holds it `Unsupported`).
- `fetch_inbox`: fetches `inbox/*` within `timeout`, never writes `history.git`; `updated` names refs that moved.
- `patches()`: `agentfs.patchRemote` (a remote name or `none`; unset with one remote means it),
  `agentfs.patchFetchTimeout` (default 30s, `0`/`off` skips), `agentfs.patchAccept` (default `cleanMerge`).

**Acceptance**: `tree_patches::the_row_survives_a_restart_and_is_carried_to_a_remote`,
`::read_built_trails_the_journal_with_no_lock`, `::an_inbox_patch_plans_only_what_differs_from_its_parent`,
`::unfit_patches_are_read_from_the_commit_alone`, `::layout_agrees_with_history_format`; transport
`git_remote::fetch::tests::fetches_inbox_refs_into_the_inbox_only`; operator settings
`patches_reads_the_three_keys_and_their_defaults`.

**Mutation probe**: read the plan against the head instead of the parent: the plan test fails.

**Gates**
```sh
cargo clippy -p agentfs-engine -p agentfs-transport -p agentfs-service -p agentfs-cli --all-targets -- -D warnings
cargo nextest run -p agentfs-engine -p agentfs-transport
cargo nextest run -p agentfs-engine --test it tree_patches::
cargo nextest run -p agentfs-repo
```

---

## S3c: the queue at mount and the patch commands on tree volumes

**Delivers.** `Domains::run_patches`; the boot run in `mount` and `host`; `agentfs patch apply`, `status` and
`submit` on tree volumes; `patchRemote`, `patchFetchTimeout`, `patchAccept = cleanMerge` built, the rest reported
not built, a `merge=` attribute logged as not built; the patch gauges and lines; the recording engine's patch
commands moved out of `patch_cmd.rs` (what the recording `front` and `serve-history` still call stays, in
`recording_patches.rs`, until S4 and M9).

**Deps:** S3b.

**Owned files**
- `crates/agentfs-patches/src/{lib.rs, run.rs}` (`counts`'s body; the "M6 slice S3a" words in the docs)
- `crates/agentfs-service/{Cargo.toml (depends on agentfs-patches), src/patches.rs, src/lib.rs, tests/patches.rs}`,
  `Cargo.lock`
- `crates/agentfs-engine/src/operator_settings.rs` (the not-built table narrowed), `crates/agentfs-engine/src/telemetry.rs`
  (`observe_patches`'s body and its metric names)
- `crates/agentfs-cli/src/{patch_cmd.rs, recording_patches.rs (new), main.rs, control.rs (Op::Apply gone),
  reference_tests.rs}`, `crates/agentfs-cli/src/launcher/{mod.rs, serving.rs, host.rs}`
- `crates/agentfs-cli/tests/cli/{cli_patch.rs, cli_telemetry.rs (the patch gauges on a tree volume), cli_mount.rs
  (`patch` leaves the recording commands refused), cli_fork.rs (the `patch apply` row)}`
- `ci/hermes/lib.sh`, `ci/e2e-telemetry.sh`, `ci/hermes/k8s/csi-driver/hermes.config`, `deploy/examples/hermes/config`
  and `deploy/examples/hermes/README.md` (their "not built" words)
- `docs/patches.md`, `docs/runbooks/patch-queue.md`, `docs/configuration.md`, `README.md`, `docs/user-guide.md`,
  `docs/operator-guide.md`, `docs/deployment.md`, `docs/supported-configurations.md`, `docs/forks.md`,
  `docs/trees.md` (operator settings' not-built example and "Limits"), `docs/library/service.md`,
  `docs/library/domains.md` (the Patches domain), `docs/library/agentfs.md`, `docs/library/engine.md`
  (`observe_patches`), `docs/library/filesystem.md`, `docs/architecture.md` (patches, service and cli rows; "M6 slice
  S3a writes its bodies" goes), `docs/telemetry.md` (`tree PatchHeld`, `tree PatchBlocked`, `tree
  PatchFetchFailed`, `agentfs.patch.{queue_depth,held,blocked}` on tree volumes)

**Frozen signatures** (as committed)

```rust
pub struct QueueCounts { pub queued: u64, pub held: u64, pub blocked: bool }          // agentfs-contracts::patches
pub fn counts(row: &PatchesRow, inbox: &[InboxPatch]) -> QueueCounts;                // agentfs-patches
pub fn observe_patches(meter: &Meter, counts: Weak<dyn Fn() -> QueueCounts + Send + Sync>); // engine telemetry
pub enum Fetch { Skipped, Fetched(FetchedInbox), Failed(String) }
pub struct QueueRun { pub fetch: Fetch, pub verdicts: Vec<(PatchNumber, Verdict)>, pub stopped: Option<QueueStop>,
    pub counts: QueueCounts }
impl QueueRun { pub fn held_or_stopped(&self) -> bool; }
impl Domains {
    pub fn run_patches(&mut self, by: &IntegratorCap, state: &Path, settings: &PatchSettings)
        -> Result<QueueRun, ServiceError>;
}
```

**Invariants**
- A run: `finish_integrations`; `InboxRepo::ensure`; the fetch (a failure: `Fetch::Failed`, line `tree
  PatchFetchFailed`, the run goes on); `take_until_quiet` (failing: stop `Failed`, recorded); then each open
  `patch/<n>/<tip>` fork finished first, its plan `InboxRepo::plan` of `read_patch(n, tip)` (the tip read by id,
  whether or not `inbox/<n>` still names it), as `integrate` would; then `PatchRun::next_action` until `Done` or
  `Stop`. Each `Take` is `integrate(by, "patches", key, base, plan, Source::Patch { .. })`; its `Integrated` maps
  to a verdict as S3a's page says (`Lost` is `Held { Conflict, paths }`, `NotOnLine` is `Held {
  ParentNotInHistory }`, `Unchanged` is `Skipped`, `Waiting` and errors are `Stop(Failed)`); a plan refused
  (`GroupMember`, `Untracked`) is `Held { Unsupported, paths }`. Each verdict and stop is `PatchStore::record`ed
  before the next action. `QueueRun::counts` is `counts(row, inbox)` after the run.
- The boot run (`mount`, `host`) runs after `finish_integrations` and before binding any view, and never fails a
  boot; its counts feed `observe_patches` until the next run. `patch apply [--no-fetch]` runs it on `Domains::open`
  (75 while held; 1 when `held_or_stopped`).
- `patch submit --volume V [--on REV] (--put P=F | --delete P)... | TIP [--barrier] [--replace N | --skip N]` builds
  the commit with `layout` on the published head and pushes `inbox/<n>`, leased; prints `queued <n>`.
- `patch status [--json]` reads `read_built`, no lock.
- A held patch is never judged again (S3a's rule 2); a held patch holds nothing but a barrier.

**Acceptance** (`cli_patch` and service `patches`): a submitted patch keeps the agent's edit and lands; a
conflicting one is held and the next lands; a gap stops; a second mount with the same inbox records nothing; a run
interrupted mid-patch (failpoints `service.integrate_applied=error`, then a rerun) converges on one change per
patch; a mount after a kill with a view open lands a queued patch (CI: FUSE); `--replace` of a held patch lands;
`cli_telemetry::a_held_patch_exports_gauges_on_a_tree_volume`.

**Mutation probes**: judge a held patch again: the second-mount test records a commit. Skip finishing open patch
forks: the interrupted-run test records the patch twice or holds it.

**Gates**
```sh
cargo clippy -p agentfs-patches -p agentfs-engine -p agentfs-service -p agentfs-cli --all-targets -- -D warnings
cargo nextest run -p agentfs-patches
cargo nextest run -p agentfs-service --features failpoints
cargo nextest run -p agentfs-cli --features failpoints --test cli cli_patch:: cli_telemetry:: cli_mount:: cli_fork::
cargo nextest run -p agentfs-cli --bin agentfs
cargo nextest run -p agentfs-core --test config_reference
cargo nextest run -p agentfs-csi --bin agentfs-csi reference_tests
cargo nextest run -p agentfs-repo
```
NOT RUN locally: FUSE mounts, `ci/e2e-telemetry.sh`, the Hermes jobs (CI).

---

## S4: serve-git on tree volumes

**Delivers.** `agentfs --state S serve-git --listen HOST:PORT` beside a served volume: fetches from `history.git`
showing only the root's branch and `refs/agentfs/patches`; pushes into `<state>/inbox.git`, whose `pre-receive`
admits, by an `[agentfsPusher]` with `offer` (and `barrier` for a barrier tip), a create of `inbox/<n>` whose tip
reads as a patch (`InboxRepo::read_patch`, `unfit` none), and an update of one not yet landed. It refuses to start
while `agentfs.patchRemote` names a remote. `Op::Judge` and `serve_judge` go.

**Deps:** S3c.

**Owned files:** `crates/agentfs-cli/src/{serve_git.rs, main.rs, control.rs, recording_patches.rs,
reference_tests.rs}`, `crates/agentfs-cli/tests/cli/{cli_serve_git.rs, serve_git_edges.rs, cli_mount.rs (the
`serve-git` row)}`, `docs/patches.md`, `docs/configuration.md` (`--listen`), `docs/user-guide.md`,
`docs/supported-configurations.md`, `docs/library/filesystem.md`, `docs/architecture.md` (the `serve_git.rs` row).

**Frozen signatures:** none new in the library (the hook reads `InboxRepo::read_patch` and `layout`).

**Invariants**: the hook reads a pushed tip before it is admitted, so it must see the push's quarantined objects:
a test pushes a commit whose objects are new to the inbox. The hook never writes `history.git`; it judges and
lands nothing.

**Acceptance**: a hand-built commit in the volume layout pushed with plain git, and `patch submit`, both land at the
next `patch apply`; a push by a pusher without `offer` is refused whole; a merge-commit tip is refused.

**Mutation probe**: admit before the tip is read as a patch: the merge-commit test admits it.

**Gates**
```sh
cargo clippy -p agentfs-cli --all-targets -- -D warnings
cargo nextest run -p agentfs-cli --test cli cli_serve_git:: serve_git_edges:: cli_mount::
cargo nextest run -p agentfs-cli --bin agentfs
cargo nextest run -p agentfs-core --test config_reference
cargo nextest run -p agentfs-csi --bin agentfs-csi reference_tests
cargo nextest run -p agentfs-repo
```

---

## S5: databases restored or reverted whole at a point (closes M6)

**Delivers.** `ApplyEntry::Group { group, point }` planned and applied: a database group restored or reverted
whole at a point of the tree's line, every member as that point holds it, members it lacks removed; the
`GroupMember` refusal goes from the restore and revert plans. Last behaviour of M6: deletes the design page and its
rows.

**Deps:** S4.

**Owned files**
- `crates/agentfs-engine/src/tree_actor/{apply.rs, mod.rs, groups.rs, points.rs, journal/mod.rs,
  history/builder.rs}`, `crates/agentfs-engine/tests/it/tree_apply.rs`
- `crates/agentfs-service/src/recover.rs`, `crates/agentfs-service/tests/recover.rs`
- `docs/runbooks/recovery-and-undo.md` (databases), `docs/trees.md` (members and points), `docs/library/engine.md`,
  `docs/user-guide.md`, `docs/architecture.md` (the M6 notes removed)
- deletes `docs/target-architecture/future/m6-patches-restore-revert.md` and its rows in `docs/README.md`,
  `docs/SUMMARY.md`, `docs/target-architecture/README.md`; updates `docs/target-architecture/future/one-engine.md`
  (M6 built), `docs/target-architecture/future/{integrator-hooks.md, live-landing.md}`,
  `docs/target-architecture/system.md`, `docs/library/agentfs.md` (their links to the deleted page)
- every code comment still naming the design page or "M6 slice", renamed to its new home:
  `crates/agentfs-contracts/src/{apply.rs, caps.rs, patches.rs, ports.rs, replication.rs}`,
  `crates/agentfs-engine/src/{inbox.rs, layout.rs, operator_settings.rs, patch_store.rs, session.rs, store.rs,
  telemetry.rs}`, `crates/agentfs-patches/src/{lib.rs, run.rs}`, `crates/agentfs-service/src/{domains.rs,
  integrate.rs, patches.rs}`, `crates/agentfs-transport/src/git_remote/fetch.rs` (comments only; `rg "M6 slice|
  m6-patches-restore-revert" crates` is empty after)

**Frozen signatures:** no new public item. `ApplyEntry::Group` exists; `PlanRefusal::GroupMember` stays only for a
patch writing a member (the inbox's plan; a patch writing a group is deferred, the design page's table), so the
variant is not removed.

**Acceptance**: `tree_apply::a_group_restored_to_a_point_passes_integrity_check` (SQLite `state.db` restored to an
earlier point passes `PRAGMA integrity_check`); `::a_group_revert_is_judged_whole`;
`recover::restore_dot_restores_a_database_whole`; upstream Hermes' `state.db` in `ci/e2e-hermes.sh` (CI only).

**Mutation probe**: write the members as files: the point test fails.

**Gates**
```sh
cargo clippy -p agentfs-contracts -p agentfs-engine -p agentfs-service -p agentfs-cli --all-targets -- -D warnings
cargo nextest run -p agentfs-engine --test it tree_apply:: tree_groups::
cargo nextest run -p agentfs-service --features failpoints
cargo nextest run -p agentfs-repo
```

At the end of M6 (not in a slice): one full model sweep (`AGENTFS_MODEL_SWEEP=1`, the `model-runs` skill) for
R18 and F53, and the ci, image, phase-1 and hermes workflows green on the final SHA.
