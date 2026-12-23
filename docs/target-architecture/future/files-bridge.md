# The files bridge: a volume's files as pull requests

**Proposed, not built.** This page proposes a service between one volume and a repository on a forge: it shows the
volume's root as a branch, and lands a reviewed pull request as a [live patch](live-landing.md). The commit that
lands this slice deletes this page and moves the behaviour into the library and operator docs.

## What stands until then

A producer pushes patches to a volume's inbox with its producer login; nothing on a forge reaches a volume. A forge
mirror of a volume is read-only history ([remotes](../../remotes.md)).

## The problem

A consumer's files live on an agentfs volume, changed by two writers: the workload itself, live, and agents, by
request. An agent's change must reach the files only after the configured approver's review of that exact change,
only if the files it produces pass the consumer's own check, and with no outage. The workload's saves are never lost.

## Terms

| Term | Meaning here |
|---|---|
| files branch | The forge branch the bridge writes: the volume's files under a configured `path` |
| projection | One commit the bridge writes to the files branch: the root's files under `path` at one root commit |
| preview | The bridge's dry run of a request on the home's current root, in a scratch state area |
| request | A pull request on the forge |
| approver | The forge account, by numeric user id, whose review approves a request |

## The shape

One in-cluster Deployment per bridged claim. Its authority comes from two things no agent can produce: the approver's
review, read from the forge's API by numeric user id, and the volume's producer login, which only the bridge holds
once a seed is done. Nothing on the forge is trusted as an inbox.

- **Projection.** A ref watch on the home, with the producer login. When `root` moves, the bridge pushes one
  fast-forward commit to the files branch: the root's files under `path`, the rest of the branch kept, trailers
  `Agentfs-Root` and `Agentfs-Volume-Id`. Database members, empty directories and modes other than the execute bit are
  left out.
- **Preview.** A request must target the files branch. Its base is the newest projection on the branch's
  first-parent chain that its head reaches; its change is the net change from that base to its head, and any path
  outside `path` refuses it. The bridge lays a scratch state area out at the home's current root `H`, makes a fork at
  the base's root and lands the change into `H` through the same entry point a host uses: the referee judges it
  there, and a collision refuses the request, naming the lines. The result is one tree, `R`. The consumer's check runs
  on `R` in a pod with no token and no network. The bridge posts a commit status and a comment with the diff from `H`
  to `R`, and records the preview (request, head commit, `H`, `R`) in its own state, never reading its comments back.
  When `root` moves, every open request is previewed again.
- **Approval binds to the tree** (owner, 2026-12-23, Q1 A). Among the approver's reviews of the request, the latest
  that is not a comment must be `APPROVED`, not dismissed, with `commit_id` equal to the request's head. Everything
  after uses that `commit_id`, fetched by id, never the branch name. A request lands with no new review only if every
  file it touches has the same bytes before and after as in the preview reviewed. A review the forge shows as made by
  an App acting for the approver is refused.
- **Apply.** With an approval and a passing check of `R` on `H`, the bridge squashes `R` onto `H` (one commit, parent
  `H`, trailer `Agentfs-Land: live`), submits it to the inbox (`patch submit --live`), and holds a ref watch until the
  row names the patch.
  - **Landed:** for each file the patch touches it compares the root's bytes with `R`'s. All equal: it projects the
    landed root with the approved `commit_id` as second parent, so the forge shows the request merged. Any differs (a
    later save, such as an editor's rename-over): it still projects, comments naming each file, the commit that
    changed it and its writer, and counts it.
  - **Held `moved`:** it previews again on the new root `H'`, giving `R'`, and replaces the patch (`--replace N`) with
    no new review only if the approval rule allows it and the check passes on `R'`; otherwise it comments and waits
    for a fresh review.
  - **Held for any other reason,** or `PatchWaiting reason=at_start`: it comments and alerts.

  Requests apply one at a time.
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

| Piece | Where |
|---|---|
| Projection, preview, the forge port, the GitHub adapter | a crate `agentfs-bridge`, run by `agentfs bridge run` |
| The Deployment, a Lease for one active replica, the check pods' Role, admission policy and deny-all NetworkPolicy, the Role and ClusterRole above, the producer label, the forge token from the External Secrets Operator | a chart `charts/agentfs-bridge` |
| A fake forge with pulls, reviews, timelines, comments, statuses and branch refs | `ci/git-http-server.sh` |
| Metrics (the oldest approved request not landed, the projection's lag, `moved` holds, failed checks, landed-overwritten, landed-not-live), alerts and a runbook | `deploy/alerts`, `docs/runbooks/files-bridge.md` |

The forge's merge button is not used. GitHub is the one adapter built; others plug in behind the forge port.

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
