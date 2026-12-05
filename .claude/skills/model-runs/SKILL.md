---
name: model-runs
description: Use before running anything of crates/agentfs-model in a container (its tests, the digest in ci/model-digest.sh, the planted-bug corpus in planted/run.py), before changing that harness, and when a model run is slow, hangs or fails without a test failing.
---

# Running the model

The rules are in `crates/agentfs-model/VERIFYING.md` ("Commands", "Refactoring without changing outcomes"). This skill
says how to run them and why, from runs that went wrong.

## Always through the wrapper

Every model job in a container goes through `ci/model-docker.sh -- COMMAND`, never a hand-written `docker run`.

| It does | Because |
|---|---|
| `TMPDIR=/tmp`, named volumes for `/target`, `/work` and the registry | Every run makes git repositories. On a Docker Desktop bind mount 8 seeds took 320 s against 24 s on the container's `/tmp`: one corpus pass did 1 bug in 19 minutes there. `run.py` and `collect` refuse a host file share (exit 2). |
| `--init` | Without it the job is PID 1 and never reaps orphaned git processes. A corpus run reached 63,472 zombie processes and hung for 2 h 24 min at 0% CPU, with `docker exec` failing. |
| `--pids-limit 4096` | A leak then fails within seconds (exit 4, "hit the container's limit") instead of freezing Docker. A fork loop failed in 5 s. |
| The stall alarm | No result for twice the slowest unit in `planted/budget.json` (or `--stall SECONDS`) kills the job and exits 3, naming the unit in flight. A hang never sits silently. |

Give each copy of the tree (a mutant probe) its own fresh `MODEL_TARGET_VOLUME`. Every copy mounts at `/src`, so two
copies sharing a target look like one tree to cargo, which keeps the first one's build when the second's files are
older than it: two mutant probes once reported the same 170 differing digests because the second ran the first's
binary. The same holds without docker: a target directory that builds from more than one copy of the tree (a
worktree, a scratch copy, a planted mutant) can hand one copy's binary to another, because dep-info paths are
relative; a reviewer's or a verifier's last build is a clean one (`cargo clean -p <crate>` first), and a test that
names a path of another copy (a `cargo metadata` of a scratch tree, say) is such a stale binary, not a bug. Volumes can be renamed for a run (`MODEL_WORK_VOLUME`, `MODEL_TARGET_VOLUME`, `MODEL_CARGO_VOLUME`) when someone watches
a particular one. Copy logs out of `/work` before you finish: the volume is not on the host.

## The regression tier and the full sweep

The owner, 2026-11-13: "a test suite should run in seconds to minutes, not hours". Every command below runs the
regression tier by default: the scenarios plus the random runs at the measured cover of seeds in
`crates/agentfs-model/tests/regression-seeds.txt` (`VERIFYING.md`, "Tiers"). Run the full sweep only for a change to
the model's rules or its generator, once, at the end, never per slice or per push.

| Command | Regression tier (default) | Full sweep |
|---|---|---|
| `cargo test --locked -p agentfs-model` | 73 s | `AGENTFS_MODEL_SWEEP=1`: 228 s |
| `ci/model-digest.sh check` | 66 s: scenarios first, stopping at their first difference, then 11 seeds | `check --all`: 500 seeds, about 2054 s |
| `planted/run.py --work DIR` | 518 s, 48 of 48 caught | `--sweep`: 590 s |
| `phase-1.yml` | every pull request and push: conformance 448 s (1400 s before) | a manual run (`gh workflow run phase-1.yml`): about 80 min |

- `run.py` stops at the first test that catches the bug, each test in its own process, scenarios first. Running the
  scenarios in one process instead was slower (890 s against 518 s): the corpus is CPU-bound, and stopping early saves
  more than process starts cost. `--full` runs both test targets whole, for counting every catcher.
- The model is bound by its `git` processes, not by the debug build (a release build ran no faster).
- A change to the generator moves the cover: `ci/model-docker.sh -- python3 ci/regression-seeds.py --work /work/cover
  --must 24` (about 3 minutes) prints the two lines for `regression-seeds.txt`; then run the corpus. A tally floor that
  fails on the regression seeds says the same.

## Which tier a change needs

`VERIFYING.md` ("Refactoring without changing outcomes") holds the deciding test; read the diff against it, not your
sense of the change's risk. The owner judged the whole gate too heavy for a rename (2026-11-11, guidance: "That gate
process seems too heavy for this").

- **Light**, for docs, comments, renames at every site, imports, formatting, unit tests added in `src/**`'s
  `#[cfg(test)]` modules, and digest keys renamed with identical values. One job at a time through the wrapper:
  `run.py --anchors-only --work /work/anchors` (silent, rc 0), `ci/model-digest.sh check` (the scenarios' and the
  regression seeds' digests match; a budget-only line is fine), `cargo test --locked -p agentfs-model`, `cargo test --locked -p
  agentfs-conformance`, the safety-net tests, and `run.py --work /work/planted --only <ids>` for each bug whose anchor
  moved (each still caught). Then `cargo fmt --all --check` and clippy.
- **Full**, for any other change to the model's `src/**` or `tests/**` (a condition, a branch, a moved function), to
  the digest's text or the harness, or to a digest value or matrix row: the whole corpus in place of `--only`, and
  `check --all` (the full sweep) once at the end in place of `check`.

## The budget

`crates/agentfs-model/planted/budget.json` holds measured seconds, like `ci/bench-budget.json`: the corpus pass and its
slowest bug, the scenario digest, the whole digest and the slowest seed. A pass over 1.5 times its budget fails;
`run.py --write` and `ci/model-digest.sh record` measure again. Measure alone: the wrapper refuses a budget write
(exit 5) while another `agentfs-dev` container runs, because another job inflated times; `MODEL_BUDGET_CONTENDED=1`
writes them with a note saying so. Run `docker ps` first. Report the measured time, not an estimate.

## Changing the harness

Any change to `run.py`, `ci/model-digest.sh`, `ci/model-docker.sh`, `mounts.py`, `digest.rs` or the checks' names:

1. The quick tier first: `python3 -m unittest discover -s crates/agentfs-model/planted -p 'test_*.py'`, the pin test
   (`cargo test -p agentfs-model --lib digest`), three bugs (`run.py --only a,b,c` on a fresh `--work`) and the scenario
   digests (`ci/model-digest.sh check`, which stops after the scenarios on a difference).
2. A review of the change.
3. Only then a full run (`check --all`, the whole corpus).

A long run that is piped through `tee` or `tail` reports the pipe's exit status: run it unpiped, or read
`${PIPESTATUS[0]}`.
