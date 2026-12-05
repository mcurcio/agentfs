# M6: patches, restore and revert on tree volumes

**Proposed, not built.** Layer: modules and interfaces, one below [one engine](one-engine.md)'s M6. Each slice moves
its behaviour into [patches](../../patches.md), [recovery and undo](../../runbooks/recovery-and-undo.md),
[trees](../../trees.md) and the [library pages](../../library/agentfs.md); the last deletes this page. Why now: asked
whether manual, git-only recovery is acceptable for the first consumer until M6, the owner answered "No. Build m6"
(2026-12-04, `OWNER-GUIDANCE.md`). Today a tree volume logs "not built: agentfs.patchremote (patches)" at every boot
and refuses `restore` and `revert`. The owner answered the three questions beside the sections they concern on
2026-12-04 (`OWNER-GUIDANCE.md`): R18 yes ("ideally, patches are just a kind of a fork"), A, and A ("ok for now").

## Goals and the slice that delivers each

| Goal | Source | Slice |
|---|---|---|
| iac's patches applied at mount, the agent's own edits kept | `AGENTS.md`, "What agentfs is for" (configuration); principle 9 | S3 |
| `serve-git` as a patch source | one-engine M6; the owner, 2026-10-28: "agentfs should be a legitimate git server" | S4 |
| `restore` on tree volumes: files, then databases | principle 8; the owner, 2026-12-04 | S1, S2, S5 |
| `revert` on tree volumes | principle 8 | S1 |
| Each is history, never a rewrite; a losing change stays on record | principle 7; the owner, 2026-11-03: "yes, "losing" patches should still be part of the history" | every slice |
| No command serves both engines | one-engine M6 gate | S1 (`restore`, `revert`), S3 (`patch apply`, `status`, `submit`), S4 (`serve-git`) |
| The patches gap's standing alarm ends | one-engine, "Goals may lapse" | S3 |
| The library gives the CLI and integrations the primitives | the owner, 2026-12-04, answer 3: "the library should provide the primitives and tools for the CLI and integrations to use" | every slice: the service's call first, the command on it |

## The shape: one step, two places

An **integrator's change** is one **Apply step**: one journal step, one commit, written by a client of the launcher
`integrator` for someone outside the mount. Where it is written depends on whether the agent's lines must survive it.

```text
 root      ──●── B ──●──●── H ──R──────L   R  a restore: an Apply on the root at the head, nothing judged
                  \               /       A  a revert or a patch: an Apply on a keyed fork made at B
 fork/<n>          A──────────────        L  A's landing, judged whole by the referee; a loss is kept by refs/collisions/*
```

| Use | Written on | The Apply step writes | Outcome |
|---|---|---|---|
| `restore PATH C` | the root, at the head | every entry C has under PATH; removes the head's entries there that C lacks | recorded when the call returns |
| `revert C` | a fork at C, key `revert/<C>` | C's first parent's version of every entry C changed | lands if no line C wrote was written over since; else loses whole ("changed again since") |
| patch `n` | a fork at its parent, key `patch/<n>/<tip>` | the tip's entries that differ from its parent | lands if no line it writes was written over since its parent; else held (`conflict`) |

