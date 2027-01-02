# AGENTS.md

Guidance for coding agents working in this repository. Humans should start with [README.md](README.md).

This project follows its maintainer's shared engineering rules: https://github.com/mcurcio/skills
(`plugins/rules/skills/global/SKILL.md`, with the reasons in the `owner-*` skills beside it). Claude
Code loads them through `.claude/settings.json`; other agents and people read them there. A rule here
that quotes the maintainer overrides them for this project.

A cloud session ignores the plugins a checked-in `.claude/settings.json` turns on, because it never
shows the trust dialog. The environment's setup script installs them before Claude starts, as the
skills README says under "Cloud sessions". When it has not, `.claude/check-plugins.sh` (a
SessionStart hook) says which are missing, and the `workflow:*` agents are absent from the session.

agentfs is a FUSE filesystem. It records every change a workload makes into git history that the workload cannot see. It pushes that history to remotes and applies patches queued by iac. It ships as a sidecar and as a CSI driver.

## What agentfs is for

- **Origin.** agentfs was built to run AI agents on Kubernetes, with infrastructure as code (iac) managing the cluster. The first agent is Hermes. Two problems needed solving:
  - **Configuration.** The agent must edit its own and its sub-agents' configuration (prompts, profiles, skills) at runtime, yet iac also owns that configuration. Overwriting whole files from iac would destroy the agent's changes.
  - **Audit.** Every change the agent makes should be on record, and that record should be out of the agent's sight and reach.
