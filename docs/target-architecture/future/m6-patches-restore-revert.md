# M6: patches, restore and revert on tree volumes

**Proposed, not built.** Layer: modules and interfaces. [One engine](one-engine.md) is the system plan and names this
milestone (M6); this page designs it one layer down. The commit that lands M6's last slice deletes this page and moves
the behaviour into [patches](../../patches.md), [recovery and undo](../../runbooks/recovery-and-undo.md),
[trees](../../trees.md) and the [library pages](../../library/agentfs.md).

Why now: asked whether manual, git-only recovery is acceptable for the first consumer until M6, the owner answered
"No. Build m6" (2026-12-04, `OWNER-GUIDANCE.md`). Two questions for the owner sit beside the sections they concern.

## Goals and the slice that delivers each

| Goal | Source | Slice |
|---|---|---|
| iac's patches applied at mount, the agent's own edits kept | `AGENTS.md`, "What agentfs is for" (configuration); principle 9 | S3 |
| `serve-git` as a patch source | one-engine M6; the owner, 2026-10-28: "agentfs should be a legitimate git server" | S4 |
| `restore` on tree volumes: files, then databases | principle 8; the owner, 2026-12-04 | S1, S2, S5 |
| `revert` on tree volumes | principle 8 | S1 |
| Each is history, never a rewrite; a losing change stays on record | principle 7; the owner, 2026-11-03: "yes, "losing" patches should still be part of the history" | design rule 1, every slice |
| No command serves both engines | one-engine M6 gate | S1 (`restore`, `revert`), S3 (`patch apply`, `patch status`), S4 (`patch submit`, `serve-git`) |
| The library gives the CLI and integrations the primitives | the owner, 2026-12-04, answer 3: "the library should provide the primitives and tools for the CLI and integrations to use" | every slice: the service's call first, the command on it |

## Today

```text
 producer ── patch submit ──▶ remote inbox/<n> ──▶ nothing: "not built: agentfs.patchremote (patches)" at every boot
 operator ── restore, revert ──▶ refused on a tree volume; runbook sections 8 and 9: git show, then cp through a mount
```

## The shape: one primitive, three uses