Why a fork at B for a revert or a patch: aligned against B, every line the agent wrote since B wins over the change's
line there ([git-model §7](../git-model.md#7-landing-the-referee-per-line-each-change-whole)). Written at the head, the
same bytes would land over the agent's lines: the overwrite iac's configuration must never do. A restore is meant to
overwrite PATH, so it is a plain write at the head: no fork, no queue, no event commits of Trees. Being a client's
write, not a landing, it is outside the crossing rules (R17.3, R17.4), so `restore .` removes objects a nested
repository gained after C.

**A rerun finishes the job.** After a kill the key finds the fork: open, `integrate` rebinds its client (as a mount
rebinds a view's) and writes the Apply while the fork holds none (`Recording::outcome` is `Unwritten`; a start holding a lock is one agentfs commit past B); ended, it reads the outcome. A second
`revert C` prints the first one's outcome and records nothing; a rerun restore writes what still differs. **One
authority** says whether a change is in: the take of its fork's entry, read through the key by `Recording::outcome`;
the Patches row records it afterwards and is rewritten from the take when behind. **The root's queue is taken until
quiet first** (an entry a stop left, a fork claim's saves): a take that keeps failing refuses a revert and stops a patch
run (`failed`); a restore goes on, and entries behind it are judged against it.

**Question 1 (general guidance; answered 2026-12-04, "ideally, patches are just a kind of a fork": yes): do you approve ledger row R18 (below), which judges an iac patch and a revert by the
referee, as a fork made at the commit it was written against?**

Background: the recording engine merged a patch with `git merge-tree` and the operator's merge drivers (such as
mergiraf). You already chose per-line judging over git's merge for every fork (R3e.1, 2026-11-03: "Let's go back to the
previous model", after git's merge, which treats neighbouring lines as one conflict, was tried and failed), and asked
that "losing" patches stay in history (2026-11-03). One judge for both follows; what is new is the row itself:

| | The referee, per line (R18) | git's merge, as the recording engine |
|---|---|---|
| Agent edits line 3, iac line 4 | both land | conflict: held |
| Both edit line 3 | held; the agent's line stays | held |
| A held patch | in history, under a collision ref | not in history until it lands |
| Merge drivers (`merge=<name>`) | not used; logged as not built | used |

Your 2026-10-16 answer, "Not A, because that assumes that a clean merge is an acceptable merge", stays in force through
`agentfs.patchAccept`, whose gated values hold every patch until approvals are built. A no sends M6 back to this page.

## Module map

| Crate | Gains | Never does |
|---|---|---|
| `agentfs-contracts` | `ApplyEntry`, `Source`, `IntegratorCap`; the Patches domain's row, events, verdicts and `Inbox` port | I/O |
| `agentfs-trees` | `create_at`: a keyed fork of the root made at a commit of the root's line, refused off it (`NotOnLine`, a fact its store port answers) | read history |
| `agentfs-engine` | `Change::Apply`; a fork whose branch starts at a commit, read as a take reads; `Recording::outcome`; the restore and revert plans from two snapshots; `Chain::Patches` | open a remote; judge a patch's order |
| `agentfs-patches` (new; rank `domain`, `no_std`) | the queue's order and verdicts: the next number, gaps, duplicates, barriers; the row after each patch | I/O; landing; whether a commit is on the root's line (Trees') |
| `agentfs-transport` | `GitRemote::fetch_inbox` into `<state>/inbox.git` | write `history.git` |
| `agentfs-service` | `Domains::{integrate, restore, revert, run_patches, take_until_quiet}` (the take loop: S1 carries it if its own bead has not landed); the `Inbox` adapter over `inbox.git` | decide a landing or a verdict |
| `agentfs-cli` | `restore`, `revert`, `patch submit`, `patch apply`, `patch status`, `serve-git` on tree volumes; each refuses a recording state area, naming the [upgrading runbook](../../runbooks/upgrading-the-sidecar.md) | compute what the service offers |

| New term | Means | Could it be an existing one? |
|---|---|---|
| integrator's change | a patch, a restore or a revert: one Apply step written for someone outside the mount | "patch" names only the producer's kind |
| Apply step | one journal step writing several entries, one commit; its bytes come from git objects, journaled as a take's are (records of at most 16 MiB) | a transaction's commit, which is not built and holds a program's calls |
| launcher `integrator` | the launcher of every integrator's client, minted by the caller beside its own | a new launcher name, as `cli` is |
| root's line | the first-parent chain of `refs/heads/root`: its commits and landing merges, not a fork's own commits | none in trees.md "Terms" |
| Patches domain | owns the queue's order and verdicts, and its row on `refs/agentfs/patches` | the recording engine's patch queue, rebuilt pure |
| `inbox.git` | the volume's inbox: patches fetched or pushed, kept out of `history.git` | the recording engine's local inbox refs |

## Interfaces (sketch; each slice's page freezes its part)

```rust
// agentfs-contracts::apply
pub enum ApplyEntry {  // File is a file or a link, by meta's kind; Group (S5) is a database group whole, at a point
    File { path: TreeName, blob: ObjectId, meta: Meta }, Dir { path: TreeName, meta: Meta }, Remove { path: TreeName },
    Group { group: TreeName, point: ObjectId } }
pub enum Source { Restore { from: CommitId, path: TreeName }, Revert { commit: CommitId }, Patch { inbox: u64, tip: CommitId, author: Signature } }
pub trait Inbox { fn patches(&self) -> Result<Vec<InboxPatch>, InboxError>; }  // number, tip, parent, entries, barrier

// agentfs-trees: the start is a parameter of this create, never a ForkSettings field: the row's format, the host
// protocol and CSI claim parameters are unchanged. TreeError gains NotOnLine(CommitId).
impl Trees { pub fn create_at(&mut self, cap: &IntegratorCap, key: ForkKey, at: CommitId) -> Result<TreeId, TreeError>; }

// agentfs-engine
impl SessionGuard<'_> { pub fn apply(&mut self, entries: Vec<ApplyEntry>, source: &Source) -> Result<Applied, Error>; }
pub enum Applied { Recorded { commit: CommitId }, Unchanged }
pub enum Outcome { Landed { at: CommitId }, Lost { collisions: Vec<Collision> }, Waiting { behind: QueueEntry } }
impl Recording { pub fn outcome(&self, fork: TreeId) -> Result<Outcome, Error>; }

// agentfs-service
pub enum Integrated { Done(Outcome), Unchanged }
impl Domains {
    /// The keyed fork at `at`, its Apply and its take, finishing a run a kill left (above).
    pub fn integrate(&mut self, key: ForkKey, at: CommitId, plan: &dyn Fn(&Snapshot) -> Vec<ApplyEntry>, source: &Source) -> Result<Integrated, IntegrateError>;
    pub fn restore(&mut self, path: &TreeName, from: CommitId, writer: &ClientLabel) -> Result<Applied, RecoverError>;
    pub fn revert(&mut self, commit: CommitId, writer: &ClientLabel) -> Result<Integrated, RecoverError>;
    pub fn run_patches(&mut self, inbox: &dyn Inbox) -> Result<QueueRun, ServiceError>;  // each patch's verdict, or the stop
    pub fn take_until_quiet(&mut self) -> Result<(), TakeFailing>;                        // TakeFailing names the entry
}
pub enum RecoverError {
    UnknownCommit, NotOnLine, RootCommit, NothingAt(TreeName), Untracked(TreeName), GroupMember(TreeName),
    NestedObjects(TreeName), RevertsNothing, TakeFailing(QueueEntry), Engine(Error),
}
pub enum IntegrateError { NotOnLine(CommitId), Trees(TreeError), Engine(Error) }
```

## Commands

| Command | Runs | Exit |
|---|---|---|
| `agentfs --state S restore PATH COMMIT [--writer L] [--dry-run]` | holding the volume's lease | 0 recorded, or `already matches: nothing to do` (nothing recorded); 1 refused or failed; 2 usage; 75 the volume is held |
| `agentfs --state S revert COMMIT [--writer L] [--dry-run]` | the same | 0 landed, or `already reverted at <oid>`; 1 refused, failed, lost (`revert lost: <path> changed again since <C>; restore it from <C>^ to undo it anyway`), or waiting (`recorded; it is decided at the next start`); 2; 75 |
| `agentfs --state S patch apply [--no-fetch]` | the same | 0 nothing held and no stop; 1 a patch held or the run stopped; 75 |
| `agentfs --state S patch status [--json]` | any time, no lock: the Patches row in `history.git` | 0; 1 unreadable |
| `agentfs patch submit --volume V [--on REV] (--put P=F \| --delete P)... \| TIP [--barrier] [--replace N \| --skip N]` | in the producer's repository | 0 `queued <n>`; 1 refused |
| `agentfs --state S serve-git --listen HOST:PORT` | beside a served volume; takes no lock | 0 stopped; 1 refused at start |
| `mount`, `host` | the patch run after stage and the restore of forks and clients, before binding any view | unchanged: the run never fails a boot |

`restore` and `revert` print `  write P` and `  remove P` lines, then `restored N path(s), removed M: commit <oid>`.
`--dry-run` prints the lines and records nothing; for `revert` it cannot say whether the change will land. Refused,
with nothing recorded: an unknown commit, one off the root's line, the Root commit, a revert that changes nothing or
that changes a nested repository's `objects/` or lock files (restore its directory instead), nothing at PATH in C or the
head, a path the rules keep untracked, a group member until S5, and a recording state area.

**Question 2 (general guidance; answered 2026-12-04, "yes": A): is restore and revert with the volume stopped enough for M6?**

Background: only the process holding the volume's lease can write it. A running `mount` has no control channel; a CSI
volume's host has one, but only its node plugin holds it. Today the recording engine restores while the volume is
served ([recovery and undo](../../runbooks/recovery-and-undo.md), "Keep the mount, pause the agent"), so A takes that
away on tree volumes:

| | A: stopped volume (recommended) | B: also while it is served |
|---|---|---|
| What the operator does | CSI: scale to zero every pod of every claim of the volume, fork claims included (the host stops only once the volume is idle), run `agentfs restore` in the node plugin pod, scale up. Sidecar and Docker: stop the pod or container, run it in a one-off job on the state | pause the agent and run it at once, as today |
| What it adds | nothing beyond this page | a request in the host protocol, a way in through the node plugin, and a control socket for `mount` |
| Safety | nothing writes meanwhile | a write racing a restore lands after it; a revert racing one loses whole |

## What is recorded

| Change (each a client's write, `Agentfs-Cause: Direct`; nothing rewritten) | Commits | Its own trailers |
|---|---|---|
| restore | `Restore by <writer>` on the root; the integrator client's attach and end | `Agentfs-Source: restore <commit> <path>` |
| revert | `ForkCreated`; the Apply; a fast-forward or a `Landing by <writer>` merge, or a collision ref when it loses; `ForkEnded`; `ForkDropped` | `Agentfs-Source: revert <commit>` |
| patch `n` | the same, its change authored by the tip's author; then `PatchJudged` on the row chain `refs/agentfs/patches`, the only patch ref | `Agentfs-Source: patch <n> <tip>` |

## The patch queue

**A patch** is one commit in the volume's layout ([what a commit holds](../../trees.md#what-a-commit-holds)) whose
parent is on the root's line: its base. `patch submit` builds it on `--on REV`, by default the root's head as the remote
holds it, so every patch is built on what was published, never on another patch; a given TIP is squashed onto its
merge base with that head. Only `files/` and `dirs/` entries may differ, at most 4096 paths. On a remote it is
`refs/agentfs/<volume>/v0/inbox/<n>`, never deleted. `--replace N` and `--skip N` move it, leased, while patch n has not
landed; a landed patch's number is refused, and a run ignores a moved landed ref (`patch status` names it).

**Question 3 (general guidance; answered 2026-12-04, "ok for now": A): may a producer's contract be `patch submit`, with plain `git push` needing commits in
the volume's layout?**

Background: history stores each file at `files/<aa>/<bb>/<path>` plus `dirs/`; the referee needs a base on the root's
line. `patch submit` reads the published head and hides the layout; a hand-built commit must use it, and breaks if the
layout changes (today producers push ordinary trees). A (recommended): the layout, nothing added. B: plain trees too,
the base named in a trailer: adds a plain view of the root's head and a path map at every run.

**A run**, at a boot before any view is bound, or `patch apply`. Holding the lease is the evidence that no workload is
attached: a killed mount's views died with it, and its `cli` clients are left for the mount's own rebind and reconcile.

1. Fetch `inbox/*` from `agentfs.patchRemote` into `<state>/inbox.git`, within `agentfs.patchFetchTimeout`; a failure
   logs `tree PatchFetchFailed` and the run goes on with what is there. `serve-git` pushes there directly.
2. Take the root's queue until quiet (above).
3. The Patches domain names the next action from the inbox's facts and its row: take, hold, wait, consume or stop. A
   take is `integrate` under the key `patch/<n>/<tip>` at the patch's parent; Trees' `NotOnLine` is the verdict
   `parent_not_in_history`. The row's `PatchJudged` records each verdict.

| Reason | Effect | On tree volumes |
|---|---|---|
| `conflict` | held | the referee's loss, its collisions named |
| `gap` | stops | as before |
| `parent_not_in_history` | held | Trees refused the fork's start |
| `merge_commit`, `too_large`, `unsupported` | held | `unsupported` adds an entry outside `files/` and `dirs/`, a keyed path, a group member, an untracked path |
| `not_judged` | held | `patchAccept = approval` or `command`: not built, so every patch is held, never landed past the operator's gate |
| `failed` | stops | a fetch the run needed, an Apply, a take or a row that failed |
| waiting | waits | behind a held barrier, until the producer replaces or skips it |
| duplicate | consumed | the same tip under two numbers: the row only, no commit |

**A held patch is not judged again.** A referee loss is final: the lines it lost to stay written over, as versions
never go back, so the same tip at the same base loses at every run. The producer fixes it with `--replace N` on the
published head, which is a new key and is judged afresh. A held patch holds nothing but a barrier, so the queue goes on
(principle 9). `unrecorded` is never met: every change is in the journal before its call returns. Lines
`tree PatchHeld`, `tree PatchBlocked`; gauges `agentfs.patch.{queue_depth,held,blocked}`; the alarms are M5's.

**`serve-git`** serves fetches from `history.git`, showing only the root's branch and `refs/agentfs/patches`, and takes
pushes into `<state>/inbox.git`, which borrows `history.git`'s objects as an alternate: a push sends only new objects,
and only the engine writes `history.git`. Its `pre-receive` admits, by an `[agentfsPusher]` with `offer` (and `barrier`
for a barrier tip), a create of `inbox/<n>` whose tip reads as a patch, and an update of one not yet landed (`--replace`,
`--skip`). It judges and lands nothing; it refuses to start while `agentfs.patchRemote` names a remote.

## Model and ledger

- **R18 (new, with question 1's yes):** "A patch or a revert is a fork's one change made at the commit it was written
  against, landed whole by rules 3 and 3e; a lost one stays in history." No model call is added: a fork made at an old
  commit decides as a fork made then whose sync was not taken before its save, which the model runs today. Its scenario
  `r18_a_change_made_at_an_old_base_keeps_the_agents_lines` uses those calls, and an engine test checks that
  `create_at` gives the same snapshot and collisions.
- git-model §7's table of the unit judged whole gains a row, an Apply step with all its entries; a full run once, at the end.

## Slices

Tracer first; S2 and S3 fan out after S1 (disjoint files); S4 after S3; S5 after S2. Each slice carries its docs, its
`docs/configuration.md` rows, its CI scripts and the removal of the recording engine's tests for the commands it
switches, so it is green alone; the last to land deletes this page and updates one-engine.md.

| Slice | Delivers | Files owned | Acceptance | Mutation probe |
|---|---|---|---|---|
| S1 tracer: revert and restore of files | `create_at`, `Change::Apply`, `outcome`, the integrator launcher, `Domains::{integrate, restore, revert}` (and the take loop if not landed), both commands switched | contracts `trees.rs`, `apply.rs`; trees `service.rs`; engine `tree_actor/apply.rs`, `journal/mod.rs`, `history/message.rs`; service `recover.rs`, `integrate.rs`, `takes.rs`; cli `recovery.rs`, `main.rs`, `tests/cli/cli_restore.rs`; `ci/e2e-trees-tracer.sh`; runbook recovery-and-undo.md, trees.md, library pages, configuration.md (`--writer`); rules-ledger.md R18 and its model scenario | a revert of a C that changed two files, after the agent changed another line of one, lands with that line kept; after a later edit of C's line in one file, it loses whole: neither file changes; a revert killed after its Apply, then run again, prints the landing and records nothing more; a restore with a queued fork save ahead writes C at PATH; exit 75 under a mount, 1 on a recording area | fork at the head instead of C: the first test reverts the agent's line; one step per entry: the loss test sees the other file reverted |
| S2 restore whole | directories, links, keyed entries, `--dry-run`, every refusal | service `recover.rs`; cli `recovery.rs`; the runbook's refusals | `restore .` of a tree with a directory, a link and a nested `.git` equals C read by git; each refusal records nothing | drop the removal of entries C lacks: the `.` test fails |
| S3 the queue at mount, and `patch submit` | `agentfs-patches`, `Chain::Patches`, `fetch_inbox`, `run_patches`, the boot run, `patch apply`, `status`, `submit`; `patchRemote`, `patchFetchTimeout`, `patchAccept = cleanMerge` built, the rest still reported not built, a `merge=` attribute logged as not built | the new crate; contracts `patches.rs`; engine `tree_actor/rows.rs`, `operator_settings.rs`; transport `git_remote/fetch.rs`; service `patches.rs`; cli `patch_cmd.rs`, `launcher/serving.rs`, `tests/cli/cli_patch.rs`; `ci/hermes/lib.sh`, `ci/e2e-telemetry.sh`; patches.md, runbooks/patch-queue.md, configuration.md, README | a submitted patch keeps the agent's edit and lands; a conflicting one is held and the next lands; a gap stops; a second mount with the same inbox records nothing; a kill mid-run converges on one change per patch; a mount after a kill with a view open lands a queued patch; `--replace` of a held patch lands | judge a held patch again: the second-mount test records a commit; defer on a crash-left client: the kill test lands nothing |
| S4 serve-git | `serve-git` on tree volumes, its pre-receive | cli `serve_git.rs`, `tests/cli/{cli_serve_git.rs,serve_git_edges.rs}`; patches.md, configuration.md (`--listen`) | a hand-built commit in the volume layout pushed with plain git, and `patch submit`, both land at the next mount; a push by a pusher without `offer` is refused whole | admit before the tip is read as a patch: a merge commit is admitted |
| S5 databases | `ApplyEntry::Group`: a group restored or reverted whole at a point | engine `tree_actor/apply.rs`; service `recover.rs`; the runbook's database sections | upstream Hermes' `state.db` restored to an earlier point passes `integrity_check` | write the members as files: the point test fails |

## Costs

- Restore and revert need the volume stopped (question 2, A); a lost revert stays recorded, under a collision ref; a
  second revert of one commit answers "already reverted" (use `restore`).
- A held patch stays held until replaced; of two patches on one published head editing the same lines, the later is
  held, as git's merge holds it today. Inbox refs are never deleted: one per patch, for ever.
- A boot's fetch adds up to `agentfs.patchFetchTimeout` (30 s) to a mount or a CSI publish; hand-built patches depend
  on the volume's layout (question 3, A).

## Deferred

| What | Home |
|---|---|
| Patches landing, or judged (`ready`), while a workload runs | [live landing](live-landing.md) |
| `patchAccept = approval` and `command`, `patchAcceptTimeout`, `patch approve`, `serve-git`'s `approve` and `integrator` rights, `POST /agentfs/apply` | [landing approvals](landing-approvals.md) |
| Patch notices (`patchNotify*`) | [checkpoints and patch notices](integrator-hooks.md) |
| A patch writing a group member or a keyed path; `patchIntegrate = rebase` (a patch is one commit); restoring inside a CSI fork claim | this page's successor slices; [nested forks](nested-forks.md) |
| `serve-git` run by the CSI driver; undo beyond restore and revert | [supported configurations](../../supported-configurations.md), "not built"; [recovery tooling](recovery-tooling.md) |

Not planned: a converter of the recording engine's inbox or status refs; a `--force` revert; `--wait-lock` (exit 75 and
run again); merge drivers.
