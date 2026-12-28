# Verifying a design change with the model

This page says how agentfs's landing rules are checked before anything is built on them: what to run, when,
and how to tell whether a passing run means anything. It is for maintainers changing the rules and for
reviewers of a design pull request. Which rules exist, and whether the owner approved each, is the
[rules ledger](../../docs/target-architecture/rules-ledger.md). The rules' full wording lives in [MODEL.md](MODEL.md) (the rule table, the
invariants, the findings) and [agentfs in git terms](../../docs/target-architecture/git-model.md) (the
foundation the implementation follows); this page does not restate them.

## What the model is for

`crates/agentfs-model` runs the target design on the real `git` program: the root and each fork are branches,
every save is a commit, and the rules decide what each tree shows. It is tests only and depends on no other
agentfs crate. A design rule counts as designed when the model encodes it, its scenario tests show it, and
every invariant holds after every step of every run. A rule that exists only in prose is not yet designed.

The model has a second world beside the landing rules: the home protocol of remote-backed volumes
(`src/home.rs`, `src/home/check.rs`, `src/home/kube.rs`; the ledger's section 14). A bare home, three nodes with
caches and phase records, two mirrors, a producer and Kubernetes' attach-detach play on the real `git`; every push is
split into Attempt (up to its send) and Apply (the receive), so any step runs between them, and Lose drops a reply.
After every step its checks read the home's refs and each node's record and judge invariants I1 to I6, each failure
printed `home_i<N>: ...`; each test ends with a fair schedule (`HomeWorld::finish`) that must settle every planned
stop and serve a new start, `home_liveness` when it does not. Its tests are `tests/home.rs`: a scenario for each way a
volume moves, and the seeded random runs `random_home_runs` (`home::run`), whose regression seeds are
`home::REGRESSION` in `src/home.rs` (the seed variables below apply to it too). HomeBack takes back the last
write the home reported, as a disk that did not keep it, and only while the hold that wrote it still has its cache.
The runs with it are `random_runs_on_a_home_that_goes_back`, apart from the others so their seeds keep their
steps. It shares no code with the landing
model, so the digest and the phase 1 replay do not cover it; its own replay on the real service does (below, "The home
traces replayed on the service").

## When to run what

| You changed | Run |
|---|---|
| A rule, a check or the model's code | the crate's tests (the regression tier), then the full sweep at 500 seeds, then the ignored findings |
| A rule you believe the checks already cover | the same, plus at least one planted bug the change should be caught by |
| `MODEL.md` or `git-model.md` only | the mdBook build and the docs reference test |
| Anything, before pushing | fmt, clippy and the model's tests; CI runs the rest of the workspace |

## Tiers

The owner, 2026-11-13: "stop running the full seed test suite every single time. thats insane. start building a more
useful set of regression tests that can quickly validate correctness. a test suite should run in seconds to minutes,
not hours." So every `cargo test`, every push's CI and every slice run the **regression tier**; the **full sweep**
runs only when asked for.

- **The regression tier** is every scenario (each past finding's regression test among them), and the random runs at
  the regression seeds of [`tests/regression-seeds.txt`](tests/regression-seeds.txt): nine seeds of the random runs,
  six of the rounds, six of the database groups (rule 16), five of the nested repositories (rule 17) and six of the live patches (rules 18 and 19), among them a seed catching each of rule 16's planted bugs in the random runs alone. They are chosen by set cover (`ci/regression-seeds.py`), never because they pass: together they
  reach every behaviour counter of the run's tally that any seed of the sweep reaches (so every tally floor holds on
  them), the mountable phase 1 seeds among them reach every counter the sweep's mountable seeds reach (so real mounts
  replay seeds too), and they keep the seed that catches the planted corpus's one bug no scenario catches. On this
  tier the planted corpus is caught whole, 122 of 122, and `matrix.tsv` reproduces.
- **The full sweep** is the random runs, the groups, the nested repositories and the live patches at seeds 1..64 (rounds 1..16): `AGENTFS_MODEL_SWEEP=1`, or
  `AGENTFS_MODEL_SEEDS=N` for 1..N, or `ci/model-digest.sh check --all` (500 seeds), or `run.py --sweep`, or a
  manual run of `phase-1.yml` (the conformance job records the sweep, and the library replays the phase 1
  generators at seeds 1 to 500 in four shards).

| Tier | Regression | Full sweep |
|---|---|---|
| The model's tests, `cargo nextest run --locked -p agentfs-model` | 114 s | 1390 s (`AGENTFS_MODEL_SWEEP=1`; the groups alone 538 s) |
| The digest, `ci/model-digest.sh check` | 96 s (the scenarios, then thirteen seeds) | `check --all`: about 3227 s |
| The library's replay of the recorded traces, in CI | 140 s (77 scenario and 25 seed traces; 94 and 25 since rules 13 to 15) | 834 s (74 and 94) |
| The planted corpus, `run.py` | 1715 s for 118 bugs (2026-12-23, four jobs); 122 of 122 caught (2026-12-27) | 590 s (`--sweep`, before rule 16) |
| The home replay, `cargo nextest run --locked -p agentfs-conformance --test home` | 111 s (thirteen seeds in one process, then the six scenarios and two hand traces) | none: `AGENTFS_MODEL_SEED=<n>` replays one seed |
| CI's `phase-1` conformance job | 448 s, on every pull request and push | 1400 s, and about 80 minutes with the shards, on a manual run |

Times are one 4-core container on 2026-11-13, except the CI rows and the model's, the digest's and the corpus's
regression figures and the model's and the digest's full sweeps, measured on 2026-12-01 with rule 16's groups. The model is bound by its `git` processes: a
release build ran a seed no faster (20.7 s against 21.3 s for eight seeds), and a library replay on tmpfs, with no
fsync cost, took 21 s against 23 s. Fewer runs is what made it fast.

When the generator changes (a new call, a new draw), every seed draws differently and the cover moves. Measure it
again and put its lines in `tests/regression-seeds.txt`, then run the corpus on the new set:

```sh
ci/model-docker.sh -- python3 ci/regression-seeds.py --work /work/cover --must 24   # about 3 minutes
ci/model-docker.sh -- python3 crates/agentfs-model/planted/run.py --work /work/planted
```

`--must` keeps the seeds the corpus needs: for a bug no scenario catches, the seeds its `run.py --sweep` log shows
failing. A floor that fails on the regression seeds after a generator change says the same: the cover moved.

## Commands

All commands run from the repository root. Without a local Rust toolchain (on macOS, say), run them in the
container from [CONTRIBUTING.md](../../CONTRIBUTING.md) ("A local Linux gate in a container") through
`ci/model-docker.sh`, never a hand-written `docker run` ("Refactoring without changing outcomes" below says
why): the model needs only `git`, which the Rust image has. Seed variables go inside the command. A whole
command, 500 seeds in the container:

```sh
ci/model-docker.sh -- env AGENTFS_MODEL_SEEDS=500 cargo test --locked -p agentfs-model --test interleavings
```

The wrapper keeps the build output and the registry in named Docker volumes, on Docker's own disk; a full
workspace build is several GB. The commands below are what goes after `ci/model-docker.sh --` in that line:

```sh
# The model: every scenario, and the random runs at the regression seeds (what CI runs).
cargo test --locked -p agentfs-model

# The full sweep: the random runs and the groups at seeds 1..64, rounds at 1..16.
AGENTFS_MODEL_SWEEP=1 cargo test --locked -p agentfs-model --test interleavings

# The home protocol alone: its scenarios and random runs.
cargo test --locked -p agentfs-model --test home

# The home traces replayed on the real service: every regression seed, the scenarios, the hand traces.
cargo nextest run --locked -p agentfs-conformance --test home
# One seed alone, as a failure's replay line names it.
AGENTFS_MODEL_SEED=22 cargo nextest run --locked -p agentfs-conformance --test home home_regression_seeds_replay

# One rule's scenarios (they are named r<N>_... after the rule they show).
cargo test --locked -p agentfs-model --test scenarios r9_

# More random runs: seeds 1..500. Run this before calling a rule change done.
AGENTFS_MODEL_SEEDS=500 cargo test --locked -p agentfs-model --test interleavings

# Replay one failing seed under the test that failed; the step log prints only on a failure.
AGENTFS_MODEL_SEED=37 cargo test --locked -p agentfs-model --test interleavings \
  random_interleavings_full_lineage -- --nocapture

# The open and rejected findings: each asserts what a rule intends and is expected to fail (below).
cargo test --locked -p agentfs-model --no-fail-fast -- --ignored

# Lint, as CI's lint job runs it.
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings

# Links: every relative link in README.md and docs/** resolves.
cargo nextest run --locked -p agentfs-repo
```

Run the model's tests locally, not the whole workspace's: the FUSE crates' tests belong to CI (see
"Safety"), and in this container one of them, `agentfs-fuse`'s
`creds::tests::as_root_the_caller_owns_what_it_creates`, fails because the container runs without the
capabilities and the FUSE device a mount needs. CI runs the whole workspace on every push.

