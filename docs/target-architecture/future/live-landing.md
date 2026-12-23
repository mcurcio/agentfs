# Live patches: landing a patch while a workload runs

**Proposed, not built.** This page proposes a patch that an integrator asks to land in a served volume now, and only
as a fast-forward of the root. The rules ledger (R19 to R19.4) and the landing model (`crates/agentfs-model`, rule 19)
hold its rules today; the engine, the CLI and the chart's git server do not. The commit that lands this slice deletes
this page, with the timing half of [landing approvals](landing-approvals.md), and moves the behaviour into the
library and operator docs. Its consumer on a forge is the [files bridge](files-bridge.md).

## What stands until then

Patches land only at mount, with nothing attached ([patches](../../patches.md)). An apply while a workload is
attached judges the queue and answers that the patches land at the next mount. Remote changes never enter a running
workload.

## Terms

| Term | Meaning here |
|---|---|
| root, head | The volume's main tree, and its latest commit |
| queue take | Taking one entry of a tree's queue ([git model](../git-model.md), §5 and §6): a landing or a sync. Never a home's line take |
| live patch | A patch whose tip carries the trailer `Agentfs-Land: live` |
| at-start patch | Any other patch: it lands only at a start, as today |
| `moved` | The new held verdict: a live patch whose parent was not the root's head when its queue take ran |

## The problem

A workload reads files from a volume and reloads them by itself when they change. An integrator has a change that was
checked against one root commit, and must reach the files without a restart and without a merge after the check: what
lands must be the tree that was checked. The workload's own saves are never lost.

## The rule

A live patch lands, whole, only into a root whose head is the patch's parent, as a fast-forward (R19). Its fork is
made at its parent (R18), which is then the head, so it is a fork made at the tree's head, which lands as a
fast-forward with no line judged ([patches](../../patches.md), "Landing a patch"; [trees](../../trees.md), "Takes").
If the head is anything else, the queue take holds it `moved`. This is a compare-and-swap on the root, like
`git push --force-with-lease`.

- **One step** (R19.1). The `moved` hold is one take record: the queue entry deleted, the fork ended, and the Patches
  row's verdict, naming the head it found. It writes no file and takes no lock, so an open file never holds it back. A
  take that found the head was the parent and waits for a write-open of its files stays waiting when the root moves
  meanwhile: the close wakes it, and that take holds it `moved`.
- **The expected root is the parent** (R19.2), read from the tip's trailer when the fork is made and kept in the fork's
  row as `fast_forward_only`. A fork a crash left open is judged again on the same terms. There is no separate
  expected commit.
- **Order** (R19.3). A run judges patches in number order. The live run stops at the first at-start patch it has not
  judged (`PatchWaiting reason=at_start`): later live patches wait behind it, with an alert. A live patch still queued
  at a start is judged there by the same rule.
- **The verdict in the take's own record** (R19.4), with the root's move or the hold. A crash finds a live patch in
  its inbox, in flight or judged, never part way.

The precondition lives in the queue take, in `agentfs-engine`. The referee never sees a live patch whose precondition
fails, and needs no judgement when it holds.

## How it lands while the workload writes

1. The producer pushes a live patch to `inbox/<n>`. The server's `post-receive` hook wakes every held ref watch of
   that repository (below).
2. The host runs the queue live while its cache is `serving`. In `leaving` or `fenced` it leaves the queue for the
   next start.
3. The patch's fork `patch/<n>/<tip>` is made at its parent. Its Apply step writes it. The fork has no view.
4. The queue take reads the root's head under the actor's lock, waits for history built through that point with the
   lock released, then decides: head equals the fork's base, a fast-forward; otherwise `moved`.
5. At its land, under the lock: a fast-forward whose head moved after the decision is refused (`HeadMoved`, built
   today) and decided again, which then finds `moved`. A write-open or a pending save of a file it writes holds it
   (`Held`), as for any landing (R9.1); the close wakes it.
6. Each outcome is one journal record, durable before any call sees it (principle 1): **landed** (the root's new head,
   the entry deleted, the fork ended, `PatchJudged landed` naming the root's commit) or **`moved`** (the entry
   deleted, the fork ended, `PatchJudged held moved` naming the head found; the root untouched).
7. The host's next stage carries the root and the row to the home in one atomic push. Nothing new is reachable
   through the mount (principle 2).

At-start patches keep their verdict in a row step after the take, as [patches](../../patches.md) describes. Nothing
reads the row during a start's run, so that window is harmless there.

| Verdict | When | Effect |
|---|---|---|
| held `moved` | a live patch whose parent was not the root's head when its queue take ran | held, nothing written, the queue goes on. Like every hold it is never judged again for its tip: the producer sends a new one with `--replace N` |

## What the workload sees

At one instant between two calls, every file of the patch changes at once, under its own name. No file is ever partly
written; a read after the queue take returns the new bytes. agentfs sends no inotify notice for a queue take, so a
consumer that reloads by itself compares content on a schedule of its own.

- **Readers between two reads.** A program that reads one file in several calls can see a queue take land between
  them.
- **Rename-over saves are outside the write-open guard.** An editor that writes a temporary file and renames it over
  the target holds no write-open on the target, so a take can land between the editor's last read and its rename.
  The rename is a later save, written over the patch's lines, so it wins; history keeps both commits. The integrator
  checks after the landing that the root still holds the patch's bytes.

## Rights

