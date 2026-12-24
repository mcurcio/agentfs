# Runbook: the files bridge

The files bridge (`agentfs-bridge`, [bridge](../bridge.md)) turns approved
requests on a forge repository's files branch into live patches of one
volume, and shows the volume's saves on that branch. This page covers each
of its alerts and what an operator does by hand. The bridge keeps nothing
it cannot rebuild: its state directory is a cache of what the forge and the
volume hold, so restarting its pod is always safe.

Read what it is doing:

```sh
kubectl -n <release-namespace> logs deploy/<release> --tail=200
```

Every line starts `agentfs-bridge:`; a request's lines name it
(`request 12: ...`), and each alarm says `ALARM <name>`.

**The approver's credentials.** The approval binds to the approver's
account id, not to a person being present: whoever holds a token that can
review as the approver can land a request. Never give the approver's
personal tokens, or any credential that can review as that account, to the
bridge, a check, or any agent, and keep them out of every agent's reach.

## Approved, not landed

`AgentfsBridgeApprovedNotLanded`: an approved request has waited more than
15 minutes. In the log, find the request's last state:

- `submitted <tip> as patch <n>`, then nothing: the volume has not judged
  the patch. A live patch lands only while the volume's host serves, and
  waits behind an earlier patch the queue holds; read the volume's queue
  ([patch queue](patch-queue.md#a-live-patch-waiting)).
- the rule refusing again on the fresh read (`refused: ...`): the head, a
  review or the volume's root moved between the approval and the submit;
  the request goes back through its preview.
- nothing after the approval: the bridge submits one request at a time, in
  the order of approval; an earlier one is still in flight.

## Projection lag

`AgentfsBridgeProjectionLag`: the volume's root moved more than 10 minutes
ago and the files branch does not show it. The log names the failure
(`projection of <root>: ...` or `push of the projection of <root>: ...`).
A push refused because the branch moved is
[files branch diverged](#files-branch-diverged); a forge that cannot be
reached is [forge unreachable](#forge-unreachable). Requests based on an
older projection are refused until the branch shows the root.

## Moved repeatedly

`AgentfsBridgeMovedRepeatedly`: three or more of the bridge's patches in a
row were held `moved`: the volume's root moved between each preview and its
landing. The workload is saving faster than a request can land. Each held
request is re-queued with no new review when the files it touches did not
change, and refused when they did. Find what the workload writes so often
(`git log` of the volume's history); a file it rewrites on every save that
nobody reviews belongs in the claim's `exclude` annotation.

## Volume unreadable

`AgentfsBridgeVolumeUnreadable`: the bridge cannot read the volume's refs
on the git server, or its PersistentVolume. The log says which:

- `PV <name>: it is not bound to bridge.claim ...` or `... not found`: the
  claim was deleted and made again, so it is bound to a new PersistentVolume
  the bridge's ClusterRole does not name. Set `volume.pv` (and, if the
  volume's name changed, `volume.name`) to the new one and upgrade the
  release.
- a `403` or a refused login on the git server: the volume's producer login
  in `agentfs-home-<pv>` was rotated or revoked
  ([home server](home-server.md)); the bridge reads it at start, so
  restart its pod after a rotation.
- the server unreachable: the CSI chart's `server.networkPolicy.extraPeers`
  must admit the bridge's namespace.

## Forge unreachable

`AgentfsBridgeForgeUnreachable`: the forge's API refused or did not answer
the bridge's last poll. `agentfs.bridge.forge_reads` by `answer` says how:

- `refused` (401, 403): the installation token in the token Secret expired
  or lost its permissions. Whatever keeps it fresh (the External Secrets
  Operator's GitHub generator, say) has stopped; the bridge reads the file
  at every request, so a fixed Secret is picked up with no restart, once
  the kubelet refreshes the mount.
- `error`: the network, the forge's CA (`forge.caFile`), or a rate limit.
  Conditional reads that answer `304` cost no rate limit; a token rotation
  costs one full read of each resource.

Requests wait while the forge is unreachable; nothing is lost.

## Forge clock skew

`AgentfsBridgeForgeClockSkew`: the forge's `Date` header and the bridge's
node disagree by more than 10 seconds. The approval rule orders previews and
reviews by the forge's own times, so the skew does not change what lands;
but one of the two clocks is wrong. Check the node's time synchronisation
first.

## Files branch diverged

`AgentfsBridgeFilesBranchDiverged`: the files branch is not where the bridge
left it, so its projection's lease was refused. The bridge never forces the
branch. Only the bridge's App may push it: the branch's rule set must block
every update, force push and delete, with that App as its only bypass and
no admin bypass. Find who pushed (the forge's audit log, the branch's
history), restore the rule set, and have the repository's administrator move
the branch back to the bridge's last projection: the newest commit on the
branch with an `Agentfs-Root` trailer by the bridge's identity. Once the
branch is back there, the next projection lands on it. What the other push
added is not lost: it is still in the forge's history, and a change that
belongs in the volume goes through a request.

## Check sandbox open

`AgentfsBridgeCheckSandboxOpen`: the canary pod of the checks namespace
reached the network (`result="open"`), or could not run (`failed`). Every
check is refused until a canary finds the sandbox closed. The log says what
it reached (`the canary reached dns api-server ...`) or why it did not run.

- `open`: the deny-all NetworkPolicy of the checks namespace is gone or
  changed, or the cluster's network plugin does not enforce NetworkPolicy.
  Upgrade the release to restore it; the canary runs again whenever the
  namespace's policies or quota change.
- `failed`: the canary's Job could not run: its image (`check.tarImage`)
  cannot be pulled, the quota is full, or an admission policy refused it.
  `kubectl -n <checks-namespace> get events` says which.

A check that cannot run is not a failed check: the request waits.