The link test does not read this page, MODEL.md or CONTRIBUTING.md: check the links you change in them by
hand.

The book: CI builds it with mdBook v0.5.4, which is not in the image. mdBook runs `python3
ci/book-links.py` as a preprocessor (book.toml), so it needs `python3`, which the Rust image has. Any `WARN`
line fails CI, so treat one as a failure locally too. In the development image, on an x86_64 or aarch64 machine:

```sh
docker run --rm -v "$PWD":/src -w /src agentfs-dev sh -c '
  v=v0.5.4; t=mdbook-$v-$(uname -m)-unknown-linux-musl.tar.gz
  curl -fsSL https://github.com/rust-lang/mdBook/releases/download/$v/$t | tar -xz -C /usr/local/bin
  mdbook build 2>/tmp/mdbook.log; s=$?; cat /tmp/mdbook.log
  [ $s = 0 ] && ! grep -q WARN /tmp/mdbook.log'
```

The output goes to `target/book`. CI checks the tarball's sha256 (`ci/install-mdbook.sh`); this
local build does not.

A sweep's seeds are every seed in `1..=n`, and the regression seeds a measured cover, never a set picked because it
passes. Every failure prints its
seed, the step, the broken invariant, a `replay: AGENTFS_MODEL_SEED=<n>` line and the step log. A replay
runs that one seed under every random-run test, so name the test that failed, as above.

### What the ignored tests are expected to show

Each ignored test fails, and its ignore reason (`coherence finding N: <what fails>`) says why. A run where
one passes, or fails for a different reason (a panic, another invariant), is a change to investigate, not
the expected failure.