An **integrator's change** is a fork made at a commit of the root's line, holding one step that writes every entry of
the change. The root's queue takes that fork's landing like any other, and the referee lands it whole or loses it
whole ([git-model §7](../git-model.md#7-landing-the-referee-per-line-each-change-whole)). Nothing else enters a queue.

```text
 root      ──●── B ──●──●──●── H ─────────────●  landing (or a fast-forward when H = B)
                  \                           /
 fork/<n>          ●  one Apply step: the change's entries, one commit, one queue entry
                      writer patch#<k>@integrator/fork/<n>       a loss: kept by refs/collisions/*, the root unchanged
```

| Use | Fork made at (B) | The Apply step writes | Lands when |
|---|---|---|---|
| `restore PATH C` | the head | every entry C has under PATH; removes the head's entries there that C lacks | always: B is the head, so it fast-forwards |
| `revert C` | C | the first parent's version of every entry C changed | no line C wrote was written over since; else it loses whole ("changed again since") |
| patch `n` | its base (below) | the tip's entries that differ from the base | no line it writes was written over since its base; else it is held (`conflict`) |

Why a fork at B and not at the head: a file aligned against B keeps every line the agent wrote since B at the agent's
version, because the patch's line there is the one written over, so it drops. Written at the head, the same bytes
would be new versions over the agent's lines and land over them: the overwrite iac's configuration must never do.

**Question 1 (general guidance): may an iac patch be judged by the referee, as a fork made at the commit it was written
against, rather than by git's own three-way merge?** A yes also approves ledger row R18 (below).

Background: the recording engine merged a patch with `git merge-tree` and the operator's merge drivers (such as
mergiraf); a conflict held it. Tree volumes already judge every fork's change per line
([rules ledger](../rules-ledger.md) R3, R3e, R3e.1). The two differ only where both sides edited nearby lines:

| | A: the referee, per line (recommended) | B: git's merge, as the recording engine |
|---|---|---|
| Agent edits line 3, iac line 4 | both land | conflict: held |
| Both edit line 3 | held; the agent's line stays | held |
| A held patch | in history, under a collision ref | not in history until it lands |
| Judges in agentfs | one: the referee | two: the referee for forks, git for patches |
| Merge drivers (`merge=<name>`) | not used | used |

The owner's 2026-10-16 answer, "Not A, because that assumes that a clean merge is an acceptable merge", stays in force
through `agentfs.patchAccept`, whose gated values hold every patch until approvals are built (below). The answer sets
which column M6 builds.

## Module map

| Crate | Gains | Never does |
|---|---|---|
| `agentfs-contracts` | `ForkStart` in `ForkSettings`; `ApplyEntry`, `Source`; the Patches domain's row, events and ports | I/O |
| `agentfs-trees` | a fork made at a commit, refused for a fork of a fork; still the one creator of forks | read history |
| `agentfs-engine` | `Change::Apply` (several entries, one step, one commit, one queue entry); a fork whose branch starts at a commit, its tree read from history with numbers of its own, as a take reads; `Recording::outcome`; the restore and revert plans from two snapshots; `Chain::Patches` | open a remote; judge a patch's order |
| `agentfs-patches` (new; rank `domain`, `no_std`) | the queue's order and verdicts: the next number, gaps, duplicates, barriers, waiting, held; the row after each patch | I/O; landing (the referee's) |
| `agentfs-transport` | `GitRemote::fetch_inbox` into `<state>/inbox.git` | write `history.git` |
| `agentfs-service` | `Domains::{restore, revert, run_patches, take_until_quiet}`, composing Trees, Clients, a session and the take loop; the `Inbox` port over `inbox.git` | decide a landing or a verdict |
| `agentfs-cli` | `restore`, `revert`, `patch submit`, `patch apply`, `patch status`, `serve-git` on tree volumes; each refuses a recording state area, naming the [upgrading runbook](../../runbooks/upgrading-the-sidecar.md) | compute what the service offers |

