# Remote-backed volumes

**Slices 1 and 3 built; slice 2 proposed.** This page proposes CSI volumes whose durable home is a git remote, so
that a volume follows its pod to any node under normal Kubernetes procedures. Slice 1, a planned move, and slice 3,
delete and alarms, are built and described in [CSI](../../csi.md#15-remote-backed-volumes),
[remotes](../../remotes.md#homes), [telemetry](../../telemetry.md#metrics) and
[stuck-pushes](../../runbooks/stuck-pushes.md#homes); what remains here is the design of slice 2. The commit that lands the last of its slices deletes this page and moves the
behaviour into the library and operator docs. Rust sketches show surfaces only.

The owner's guidance is in `OWNER-GUIDANCE.md` ("Kubernetes and storage", 2026-12-06 and 2026-12-07). One of those
answers is a requirement: **a planned move ends only when the home holds every recorded change.** Everything else on
this page is a design choice.

## What stands until then

A node-homed CSI volume lives on the disk of the node that created it, and the PV's node affinity keeps its pods
there ([CSI](../../csi.md#11-where-volumes-live)). A remote-backed volume moves with its pod through a planned
move (slice 1). A node's death, a cache staged for another pod and settling orphan caches are not built: such a
start refuses with the decision it would take.

## 1. What it is

A **remote-backed volume** is a tree volume whose **home** is a git remote. A StorageClass names the home with the
parameter `homeRemote: <remote>`, where `<remote>` is a `[remote]` of the class's profile. The home holds the volume's
history under its prefix ([remotes](../../remotes.md#the-layout-on-a-remote)). A node holds a **cache**: a state
area laid out from the home wherever the pod lands, and removed once the home holds everything the cache recorded.
Without `homeRemote`, a class keeps today's node-homed volumes.

```
   pod P1 (source agentfs:<volume>)         pod P2, after the move
        │ view                                    │ view
 ┌──────▼─────────────── node A ┐        ┌────────▼────────────── node B ┐
 │ host; cache staged for P1    │        │ host; no cache: lay out at    │
 │ journal ─▶ history ─▶ push   │        │ the home's tips, stage, serve │
 └─────────────┬────────────────┘        └──────▲─────────────┬──────────┘
  1 drain, push│until settled       3 fetch     │             │ 4 VolumeStaged pushed,
  2 cache gone ▼                    (depth 1)   │             ▼   each ref leased
 ┌───────────────────────────────────────────────────────────────────┐
 │ HOME: any remote whose receive-pack advertises `atomic`           │
 │ refs/agentfs/<volume>/v0/{root, rows/*, collisions/*}, notes      │
 └───────────────────────────────────────────────────────────────────┘
   the profile's other remotes stay mirrors, as today
```

| Term | Meaning |
|---|---|
| home | the one remote a remote-backed volume is created on, starts from and settles on |
| cache | a node's state area of a remote-backed volume; it never wins over the home |
| settled | the home holds every carried ref's value, at its own name or as its diverged save |

## 2. Create, move and start

**Create.** CreateVolume, on the node the provisioner picked, makes the volume and pushes its Root commit and rows
to the home, all refs created together. The record of the create is the home, never the node's `csi.json`. The
volume name holds `{pvName}`, which is never reused, so a prefix already on the home that carries that name is this
claim's: a retry on any node adopts its id and succeeds. CreateVolume answers the volume id in the PV's volume
context and **no topology**, so the PV names no node. It fails (`FailedPrecondition`) when the home is unreachable,
when it does not advertise `atomic`, and for any access mode but ReadWriteOncePod or a fork class.

**A planned move** (a drain, a deleted pod, a rollout):

1. NodeUnpublish on A: the host drains the volume as today. It then pushes until the home is settled through its
   last record, `VolumeReleased` included, with no grace deadline. The node's published record is marked `leaving`
   and kept until then. Every NodeUnpublish of a `leaving` record answers `Aborted`, a retry after a plugin restart
   included. A restarted plugin starts a host with no view for each `leaving` record, to finish the push.
2. The host exits, then the record and the cache are removed, and NodeUnpublish answers OK. Until then P1 stays
   `Terminating`, and ReadWriteOncePod keeps P2 off the claim.
3. NodePublish of P2 on B: the host fetches the tips of every live ref under the prefix at depth 1, checks the id,
   and lays the state area out at root's tip. Every counter the journal hands out (events, opens, forks, clients)
   continues past the highest those tips carry.
4. It records `VolumeStaged` with P2's pod id and pushes it. Then it serves.

**Every start** of a remote-backed volume decides from the cache and the home:

| Cache | Home | Decision |
|---|---|---|
| staged for this pod's id | not asked | serve the cache: a host crash, or a plugin restart. ReadWriteOncePod means the same pod is on no other node |
| any other cache | the volume row's tip is the cache's own `VolumeStaged` (the line is still this cache's) | push the cache's tail, then serve the cache: a graceful node shutdown or a reboot, which gives the pod a new id |
| any other cache | another start holds the line | push the cache's tail as diverged saves, remove the cache, lay out |
| none | the prefix carries the id | lay out |
| any | unreachable; no prefix for the id; another id; root saved as diverged by the current holder | wait: NodePublish answers `Unavailable`, and the kubelet retries. A home that shows no prefix is lost or misconfigured: a start never creates |

At its own start, a node plugin settles each cache that no published record names (a node back from the dead) by the
same table, then removes it.

## 3. One atomic push per attempt

Each attempt sends every carried ref of the volume in **one atomic push**. Each ref carries the old value the remote
advertised in that connection, and the server applies all of them or none. The volume row, `rows/volume`, is in
every attempt, and every start moves it.

- **A start elsewhere refuses a holder whole.** Once B's `VolumeStaged` is on the home, A's next attempt finds
  `rows/volume` off its history, and nothing of that attempt lands. Its second push sends every ref only as a
  diverged save, `diverged/<ref>/<found>`, where `<found>` is the volume row's value for every ref. A stays recording
  and serving its pod, and logs `PushDiverged` as today. One fenced start costs one set of saves, not a new set per
  attempt.
- **Settled counts saves.** A ref whose value is on the home as its save is settled, so a ref that stays diverged
  never holds a stop.
- **The push.** libgit2 never asks for the `atomic` capability: in libgit2 1.9.7, the version `Cargo.lock` pins, a
  push's first command line requests only `report-status`, `push-options` and `side-band-64k`. So the home's push
  runs the `git` program, `--atomic` with explicit refspecs and no force; the slice records the choice under
  [technology choices](../../architecture.md#technology-choices). `git receive-pack` advertises `atomic` unless
  `receive.advertiseAtomic` is false, so the chart's git server (`git http-backend`) qualifies. Mirrors keep their
  libgit2 push.

Slice 1 built these interfaces; the library pages are their home:
[domains](../../library/domains.md#replication) (`Home`, `HomeSeen`, `Floors`, `Mirror::settle` and `settled`,
`decide_start`, `StartFor`, `StartStep`, `Volume::stage_for`), [service](../../library/service.md#mirrors)
(`init_on_home`, `start_from_home`, `stop_settled`), [transport](../../library/transport.md#homes) (`HomeRemote`) and
[engine](../../library/engine.md#the-domains-store) (`Cache::lay_out`, `facts`). They differ from the first sketch:
settlement is Replication's (`settles`, `Mirror::settled`), not the `Home` port's; `fetch_tips(into)` answers
`HomeSeen`; a start first answers `StartStep::AskHome`; `StartFor::Leaving` starts a planned stop again; and
`VolumeSpec` is unchanged (a home is the launcher's argument, its id the claim's).

Volume's `decide_start` is pure, over the cache's row and the home's tips. Replication's `judge` gains one rule: a
stopped volume row diverges the whole attempt.

## 4. Hard cases

| Case | What happens |
|---|---|
| **Node death** | Kubernetes' procedure, the `node.kubernetes.io/out-of-service` taint or a forced pod delete, frees the claim. P2 lays out at the last settled push. A's tail is lost from the line, and becomes diverged saves if A returns |
| **A zombie push in flight** | A push A negotiated before B's `VolumeStaged` landed can still land after it, root included. B's first push then finds root diverged: B saves root as `diverged/root/<found>`, keeps recording, raises the alarm, and the next start waits for an operator ([divergence](../../runbooks/divergence.md)). Kubernetes requires the node to be shut down before the taint, so this needs that rule broken and a push under way |
| **Home unreachable** | At a start with a cache staged for this pod: serve, and push when it returns. Otherwise: wait. At a planned stop: the pod stays `Terminating` (the requirement) |
| **Home on the drained node** | The home must move too: the chart's server needs network storage, never node-local and never agentfs. Drained, it is rescheduled, and the agentfs pods' stops settle once it serves again |
| **Database groups** | Laid out whole at the last pushed point. A planned stop's last step is the stop's point |
| **What any move loses** | What history never holds: the untracked area, file times and node numbers. A profile that excludes nothing loses only SQLite's `-shm` and a nested repository's lock and temporary files |
| **Patch inbox** | On the patch remote, fetched again into `<state>/inbox.git` at each start. Name the home as the patch remote |
| **Forks** | Refused for a remote-backed source (`forks of remote-backed volumes are not built`): a fork claim pins its pod to its source's node, and a live fork view holds the source's stop |
| **Deleting a claim** | No node holds anything after a settled stop. DeleteVolume removes nothing and logs `kept on <remote>`. In `--node-deployment` mode every node's provisioner may call it for a PV with no affinity (external-provisioner's delete check), so it does nothing and answers success |

## 5. What recorded means

A change is durable on the node as [trees](../../trees.md#recording-and-durability) says, and **durable beyond the
node** once the home is settled through it. A planned move loses no recorded change. A node's death loses what the
home did not hold. [Guarantees](../../guarantees.md#tree-views) gains this, and the list of what any move loses. The
provisioner's admission policy admits this driver's PVs with no node affinity: a compromised node can create or
delete them, but not their history.

## 6. A disk home, later

The owner also wants volumes whose state lives on a disk attached where the pod lands. In the domain it is a third
`VolumeHome`: the start serves the disk's state area, and settled means durable and unmounted. Its CSI shape is
different: the attach step (ControllerPublish, an external-attacher and a controller Deployment) fences the second
node, and NodeStage mounts the disk. It is not designed here.

## 7. Slices

Each lands green. Slices 2 and 3 touch disjoint files, so they can run at the same time after the tracer.

| Slice | Delivers | Files | Proof |
|---|---|---|---|
| 1. Tracer: a planned move (**built**; its proof is `ci/e2e-csi-home.sh`, a job of its own in f8, not `ci/e2e-csi-move.sh`) | `homeRemote`; create on the home; the atomic push; depth-1 lay-out with floors; the `ServeCache`, `LayOut` and `Wait` starts; the `leaving` record; cache removal | `agentfs-contracts` (`volume.rs`, `replication.rs`), `agentfs-volume`, `agentfs-replication`, `agentfs-transport`, `agentfs-engine` (lay-out at a commit), `agentfs-service`, `agentfs-cli`, `agentfs-csi`, `deploy/csi`, the chart, `ci/e2e-csi-move.sh`, `csi.md`, `remotes.md`, `trees.md`, `guarantees.md`, `moving.md` | the f8 job: files and a SQLite database written; worker 1 drained; P2 on worker 2 reads them and `integrity_check` passes; root on the git server is one line whose saves carry both nodes; worker 1's directory gone; `kill -9` of the host serves the same pod's cache |
| 2. Node death (**built**; its proof is `ci/e2e-csi-node-death.sh`, a job of its own in f8) | `PushTailThenServe`, `SaveTailThenLayOut`, the whole-attempt rule, settling orphan caches at plugin start | `agentfs-volume` (`decide_start`), `agentfs-replication` (`judge`), `agentfs-csi` (`supervisor.rs`), a new `ci/e2e-csi-node-death.sh`, `divergence.md` | kind: stop worker 1's kubelet while P1 writes; taint it out of service; P2 serves on worker 2; worker 1's pushes land only as saves; worker 1 restarted: its tail saved, its cache removed |
| 3. Delete and alarms (**built**; the volume's CSI id `<pv>.home-<remote>` lets every node refuse a fork and keep a deleted volume by its id alone) | DeleteVolume's no-op; an unsettled-age gauge and `AgentfsHomeUnsettled` | `agentfs-csi` (`controller.rs`), `agentfs-service` telemetry, `deploy/alerts`, `telemetry.md`, `stuck-pushes.md` | the alerts workflow; kind: a claim deleted, its prefix still on the server |

## 8. Costs and what is untested

1. **A drain waits on the home.** For as long as the home is down, or until an operator forces it and accepts the
   loss.
2. **Two push paths.** The home runs `git`, the mirrors libgit2. `git` needs the volume's credentials, proxy and SSH
   host keys handed to it, and its errors classified as the transport's are.
3. **A remote without `atomic`** cannot be a home: CreateVolume refuses it. A home that stops advertising it fails
   every push of a served volume, which keeps recording but cannot settle or move.
4. **Start time** is the fetch of the tips' trees, about the volume's size. Not measured.
5. **Untested:** GitHub's, GitLab's and Gitea's `atomic` (documented, not run); a push from a depth-1 cache; kind
   with a stopped kubelet; the no-op DeleteVolume on every node (read in external-provisioner's source, not run).

## Where it meets the existing code

- `agentfs-csi`: the parameter parser, CreateVolume (a push, idempotent on the home), the topology, NodeUnpublish's
  published record (removed today before the host has stopped), the admission policy and the fork-class refusal.
- `agentfs-replication`: `judge` today sends every unstopped ref in its second push. Under the whole-attempt rule a
  diverged volume row sends only saves.
- [Volume](../domains/volume.md): its start line was designed for moves as new volumes (2026-10-16). For moves it
  is replaced: a moved volume continues its own line, and "the release waits for settlement" becomes "the host's exit
  waits", so `VolumeReleased` travels with the last push.
