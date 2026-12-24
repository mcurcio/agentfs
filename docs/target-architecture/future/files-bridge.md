# The files bridge: a volume's files as pull requests

**Partly built.** This page proposes a service between one volume and a repository on a forge: it shows the
volume's root as a branch, and lands a reviewed pull request as a [live patch](../../patches.md#live-patches). Its
library is built ([the files bridge](../../library/bridge.md)): the values and ports, the request's machine, the
approval rule and the base rule, the volume side and the inbox push. This page holds what is not built: the
service that runs them, its forge and check adapters, its chart and its tests in a cluster. The commit that lands
the rest deletes this page and moves the behaviour into the library and operator docs.

## What stands until then

A producer pushes patches to a volume's inbox with its producer login; nothing on a forge reaches a volume. A forge
mirror of a volume is read-only history ([remotes](../../remotes.md)). The library can preview a request, build its
tip and project a root, but nothing runs it against a forge.

## The problem

A consumer's files live on an agentfs volume, changed by two writers: the workload itself, live, and agents, by
request. An agent's change must reach the files only after the configured approver's review of that exact change,
only if the files it produces pass the consumer's own check, and with no outage. The workload's saves are never lost.

## Terms

| Term | Meaning here |
|---|---|
| files branch | The forge branch the bridge writes: the volume's files under a configured `path` |
| projection | One commit the bridge writes to the files branch: the root's files under `path` at one root commit |
| preview | The bridge's dry run of a request on the root's head, from history objects only ([built](../../library/bridge.md#the-patch)) |
| request | A pull request on the forge |
| approver | The forge account, by numeric user id, whose review approves a request |

## The shape

One in-cluster Deployment per bridged claim. Its authority comes from two things no agent can produce: the approver's
review, read from the forge's API by numeric user id, and the volume's producer login, which only the bridge holds
once a seed is done. Nothing on the forge is trusted as an inbox.

- **Projection.** A ref watch on the home, with the producer login. When `root` moves, the bridge pushes one
  commit to the files branch, leased on its previous tip and never forced; a branch that moved under it raises an
  alarm and is not overwritten. The commit itself is built (`VolumeBridge::project`,
  [service](../../library/service.md#the-files-bridge)): the root's projected names under `path`, deterministic,
  trailers `Agentfs-Root` and `Agentfs-Volume-Id`, and on a landing the request's approved head as second parent.
- **Preview, approval and apply.** Built as a library ([the files bridge](../../library/bridge.md)): the base rule,
  the table against the root's head with no merge, the tip on `H`, the approval rule bound to the tree (owner,
  2026-12-23, Q1 A), the request's states, withdrawal, the `moved` count and re-queue with `--replace N`. Not built:
  the loop that drives them, which lives in `agentfs-service` over the four ports, so the binary only polls the
  forge and adapts it. It posts each preview and check as a Check Run created completed and never updated
  (`agentfs-bridge/preview`, `agentfs-bridge/check`), polls the forge every 60 s with conditional reads, holds a
  ref watch on the home for `root`, `inbox/*` and `rows/patches`, and submits one request at a time in the order of
  approval.
- **Checks, isolated.** The consumer's check runs on the check input P in a Job in a dedicated empty namespace: no
  network, no Secret, no service-account token, a gzip tar of P unpacked by a digest-pinned init container,
  admission policies binding the Job's and its Pods' shape, and a canary that fails every check while the
  namespace can reach the network. Its result is the container's termination message.
- **Landed is not live.** An optional live probe, an HTTP GET whose JSON names the version the workload loaded and
  whether its last reload succeeded, lets the bridge comment `live` or `landed, not live: <error>`. With no probe it
  says `landed; not confirmed live`.

## Settings and rights

- The installer passes the claim and its PV's name (read from the bound claim), the forge repository, the files
  branch and `path`, the approver's numeric user id, the check's image and command, and an optional live probe.
- The bridge's account gets a Role in the driver's namespace (`get` on `agentfs-producer-<pv>` and the CA ConfigMap,
  by `resourceNames`) and a ClusterRole (`get` on its one PV). A re-created claim binds a new PV, which the RBAC
  refuses; the bridge alerts (`AgentfsBridgeVolumeUnreadable`) until the installer pins the new name.
- **The files branch.** Every installation gives it a rule set that blocks every update, force push and delete, with a
  GitHub App made for that installation's bridge as its only bypass and no admin bypass.
- **The approver's credentials.** No installation gives the approver's token, or any other credential that can review
  as the approver, to the bridge, a check or any agent: whoever holds one could approve as the approver.

## Where each piece lives

| Piece | Where | Built |
|---|---|---|
| Values and ports, the request's machine, the volume side, the inbox push | `agentfs_contracts::bridge`, `agentfs-bridge`, `agentfs_service::bridge`, `agentfs_transport::inbox` | yes ([library](../../library/bridge.md)) |
| A domain-free Kubernetes client, extracted from `agentfs-csi`'s `kube.rs` | a crate `agentfs-kube`, rank `leaf` | no |
| The driver loop: every request's machine stepped from what the ports read, the actions carried out, the order of submits | `agentfs-service`, over the four ports | no |
| The bridge binary: the GitHub `Forge` (REST), the Job `Validator`, the canary; it only polls and adapts, every decision is the driver loop's | a crate `agentfs-bridge-kube`, rank `kubernetes`, run as `agentfs-bridge run --config FILE` | no |
| The Deployment (one replica, `Recreate`), the checks' namespace, its admission policies and deny-all NetworkPolicy, the Role and ClusterRole above, the forge token from the External Secrets Operator | a chart `charts/agentfs-bridge` | no |
| A fake forge with pulls, reviews, immutable Check Runs, suites and ETags | `ci/` | no |
| Metrics, alerts and a runbook | `deploy/alerts`, `docs/runbooks/files-bridge.md` | no |

The forge's merge button is not used. GitHub is the one adapter planned; others plug in behind the forge port.

## What it gives up

- **The bridge is trusted.** It holds the producer login and the only bypass of the files branch.
- **Self-approval.** The forge refuses an author's own approval, so the approver's own requests do not land through
  the bridge; the approver's own edits go through the workload.
- **Whether GitHub marks an App-made review is unproven.** The bridge reads the request's timeline for
  `performed_via_github_app`; a job against real GitHub must prove the field is set, and until then keeping the
  approver's credentials from every agent is the defence.
- **Steady writes.** A root that moves faster than a preview cycle never lands a request; the bridge alerts when one
  request is held `moved` three times in a row.

## Verification

A kind job in `f8.yml` against the fake forge, a test that the preview's tree is the landed tree, then a job against
real GitHub on a scratch repository.