| Test | Finding | Fails with |
|---|---|---|
| `finding_1_git_merge_base_on_crossing_merges` | 1 | a sync leaves a line "which T0 already took" |
| `random_interleavings_git_merge_base` | 1 | at the sweep (`AGENTFS_MODEL_SWEEP=1`), 16 of 64 seeds since R9.18 (2026-11-12: a file open inside a transaction holds back every take into its fork), one of them (seed 17) a "harness panic: a model file in git"; 15 of 64 seeds since the one-step take of finding 49, whose generator draws differently (2026-11-08, none a harness panic); 38 since the name locks of finding 46 (2026-11-07; 40 before them), 2 of them (seeds 32 and 46) a "harness panic: a model file in git": a sync that leaves a line "which T0 already took" or drops a line (with the calls of programs outside a transaction, 2026-11-05; 34 with no P3 and the prefix sync; 35 after the fix pass of the review of 2026-11-04, whose generator changes move the random calls; with creates, crashes and the progress rules 36; with the byte calls alone 32; before them 39 of 64, 2 of them a "harness panic: a model file in git", when git's merge leaves one line identity twice) |
| `finding_6_git_hunks_on_neighbouring_lines` | 6 | a sync leaves a line "which T0 already took" |

Findings 36 to 49 pass in `crates/agentfs-conformance/tests/replay.rs` since the owner's answers (48 and 49 on 2026-11-08). These
were the results at seeds 1..64 on 2026-11-05, unchanged on 2026-11-06; a change that moves a count says so in
its pull request. Findings 29, 31, 32 and 33 pass since the owner's rules R10.6, R10.3, R10.8 and R10.9, under
`r10_*` names (MODEL.md); finding 35 passes since the owner's answer of 2026-11-06 under R10.6, under its own name. Finding 27's and finding 28's tests pass since the owner's decisions of 2026-11-05 (one of them went
with squashing; finding 28's are `r10_two_deletes_of_one_line_agree_over_an_unseen_edit` and
`r10_a_later_delete_agrees_with_the_winning_delete`). Finding 3's two tests went with the per-file setting when the owner chose whole changes (rule 3e); finding
24's test passes since the owner deleted P3 (2026-11-04), as `r9_cooperating_programs_never_deadlock`.

CI runs `cargo nextest run --workspace` and `cargo test --doc --workspace` (so the scenarios and the regression seeds), fmt, clippy with `-D warnings`, and the
mdBook build. It does not run 500 seeds, the ignored tests or planted bugs: those stay local, and a design pull
request says in its body that they were run and what they showed.

## The procedure

1. **Encode the rule in the model first.** Change `src/world.rs` (`src/referee/` for a line or name rule,
   `src/recording.rs` for an open, a byte call, a path call or a save, `src/queue.rs` for a queue's order, a lock or
   a deferred call, `src/content.rs` for what a file holds) so the model does what the rule says. The rule must
   already be in the [rules ledger](../../docs/target-architecture/rules-ledger.md) as `owner` or `approved`. A rule that is not
   there goes to the owner as a question first, with a recommendation, and is built only after he answers.
   Then add or change the rule's row in MODEL.md's table: the rule in plain words, its ledger ID, and the
   scenario tests that show it. Never present a choice as an owner decision.
2. **Let the invariants judge every step.** `src/check.rs` holds the invariants. The scenarios and the random
   runs call them after every step, and the random
   runs also check convergence once writes stop. A rule is only as safe as the invariants that would notice
   it breaking.
3. **Prove the checks can fail, by planting bugs.** A test that passes proves nothing until a wrong model
   makes it fail. See "Planting bugs" below.
4. **Have it reviewed adversarially.** A reviewer who did not take part in the design reads the model and the
   docs and attacks two things: coherence (do the rules contradict each other or the owner's words?) and
   fidelity (do the checks catch what they claim?). The reviewer plants their own bugs, runs the tests in
   the container, and reports findings ranked P0 (a rule or invariant is wrong or unchecked), P1 (a gap that
   can hide a bug) and P2 (clarity), each with file and line. Then make one fix pass. If that fix pass is not
   reviewed again, the pull request says so.
5. **Record what cannot hold, never weaken a check.** When the model shows a rule cannot be kept as stated,
   write a test that asserts the rule's intent and mark it
   `#[ignore = "coherence finding N: <what fails>"]`, and add finding N to MODEL.md. Do not loosen an
   invariant, add an excuse to it, or narrow the random runs so the suite passes. Calling a check "stricter
   than the rule" or "a check bug" does not change this. If the rule the check enforces is in the ledger
   as `owner` or `approved`, the model is wrong. If it is not, the question goes to the owner (§"Fix passes"). A rejected alternative keeps
   its ignored test as the evidence for rejecting it. When it is a policy setting in `Policies`, the test
   lands with it (findings 1 and 6: `MergeRule::GitMergeBase`). When it replaces
   the model's code, its tests cannot land without that code: push it as a branch that is never merged,
   and name the branch and commit in its finding (finding 13 does this).
6. **Docs follow the model.** In the same pull request, update MODEL.md (rules, invariants, findings, costs)
   and git-model.md (the foundation). Owner decisions made during the work go into MODEL.md's list of the
   owner's words (step 1); the pull request body quotes them too, so a reviewer sees them in one place. CI is the gate: fmt, clippy, the tests and the mdBook build must be green.

## Fix passes

A fix pass answers a review or a failing seed. It is where agents have invented rules: an exception added to
make one seed pass, a "cheap" shortcut, a check taught to excuse a case. Each one was a design decision nobody
asked the owner about, and several later had to be torn out (P3, held states, the dropped agreeing delete).
So a fix pass may only do two things:

- **delete** code, a check exception or a mechanism;
- **correct** the model, a check or a test toward a rule the ledger marks `owner` or `approved`.

It may not add a rule, an exception (in the model or in a check), a refusal, a wait, or a setting. It may not
loosen, narrow or excuse a check, and it may not reword a rule. Any of these goes back as a question for the
owner, in the fix pass's result, with:

1. the failing seed or scenario;
2. the ledger rule or rules involved, or "none";
3. two or three options in plain words, with a recommendation.

The fix pass then stops on that item. It records the item as an open coherence finding with an ignored
test (procedure step 5); it does not patch around it.

A rule is binding only until a blocking consideration is found (the owner, 2026-11-05, quoted at the top of the
ledger). Code that bends to keep a rule (a hack, an exception, a special case) is a code smell: escalate it to the
owner as a reason to reopen the architecture, never build it.

Before fixing, ask **which ledger rule caused this?** A defect that traces to a `proposed` rule, or to no rule,
is a question for the owner, not a fix. When the same mechanism has needed two exceptions, or draws a third
finding, the mechanism's premise is wrong: stop and bring the owner options for removing it.

Every exception in `src/check.rs` is a line marked `// excuse: R<id> <why>`, citing the ledger rule that
requires it. The ledger check fails on an excuse with no rule, or one whose rule is not `owner` or `approved`.

## Adding a rule, a scenario or an invariant

- **A scenario** goes in `tests/scenarios.rs`, named `r<N>_<what it shows>`. Use the helpers there: `take`
  steps and checks every invariant, `next` takes one queued change whole, `drain` runs every pending step and
  then checks convergence.
  Assert the outcome you expect (what each tree shows, what the collision names), not only that nothing
  failed. List the scenario in the rule's row.
- **A random-run action** goes in `tests/interleavings.rs`. The generator is seeded and written there, so
  every run replays exactly; keep it that way (no system randomness, no clock). A new kind of call in the
  random runs is how a rule meets every other rule. Make every byte call through `Oracle::write`, register every open
  with `Oracle::opened`, make every unlink and rename through `Oracle::path_call`, close through `close_checked`,
  end a client through `end_checked` and crash through `crash_checked`, so the byte oracle and its object table
  see the same calls the model does;
  after a step a referee takes (a queue step, a transaction's commit) the oracle reads the trees again.
- **An invariant** goes in `src/check.rs`, called from `Checked::check` (after any step), `Checked::step_checked`
  (what only the step itself shows) or `Checked::converged` (once writes stop). Whatever it must remember between
  checks goes in its `Checker`, never in `World`, which does not know it is checked. Read the truth from git or from the harness's own
  record, not from the model's bookkeeping it is meant to check: a check derived from the model's own record
  agrees with the model's bugs. Add it to MODEL.md's "What must always hold" table, then plant a bug it alone
  should catch.

## Planting bugs (mutation probes)

A planted bug is one deliberate mistake in a copy of the model. It shows which tests protect a rule.

1. Copy the working tree, uncommitted changes included, to a scratch directory on a disk with room. The
   crate inherits workspace settings, so copy the repository, not just the crate; and copy the working tree,
   not `HEAD`, or the bugs go into the model as it was before your change:
   `mkdir -p <scratch>/m1 && git ls-files -z -co --exclude-standard | tar --null -T - -cf - | tar -xf - -C <scratch>/m1`.
   (Restore or commit a deleted tracked file first: `tar` stops on a listed file that is gone.)
2. Plant exactly one bug per copy, in the code a rule depends on. Bugs that have proved useful: a sync that
   decides a collision itself; the fork winning instead of the upstream; dropping a flag a later step reads;
   skipping a lock release when a client dies; an append that ignores where the file ends; skipping the ref
   that keeps a losing commit reachable; applying the lines of a losing save that did not collide; letting a
   transaction's clean lines apply when one of its lines lost; a file-rule loss that does not cost its whole change; a judge that skips one of a take's changes (only the
   `gitledger` check sees it at the step); a landing that locks only the files its plan writes; an append onto a partial last line that adds a line instead of finishing it; a landing that lets a line follow the
   upstream's unfinished last line; a
   hole filled with other bytes than NUL; a collision record in the wrong commit, or none;
   placing an incoming insert before the upstream's at one place; letting an edit of a file the upstream unlinked
   apply; an entry going ahead of an earlier waiting one it shares a file with, or one of its own fork (P1); an
   atomic save that
   leaves the replaced file's old object at its path; a crash whose replay saves an open a save already names, or
   drops the journal. From the review of 2026-11-04: a crash replay that re-links each open to its file identity
   (a dead handle saved into the file that replaced it); a waiting take that records only its files open now; a
   crash that keeps an open transaction (R5.3's pick: it rolls back). From the owner's decisions of 2026-11-04: P3 reintroduced (a
   new write-open waits behind a waiting take); a sync that delivers the upstream's head whatever is open (past an open
   file); a sync that never delivers a prefix (it waits whole); and
   each fix of findings 11, 25 and 26 reverted. From R5.3: a close of a transaction's file that saves at once; deferred
   calls applied out of order; a rollback that drops them; a crash that drops them. From R5.5: a staged save that
   commits on the transaction's branch; a transaction's commit that keeps the index's raw records (not one save over
   begin); one that merges though its fork is still at begin (R6.2); one that commits when it changes nothing.
3. Run `cargo test --locked -p agentfs-model --no-fail-fast` in the copy (and 500 seeds for a bug the
   scenarios miss), with a separate target directory per copy: in the container, mount the copy as `/src`
   and a volume of its own as `/target` (`-v agentfs-target-m1:/target`).
4. Record, per bug, which tests failed and how many seeds.

What counts: a bug is caught when an invariant or a scenario assertion fails because of it. A build error or
a harness panic unrelated to the rule does not count. A check that no planted bug trips is not counted as
protection: either plant a bug it should catch, or say in the pull request that it is unproven. A bug that
nothing catches is a finding: add the missing check, then confirm it now catches the bug.

The corpus's bugs in the home protocol (ids `home_*`, rules H1 to H4) run `tests/home.rs` first, then the
landing model's targets (`planted/run.py`, `targets`).

Planted bugs stay local. CI does not run them; record the results in the pull request body.

## Refactoring without changing outcomes

A refactor that moves code must not change what any run decides. Two baselines, both local (CI runs neither;
the pull request body reports them), prove it:

- **The digest** (`src/digest.rs`, `baseline/digests.txt`, `ci/model-digest.sh`): one canonical text per run
  built only from git (every reachable commit numbered by a walk from the refs, with its git tree, parents by
  number and whole message, then the local refs and the mirror's refs with their tips' numbers), hashed
  with `git hash-object`. Commit ids, dates and in-memory records are left out; tree names become labels (`T<tree number>`,
  the root `T0`, and `X<transaction id>`) through the one place that names trees
  (`world::TreeNames`), so a rename edits that place only and changes no digest. `canonical_text_is_pinned` pins the
  text on a hand-built repository: a change to the format fails it, and is a deliberate re-record of the golden.
  The golden holds for one git release (`ci/git-release`); the runner refuses any other.
- **The planted-bug corpus** (`planted/corpus.toml`, `planted/run.py`, `planted/matrix.tsv`): each bug is an
  exact find-and-replace matched exactly once across `src/**`, leading whitespace included. A verbatim move
  needs no change; a move that changes indentation, or an edit of the anchor, reports STALE, which stops the
  run before any bug runs, and is re-anchored in the same commit. A bug counts as caught only by a named check
  (an invariant of `src/check.rs`, the random runs' `oracle_*` checks or the `ledger`, whose names `run.py` reads
  from the code: `named("...")` in `src/check.rs`, a message starting `oracle_<name>: ` or `ledger: ` in the tests)
  or by an explicit assertion in a test file; a panic in the model or the harness never counts, in either test binary.

Which gate a change needs is decided by what its diff touches, not by judgement. The owner, 2026-11-11: "That gate
process seems too heavy for this. Isn't the big gate about validating the merge framework?"; asked whether a light
tier serves renames, docs and changes that move no rule logic: "Yes" (guidance).

- **The light tier**, when every change is one of these: a doc or Markdown file; a comment; an identifier, test name
  or message text renamed at every site; an import or formatting; a unit test added in a `#[cfg(test)]` module of
  `src/**` (neither the digest nor the corpus runs those); a digest key renamed with its value byte for byte the same
  (show the value column before and after). It runs, through `ci/model-docker.sh`, one job at a
  time: `planted/run.py --anchors-only` (silent), `ci/model-digest.sh check` (the scenarios' and the regression seeds'
  digests match), the model's tests (scenarios and the regression seeds), conformance's tests, the safety-net tests, and `planted/run.py --only`
  the bugs whose anchors moved (each still caught); then `cargo fmt` and `cargo clippy`.
- **The full gate**, for anything else that touches `crates/agentfs-model/src/**` or its `tests/**`: a changed
  condition, branch, statement, call or loop; code moved between functions or files; a change to `src/digest.rs`'s
  text, to `ci/model-digest.sh` or `planted/run.py`; a digest value, a `planted/matrix.tsv` row or a
  `planted/corpus.toml` find or replace changed for any reason but re-anchoring a renamed token. It is the light
  tier with `ci/model-digest.sh check --all` (all runs) and the whole corpus in place of `check` and `--only`.

Run every model job in a container through `ci/model-docker.sh`, never a hand-written `docker run` (the repo skill
`model-runs` says how and why). The wrapper always passes `--init` (without it, orphaned git processes pile up as
zombies until nothing can start, and the run hangs), `--pids-limit 4096` (a process leak then fails within seconds,
exit 4, instead of freezing Docker), `TMPDIR=/tmp` and named volumes for the target, work and registry folders. On a
Docker Desktop bind mount 8 seeds took 320 s against 24 s on the container's `/tmp`, so `run.py` and `collect` read
`/proc/self/mountinfo` and refuse (exit 2) a `TMPDIR` or `--work` on a host file share. The wrapper is also the alarm:
it kills the job and exits 3, naming the unit in flight, when no unit (a bug, a seed, the scenarios) finishes within
twice the slowest unit in `planted/budget.json`, or `--stall SECONDS`.

```sh
# From the repository root; each line is one wrapped job.
ci/model-docker.sh -- cargo test --locked -p agentfs-model          # the model's tests
ci/model-docker.sh -- ci/model-digest.sh check        # fast: scenarios first, stops at the first difference, then the regression seeds
ci/model-docker.sh -- ci/model-digest.sh check --all  # every run, every difference listed
ci/model-docker.sh -- ci/model-digest.sh record       # after a change meant to change outcomes; times the budget
# In parts, for a time limit: each shard into its own new directory, chained with &&.
ci/model-docker.sh -- sh -c 'ci/model-digest.sh collect /work/d0 0 2 && ci/model-digest.sh collect /work/d1 1 2 && ci/model-digest.sh compare /work/d0 /work/d1'
# Each run's text beside its digest, to diff two runs:
ci/model-docker.sh -- env AGENTFS_MODEL_DIGEST_TEXT=1 ci/model-digest.sh collect /work/texts
ci/model-docker.sh -- python3 crates/agentfs-model/planted/run.py --work /work/planted [--only a,b] [--full] [--sweep] [--write]
```

`ci/model-digest.sh` and `run.py` need the container's `git` (`ci/git-release`). A test process that passes its limit
(30 minutes) or a process that cannot start fails the run: `run.py` reports `TIMEOUT` or `HARNESS`, and the digest's
`collect` counts that test as failed. A failing test does not stop `collect` or `check --all`: the failed run's digest
is missing, the rest are compared, and the command fails. `collect` refuses a directory that is not empty and writes a
success marker only when every test passed; `compare` and `accept` need one marker per shard, so a missing digest is
never filled by an old one. `run.py` keeps each result under a hash of its corpus entry, the mode and the model's
sources and tests, so a changed model or bug always runs again.

`run.py` runs in fast mode by default: each test in its own process, the scenarios first and then the random runs at
the regression seeds, in name order, stopping at the first test that catches the bug (a failure that is only a panic
does not stop it). `--sweep` runs the random runs at the full sweep instead.
`--full` runs both test targets whole and records the check that tripped first most often. Every bug must be caught: a
surviving mutant, a stale anchor or a build error fails the run; `matrix.tsv` records each bug's id, rule, seeds,
status and catching check (`assert`: an explicit assertion in a test file, never a panic) and must reproduce.
`planted/budget.json` holds measured seconds, as `ci/bench-budget.json` does for the benchmarks: the corpus pass and
its slowest bug, the scenario digest and the whole digest. A corpus pass or a `check` over 1.5 times its budget fails;
`run.py --write` and `ci/model-digest.sh record` measure them again, alone: the wrapper refuses a budget write while
another `agentfs-dev` container runs (exit 5), or with `MODEL_BUDGET_CONTENDED=1` writes it with a note saying so. A change meant to change outcomes re-records the
golden and matrix in the same commit, and says why.

The mirror's check, `mirror_current`, runs after every step and reads both sides from git (`git for-each-ref`) only
when no push is listed. Measured on one machine about 3x slower than the budget's, `check --all` took 2054 s against
1964 s before the mirror left `World` (about 5% more; reading git after every step cost about 35%). `planted/budget.json`
was not re-measured for it: whether the budget changes is the owner's call.

The safety net has tests of its own, plain Python and bash that CI runs in the lint job
(`python3 -m unittest discover -s crates/agentfs-model/planted -p 'test_*.py'`), and `canonical_text_is_pinned`.

## Reading a failure

Start from the printed seed and step log, replay the seed under the test that failed, and decide which of
three things failed. `random_interleavings_commit_dates_decide_nothing` first requires each run to pass on
its own, so a failure there that names an invariant is that invariant failing; only a "left != right"
mismatch between two passing runs says that commit dates changed a decision.

| Kind | Signs | What to do |
|---|---|---|
| Model bug | the model does something the rule's text does not say; a scenario of that rule fails too, or a small scenario built from the log does | fix the model; add the small scenario |
| Harness bug | the random run asked for something no client can do, or the check reads the model's own record and disagrees with git; "harness panic" in the message | fix the harness or the check, and plant a bug to show the fixed check still catches what it should |
| Design finding | the model follows the rule exactly and an invariant still breaks: the rules contradict each other or an owner requirement | record it as a coherence finding with an ignored test (procedure step 5) and ask the owner; do not change the rule on your own |

Never re-run until a seed passes, skip a seed, or lower the seed count to get green.

## Reviewer checklist for a design pull request

Review provenance before behaviour. For every finding, name the ledger rule that caused it. If that rule is
`proposed`, or there is none, the finding goes to the owner as a question, not to a fix pass.

- Every changed or new rule is in the [rules ledger](../../docs/target-architecture/rules-ledger.md), and
  every outcome-deciding change traces to an `owner` or `approved` entry. Look in particular for a new
  shortcut, exception, refusal, wait or setting with no ledger entry: an unapproved rule.
- No check got weaker: diff `src/check.rs` for new `excuse:` lines, removed assertions, narrowed loops or
  conditions. A weaker check is a finding, whatever reason the commit gives.
- Every rule row names scenarios that exist and assert the outcome.
- New invariants read from git or the harness's own record, and appear in MODEL.md's table.
- No invariant was weakened, excused or skipped; any rule that cannot hold is an ignored finding test.
- The body reports: CI seeds green, 500 seeds run (and the result), the ignored tests run, the planted bugs
  and what caught each, and checks that were not run, listed as not run.
- An adversarial review happened; its P0 and P1 findings are fixed or recorded; an unreviewed fix pass says
  so.
- MODEL.md and git-model.md describe the code as committed; owner decisions are in MODEL.md's list of the
  owner's words, and quoted in the body.
- CI is green: fmt, clippy, tests, mdBook.

## Safety

- The model runs `git` in temporary directories only; it never mounts a filesystem. Do not add FUSE mounts,
  root or kernel interfaces to it.
- On a shared or development machine, never write to `/sys/fs/fuse/connections`, never restart the container
  engine to clear a hang, and never run probes meant to deadlock a FUSE mount. The FUSE crates' tests belong
  to CI.
- Build output, scratch copies for planted bugs and long seed logs go on a disk with room, not a small system
  disk.

## The model as the conformance suite

[The tree library](../../docs/trees.md) implements the proposed design so real end-to-end tests can
validate this model. The scenario bodies assert on the model's internals, so they are not ported. **The model runs
them unchanged and records each call plus what each tree showed (`src/calls.rs`); the same calls replay against the
real library and real mounts (`crates/agentfs-conformance`); the real run must show the same, and passes invariants
of its own.** Those read `git`, the crate's own reader of each commit's line maps and name histories and its own byte
oracle, never the library's bookkeeping. Assertions reach the real system only through that equality, so only for
what a trace's `Shown` exposes: each tree's files, its directories and the kind, mode and owner of every entry
whose metadata is not a created file's, the lost lines of each collision, each loss by rules 13 and 14 with its
cause (`metadata`, `directory-not-empty`, `directory-gone`) and entry, and for a take that took, its tree's head
(`Agentfs-Cause` and the number of parents). The engine's own invariants include D1, read from its history: every
entry's parent has a `dirs/` record, or is the root, and no path names two entries.

The replay (`calls::replay`) is also the recorder's first source: it gives each call, with what the system answered
and then showed, to a sink (`calls::Sink`; `calls::Recorder` keeps them as a trace), stopping after the first call
that differs from the trace. A failed call is kept, written ` !<errno>` after the call (` !-` without one), and a
replay of it must fail with the same errno. So what the library or a mount did is a trace the model replays (below,
"A regression found on the engine"). Every hand scenario of `crates/agentfs-conformance/tests/replay.rs` checks that
the model's and the library's recordings equal the trace they replayed. To make each record whole, the replay reads
every tree made so far and the collisions after every call, not only the trees the trace lists: a read that fails
fails that call, and a replay costs a read of every tree per call. A call the trace cannot make (an open number it
never opened) is an error, not a record, since no system answered it. The only failed calls shown so far are the
unit tests' scripted ones: no test yet records a library or mount failure and replays it in the model.

```sh
# Record (the same run CI makes on a push), then replay. Without Linux and /dev/fuse, mounts stay NOT RUN.
AGENTFS_MODEL_TRACE_DIR=$T cargo test --locked -p agentfs-model --test scenarios --test interleavings
cargo run --locked -p agentfs-conformance --bin phase1-replay -- model   "$T" --min-scenarios 74 --min-seeds 25
cargo run --locked -p agentfs-conformance --bin phase1-replay -- library "$T" --min-scenarios 74 --min-seeds 25
# The full sweep, as a manual run of phase-1.yml records it: AGENTFS_MODEL_SWEEP=1 on the record, floors 74 and 94.
# One trace, its state kept to read with git:
PHASE1_REPLAY_KEEP=/tmp/k phase1-replay library "$T" --min-scenarios 0 --min-seeds 0 --only NAME
```

What a replay decides, each reported rather than hidden:

- **Scope.** A trace is out if it used transactions, `Client::Outside`, nested forks, `Step::Drop` or another policy
  (`scope_of`). `random_interleavings_phase1_scope` and `random_interleavings_rounds_phase1_scope` make none of the
  first four, every invariant on. Directories, metadata and links (rules 13 to 15) are in scope: `mkdir`, `rmdir`,
  `set-meta` and `symlink` are calls, and a directory's rename is a `rename`. Only scenarios make them; the random
  runs do not, so these rules meet the others only where a scenario puts them together. Their seventeen scenarios
  are also kept as traces in `crates/agentfs-conformance/tests/rules/`, which `cargo test -p agentfs-conformance`
  replays on the model and the library (re-record them as that test's header says).
  Database groups (rule 16) are in scope on the root: each member call is a `g-` call (`RecordedCall::Group`), and
  after the first one every call's record holds each tree's groups as its head holds them (`Shown::groups`: the
  point's writer and every member's bytes, which `EngineHistory::group` reads from `pieces/` in index order, cut to
  the leaf's length). The library replays them through a bound session's member calls, with the untracked area's
  file operations between their reports as a view makes them, under `*.db* agentfs.commit=fsync
  agentfs.group=sqlite`. A failed `unlink`, `rename` or `link` is recorded with the errno a program reads (`ENOENT`,
  `EEXIST` from the kernel, then the view's `EXDEV`). Group traces with forks, landings and syncs are in scope;
  rule 16's two transaction scenarios stay out with every transaction trace. The library and the mounts replay
  the model's scaled byte trigger (24 bytes) as theirs (`Upkeep::point_after`; a mount's `AGENTFS_POINT_AFTER`), and
  repack any two packs (`Upkeep::repack_from`; `AGENTFS_REPACK_FROM`), so that a short trace runs the repack.
  Every `groups` seed ends its forks (`drop`), so no seed of that generator is in scope; the root scenarios of rule
  16 are.
  Patches (rules 18 and 19) are out: a producer's patch, its run's `TreeStep::Apply` and a start's `TreeStep::Serve`
  are recorded as out of scope (`patch`), so no `live` seed and no `r19_*` scenario is a trace. Their replay on the
  library and on real mounts is still to build (the live-landing design page); the engine's own test of a live
  patch whose head moves between its decision and its land covers that re-check meanwhile.
- **A take.** A take is one atomic step, at `take_next`, in the model as in the real system (the owner, 2026-11-08,
  finding 49: "Without any other information, B sounds reasonable. Obviously atomic operations are more reliable"): it
  chooses its entry, locks its keys and writes, with no call in between. So the trace is the order the calls ran in, a
  take is recorded once, after its write, and the trees are compared after every call. One ordering is left in
  `world.rs`'s trace (`record_take`): a queue step that only marks a wait while another entry is free is not a call,
  since a real take goes on to the free entry. No take is in progress at a crash. Until 2026-11-08 the model's take
  was two steps, and a take recorded later than it began could pick another entry at its recorded place (finding 49).
- **Mounts.** `mountable` takes a trace's group calls only when each tree's are one writer's: a view writes as its
  one client (`<label>#<n>@<launcher>/<tree>`), never as the trace's writer, so two writers' calls are one client's
  there and the model's point before another writer's change is not made. Read through a mount
  (`EngineHistory::viewed`), a point named by the view's client, or by `agentfs` (a restart's recovery point, which
  the model names by the group's last writer), reads as the tree's one writer; any other writer reads as it is. The
  harness writes the group rules into the volume's git directory before it mounts, and its walk leaves a group's
  names out, as the model's trees do: members compare through history, and a `-shm` is an untracked file. It takes at most one fork, made before any client call, and no open that both appends and
  writes at an offset: Linux has no such descriptor. Nor a call of rules 13 to 15 that Linux makes in two system
  calls, which would be two changes: a metadata change of both mode and owner (`chmod(2)` and `lchown(2)`), a
  directory or link owned by anyone but the harness (root), or a directory mode `mkdir(2)` drops (set-user-ID,
  set-group-ID). The take gate (`AGENTFS_TAKE_GATE`, a failpoints build) runs each
  take at the trace's point and answers by a fifo, and a synchronous request after `close(2)` proves its `RELEASE`
  ran, so the replay has no poll and no timer but the wait for a mount to appear. The compaction gate
  (`AGENTFS_COMPACT_GATE`, the same build) makes the mount compact its journal at every built event and parks its
  compactor at each of a compaction's five gaps in turn while one whole replayed call runs, so the replay covers
  compaction across the model's steps and its crashes. The library replay does the same through its volume's
  `Upkeep` (`compact_turns.rs`).

| Rule | Replay | Where else |
|---|---|---|
| R1.4 mappings | no mmap call | page-cache job |
| R9, R9.7: a client call waiting on a take | none in the model, whose take is one step; the replay order stands for it, and only `Waiting` of takes is compared | mounted P1/P2 cases, finite, no seeds |
| R12 mid-step or with unsynced loss | crash between calls only | recording-faults, power-loss jobs |
| ENOSPC, EIO | no injected failure; a failed call's `errno` is compared and recorded | enospc job |
| Trace with two forks | library only (§18 asks one fork) | - |
| Automatic takes (R1) | a mount takes only through the gate | mounted P1/P2 cases |
| R1.3 an open's own read, R1.1 another reader | no calls: the replay makes neither read, so nothing compares them | byte and page-cache jobs |

At the regression seeds the in-scope traces are 103 from scenarios (17 of them rules 13 to 15's, 9 rule 16's) and 25 from seeds (9
and 6 of the tree-library generators, and 10 of the ordinary ones that happened to stay in scope); 87 of the
scenario traces (5 of rules 13 to 15's, 8 of rule 16's) and 14 of the seeds are mountable. At the full sweep they
were 74 and 94 (64 and 16 of the tree-library generators, and 14 of the ordinary ones), 16 of them mountable. The rest are
excluded by the reasons above, and the replay prints the count of each. The floors in `.github/workflows/phase-1.yml` are
what passes: on a push 103 and 25 on the model and the library and 87 and 14 on mounts; on a manual run, the full
sweep, 103 and 94 and 87 and 16. Library and model replay every in-scope trace. `[phase1-seeds]` in a pushed commit message, or a manual run,
replays the tree-library generators at seeds 1 to 500 on the library, in four shards (`ci/replay-seeds.sh`): too slow for
every push, and fast enough for a job. `[phase1-measure]` runs every measurement mode, and `[phase1-held]`, `[phase1-calls]` or
`[phase1-pilot]` one; the [tree views page](../../docs/trees.md#how-it-is-verified) has each exit row's run.

A mismatch is a finding (MODEL.md), never a change to either side without a ledger rule. Its traces
go in `crates/agentfs-conformance/open-findings.txt` with its number and must keep failing, as an ignored test must, and
its small reproduction is an ignored test in `crates/agentfs-conformance/tests/replay.rs`. CI's seeds list none, and since findings
48 and 49 closed (2026-11-08) neither do seeds 1 to 500. A listed trace that passes fails the job.

The model and the library share the alignment's call (`agentfs_align`): one environment and one program lookup, so a replay runs one
release of `git` on both sides. Identities depend on the release, so `ci/git-release` pins one for the image and for CI, and `ci/check-tree-git.sh` fails on another (R10.10).

## The home traces replayed on the service

The home protocol's world has its own replay (`crates/agentfs-conformance`, `src/home.rs` and `tests/home.rs`). The
model runs a seed (`home::run`, which hands each step and each step of its fair finish to a recorder with the world
after it); `HomeReplay` makes the same actions on real hosts of a cache (`agentfs_service::HomeHost`, one cache root
per node) against one `agentfs_test_home::TestHome`, and after every step the real side must show what the model
shows: the home's ref names, the line's kind and hold, and each node's phase. A real `Settled` and no record both
stand for the model's settled or absent cache, so a kept cache agrees with a removed one.

**The held front.** The model splits a push into its Send (at an Attempt) and its Apply (later), and Lose drops the
host's wait at once whether or not the push has applied. On a `file://` home the host would hear nothing until a
`pre-receive` hook let the push go, so each node reaches the home through its own `HeldFront`, an HTTP front over
`git http-backend`, and the front is the network. A receive-pack request waits there unsent until `HeldPush::apply`;
its answer waits until `deliver`; `lose` closes the client's connection, which ends the host's `git push` at once,
and the request still applies at `apply`. Fetches, the advertisement and a lone-flush probe are served at once.

**How the real side keeps step**, never on a timer:

- Each node's host runs a loop that does its `HostWork` as the binary's host does (the patch queue, the views, each
  take settled and told to the host). Its wakes are held until the model's host acts for that node (an Attempt), then
  handed over in order until the node's record shows the model's and the replay holds the model's flights.
- A push that moves the line is the node's flight once the model has sent it; one the host sends first waits unsent.
  Any other push (a fenced save) is applied and answered in the first step whose world shows each ref it writes. A
  push still held at a trace's end that the model never showed is a disagreement (`HomeReplay::finish`).
- A send the client refused before it reached the front (its lease against a moved line, which `git` checks on the
  advertisement) stands for the model's flight when the model has one more in flight than the replay holds.
- An Apply applies the node's oldest flight, its answer kept until the node's next Attempt; a Lose loses the newest
  flight not yet lost. PluginRestart, Crash and a power cut that lost nothing lose every flight of the node, then open
  its host again on the same root; Die drops it until Return. A lay-out not yet begun agrees with no record, so the
  real Publish is made at the model's first Attempt of it.
- HomeBack sets each ref the last landed write moved back to its value before it, in the home itself, and tells the
  watching host. HomeDown and HomeUp move the home's directory away and back; MirrorAttempt feeds the host's followers (two more
  `TestHome`s); ProducerPush pushes an `inbox/<n>` with `git`; OperatorWrite moves a tip with
  `TestHome::operator_write`.

**What it cannot make.** A power cut that dropped records not built needs the page cache dropped, which one process
cannot do: `scope` puts it `Outside("power-loss job")`, and the trace's replay ends there, counted, never skipped
silently. A power cut that lost nothing (`HomeWorld::lost()` is 0) is replayed as a crash. Records are made only
while a node serves, so `home_regression_seeds_replay` checks that every seed reaches its first serving step before
its replay ends.

| Test | Mutation that turns it red |
|---|---|
| `home_regression_seeds_replay`: every seed of `home::REGRESSION` replays with no disagreement to its end or a power cut that lost records, past its first serving step | in `agentfs-service`, treat a send's `JudgeNext` as landed; or answer `Unpublish` OK at `Serving`; or send a stage without `line` |
| `home_regression_seeds_replay_on_a_home_that_goes_back`: five of those seeds on a home that loses its last write, the host going on from the older value | in `agentfs-replication`, judge a value of its own hold overtaken |
| `a_home_that_goes_back_replays`: the same as one hand trace | as above |
| `the_scenarios_replay`: `tests/home.rs`'s six scenarios as traces, the lost reply among them | as above |
| `a_send_refused_before_the_front_is_the_models_flight` | hand a refused send's answer to the host at once |
| `a_fenced_save_waits_for_the_model_to_save` | deliver a save at once |
| `a_save_is_shown_once_the_world_has_each_ref_it_writes` (unit) | a save shown whatever the world has |
| `a_power_cut_is_replayed_only_when_it_lost_nothing` (unit) | `Replayed` for a power cut that lost records, or `Outside` for one that lost none |
| `held_front_*` (`agentfs-test-home` units) | `apply` a no-op; `lose` that keeps the connection; a receive-pack request served at once; `updates` that reads no command |

Each regression seed must pass alone (`AGENTFS_MODEL_SEED=<n>`) as well as in the list: a seed's timing differs
alone, and seed 22 alone found a host that ended for good on a release over tips its cache had never fetched. A seed
that passes only in the list is a bug, never a tolerated case.

## A regression found on the engine

A mismatch on the library or a mount is first a question: which side is wrong? Its recording answers it in the model.
The recording is the engine's own record of the calls, through the first that differs, with what the engine showed.

```sh
# Record: what the library (or a mount) did with each trace, into an empty OUT.
phase1-replay library "$T" --min-scenarios 0 --min-seeds 0 --only NAME --record "$OUT"
# Replay it in the model: it fails at the call where the engine left the rules.
phase1-replay model "$OUT" --min-scenarios 0 --min-seeds 0 --only NAME
```

The phase 1 jobs record their replays this way. `ci/e2e-tree-replay.sh` replays each mount's recording on a fresh
model at the mount's floors, whether or not the mounts passed, and exits with the mounts' status, or else the
model's. A mount that differs in what the trees show then fails in the model at that call too, with the model's
answer in the log; one that broke only an engine invariant passes there. When every mount passes, each recording
equals its trace, and the step repeats the model's own replay. The seed shards keep the library's recordings beside
the traces (`ci/replay-seeds.sh`), for replay by hand. Both are in the jobs' artifacts, so a mismatch arrives as an
engine trace to replay.

A fixed regression is kept as a fixture in `crates/agentfs-conformance/tests/regressions/`, with a test in
`tests/regressions.rs` that asserts two things. The model fails the fixture at its call, agreeing with every record
before it, and shows there what the regression lost. Today's library makes the fixture's calls as recorded up to that
call, and there makes the model's own record. The first proves the model catches the regression; the second proves
the fix holds and the fixture is not stale. Beside each fixture, a `.patch` removes its fix; its header names the
base it applies to and the commands that recorded the fixture.

- **Record a fixture** once, on a scratch copy of the engine with the fix removed (`git worktree add`; its own cargo
  target or `MODEL_TARGET_VOLUME`, since every copy mounts at `/src`): write the model's trace of the scenario that
  found it (`AGENTFS_MODEL_TRACE_DIR=$T cargo test --locked -p agentfs-conformance --test replay NAME`), confirm the
  copy fails that test, then `cargo run --locked -p agentfs-conformance --bin phase1-replay -- library "$T" ... --only
  NAME --record "$OUT"` (it exits 1 at the regression's call and still writes the recording; `$OUT` must be empty) and
  copy `$OUT/NAME.trace` into `tests/regressions/`. Through `ci/model-docker.sh`, run a command with a leading variable
  under `sh -c`, and the copy too, since `/work` is a Docker volume; the finding-51 `.patch` header has the exact lines. Commit the trace and, as `<fixture>.patch`, the diff that removed the fix, its header naming
  the base commit and the commands. Record with the release of git in `ci/git-release`, through
  `ci/model-docker.sh`: line identities depend on it, so the tests may fail on another release.
- **Re-record** when an unrelated engine change makes the second test fail before the fixture's call: apply the
  `.patch` to a scratch copy of today's engine (rebase it if it no longer applies, and update its header), and run its
  header's commands, in the same commit, with the regression still failing at its call.
- **Retire** the fixture and its test with the ledger change, if an approved rule change makes the model agree with
  the recording at that call.

The fixture of finding 51 is the library without the shows-the-same guard of a sync's fast-forward (introduced in
`6049b1b`, fixed in `e9ab747`), on `finding_51_a_sync_that_cannot_show_the_upstreams_commit_merges`: the model
fails it at call 15, the fork's sync, where the engine's fork lost its saved line. Its `.patch` hunk is re-cut
against today's guard, the free function `shows_the_same` in agentfs-engine's `tree_actor/history/take.rs`, and the
trace is not yet re-recorded on it: that the fixture still reproduces the regression on today's engine is unverified.
With the re-cut hunk applied, `todays_library_differs_from_the_regression_only_at_its_call` did not finish in 750 s
(about 10 s with the fix). The re-record is this page's "Re-record" step above, through `ci/model-docker.sh`.

The fixtures `pieces-shorter-run-306` and `-414` are the library before a take placed each line from a source whose
run holds it, on seeds 306 and 414 of `random_interleavings_rounds_phase1_scope` (found by the full sweep, outside
the regression seeds): the model makes the take at call 38 and call 127, where the engine failed it with EIO because
a shorter run of the same versions in the taken tree hid the head's whole run.
