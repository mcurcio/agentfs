# Remote-backed volumes: the home traces replayed on the service

**Design of the one slice of the remote-backed rework that is not built, S10.** The rest of the rework is built,
and its behaviour is in [remotes](../../remotes.md#homes) (Rule L, the one pending, what the protocol holds),
[csi](../../csi.md#15-remote-backed-volumes) (the phase record, the kept cache, the chart's git server as a full
remote, the identity record), [the transport](../../library/transport.md) (one transport, and the facts of git
it rests on), [home-server](../../runbooks/home-server.md) and the [rules ledger](../rules-ledger.md#14-homes)
(H1 to H4). This page keeps only S10's rows. The owner approved the rework and its slice plan on 2026-12-09
("Approved"; [OWNER-GUIDANCE.md](../../../OWNER-GUIDANCE.md)). The commit that lands S10 deletes this page and
moves its verification into [csi](../../csi.md#13-how-it-is-tested).

## What S10 adds

| Layer | What | Where |
|---|---|---|
| Conformance | the home model's traces replayed on the real service and transport | `agentfs-conformance` |
| Pausing home | a front that holds a push and its reply, so a lost reply is a real one | the test crate `agentfs-test-home` |

| Slice | Owns | Done when | Status |
|---|---|---|---|
| **S10 conformance** | `agentfs-conformance`'s home replay; the model's `home::run`; `agentfs-test-home`'s held front; the planted corpus's `bytes_point_after` re-anchored | the model's regression seeds replayed on the service and `TestHome`, each to its end or a power cut that lost records; no stale anchor in the planted corpus | not built; page frozen |

**The model's world** (built, `crates/agentfs-model/src/home.rs`): a bare home, N nodes with caches and phase
records, two mirrors, a producer, and Kubernetes' attach-detach (one attachment per handle, detach after an OK
unpublish, forced detach only of an unhealthy node, plugin restarts). Pushes are the real `git` program to a local
path, each split into Send and Apply so any action runs between; Lose drops the reply. Actions: Publish, Record,
Build, Attempt, MirrorAttempt, Unpublish, PluginRestart, Crash, PowerCut, Die, Return, ForcedDetach,
OperatorWrite, ProducerPush, HomeDown, HomeUp.

**Frozen pages.** A frozen page is the exact surface a slice introduces or changes, its owned files, its tests
with the mutation that turns each red, and its land command. An implementer who finds a frozen signature wrong
appends to `.claude/errata.md` and stops: the change comes back through an erratum, never a local edit. Private
items, test helpers and the bodies are the implementer's.

### S10: the home traces replayed on the service

Runs after S8, alone. **Owns:** `crates/agentfs-model` (`src/home.rs`, `tests/home.rs`,
`planted/corpus.toml`); `crates/agentfs-conformance` (`src/home.rs`, `tests/home.rs`); `crates/agentfs-test-home/src/lib.rs`
(the held front). Re-cut 2026-12-09 from the S10 erratum: a power cut that lost nothing is replayed as a crash, and
the replay's home is reached through a front that holds each push and its reply, so a Lose is a real lost reply.

```rust
// agentfs_model::home
pub fn run(seed: u64, record: &mut dyn FnMut(&Action, &HomeWorld)) -> Result<(), check::Violation>;
                                                         // the random run of tests/home.rs, moved here, each step
                                                         // and each step of its fair finish handed to `record`
                                                         // with the world after it
pub const REGRESSION: &[u64];                            // moved from tests/home.rs
pub const STEPS: usize;                                  // moved from tests/home.rs
impl HomeWorld {
    pub fn line(&self) -> Option<(&'static str, Option<String>)>;  // the line's kind and hold
    pub fn lost(&self) -> u32;               // records the last step's PowerCut dropped unbuilt; 0 after any other step
    pub fn pod(&self) -> Option<&str>;       // the attachment's pod
    pub fn pending(&self, node: NodeId) -> bool;  // its record holds a pending write
    pub fn taken(&self, node: NodeId) -> bool;    // its lay-out has landed its take
    pub fn saved(&self, node: NodeId) -> bool;    // its fenced cache has saved what the home lacks
    pub fn flights(&self, node: NodeId) -> usize; // its pushes sent and not yet applied
    pub fn waiting(&self, node: NodeId) -> bool;  // its host awaits a push's reply
}
// agentfs_test_home (committed)
impl TestHome {
    pub fn held_front(&self, on_push: impl Fn(HeldPush) + Send + Sync + 'static) -> io::Result<HeldFront>;
}
pub struct HeldFront;                                    // url(); dropped, it stops as an HttpHome does
pub struct HeldPush;                                     // one receive-pack request, held unsent at the front
impl HeldPush {
    pub fn apply(&mut self) -> io::Result<()>;           // sent to the home, its answer read and held; once
    pub fn lose(&mut self);                              // the client's connection closed now; unapplied, the
                                                         // request still applies at `apply`, its answer dropped
    pub fn deliver(self) -> io::Result<()>;              // applied if not yet, the answer written, the connection closed
}
// agentfs_conformance::home (committed)
pub enum Scope { Replayed, Outside(&'static str) }
pub fn scope(action: &Action, after: &HomeWorld) -> Scope;  // a PowerCut with after.lost() > 0 is
                                                         // Outside("power-loss job"); every other action Replayed
pub struct Disagreement { pub step: usize, pub action: Action, pub detail: String }
pub struct HomeReplay;                                   // new(nodes), step(action, after), agrees(world)
pub struct Replayed { pub steps: usize, pub ended_at: Option<usize> }
pub fn replay_seed(seed: u64) -> Result<Replayed, Disagreement>;
```

**The power cut.** The model's PowerCut drops the records not built, then restarts the host as a Crash does
(`HomeWorld::step`): with every record built, the two steps are the same step. `lost()` says which it was, read on
the world after the step that `run` hands `record`. A PowerCut that lost nothing is replayed as a Crash; one that lost
records needs the page cache dropped, which one process cannot do, and ends that trace's replay, counted. Records
are made only while a node serves, so every power cut before a seed's first serving step lost nothing. On the
regression seeds, only seeds 5 and 13 reach a power cut that loses records, at steps 32 and 21, after their first
serving steps at 23 and 7 (probed on the S10 attempt, `wip/s10`).

**The held front.** The model's push is a Send at Attempt and an Apply later; Lose drops the host's wait, at once,
whether the push has applied or not (`host.waiting` or `host.reply`), and the push still applies at its Apply. On a
`file://` home the push's `receive-pack` is the client's child and holds its standard error, so the host hears
nothing until the hook lets it go (probed: a killed `git push` held in `pre-receive` keeps its caller's read of
standard error open until the release). So each node's host reaches the home through its own `HeldFront` over the
one `TestHome`, an HTTP front built on the same `git http-backend` runner as `TestHome::http`, and the front is the
network: a receive-pack request waits there unsent until `apply`; its answer waits until `deliver`; `lose` closes the
client's connection, which ends the host's `git push` at once (probed: an HTTP push whose connection closed while the
home held it returns at once; the home applied it on release). Fetches, the push's advertisement and a receive-pack
request whose body is a lone flush packet (git's probe before a large pack) are served at once. No `pre-receive` hook
is used, so no push passes a hook being re-armed.

Contract points:

- Each node is a cache root with its own `HomeHost`, driven by a loop that does its `HostWork` as the service's test
  loop does. Each host, and each opening again, is minted its launcher and its `PublishCap` by the replay, its own
  composition root (`HomeHost::open` takes the capability by value).
- `step(action, after)` makes `action` and waits, on the hosts' wakes and the fronts' pushes, never a timer, until
  the real side shows what `after` shows or a deadline fails the step: an Attempt hands its node's held wakes to its
  host until the node's record shows `after`'s and the pushes its front holds are `after`'s flights of that node.
  `agrees(after)` then compares, and only compares.
- A push reaching node `n`'s front is held when `after` has one more flight for `n` than the front holds; any other
  (a fenced save, a write `after` shows landed) is delivered at once. Apply applies `n`'s oldest held push. Its answer
  is delivered when the model's host takes its reply (`n`'s next Attempt); Lose loses `n`'s newest push not yet lost,
  applied or not.
- PluginRestart and Crash (and a PowerCut that lost nothing) drop the host and open it again on the same root; Crash
  and PowerCut first lose every push of that node the front holds. Die loses them, drops the host and marks the node
  dead; Return opens it again. ForcedDetach lets another node publish. A lost push still applies at its Apply.
- A lay-out not yet begun (the model's `LayingOut` with no take landed or pending) agrees with no record: the real
  Publish is made at the model's first Attempt of it, so the take reads the line the model reads.
- HomeDown and HomeUp move the home's directory away and back; MirrorAttempt feeds the host's followers (two more
  `TestHome`s); ProducerPush pushes an `inbox/<n>` with `git` straight to the home's path; OperatorWrite moves a tip
  with `TestHome::operator_write`.
- `agrees` compares the home's ref names, the line's kind and hold, and each node's phase name, a real `Settled` or
  no record both matching the model's settled or absent.

**The planted corpus:** `bytes_point_after`'s `find` is re-anchored on `world/points.rs` as it is since 4404c6a (the
`out_of_scope` trace call is gone):

```text
            } else {
                let due = self.groups.bytes_due(o.tree, g, bytes.len());
                self.point_if(due);
            }
        }
        if self.groups.write(id, at, bytes)
```

with its `replace` unchanged in meaning (the byte trigger read after the write).

| Test | Mutation that turns it red |
|---|---|
| `home_regression_seeds_replay` (conformance `tests/home.rs`): every seed of `REGRESSION` replays with no disagreement until its end or a power cut that lost records, and reaches at least one serving step before that | in `agentfs-service`, treat a send's `JudgeNext` as landed; or answer `Unpublish` OK at `Serving`; or send a stage without `line` (each once, then restored) |
| `the_scenarios_replay` (conformance): `tests/home.rs`'s six scenarios as traces, the lost reply among them | as above |
| `a_power_cut_is_replayed_only_when_it_lost_nothing` (conformance unit, on a model world stepped to each case) | answer `Replayed` for a power cut that lost records; or `Outside` for one that lost none |
| `held_front_*` (test-home unit): a push held unsent until `apply`; an answer held until `deliver`; `lose` before `apply` ends the client at once and the update still lands at `apply`; `lose` after `apply` ends the client with the update landed; a fetch served at once | `apply` a no-op; `lose` that keeps the connection; serve a receive-pack request at once |
| the model's `tests/home.rs`, on `home::run` | the model's mutants, as built |
| `planted/run.py --anchors-only` reports no stale anchor, and `--only bytes_point_after` turns red | the old anchor |

Run: `cargo clippy -p agentfs-model -p agentfs-test-home -p agentfs-conformance --all-targets -- -D warnings`;
`cargo nextest run -p agentfs-model -p agentfs-test-home -p agentfs-conformance` (the regression tier only); `cargo
nextest run -p agentfs-transport -p agentfs-service` (the test home's other users); `python3
crates/agentfs-model/planted/run.py --anchors-only --work <scratch>` and `--only bytes_point_after` (the `model-runs`
skill). Land:

```sh
P="crates/agentfs-model crates/agentfs-conformance crates/agentfs-test-home"
git add -A -- $P && git commit -m "test(conformance): the home traces replayed on the service" -- $P \
 && git push origin HEAD:claude/bold-hopper-72ixu2
```

