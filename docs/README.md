# agentfs documentation

agentfs is a FUSE filesystem that records every change to a directory in
git history its users cannot see. It has two engines: the tree views, which
every launcher runs (the sidecar, the Docker examples, the CLI's `init` and
`mount`, and the CSI driver), and the recording engine, which serves
recording state areas, pushes their history to git remotes and applies
patches queued from outside, and which no launcher runs any more. This is the index of its
documentation, also published as a book at
<https://mcurcio.github.io/agentfs/>. New here? Start with the [user guide](user-guide.md) and the
[README's quick start](https://github.com/mcurcio/agentfs#quick-start).

These pages describe what agentfs does now. The code and the tests are the
reference: tests check [configuration](configuration.md) and
[architecture](architecture.md) against it. Designs for work that is not built
are under [Future designs](#future-designs).

## Using agentfs

| Page | For |
|---|---|
| [User guide: terms and actions](user-guide.md) | Start here: what agentfs is in one diagram, every term with an example and whether it is built, when collisions happen, and who runs what |
| [Tree views](trees.md) | What the sidecar, Docker, the CLI and the CSI driver run: `init`, `mount`, `host`, operator settings, restarting after a crash, upstreams and forks, how saves flow |
| [Guarantees and limits](guarantees.md) | What agentfs promises, what it does not, and which test backs each claim |
| [How agentfs records changes](recording.md) | The recording engine: what is recorded and when, and how records become commits |
| [Remotes and pushing](remotes.md) | Remotes for both engines: a tree volume's mirrors (its prefix on each remote, the published branch, when pushes run, divergence, a volume holding the name, the stop), then the recording engine's: configuring remotes, when pushes run, what a failed push does, several volumes on one repository |
| [Operator guide](operator-guide.md) | Running the recording engine (`serve-history` and `front`) on a recording state area: requirements, layout, flags, settings, permissions, what is recorded when, lifecycle, the state-area lock, crashes, recovery, LFS, databases, troubleshooting, several mounts of one volume |
| [Patches](patches.md) | A tree volume's patch queue: `patch submit`, each patch landed as a fork made at its parent, verdicts, crashes, `serve-git`; then the recording state areas' own queue |
| [Forked volumes](forks.md) | The recording engine's forked volumes: a copy of a volume that publishes one change for review, and delivering that change |
| [Telemetry](telemetry.md) | Turning on OpenTelemetry export, what is exported, and the example alerts |
| [Configuration reference](configuration.md) | Every git config key, operator attribute, flag and environment variable (checked against the code in CI) |
| [Supported configurations](supported-configurations.md) | The dimensions a configuration varies on (integration point, sharing, remotes, knobs), built or designed, and named example configurations to check a design against |

## Library

| Page | For |
|---|---|
| [The library: `agentfs`](library/agentfs.md) | The one crate a consumer depends on: the tree engine, the shared kernel, the domains and the service under one name, the consumer API and what it leaves out |
| [The library: the shared kernel and the domains](library/domains.md) | The Volume, Clients and Trees domains over the shared kernel's ports: their services, rows, events and invariants |
| [The library: `agentfs-service`](library/service.md) | One tree volume composed: its domains wired onto one store from the capabilities its caller mints, their events dispatched, the drain at a stop |
| [The library: the files bridge](library/bridge.md) | A forge's reviewed request turned into a live patch: the values and ports, the request's machine and the approval rule (`agentfs-bridge`), the volume side and the loop (`agentfs_service::bridge`) and the inbox push (`agentfs_transport::inbox`) |
| [The library: `agentfs-core`](library/core.md) | The recording engine: recording, history, pushing, restore, patches, forks and the history service, for building another front end or tooling |
| [The library: `agentfs-engine`](library/engine.md) | The tree engine: git-backed tree views, their sessions, the domains' rows and the state area, for building another front end over tree views or tooling |
| [The library: `agentfs-transport`](library/transport.md) | Git remotes for both engines: binding a remote, the push with its claim judged in the negotiation, credentials and host keys, failure kinds and the push stop |
| [The tree engine's storage forms: `agentfs-forms`](library/forms.md) | When a tracked file is recorded and where its bytes are served: the forms, the triggers every call asks, the receipt every durability wait takes, the stores (lines, and a database member's pieces) and what a third form costs |
| [The tree engine's landing rules: `agentfs-referee`](library/referee.md) | The tree views' landing rules, pure: how a fork's change lands in its upstream and what a sync shows, the queue's order and locks, and how their purity is checked |
| [The filesystem: `agentfs-fuse` and `agentfs-cli`](library/filesystem.md) | The FUSE operations, the `agentfs` binary's commands, exit codes and control socket |
| [The Kubernetes adapter: `agentfs-csi`, `agentfs-kube` and `agentfs-bridge-kube`](library/kubernetes.md) | The CSI driver as the adapter layer, and how to build on it; the Kubernetes client; the files bridge's adapters |

## Deploying

| Page | For |
|---|---|
| [Docker](docker.md) | The agentfs container and workload containers, with `docker run` and Compose |
| [Kubernetes sidecar](deployment.md) | The container image and the privileged native sidecar on tree views, with the alert rules and Hermes |
| [CSI driver](csi.md) | Tree volumes as claims for unprivileged pods: one `agentfs host` per volume, one pod per claim, fork claims landing in their source, kept volumes |
| [Helm charts](helm.md) | The CSI driver chart, the remote chart (one remote of the driver), the files bridge's chart and the sidecar library chart |
| [The files bridge](bridge.md) | One volume's files as a branch on a forge, and an approved, checked pull request landed as a live patch: the loop, the GitHub App, the isolated checks and the canary, rights and what it gives up |

## Runbooks

One procedure per failure mode, each linked from the alarms and alerts
that point to it.

| Runbook | When |
|---|---|
| [Recovery and undo](runbooks/recovery-and-undo.md) | Finding a change and bringing files back, or undoing a commit |
| [Recording failures](runbooks/recording-failures.md) | `close` fails with `EIO`, `RecordFailed` or `CommitFailed` |
| [Pushes that keep failing](runbooks/stuck-pushes.md) | `PushFailed` again and again, a growing push backlog |
| [A diverged remote](runbooks/divergence.md) | Someone else moved the volume's branch (`Diverged`) |
| [Removing a recorded secret](runbooks/history-rewrite.md) | A secret reached history: rewrite it, the one documented force-push |
| [The patch queue](runbooks/patch-queue.md) | A held patch or a blocked queue (`PatchHeld`, `PatchBlocked`, `PatchRuleFailed`), patches held after an unclean stop (`PatchQueueDeferred`), a notice that failed (`NotifyFailed`), a refused push to `serve-git`, a fork of a fork whose parent finished first (`ForkParentFinished`), a fork that finished with patches its change does not carry (`ForkInboxNotCarried`) |
| [LFS storage](runbooks/lfs-storage.md) | The LFS cache's size, pruning and fetching objects |
| [A crashed sidecar](runbooks/crashed-sidecar.md) | The daemon died in a pod |
| [Upgrading the sidecar](runbooks/upgrading-the-sidecar.md) | Rolling out a new image for the sidecar, and moving a recording volume onto a tree volume |
| [The history service is down](runbooks/history-service-down.md) | Fronts failing with `EIO` (`HistoryServiceUnavailable`) |
| [The files bridge](runbooks/files-bridge.md) | An `AgentfsBridge*` alert: an approved request not landed, the files branch behind or moved, the volume or the forge unreachable, the check sandbox open |
| [The chart's git server as a home](runbooks/home-server.md) | A server-homed volume's repository and login: attaching or removing a kept volume, re-issuing or rotating a login, rotating the certificate, adding an install |
| [Recovering CSI volumes](runbooks/csi-recovery.md) | Incidents under the CSI driver: a crashed host, a lost hosts pod, a pod that will not mount, a claim that will not delete |
| [A remote object refused](runbooks/remote-objects.md) | A CSI remote's Secret or grant that a claim or a host start refuses, by kind: missing, not granted, a bad config, a path in the config, an unknown key, a claim namespace left out |
| [Upgrading the CSI driver](runbooks/upgrading-the-csi-driver.md) | Rolling a new release onto the nodes, a node that does not switch, a plugin that refuses its hosts pod, moving remotes to remote objects |
| [Moving a CSI volume](runbooks/moving.md) | A recording-format CSI volume never served (`FAILED_PRECONDITION` naming it), or a volume's files wanted on another node |
| [The start branch moved](runbooks/start-branch-moved.md) | `StartBranchMoved`: the old branch received commits after a move |
| [A fork's publish is refused](runbooks/fork-refused.md) | `ForkRefused`, by reason |
| [A moved directory could not be reconciled](runbooks/reconcile-failed.md) | `ReconcileFailed` |
| [Restoring a nested repository](runbooks/nested-repositories.md) | A git repository nested in a tree volume wanted back from history: laying it out of a commit with `git`, then `git fsck` |

## How it works

| Page | For |
|---|---|
| [Architecture](architecture.md) | The crates, every module, the data flow of a change and the crash model (checked against the code in CI) |
| [Performance](performance.md) | Measured costs, the benchmark and the performance budget |
| [Building and testing](development.md) | Building, the features, what each CI workflow runs, and running the end-to-end tests yourself |
| [agentfs in git terms](target-architecture/git-model.md) | Every tree, save, lock, landing and sync of the tree model as git branches, commits and refs. The baseline the model and its tests prove |
| [The rules ledger](target-architecture/rules-ledger.md) | Every rule of that model in plain words, with the tests that check it |
| [The fork and upstream rules in plain git](target-architecture/demo/walkthrough.md) | The rules run with a shell script that uses only `git` and coreutils, run in CI |

## Future designs

[Overview](target-architecture/README.md). The designs of slices that are not
built are under `target-architecture/`; the baseline pages are listed above. When
a slice is built, its page is deleted and the behaviour is in the pages above.
The plan from today's two engines to one is
[One engine](target-architecture/future/one-engine.md).

## The project

Contributing, the Code of Conduct, security reports and the licences are
in the repository:
[CONTRIBUTING.md](https://github.com/mcurcio/agentfs/blob/main/CONTRIBUTING.md),
[CODE_OF_CONDUCT.md](https://github.com/mcurcio/agentfs/blob/main/CODE_OF_CONDUCT.md),
[SECURITY.md](https://github.com/mcurcio/agentfs/blob/main/SECURITY.md),
[OWNER-GUIDANCE.md](https://github.com/mcurcio/agentfs/blob/main/OWNER-GUIDANCE.md) (the owner's standing answers),
[LICENSE-APACHE](https://github.com/mcurcio/agentfs/blob/main/LICENSE-APACHE) and
[LICENSE-MIT](https://github.com/mcurcio/agentfs/blob/main/LICENSE-MIT).