- `ProducerRights` gains `live`. The inbox's one judge refuses a live patch from a pusher without it
  (`agentfs: push refused: patch <n>: live: this login may not ask for live landing`).
- `serve-git`: `[agentfsPusher "<name>"]` gains `live = true`.
- The chart's git server gives `live` to a volume's producer login only when the claim carries
  `agentfs.mcurcio.github.io/live-patches: "true"`. Admission freezes it, like the rule annotations. CreateVolume
  writes it into the repository's config at `ensure`. Every other volume keeps "no live landing".
- **The producer Secret.** CreateVolume writes the producer login into its own Secret, `agentfs-producer-<pv>`, in the
  driver's namespace; `agentfs-home-<pv>` keeps the writer login alone. An integrator's account is given `get` on that
  one Secret by `resourceNames`.

## The ref watch

The host must hear that a live patch arrived. Git's smart HTTP has no way to wait for a ref change, so the server
answers a conditional request with a wait, from two existing HTTP standards: `If-None-Match` (RFC 9110) and
`Prefer: wait=<s>` (RFC 7240).

- `GET /watch/git/<install>/<id>.git` (the volume's writer logins, which its host holds) and
  `GET /watch/inbox/<install>/<id>.git` (its producer logins). nginx checks the login with the same `auth_basic` files
  as `/git/` and `/inbox/`.
- The answer is the repository's ref list, one `<oid> <ref>` per line, with an `ETag` of its digest. If the request's
  `If-None-Match` equals the current digest, the server holds the request until the refs change or the wait ends (at
  most 240 s, under nginx's proxy timeout), then answers `304`.
- It is served by the `admin` container, through nginx's `proxy_pass`, never through fcgiwrap: a held watch takes no
  git worker.
- The repository's `post-receive` hook (`agentfs server-hook post-receive`) runs after git has moved the refs and sends
  one notice over the admin socket. A failed notice never fails a push.
- The watch is level-triggered. Each re-arm compares the current digest, so a lost notice delays an answer by at most
  one wait, never forever. A dropped connection re-arms with the last digest, after a backoff.
- The host holds one watch per served volume whose repository allows live landing. A host whose patch remote is
  `none`, fed by `serve-git` into its own `inbox.git`, watches that directory with inotify. A plain remote such as
  GitHub offers no watch: a live patch there waits for the next start.

[Patch notices](integrator-hooks.md) go the other way, from a host to an integrator, and do not serve here: they fire
before the stage carries the verdict to the home, carry no root moves, and need a path from the hosts pod to each
integrator. The watch is the inbound half they lack.

## Where each piece lives

| Piece | Layer |
|---|---|
| The fast-forward-only rule and `HeadMoved` decided again | `agentfs-engine` (`tree_actor/takes.rs`); the referee is not changed |
| The `moved` hold and a live patch's `landed` verdict, each in its take's record | `agentfs-engine` (the take record), `agentfs-patches` (the verdict) |
| The trailer, the live run's order, the `live` right in `ProducerRights` | `agentfs-patches`, `agentfs-contracts` |
| `run_patches_live`: fetch the inbox, judge the queue on the staged volume | `agentfs-service`, on the take worker's queue; the CLI's `host` |
| `patch submit --live`; `serve-git`'s `live` | `agentfs-cli` |
| `patch diff --dir DIR --on REV`: what a directory and a root commit differ in, under the volume's rules | `agentfs-cli` |
| The `live` right, `post-receive`, the ref watch | the chart's git server (`server-hook`, the `admin` container, nginx) |
| `agentfs-producer-<pv>`, the `live-patches` annotation | `agentfs-csi`, the CSI chart's admission policies |

Telemetry: `agentfs.patch.live_waiting` (1 while a live patch waits behind an at-start patch), the log line
`tree PatchWaiting: patch=<n> behind=<m> reason=at_start`, the alert `AgentfsLivePatchWaiting`, and a count of
`moved` holds.

## What it gives up

- **Steady writes livelock a live patch.** Each `moved` hold costs the integrator a new check. A root that moves more
  often than that cycle never lands a live patch. agentfs reports `moved` counts; it does not solve it.
- **A start needs the home.** A remote-backed volume's pod start needs the home and the hosts pod; a running workload
  keeps serving and recording while either is down.
- **No live landing from a plain remote:** only the chart's git server and `serve-git` offer a watch.
- **No merge after the check, by design.** A live patch whose root moved is never merged onto the new head; the
  integrator checks again and replaces it.

## Verification

- **Model and ledger** (built): ledger R19 to R19.4; the model's live-patch call in a random run of its own
  (`random_interleavings_live_patches`), among the root's saves, opens, renames, fork landings, at-start patches and
  crashes; the invariant `expect_held`; the scenarios `r19_*`, three of them crash scenarios; planted bugs for each
  sub-rule ([MODEL.md](../../../crates/agentfs-model/MODEL.md), rule 19).
- **Still to build:** the home model's two cases (a live patch landed by a serving cache, its root and row on the line
  in one stage; one pushed while the cache is leaving, which waits for the next start); the Phase-1 replay of the live
  call on the library and real mounts; mount and kind tests; and the tracer, one kind job: a pod appends to a file on
  a remote-backed volume, a producer pod submits a live patch whose parent is the root's head, the host wakes from its
  watch and lands it, and the pod reads the new file with no restart, while a second patch with a stale parent is held
  `moved` and changes nothing.