The take loop moves into the service first (the owner's answer 3 above): if its own bead has not landed, S1 carries it.

| New term | Means | Could it be an existing one? |
|---|---|---|
| integrator's change | a patch, a restore or a revert: one change written by agentfs for someone outside the mount | "patch" names only the producer's kind |
| Apply step | one journal step writing several entries, one commit | a transaction's commit, which is not built and holds a program's calls |
| Patches domain | owns the queue's order and verdicts, and its row | the recording engine's patch queue, rebuilt pure |
| `inbox.git` | the volume's inbox: patches fetched or pushed, kept out of `history.git` | the recording engine's local inbox refs |

## Interfaces (sketch; each slice's page freezes its part)

```rust
// agentfs-contracts::trees
pub enum ForkStart {
    Head,                 // every fork today
    At(CommitId),         // a commit of the upstream's line: its head or an ancestor
}

// agentfs-contracts::apply
pub enum ApplyEntry {
    File { path: TreeName, content: Content, meta: Meta },  // a file or a link, by meta's kind
    Dir { path: TreeName, meta: Meta },
    Remove { path: TreeName },
    Group { group: TreeName, members: Vec<(TreeName, Content)> },  // S5: a point, the group whole
}
pub enum Source {
    Restore { from: CommitId, path: TreeName },
    Revert { commit: CommitId },
    Patch { inbox: u64, tip: CommitId, author: Signature },
}

// agentfs-engine
impl SessionGuard<'_> {
    /// Every entry as one step and one commit, after the tree's pending closes.
    pub fn apply(&mut self, entries: Vec<ApplyEntry>, source: &Source) -> Result<Applied, Error>;
}
pub enum Applied { Recorded(Recorded), Unchanged }
pub enum Outcome { Queued, Landed { at: CommitId }, Lost { collisions: Vec<Collision> }, Empty }
impl Recording {
    pub fn outcome(&self, fork: TreeId) -> Result<Outcome, Error>;  // read from history, once its entry is taken
}

// agentfs-service
impl Domains {
    pub fn restore(&mut self, path: &TreeName, from: CommitId, label: &ClientLabel) -> Result<Integrated, ServiceError>;
    pub fn revert(&mut self, commit: CommitId, label: &ClientLabel) -> Result<Integrated, ServiceError>;
    pub fn run_patches(&mut self, inbox: &dyn Inbox) -> Result<QueueRun, ServiceError>;
    pub fn take_until_quiet(&mut self) -> Result<Progress, ServiceError>;
}
```

Every integrator's client is attached by the launcher `integrator`, which the caller mints beside its own. Only the
process holding the volume's lease writes, so a boot that finds an `integrator` client finds a crash's: the patch run
rebinds it to finish its keyed fork, then the boot ends the rest.

## Commands

| Command | Runs | Exit |
|---|---|---|
| `agentfs --state S restore PATH COMMIT [--writer L] [--dry-run]` | with no process holding the volume | 0 recorded, or `already matches: nothing to do`; 1 refused or failed; 2 usage; 75 the volume is held |
| `agentfs --state S revert COMMIT [--writer L] [--dry-run]` | the same | 0; 1 refused, failed, or lost (`revert lost: <path> changed again since <C>; restore it from <C>^ to undo it anyway`); 2; 75 |
| `agentfs --state S patch apply [--no-fetch]` | the same | 0 nothing held or stopped; 1 a patch held or the run stopped; 75 |
| `agentfs --state S patch status [--json]` | any time, no lock: the Patches row in `history.git` | 0; 1 unreadable |
| `agentfs patch submit --volume V [--on REV] (--put P=F \| --delete P)... \| TIP [--barrier] [--replace N \| --skip N]` | in the producer's repository | 0 `queued <n>`; 1 refused |
| `agentfs --state S serve-git --listen HOST:PORT` | beside a served volume; takes no lock | 0 stopped; 1 refused at start |
| `mount`, `host` | the queue at boot, after `stage` and the boot's takes, before the first view | unchanged: the queue never fails a boot |

`restore` and `revert` print `  write P` and `  remove P` lines, then `restored N path(s), removed M: commit <oid>`.
`--dry-run` prints the lines and records nothing; for `revert` it cannot say whether the change will land, since only
the referee decides. `revert` has no `--force`: after a loss, `restore` the paths from C's first parent instead.
Refused, with nothing recorded: an unknown commit, one off the root's line, the Root commit, a revert that changes
nothing, nothing at PATH in C or the head, a path the rules keep untracked, and a group member until S5.

**Question 2 (general guidance): is restore and revert with the volume stopped enough for M6?**

Background: only the process holding the volume's lease can write it. A running `mount` has no control channel; a
CSI volume's host has one, but only its node plugin holds it.

| | A: stopped volume (recommended) | B: also while it is served |
|---|---|---|
| What the operator does | CSI: scale the workload to zero (NodeUnpublish stops the host), run `agentfs restore` in the node plugin pod, scale up. Sidecar and Docker: stop the pod or container, run it in a one-off job on the state | run it at once |
| What it adds | nothing beyond this page | a request in the host protocol, a way in through the node plugin, and a control socket for `mount` |
| Safety | nothing writes meanwhile | no write is overwritten: one that races the restore wins, and the restore loses whole |

The answer sets whether live recovery is built in M6 or stays a later slice.

## What is recorded

| Change | Commits | Its own trailers |
|---|---|---|
| restore | `ForkCreated`; `Restore by <writer>`, fast-forwarded into the root; `ForkEnded`; `ForkDropped` | `Agentfs-Source: restore <commit> <path>` |
| revert | the same; a `Landing by <writer>` merge when the root moved past C, or a collision ref when it loses | `Agentfs-Source: revert <commit>` |
| patch `n` | the same, its change authored by the tip's author; the built ref `refs/agentfs/patches/<n>` to its change; a `PatchesRun` event on `refs/agentfs/patches` | `Agentfs-Source: patch <n> <tip>` |

Each change is a client's write (`Agentfs-Cause: Direct`). Nothing is rewritten, and a lost change stays reachable.

## The patch queue

**A patch** is a commit in the volume's own layout ([what a commit holds](../../trees.md#what-a-commit-holds)), or a
line of single-parent commits judged as one change, tip against base. Its base is its parent when that is on the
root's line, or the change of a patch the volume took when its parent is that patch's tip (`refs/agentfs/patches/<n>`
says which). `patch submit` builds on `--on REV`, by default the tip of the highest-numbered patch the remote lists,
else the root's head there. So a producer chains its patches, and the agent's edits since its last one are kept. Only `files/` and
`dirs/` entries may differ, at most 4096 paths. On a remote it is `refs/agentfs/<volume>/v0/inbox/<n>`, never
deleted; `patches/<n>` and `rows/patches` are pushed by the mirrors with the root.

**A run**, at a boot with nothing attached, or `patch apply`:

1. Any client attached of another launcher than `integrator`: judge nothing, log `tree PatchQueueDeferred`.
2. Fetch `inbox/*` from `agentfs.patchRemote` into `<state>/inbox.git`, within `agentfs.patchFetchTimeout`; a failure
   logs `tree PatchFetchFailed` and the run goes on with what is there. `serve-git` pushes there directly.
3. The Patches domain names the next action from the inbox's facts and its row: take, hold, wait, consume a duplicate
   or stop. A take is: a fork at the base under the key `patch/<n>/<tip>`, an `integrator` client `patch`, one Apply,
   the client detached, the fork ended, `take_until_quiet`, then `outcome`.
4. The row's event records the verdict. A kill anywhere converges: the key finds the fork, and the built ref says
   whether its change is in.

| Reason | Effect | On tree volumes |
|---|---|---|
| `conflict` | held | the referee's loss, its collisions named |
| `gap` | stops | as before |
| `parent_not_in_history` | held | its parent is neither on the root's line nor a taken patch's tip |
| `merge_commit`, `too_large`, `unsupported` | held | `unsupported` adds an entry outside `files/` and `dirs/`, a keyed path, a group member and an untracked path |
| `not_judged` | held | `patchAccept = approval` or `command`: not built, so every patch is held, never landed past the operator's gate |
| `unrecorded` | stops | never met: every change is in the journal before its call returns |
| `failed` | stops | a fetch the run needed, an Apply, a take or a row that failed |
| waiting | waits | behind a held barrier, or a held patch that touches its paths |
| duplicate | consumed | the same tip under two numbers: the row only, no commit |

Lines `tree PatchHeld`, `tree PatchBlocked` and gauges `agentfs.patch.queue_depth`, `agentfs.patch.held`,
`agentfs.patch.blocked`; the alarms are M5's.

**`serve-git`** serves fetches from `history.git`, showing only the root's branch, `refs/agentfs/patches/*` and the
Patches row, and takes pushes into `<state>/inbox.git`, which borrows `history.git`'s objects as an alternate: a
push sends only new objects, and no process but the engine writes `history.git`. Its `pre-receive` admits a create of
`inbox/<n>` by an `[agentfsPusher]` with `offer` (and `barrier` for a barrier tip) whose tip reads as a patch. It
judges and lands nothing; it refuses to start while `agentfs.patchRemote` names a remote.

## Model and ledger

- **R18 (new, with question 1's yes):** "An integrator's change (a patch, a restore, a revert) is a fork's one change
  made at the commit it was written against, landed whole by rules 3 and 3e; a lost one stays in history." No model
  call is added: a fork made at an old commit decides as a fork made then whose sync was not taken before its save,
  which the model runs today. Its scenario `r18_a_change_made_at_an_old_base_keeps_the_agents_lines` uses those
  calls, and an engine test checks that `ForkStart::At` gives the same snapshot and collisions.
- git-model §7's table of the unit judged whole gains a row: an Apply step, all its entries.
- Gate: a full run once, at the end, since the takes judge a new kind of step.

## Slices

Tracer first; S2 and S3 fan out after S1 (disjoint files); S4 after S3; S5 after S2; S6 last.

| Slice | Delivers | Files owned | Acceptance | Mutation probe |
|---|---|---|---|---|
| S1 tracer: revert and restore of files | `ForkStart::At`, `Change::Apply`, `outcome`, the integrator launcher, `Domains::{restore, revert}` (and the take loop if not landed), both commands switched | contracts `trees.rs`, `apply.rs`; trees `service.rs`; engine `tree_actor/apply.rs`, `journal/mod.rs`, `history/message.rs`; service `recover.rs`, `takes.rs`; cli `recovery.rs`, `main.rs`; `ci/e2e-trees-tracer.sh` | a revert of C after the agent changed another line of the file lands, that line kept; after a later edit of C's line, it loses whole and the root is unchanged; a kill between Apply and take lands it once at the next boot; exit 75 under a mount, 1 on a recording area; the tracer restores a file with the workload stopped and reads it back with git | fork at the head instead of C: the first test reverts the agent's line; one step per entry: the loss test sees a partial landing |
| S2 restore whole | directories, links, keyed entries, `--dry-run`, every refusal | service `recover.rs`; cli `recovery.rs` | `restore .` of a tree with a directory, a link and a nested `.git` equals C read by git; each refusal records nothing | drop the removal of entries C lacks: the `.` test fails |
| S3 the queue at mount | `agentfs-patches`, `Chain::Patches`, `fetch_inbox`, `run_patches`, the boot run, `patch apply`, `patch status` | the new crate `agentfs-patches`; contracts `patches.rs`; engine `tree_actor/rows.rs`; transport `git_remote/fetch.rs`; service `patches.rs`; cli `patch_cmd.rs`, `launcher/serving.rs` | a chained patch keeps the agent's edit and lands; a conflicting one is held and the next lands; a gap stops; a kill mid-run converges on one change per patch; a client attached defers; tracer: a producer's patch at the next mount | land a held patch's successor that touches its paths: the waiting test fails; skip the deferral: the attached test lands |
| S4 producers and serve-git | `patch submit` on the volume layout and `--on`; `serve-git` | cli `patch_cmd.rs` (submit), `serve_git.rs` | a plain `git push` and `patch submit` to `serve-git` both land at the next mount; a push by a pusher without `offer` is refused whole | admit before the tip is read as a patch: a merge commit is admitted |
| S5 databases | `ApplyEntry::Group`: a group restored or reverted whole at a point | engine `tree_actor/apply.rs`; service `recover.rs` | Hermes' `state.db` restored to an earlier point passes `integrity_check` | write the members as files: the point test fails |
| S6 docs | patches.md, the recovery runbook, trees.md, library pages, configuration.md, supported configurations, one-engine.md; this page deleted | `docs/**`, `README.md` | `agentfs-repo` green | none |

## Costs

- Restore and revert need the volume stopped (question 2, A); a CSI workload is scaled to zero for each.
- A revert that loses still records its change, under a collision ref: the referee decides after the change is in.
- Inbox refs are never deleted on a remote: one ref per patch, for ever.
- A run fetches at boot, adding up to `agentfs.patchFetchTimeout` (30 s) to a mount or a CSI publish.
- A new crate and a new row chain; per-line merging lands neighbouring edits git would call a conflict (question 1, A).

## Deferred

| What | Home |
|---|---|
| Patches landing while a workload runs | [live landing](live-landing.md) |
| `patchAccept = approval` and `command`, `patch approve`, `serve-git`'s `approve` and `integrator` rights and `POST /agentfs/apply` | [landing approvals](landing-approvals.md) |
| Patch notices | [checkpoints and patch notices](integrator-hooks.md) |
| A patch writing a group member or a keyed path; forks of forks rolling a change up | this page's successor slices; [nested forks](nested-forks.md) |
| `serve-git` run by the CSI driver | [supported configurations](../../supported-configurations.md), "not built" |
| Undo beyond restore and revert | [recovery tooling](recovery-tooling.md) |

Not planned: a converter of the recording engine's inbox or status refs; a `--force` revert.
