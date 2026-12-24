# The files bridge

The files bridge shows one volume's files on a forge as a branch, the
**files branch**, and lands a pull request on that branch as a [live
patch](patches.md#live-patches) of the volume once the configured approver
has approved that exact change and the consumer's own check has passed it.
The workload keeps writing its files the whole time, and none of its saves
is lost. It runs in a cluster as `agentfs-bridge`, one Deployment per
bridged volume, installed by `charts/agentfs-bridge`
([chart README](../charts/agentfs-bridge/README.md)).

Its library (the values and ports, the request's machine, the approval and
base rules, the volume side, the inbox push) is described in
[the library: the files bridge](library/bridge.md). This page covers the
running bridge: what it reads and writes, its rights, its checks, and what
it gives up.

The workload carries no agentfs logic: it sees its files change and reloads
them. It may offer a check, an image that validates its files, which the
bridge runs; the image knows nothing of agentfs.

## Terms

| Term | Meaning here |
|---|---|
| files branch | The forge branch the bridge writes: the volume's projected files under `forge.path` |
| projection | One commit the bridge writes to the files branch: the root's projected files at one root commit ([library](library/bridge.md#terms)) |
| request | A pull request on the forge whose base is the files branch |
| approver | The forge account, by numeric id, whose approval lands a request |
| preview | The bridge's dry run of a request on the volume's root, posted as a Check Run |
| check | The consumer's image run on a request's files, posted as a Check Run |

## The loop

The bridge is one process with one loop (`agentfs_service::bridge::driver`,
[service](library/service.md#the-files-bridges-loop)). Each cycle it reads
the volume's refs (`root`, `inbox/*`, `rows/patches`) from the git server
with the volume's producer login, and every 60 seconds it reads the forge:
the open requests on the files branch, each one's reviews, and the files
branch's tip. Between polls it waits on the volume's ref watch, so a root
move is projected at once. There is no inbound endpoint.

For each request it steps the request's machine ([one request's
states](library/bridge.md#one-requests-states)) and carries out what the
machine asks:

1. **Preview.** The request's patch tip is built from history objects only
   and its diff posted as the Check Run `agentfs-bridge/preview`, created
   completed with the conclusion `neutral` and never updated. A refused
   request gets a comment naming why ("rebase onto the files branch", ...).
2. **Check.** The consumer's check runs on the request's check input
   ([checks](#checks-isolated)); its result is the Check Run
   `agentfs-bridge/check`, `success` or `failure`, with the check's message.
   A check runs once per input.
3. **Approval.** The approval rule ([approval](library/bridge.md#approval))
   reads the approver's latest review against the previews posted on the
   head, with the forge's own times.
4. **Submit.** One request at a time, in the order of approval: the rule is
   judged again on a fresh read, then the tip is pushed to the volume's
   inbox as a live patch.
5. **Verdict.** The volume's verdict is read from `rows/patches`. A landing
   is projected with the request's approved head as the projection's second
   parent, which the forge reads as the request merged. A patch held
   `moved` is re-queued; any other outcome is commented on the request.
6. **Withdrawal.** A request closed, retargeted, or whose head or approval
   changed after its submit is withdrawn with a leased skip of its patch.

Every root move is projected onto the files branch, leased on the branch's
last tip and never forced. Nothing is kept but what the forge and the volume
show: a restart steps each request again from the start, and every write is
deduplicated by its key (a preview by its key, a check by its input, a tip
by its id) or leased.

## The forge

GitHub is the one forge built (`forge.kind = github`), github.com or a GitHub
Enterprise Server (`forge.url`). The bridge acts as a GitHub App made for
that installation, with an installation token for the one repository:
`contents: write`, `pull_requests: write`, `checks: write` and
`metadata: read`. It reads the token from `forge.tokenFile` at every request,
so something else keeps it fresh (the External Secrets Operator's GitHub
generator, say). Every read carries the last answer's ETag, and a `304`
costs no rate limit; ETags vary with the token, so a rotation costs one full
read of each resource.

At start it reads the App (`forge.app`): its id names the bridge's own
check suites, and its bot account the bridge's own reviews, which never
count. The files branch is fetched and pushed with `git`, through a
credential helper that reads the token file.

**The files branch** must be protected by a rule set that blocks every
update, force push and delete, with the bridge's App as its only bypass and
no admin bypass.

## The volume

The bridge bridges one volume homed on the CSI chart's git server
(`homeRemote: agentfs-server`, [csi](csi.md#15-remote-backed-volumes)) whose
claim carries the live-patches annotation. At start it reads the volume's
PersistentVolume, by name (`bridge.pv`): it must be bound to `bridge.claim`
and name `bridge.volume`, and its claim's rules decide which names project.
It reads the volume's producer login from `agentfs-home-<pv>` and the
server's CA from `agentfs-git-server-ca` in the driver's namespace. A
re-created claim binds a new PersistentVolume, which the bridge refuses
until the installer names it.

## Checks, isolated

Each check is a Job in the checks namespace (`check.namespace`), which the
chart makes and keeps empty: restricted Pod Security, a deny-all
NetworkPolicy both ways, a quota, a LimitRange, no Secret, and the account
`agentfs-check` with no token.

- **Input.** The check input, as the files branch holds it, is a gzip tar
  in one ConfigMap `agentfs-check-<input>`, owned by its Job. Over
  `check.maxBytes` compressed (default 900 KiB), the check fails as "too
  large to check" without running.
- **The pod.** An init container of `check.tarImage` (busybox, by digest)
  unpacks the archive into an emptyDir; the container of `check.image` (by
  digest) gets it read-only at `check.mountPath` and runs `check.command`.
  Symlinks and modes survive. Both run as `check.runAsUser` (not root),
  with every capability dropped: an image that needs root cannot be a check
  image. No agentfs code runs in the pod.
- **Result.** The image writes its message to `/dev/termination-log` (4096
  bytes at most); with `FallbackToLogsOnError`, a crash reports its log's
  tail. Exit 0 passes. A timeout (`check.timeout`) fails. The bridge reads
  the pod's status, never its log.
- **Admission.** Two ValidatingAdmissionPolicies, both failing closed on
  `CREATE` and `UPDATE` of pods, their ephemeral containers, jobs and
  configmaps in the checks namespace: one, keyed on the bridge's account,
  admits only Jobs and ConfigMaps of a check's shape and no Pod; the other
  admits only Pods of a check's shape (the two images, a Job owner, its
  ConfigMap and an emptyDir). ValidatingAdmissionPolicy needs Kubernetes
  1.30.
- **Canary.** At start, and whenever the namespace's NetworkPolicies or
  quota change, the bridge runs a canary Job of the same shape whose init
  container tries DNS, the API server, the git server, the node's kubelet
  and SSH ports and the metadata address. If any answers, every check is
  refused and `AgentfsBridgeCheckSandboxOpen` fires. The checks namespace's
  deny-all must also cover pod-to-host egress (the API server, the node's
  DNS and kubelet), from a pod's first packet, or every check is refused:
  kind's kindnet admits a new pod's first second or so of traffic, so the
  `e2e-bridge` job runs on Calico.

## Rights

The bridge's ServiceAccount gets:

- in the driver's namespace, `get` on `agentfs-home-<pv>` and
  `agentfs-git-server-ca`, by name;
- in the checks namespace, Jobs and ConfigMaps `create`, `get`, `watch` and
  `delete`; Pods `get` and `watch`; NetworkPolicies and ResourceQuotas
  `watch`;
- `get` on its one PersistentVolume.

No `pods/log`, nothing in the claim's namespace, and no Pod creation. The
bridge holds the producer login, the App's token and its own account's
token: no writer login and no approver credential. The CSI chart's
`server.networkPolicy.extraPeers` must admit the bridge's namespace.

The approval binds to the approver's account id, not to a person being
present: the approver's personal tokens must never be reachable by agents
([runbook](runbooks/files-bridge.md)).

## Settings

Every key is in [configuration](configuration.md#the-files-bridge-agentfs-bridge);
the chart's values name the same settings. One replica runs, replaced whole
(`Recreate`), with no lease: every write is a compare-and-swap or
deduplicated.

## What it gives up

- **The bridge is trusted.** It holds the producer login and the only bypass
  of the files branch.
- **Self-approval.** The forge refuses an author's own approval, so the
  approver's own requests do not land through the bridge; the approver's own
  edits go through the workload.
- **App-made reviews.** A review counts only if neither its author is a bot
  nor GitHub marks it `performed_via_github_app`. That GitHub sets the field
  on a review an App makes for a user is not yet proven against real GitHub;
  until it is, keeping the approver's credentials from every agent is the
  defence.
- **The forge's times.** The rule orders previews and reviews by the times
  the forge sets on them (`started_at`, `submitted_at`). That GitHub sets a
  Check Run's `started_at` itself, and keeps it, is not yet proven against
  real GitHub.
- **Steady writes.** A root that moves faster than a preview cycle never
  lands a request; the bridge alerts when its patches are held `moved` three
  times in a row.
- **Reports are comments.** An outcome is a comment on the request; a
  restart may repeat the last one.
- **Landed is not live.** The bridge reports a landing, not whether the
  workload loaded it.

## Tests

The machine, the rules and the loop run against fakes of their ports in
their unit tests (`crates/agentfs-bridge`,
`crates/agentfs-service/src/bridge/driver/tests.rs`); the volume side
against a real volume (`crates/agentfs-service/tests/bridge.rs`). The `f8`
workflow's `e2e-bridge` job (`ci/e2e-bridge.sh`) runs the chart on kind,
with Calico as its network plugin (`ci/kind-calico.sh`), against a fake GitHub (`ci/fake-github.py`, with immutable Check Runs,
suites, server-set `started_at` and ETags): a save projected; a request
landed live, read by the pod, merged, its files on the branch; approvals by
the author, the bridge, an App and another user refused; a check that fails,
a set too large to check and a symlink checked; and the canary finding the
sandbox open without its NetworkPolicy. A review after two differing
previews, saves around a request, withdrawals, a kill after a submit,
stacked requests and the run bound are checked by the unit tests only.