- **The earlier attempt.** An earlier attempt, ArtifactFS, stalled on mounting one FUSE volume that both root and non-root processes could use. agentfs was redesigned from first principles. Its design was reviewed adversarially before any code was written.
- **No deployment's own details.** Never record a particular deployment's settings, policy or paths (the owner's own Hermes included) in this repo. Describe consumers as their upstream projects ship them.
- **The goal is general.** agentfs is meant as a general tool for the cluster: any workload whose directory should carry an audit trail and accept versioned patches. Hermes is the first consumer, used to validate the design ([Kubernetes sidecar](docs/deployment.md#10-hermes)), not the design target. Don't specialise the code for it.

## Principles

These are the owner's priorities. When a choice is unclear, decide by them. Each links to the page that applies it.

1. **Recording is the baseline; everything else is an extra.** A change that reached the filesystem must be recorded before the call returns, or fail loudly ([guarantees](docs/guarantees.md), [recording](docs/recording.md)). A tree view records it in its journal before the call returns, and makes it power-cut safe at fsync or FSYNCDIR; a close does not wait for the disk (the owner, 2026-11-13 and 2026-11-21, in [OWNER-GUIDANCE.md](OWNER-GUIDANCE.md); [trees](docs/trees.md#recording-and-durability), which describes what is built today). Never trade recording for a feature, a speedup or convenience.
2. **Invisible and untouchable by the workload.** No history, journal, state or credential is reachable through the mount, and nothing in the tree can turn recording off ([guarantees](docs/guarantees.md#threat-model), [recording](docs/recording.md#which-paths-are-recorded)). The threat is an agent's mistakes, not malice, so don't over-engineer against an adversary.
3. **Git idioms, not invented configuration.** Use `.gitignore`, `.gitattributes`, `.lfsconfig`, `$GIT_DIR/info/*` and git-config syntax. Operator policy lives in the git directory, which iac sets. Rule files in the tree only classify untracked paths ([recording](docs/recording.md#where-rules-come-from)).
4. **The right technology for the job.** The owner, 2026-10-28: "i never said "no native libraries". lets choose the right technology for the job". Today agentfs uses libgit2 through git2-rs and its own LFS, HTTP and SSH clients, and runs the `git` program where git does the job better, for example `git repack`. Record each choice and its reason under "Technology choices" in [architecture](docs/architecture.md#technology-choices).
5. **Keep operating.** A failed push, an unreachable remote or a divergence raises an alarm and is retried. The filesystem keeps working ([remotes](docs/remotes.md#when-a-push-is-rejected)). Recording failures are the only failures that surface to the workload.
6. **Any remote, or none.** GitHub is one option, not an assumption. Several volumes may share one repository ([remotes](docs/remotes.md)).
7. **History is the product.** Never rewrite history or force-push automatically. A divergence is saved and an alarm is raised, never overwritten ([remotes](docs/remotes.md#divergence)). History rewrites are manual operator procedures ([runbook](docs/runbooks/history-rewrite.md)).
8. **Recovery is manual but supported.** Recovery uses `restore`, `revert` and the [runbooks](docs/runbooks/recovery-and-undo.md). Further undo tooling is added as real use shows the need ([future design](docs/target-architecture/future/recovery-tooling.md)).
9. **Merging is an extra.** The core records history. The patch queue applies producers' changes at mount, with nothing attached: in order, holding a patch that cannot land whole and going on, and stopping only at a gap, unrecorded changes or a failure, with the rest left queued ([patches](docs/patches.md)). The owner, 2026-10-29: "No live landing yet"; lifted on 2026-12-23 only for a patch an integrator asks to land now, a live patch, which lands while the volume serves and only as a fast-forward of the root from its parent ([live patches](docs/patches.md#live-patches), [OWNER-GUIDANCE.md](OWNER-GUIDANCE.md)); and on 2026-12-26 for a commit someone else puts on a files branch, which lands while the volume serves by the fork rules ([files branches](docs/branches.md)).
10. **Three layers, each an integration point.** The owner, 2026-10-29: "There is “the library” of agentfs, and “the filesystem” agentfs, and the kubernetes adapter layer — and each of these provides a unique integration point for consumers to tap into". The library is the crate `agentfs`, the one name consumers depend on, which re-exports the tree engine `agentfs-engine` (tree views), the shared kernel, the domains and `agentfs-service`, which hands consumers a working volume, its domains wired onto one store; the recording engine `agentfs-core` is a library crate beside it. The filesystem is `agentfs-fuse` and `agentfs-cli`, whose binary is `agentfs`, and the adapter is `agentfs-csi`. Put each primitive in the lowest layer that can own it, and give it a good API and docs there ([library pages](docs/library/agentfs.md)). All are Rust. OpenTelemetry is used for everything observable ([telemetry](docs/telemetry.md)).

## Working with the owner

- **Decisions.** The owner's answers are in [OWNER-GUIDANCE.md](OWNER-GUIDANCE.md), dated, in his words. Don't reopen them without new evidence. Record a new answer there in the same commit. Behaviour that follows from an answer is in the library and human docs, not there.
- **Ask about what is genuinely the owner's call**: policy, security trade-offs, cost. Examples are what a workload's sandbox may reach, or choosing a licence. Decide the rest with the principles above, and say what you decided.
- **Large multi-agent runs need an explicit request.** Workflows and fan-outs are expensive. Describe the scale first.
- **Reports must be honest.** Say what is untested, tested only locally, or cut, with the reason.

## How these notes are organised

Every fact has one home, and other files link to it rather than copying it.

| Home | Holds |
|---|---|
| `README.md` | What users need: pitch, install, quick start |
| `docs/guarantees.md`, `docs/recording.md`, `docs/remotes.md`, `docs/patches.md`, `docs/branches.md`, `docs/forks.md`, `docs/trees.md` | What agentfs does and promises, in the present tense |
| `docs/library/` | The three layers as integration points: `agentfs` (with the shared kernel and the domains), `agentfs-engine` (with its landing rules, `agentfs-referee`), `agentfs-transport` and `agentfs-core`, `agentfs-fuse` and `agentfs-cli`, `agentfs-csi` |
| `docs/architecture.md`, `docs/configuration.md` | Code map and reference. Tests check them against the code |
| `docs/runbooks/` | Operator procedures for each failure mode |
| `docs/target-architecture/` | Designs for slices that are not built, and the baseline: the git model, the rules ledger, the model and the walkthrough |
| `OWNER-GUIDANCE.md` | The owner's answers, dated, in his words |
| `AGENTS.md` (this file) | Orientation for agents: purpose, principles, norms, environment, and links to the homes above. Keep it short: it is loaded into every session |
| `.claude/skills/` | Procedures agents run, such as milestone orchestration |

When you learn something durable, write it to its home in the same commit. Never leave it only in a conversation or a PR description.

### Design docs

**A design doc exists only until its slice is built; the commit that lands the slice deletes it and moves the behaviour into library or human docs.** (Owner, 2026-11-09, asked as an absolute requirement, answered yes: "Yes, this is a good idea to record: docs should be written towards future readers".)

- Write docs for a future reader who uses or operates agentfs, or builds on its library: what it does and how to use it, in the present tense. Not history, plans, drafts, review findings or who decided what.
- The one exception is the rules ledger and `docs/target-architecture/git-model.md`, with the model's `MODEL.md` and `VERIFYING.md` and the walkthrough. The owner, 2026-11-09: "These stay as the baseline proof and testbed".
- Code comments name a page, not a section number of it, because pages are rewritten. The baseline pages keep their numbering and may be cited by section: `docs/target-architecture/git-model.md`, and the model's `MODEL.md` and `VERIFYING.md`.

## Read first

- The docs index is [docs/README.md](docs/README.md). The library and human docs describe what exists, and tests check them against the code. [OWNER-GUIDANCE.md](OWNER-GUIDANCE.md) holds the owner's answers.
- `docs/target-architecture/README.md` lists the designs of unbuilt slices and the baseline pages.
- `docs/architecture.md` maps modules to responsibilities, and a test enforces it.
- `docs/configuration.md` lists every key, attribute, env var and flag. A test enforces that too.
- `docs/supported-configurations.md` lists the supported configurations: check a design against every example it touches.
- Read the existing code before changing it. Learn the current state from the repo, not from old conversation transcripts.

## Layout

| Path | What |
|---|---|
| `crates/agentfs` | The library under one name, the one crate consumers depend on: re-exports of the tree engine, the shared kernel, the domains and the service, each a module; no workspace crate depends on it |
| `crates/agentfs-contracts` | The shared kernel of the domains around the git model: values (repository paths, durations and sizes among them), capabilities, each domain's trait and events, and the ports adapters implement. No I/O |
| `crates/agentfs-volume`, `crates/agentfs-clients`, `crates/agentfs-trees` | The Volume, Clients and Trees domains, each pure over the ports in `agentfs-contracts` and `no_std` outside its tests |
| `crates/agentfs-patches` | The Patches domain, pure and `no_std` outside its tests: the patch queue's order at mount, each patch taken as a keyed fork at its parent, and its row's verdicts |
| `crates/agentfs-replication` | The Replication domain, pure and `no_std` outside its tests: one remote's mirror of a volume, when an attempt is due, what it sends under the volume's prefix and published branch, how it judges what the remote holds |
| `crates/agentfs-transport` | Git remotes: for tree volumes, the `git` program (`GitProgram`, SSH by OpenSSH) as Replication's `Remote` and `LineObjects` ports; for both engines, each remote's rules, credentials, host keys, proxies and the push stop. It links no libgit2, russh or tokio |
| `crates/agentfs-failpoints`, `crates/agentfs-os`, `crates/agentfs-git`, `crates/agentfs-lines` | Leaves (ranks in [architecture](docs/architecture.md#ranks)): below both engines, the failpoints registry; file locks, atomic files, confinement, mounts, the shared-filesystem check, listening sockets and the allocator; the `git` program and the one libgit2 setup (its `libgit2` feature); below the tree engine and the referee, the line maps |
| `crates/agentfs-core` | The recording engine: journal, pending, history, push, its own libgit2 and SSH transports (`remote`), lfs, patch, history_service, telemetry |
| `crates/agentfs-engine` | The tree engine, the recording engine's sibling: the tree views' actor (`tree_actor`), its git store, sessions, the domains' store adapters, the state area, operator settings, its telemetry |
| `crates/agentfs-service` | One tree volume composed, the only crate that composes one: the Volume, Trees and Clients domains wired onto the engine's store as one launcher from the capabilities its caller mints, the one queue that dispatches their events, a Replication mirror per remote, the drain and last push at a stop; the binary's `init`, `mount`, `host` and `fork end` use it |
| `crates/agentfs-fuse` | FUSE operations, kernel-independent `Ops` plus a thin fuser adapter |
| `crates/agentfs-cli` | The CLI package, whose binary is `agentfs`: `init`, `mount`, `host` (which the CSI driver starts), `verify`, `fork end`, `probe`, `restore`, `revert`, `patch` and `serve-git` on tree volumes; `front` and `serve-history`, which no launcher starts; the recording engine's one-shot commands (`record`, `push`, ...) on its state areas |
| `crates/agentfs-csi` | CSI driver |
| `crates/agentfs-rules` | The Rules domain of the tree views, pure and `no_std` outside its tests: where each new name of a tree lives, recorded or in its untracked area, from the operator's `info/exclude` and `info/attributes` |
| `crates/agentfs-referee` | The tree views' landing rules, pure and `no_std` outside its tests: how a fork's change lands in its upstream (`land`), what a sync shows (`sync`), a step's lock keys (`touches`), the queue's order and locks (`queue`) and the values they read (event numbers, line versions, file identities, name histories); the tree engine is its one user |
| `crates/agentfs-forms` | The tree views' storage forms, pure and `no_std` outside its tests: when a tracked file is recorded (the triggers) and how history keeps it (the stores, over the engine's ports), each a sealed contract with one dispatch and two implementations, lines and a database group's points and pieces; the tree engine is its one user |
| `crates/agentfs-align` | Git's histogram diff, called one way: the alignment's one call, shared by the tree library and the model so line identity does not depend on how `git` is called |
| `crates/agentfs-model` | Tests only: an executable model of the target architecture's landing rules (`docs/target-architecture`) on the `git` program, with seeded random interleavings. Depends only on `agentfs-align` |
| `crates/agentfs-conformance` | Tests only: the model's recorded calls replayed on the real tree library and on real mounts, with invariants read from git (`crates/agentfs-model/VERIFYING.md`, "Phase 1"), and the home model's traces on real hosts of a cache |
| `crates/agentfs-test-metrics` | Tests only: the one in-memory reader of OpenTelemetry metrics the engines' tests share (a meter over the SDK's in-memory exporter, and a metric's point by name and attributes) |
| `crates/agentfs-test-home` | Tests only: a home on real git for the lease's and the transport's tests (a paused `pre-receive`, a lost reply, a planted ref lock, an HTTP front that redirects, a front that holds each push and its reply) |
| `crates/agentfs-repo` | Tests only: checks over the whole repository (docs against code, workflows, repository-wide source rules, the crates' ranks); its library, a reader of `docs/` and of `cargo metadata`, is shared with the binaries' documentation tests |
| `ci/` | End-to-end scripts run by GitHub Actions; `ci/lib.sh` has the shared helpers |
| `deploy/` | Kubernetes manifests for the sidecar and CSI, plus examples (Hermes) |
| `examples/docker` | Docker examples: `docker run` and compose (docs/docker.md) |
| `docs/` | Guarantees, recording, remotes, operator guide, library pages, configuration, deployment, CSI, performance, runbooks, and designs of unbuilt slices; `docs/README.md` is the index and `docs/SUMMARY.md` the book's table of contents (a new page goes in both) |

## Style

- Module doc comments say what the module does and name the page that explains it, without section numbers.
- Errors are `thiserror` enums.
- Unit tests live in `#[cfg(test)]` modules; integration tests live under `crates/*/tests`.
- No `unwrap()` outside tests, except for documented invariants.
- Prose in docs: short sentences, concrete, and no claims the tests don't back.

## Local gates (every commit)

Run fmt, then clippy and the tests of the packages the change touches; CI is the full gate (owner, 2026-11-24: "Agreed", in [OWNER-GUIDANCE.md](OWNER-GUIDANCE.md)).

```sh
. ~/.devenv   # if the container uses the no-root toolchain (see below)
cargo fmt --all --check
cargo clippy -p <crate> -p <crate> --all-targets -- -D warnings
cargo nextest run -p <crate> -p <crate>   # add --features failpoints where the change touches failpoints
cargo test --doc -p <crate>               # only for a crate with doctests: nextest does not run them (on `agentfs`, whose one test is its doctest, nextest exits 4)
```

Tests run with [cargo-nextest](https://nexte.st), each in its own process, all programs at once; `.config/nextest.toml` sets its profiles, and the workflows select the `ci` profile with `NEXTEST_PROFILE: ci`, and on GitHub Actions the slow tree tests build their full sizes ([development](docs/development.md#running-tests)). Where it is missing, install the release CI pins (the archive's SHA-256 is in `ci/dev-image.sh`):

```sh
curl -LsSf https://get.nexte.st/0.9.152/linux | tar zxf - -C ~/.cargo/bin
```

A doc change also runs `cargo nextest run -p agentfs-repo`; a change to docs/configuration.md also `cargo nextest run -p agentfs-core --test config_reference`, `cargo nextest run -p agentfs-cli --bin agentfs reference_tests plan_reads_only_env_vars` and `cargo nextest run -p agentfs-csi --bin agentfs-csi reference_tests`; to docs/runbooks/fork-refused.md or patch-queue.md also `cargo nextest run -p agentfs-cli --bin agentfs fork_cmd::`; to the rules ledger or git-model.md also `cargo nextest run -p agentfs-model --test ledger`. Run one module of a merged test program with `cargo nextest run -p agentfs-engine --test it tree_actor::` ([development](docs/development.md#test-programs)); `-E 'test(/^tree_actor::/)'` is nextest's exact form. `--all-features` needs OpenSSL and libssh2. CI builds it; a minimal container may not be able to.

## What only CI can test

These usually can't run in an agent container:
- FUSE (no `/dev/fuse`)
- docker, kind and helm
- root
- sshd, nginx and dm-log-writes

GitHub Actions runners can, so put such tests in a script under `ci/` and a job in a workflow. Run anything you can locally first.

| Workflow | Runs on | Typical duration | Covers |
|---|---|---|---|
| `ci.yml` | every push and PR | ~7 min | lint, docs checks, unit/integration tests, FUSE mounts, crash injection, telemetry (the tree mount's `agentfs.not_built` at a real collector), phase 1 tree views, the nested git tracer (`ci/e2e-nested-git.sh`: a commit loop and a gc in a view, the host killed, the remote's commits laid out by the runbook and fsck'd), csi-sanity against `agentfs-csi` with real `agentfs init` and `agentfs host` children and FUSE views |
| `image.yml` | every push and PR | ~10–12 min | container image, kind sidecar e2e, the CSI driver on one kind node (`ci/e2e-csi.sh`: a volume's `agentfs host`, refusals, crash recovery, kept volumes; `ci/e2e-csi-forks.sh`: a fork claim landing in its source, a database whole; `ci/e2e-csi-plugin-restart.sh`: the node plugin's restarts keep a writer's open file, its host in the hosts pod; `ci/e2e-csi-upgrade.sh`: a new release switches a node only once its writer's pod ends; `ci/e2e-csi-upgrade-from-main.sh`: main's driver with named profiles upgraded and its volume rebound as the runbook says, a new pod reading what the old one wrote), the tree views' tracer and release figures on ext4 and XFS (the many-file `create` fails the job when it misses its bar, any other miss is a warning; about fifteen minutes); the git server's image with a fetch it packs for longer than its client waits in silence and with clients that die (`ci/e2e-server-clients.sh`) and under power cuts, on ext4 and XFS (`ci/e2e-server-power-cut.sh`); publishes to GHCR on main |
| `alerts.yml` | pushes and PRs touching `deploy/alerts`, its `ci/` scripts or the telemetry code | ~4 min | promtool checks and unit tests of the example alert rules, the generated `PrometheusRule`, the rules against the binary's metrics in a real Prometheus (a tree mount, and a remote-backed host whose home refuses its stop's push) |
| `docker.yml` | pushes and PRs touching the image, `examples/docker`, `ci/hermes` or `deploy/examples/hermes` | ~5–8 min | the Docker examples (`docker run`, compose, compose with a git server remote) via `ci/e2e-docker.sh`, one job each; upstream Hermes' published image on the compose example, with its tool containers on docker-in-docker and a scripted model server, via `ci/e2e-hermes.sh` (a ~2.5 min job; deployment.md §10) |
| `helm.yml` | every push and PR | ~3–4 min | Helm charts: helm lint, ct lint, READMEs current with helm-docs, charts equal to `deploy/`, the remote chart's refusals and its renders against the Kubernetes and ESO schemas (kubeconform); `ct install` of the CSI chart on kind and `ci/e2e-csi.sh` against it (tree volumes); the charts of the commit before upgraded to this one's on kind with nothing deleted by hand (`ci/e2e-helm-upgrade.sh`) |
| `charts-publish.yml` | each completed helm or image run of a push to main or a `v*` tag (`workflow_run`, from main's copy of the file) | ~1 min | publishes the charts to `oci://ghcr.io/mcurcio/charts` once both workflows of the push have ended, helm's green and both images published (docs/helm.md) |
| `docs.yml` | every push and PR | ~2–3 min; ~10 min for the README Docker job | logo PNGs in `docs/assets/` match fresh renders of their SVGs (`ci/render-assets.sh`); the mdBook of `docs/` (`book.toml`, `docs/SUMMARY.md`; an mdbook warning fails it; mdBook from `ci/install-mdbook.sh`, its crates.io fallback drilled), deployed to GitHub Pages from main; the README's Docker quick start as written, against the image built from the commit |
| `hermes.yml` | pushes and PRs touching the image, `ci/hermes`, `ci/k8s`, `ci/k8s-csi/driver`, `deploy/examples/hermes`, `deploy/sidecar`, `deploy/csi` or `docs/deployment.md` | ~5–6 min | upstream Hermes on kind via `ci/e2e-hermes-kind.sh`, one job each: the sidecar pod of deployment.md §10 (the migration Job as written, a sidecar-only restart), its read-only fence alternative, Hermes on a CSI claim (the volume's `agentfs host` in the node's hosts pod, the not built lines, a restart onto a new host with its database at its last point) |
| `f8.yml` | every push and PR | ~5–6 min; ~20 min for the disk faults job | F8 end to end on kind, each job on its own runner: node-local volumes on two workers with `startFrom` refused and a deleted claim's directory kept (`ci/e2e-csi-move.sh`); the chart's own git server, `server.enabled`, as the home of remote-backed volumes, each with a repository and a login of its own over HTTPS, refused across volumes and installs, its shared class mirroring each claim to its namespace's remote and refusing a namespace without one, and its NetworkPolicy refusing other pods, a held push not stalling other volumes and a killed fcgiwrap restarting it (`ci/e2e-chart-server.sh`); a fork claim of a fork claim refused (`ci/e2e-csi-fork-of-fork.sh`); a remote-backed volume's pod moved by a drain, its home the runner's git server and its files branch on a mirror, a commit made there while the home was cut off landing after the move, a fork of it refused and its claim deleted with its prefix kept (`ci/e2e-csi-home.sh`); a node's death, its kubelet stopped while its pod writes and its pushes landing only as saves (`ci/e2e-csi-node-death.sh`); remote objects installed by `charts/agentfs-remote`, rotated by its upgrade, removed and refused by name, namespace and grant, then switched to a GitHub App token minted by a running External Secrets Operator from a fake GitHub API, rotated and uninstalled (`ci/e2e-csi-remotes.sh`); a volume on a disk of its own, with no remote and with remotes that never answer, moved by drains between two workers on a test disk driver that records any disk two nodes use, its host killed and its disk kept in use by another container (`ci/e2e-csi-disk.sh`), and with its storage hanging and failing, its node silent, then killed (`ci/e2e-csi-disk-faults.sh`) |
| `landing-memory.yml` | pushes and PRs touching `crates/`, `vendor/`, `Cargo.*`, `rust-toolchain.toml`, the CSI chart, the image or its scripts; by hand with `image_ref` for another release's figure | ~16–22 min; ~25 min with `image_ref` | a seed's landing on one kind node (`ci/e2e-csi-seed-memory.sh`): a producer's patch of 120,000 files and a 1% re-seed land beside a second idle host, the host keeper's container under a 1 GiB limit; it gates on the re-seed's sampled anonymous memory under its bar and on no out-of-memory kill or restart, and only warns on the seed's figure |
| `phase-1.yml` | pushes and PRs touching `crates/`, `ci/`, `vendor/` or `Cargo.*`; the full sweep on a manual run only | ~8 min; manual ~80 min | the tree engine's phase 1: the model's calls at its regression seeds replayed on a fresh model, the library and real mounts, power loss, page cache, exhaustion. A manual run (`gh workflow run phase-1.yml`) is the full sweep: seeds 1..64 and the library at seeds 1 to 500 in four shards (`crates/agentfs-model/VERIFYING.md`, "Tiers") |

Rules:
- Pin third-party actions by full commit SHA (`gh api repos/OWNER/REPO/commits/TAG --jq .sha`).
- Pin runners to `ubuntu-24.04`, never the floating `-latest` label. A test (`workflows_pin_runners`) enforces this.
- A change is done when the **ci** and **image** runs for your final pushed SHA are green. Wait for both: `gh run list -R mcurcio/agentfs --commit <sha>`, then `gh run watch <id> -R mcurcio/agentfs --exit-status`. Don't report success while either is still in progress.
- Run the regression tier, never the full sweep, for a push or a slice: `cargo nextest run` runs it, and so does `phase-1.yml` on a pull request. The full sweep (`AGENTFS_MODEL_SWEEP=1`, `ci/model-digest.sh check --all`, a manual `phase-1.yml`) is for a change to the model's rules or generator, run once at the end. The owner, 2026-11-13: "a test suite should run in seconds to minutes, not hours".
- A release figure that misses a bar other than `create`'s is a warning, a follow-up to fix and report, not a reason to hold the change.
- Read failures with `gh run view <id> --log-failed`. A test that fails only sometimes is a broken test: find the mechanism, then fix the test or the product bug it exposes. Never rerun it as the fix, and never keep a list of tolerated flakes. The owner, 2026-10-18: "“Known flake” is not an acceptable category. Broken tests must be fixed".

## Git

- **Identity:** `bot-einstein <265368963+bot-einstein@users.noreply.github.com>`, the account's GitHub no-reply email. Cloud sessions get it from the environment's `GIT_AUTHOR_*` and `GIT_COMMITTER_*` variables. Don't change it.
- **Commit messages:** an imperative subject of at most 72 characters and a short body, ending with the attribution trailer your harness specifies (currently `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`).
- **Pushing:** work goes straight to `main`, which is the owner's chosen practice for this repo. Run `git pull --ff-only origin main` before pushing. Never force-push.
- **Docs travel with the code:**
  - When behaviour changes, update the library and human docs in the same commit. When a commit lands the last of a slice, delete its design page in that commit. Record an owner's answer in `OWNER-GUIDANCE.md`.
  - Update `README.md` for anything users see.
  - Update `docs/configuration.md` for every new key or flag.
  - Add or update runbooks for new failure modes.
- **Reports:** list what is unfinished, untested or tested only locally. Don't round "mostly works" up to "done".

## The no-root toolchain

Some agent containers have no root and no C compiler. Earlier sessions used:
- **Rust:** rustup, which installs the release `rust-toolchain.toml` pins on first use ([development](docs/development.md#the-rust-toolchain)).
- **C compiler:** Zig as the C compiler, through wrappers in `~/.local/bin`: `cc`, `c++`, `ar`, `ranlib`, and `gcc` as a symlink to `cc`. `cc` drops `--target` flags and runs `zig cc -target x86_64-linux-gnu.2.28 -fno-sanitize=undefined`, because libgit2's sha1dc trips UBSan.
- **gh:** the static binary.
- **Debian packages without root:**

  ```sh
  O="-o Dir::State::Lists=/tmp/apt/lists -o Dir::Cache=/tmp/apt/cache -o Debug::NoLocking=1"
  mkdir -p /tmp/apt/lists/partial /tmp/apt/cache/archives/partial
  apt-get $O update && apt-get $O download zip && dpkg-deb -x zip_*.deb /tmp/apt/root
  ```

Install real tools this way rather than writing substitutes.

## Large changes

For milestone-sized work, use the orchestration method in [.claude/skills/milestone-orchestration/SKILL.md](.claude/skills/milestone-orchestration/SKILL.md). Its steps are architect, implementer, adversarial reviewer, one bounded fix round, CI as the referee, and a completeness critic.

## Work items (beads)

Open work lives in [beads](https://github.com/steveyegge/beads) (`bd`), configured in `.beads/`. Its database is not in git: it syncs to GitHub under `refs/dolt/data`, and every change pushes automatically (`dolt.auto-push` in `.beads/config.yaml`).

- **Fresh clone or new machine:** run `bd bootstrap`. It clones the issues from `refs/dolt/data` and never deletes existing ones.
- **Pick work:** `bd ready` lists unblocked items; `bd show <id>` gives the brief.
- **Claim:** `bd update <id> --claim`. **Finish:** `bd close <id>` once the work has landed on main with CI green.
- Each bead names its files and done condition. A bead that needs the owner's answer (a design gate, deleting branches) says so: ask before acting.
- The repo runs bd's git hooks (`core.hooksPath` = `.beads/hooks`); never bypass them.
