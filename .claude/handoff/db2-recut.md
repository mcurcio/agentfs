# DB2 re-cut: the rest of database groups, and DB3 amended (frozen, code architect, 2026-12-01)

Re-cuts what DB2b left (errata "2026-12-01, DB2b"; 849634f). `forms-pages.md` §0 binds; §5.1-§5.6 where not changed
here; §6 as amended in §5. Precedence: OWNER-GUIDANCE.md, frozen code, this page, forms-pages.md, the design pages. A
contradiction is an erratum (`.claude/errata.md`) and STOP. Commit only your owned paths, named in the commit; every
command FOREGROUND, one Bash call, long timeout.

**Built** (836b6ec, 849634f): the vocabulary, `AtPoints`, `Pieces`, `Value::Opaque`, Rules' lines, points copied off
the actor's lock with the group's gate held, `pieces/`, `envelope-3`, the group's lag, the recovery point,
`MemberCall`. **Left**: the two gaps (§1), the views (EINVAL today), the tracer, conformance and the model's group
calls, power loss, the bars, `docs/guarantees.md`, then DB3.

## 1. The two gaps, decided (design choices, revisable; none is the owner's policy)

### 1.1 A member's name is journaled when it is made (gap 1)
**Decision.** Before the view makes a member's file, the actor appends `Entry::Member { tree, path, by }`, a journal
record and **not a step** (no commit, no lag), as `Entry::Open`, `CloseBegun` and `PageWrite` are. Its object is
`taken_number(Taken::Member, EventNumber::new(<its own number>), 0)`, so a replay mints the same. The fold and the
checkpoint keep it until a `Point` of its group lists the group's members; at open the actor knows every member a
point recorded or a record made, so a kill's recovery point copies it and the views route it as a member, never as an
unadopted file. The area is the truth for presence: a known name without a file is gone (the copy skips it,
`points.rs` `is_gone`), so no unlink is journaled. The record precedes the file, never the reverse.

| Option | Why not chosen |
|---|---|
| A step `Change::Create` with the member's form (the errata's proposal) | Every step is a commit: a commit holding the group at no point (G1/G2 are about points), one more per rollback transaction (the `-journal` is made at each transaction's start), against the owner's "A makes sense" (one point per rollback transaction, 2026-12-01); and a model change (rule 16 says a free name "makes an empty member, a change of its group", recorded only by points), which this container cannot run (no docker) |
| The create as a point trigger ("the new membership", like a rename) | The same extra commit per transaction, and the same model change |
| At recovery, adopt every area file at a member's name | Breaks the documented adoption rule (a file made before its rules stays untracked until moved out and back in): a kill would adopt what a clean stop does not |

Principle 1 holds: the name is in the journal before the call returns, power-cut safe at the next fsync or FSYNCDIR,
and the bytes are recorded at points as R16 approved, the recovery point included. Cost: a record of about 100 bytes
per member made (one per rollback transaction, no fsync); a checkpoint field skipped when empty (R0's baseline holds).

### 1.2 Member calls run on their group's own worker (gap 2)
**Decision.** Beside each group's gate the engine keeps a FIFO queue and one named worker (`tree-group`) per `(TreeId,
GroupKey)`, started at its first call, joined when its tree or the recording is dropped. `TreeSession::member_then(at,
job)` resolves the group in a short actor hold and queues `job`; the worker runs it with the call held (gate, then the
group's lag), and the view answers the kernel from it, as `admit_then` and `durable_then` do. Every member call that
changes a member or may make a point goes there; reads, `getattr`, `lookup`, `readdir`, a read-only open, `flush` and
a setattr without a size stay on the view's thread, from the area. A rename across two groups runs on the first
group's worker (`GroupKey` order) holding both gates in that order.

| Option | Why not chosen |
|---|---|
| One member worker per view, as the save worker | Two groups in one view would wait on each other: "only the group's calls wait" broken within a view |
| `n_threads > 1` for the views | Every call concurrent: the view's ordering (RELEASE before a later OPEN, the handles' lock order) re-proved everywhere for one feature |
| A thread per waiting call | No arrival order, and a spawn per SQLite write |

Prior art: a serial executor per key (an actor per entity), and this repo's save worker and gate thread. Guidance:
"Multi threading sounds important" (2026-11-22); resumed work on named workers (2026-11-23). A group's worker waits
only on its own gate and lag (a built event), so it holds no other duty. Cost: a queue hand-off per member call (DB2d
reports a member write's round trip) and a thread per group in use.

## 2. Slice order: DB2c, DB2d, DB3 (DB3a, DB3b)

Package depth first; nothing concurrent (DB2d replays DB2c's API; both own `ci/trees-groups.py`). Seams: only if one pass cannot clear a slice.

| Id | Section | depends_on | Seam (each half green alone) |
|---|---|---|---|
| DB2c | §3 | DB2b | DB2c1 engine (§3.1; the views still EINVAL) / DB2c2 views, e2e, docs (§3.2 on) |
| DB2d | §4 | DB2c | DB2d1 model calls and conformance / DB2d2 power loss, bars, `performance.md` |
| DB3 | §5 (amends forms-pages §6) | DB2d | DB3a library / DB3b consumer, docs, pages deleted |

## 3. DB2c: members served through the views (the tracer)

**Goal.** A SQLite database on a tree view is recorded at its points through the mount, each change answered after its
point; a kill at any moment (before a first point too) reopens with a recovery point; only the group's calls wait.

### 3.1 Engine (`agentfs-engine`)
```rust
// tree_actor/journal/mod.rs: Entry::Member, not a step, its object from its own number (§1.1)
Entry::Member { tree: String, path: String, by: WriterAt }
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::tree_actor) struct MadeMember { pub tree: String, pub path: String, pub object: u64 }
// Checkpoint (compaction.rs) and Folded (fold.rs): members a record made that no later Point of their group lists
#[serde(default, skip_serializing_if = "Vec::is_empty")] pub members: Vec<MadeMember>,   // Checkpoint
pub(in crate::tree_actor) members: Vec<MadeMember>,                                    // Folded
// tree_actor/due.rs
impl TreeActor {
    /// Before a member's file is made: appends `Entry::Member`, mints its object, and asks `writing` with
    /// `Written::Range(0..0)` (another writer's unrecorded change makes a point first; the group is now `by`'s).
    pub(in crate::tree_actor) fn on_member_made(&mut self, tree: TreeId, path: &str, by: &WriterAt) -> Result<Answered>;
}
// `member_object` no longer mints: a name neither the tree nor a record made is `Error::NotFound`.
// `held_groups` (recovery) and `on_forking`'s set: the shape's members and the folded `MadeMember`s.
// tree_actor/groups.rs: each group's gate and its call queue
pub(crate) type GroupJob = Box<dyn FnOnce() + Send + 'static>;
impl Groups {
    /// Queues `job` behind the group's earlier jobs on its worker; never blocks; inline after `close`.
    pub(in crate::tree_actor) fn submit(&self, tree: TreeId, group: &GroupKey, job: GroupJob);
    /// No more jobs for `tree`'s groups (`None`: all); runs what is queued; joins each worker but the caller's.
    pub(in crate::tree_actor) fn close(&self, tree: Option<TreeId>);
}
// call_path.rs
impl Recording {
    /// The group whose worker runs a call at `at` (a rename of two groups: the first in GroupKey order).
    pub(crate) fn member_worker(&self, tree: TreeId, at: MemberAt<'_>) -> Result<GroupKey, Error>;
    pub(crate) fn submit_member(&self, tree: TreeId, group: &GroupKey, job: GroupJob);
    /// A client's end (`Sessions::unbind`, after the actor's lock is dropped): each of `by`'s member opens in
    /// `tree` closed by a job on its group's worker (a `closed` report; the last close's point).
    pub(crate) fn end_member_opens(&self, tree: TreeId, by: &WriterAt);
}
// Groups::close: Some(fork) where a fork is dropped, after its step, never under the actor's lock; None in Recording's drop.
// session.rs (re-exported where TreeSession is)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemberAt<'p> { Name(&'p str), Rename { from: &'p str, to: &'p str } }
pub type MemberJob = Box<dyn for<'c> FnOnce(Result<MemberCall<'c>>) + Send + 'static>;
impl TreeSession {
    pub fn member(&self, at: MemberAt<'_>) -> Result<MemberCall<'_>>;   // was `member(path)`; holds every gate of `at`
    /// Runs `job` on the group's worker, in arrival order, the call held; never on the caller's thread.
    /// `Error::Invalid` (no group) is given to `job` on the caller's thread.
    pub fn member_then(&self, at: MemberAt<'_>, job: MemberJob);
}
impl MemberCall<'_> {
    pub fn creating(&mut self) -> Result<()>;   // NEW: `on_member_made`, before the view makes the file
    pub fn renamed(&mut self) -> Result<()>;    // was `renamed(to)`: `to` is `at`'s; `Error::Invalid` for a `Name` call
    // opened, writing, truncating, truncated, synced, closed, unlinked: as built (849634f)
}
impl SessionGuard<'_> {
    /// A member its tree knows (a point recorded it, or a record made it since): served from the area, its
    /// changing calls through `member_then`. An area file it does not know is unadopted, `Untracked`.
    pub fn is_member(&self, path: &str) -> bool;
    // `node`, `node_at`, `children`: a member's name answers as not the tracked half's (NotFound, unlisted).
}
```

### 3.2 Views (`agentfs-fuse`, private, frozen as named)
`enum Half { Tracked, Untracked, Member }`: `half()` asks `is_member`, then a tracked node, then the area (unadopted),
then `serving` (`Reported` gives `Member`). `enum Open { …, Member { area: AreaOpen, handle: u64, sync: bool } }`.
Through `member_then`, answering from the job: `create` and `mknod` of a regular file (a free name: `creating`, then
the area's file, then `opened`), a write-open (`opened`; an `O_TRUNC` as `truncating(0)`, `ftruncate`,
`truncated(0)`), `write` (`writing`, `pwrite`, then `synced` when `sync`), `setattr` with a size, `fsync` of a member
write-open (`fsync(2)` on the area's descriptor, then `synced`), `release` (`closed`), `unlink` (the area's unlink,
then `unlinked`), `rename` of two members (`MemberAt::Rename`; the area's rename, then `renamed`). A rename with a
member on one side only, a `link(2)` of a member or onto a member's name: `EXDEV`, nothing changed. A view's end
waits, after its session ends and before `HostEvent::ViewEnded`, until every member job it queued has answered (as
`SaveWorker::drain`).

**Owns.** `crates/agentfs-engine/{src/**,tests/**}`, `crates/agentfs-fuse/src/**`, `ci/e2e-trees-groups.sh` (new),
`ci/trees-groups.py` (new), `.github/workflows/image.yml` (job `trees-groups`), `docs/trees.md` ("Members and points",
"The journal"'s records), `docs/guarantees.md` ("Files changed in place", "Crash and power loss", "Tree views":
members), `docs/library/{engine,filesystem}.md`, `docs/architecture.md` rows.

**Acceptance (the real artifact).** The tracer (CI, `image.yml` `trees-groups`, ext4, as `ci/e2e-trees-tracer.sh`):
`*.db* agentfs.commit=fsync agentfs.group=sqlite`; three `python3` SQLite writers committing numbered rows through the
mount (`delete` at `FULL`; WAL at `FULL`, `wal_autocheckpoint=10`; WAL at `OFF`); the host `docker kill`ed at a seeded
moment (`AGENTFS_GROUPS_SEED` replays it), one seed class before any first point (a new database at `OFF`); reopened,
resumed, stopped cleanly; pushed to a bare remote and through `ci/git-http-server.sh`. Every `Point by` commit
restored with every member by the reader (`git archive` of `pieces/`, cut to `lines/`'s length; a hot `-journal`
beside its database) passes `integrity_check` with rows 1..k; every row a `FULL` writer saw committed before the kill
is in the first point after it; points per transaction printed (rollback: 1); no `tree Unadopted` line; a tracked
file's writes in that view during a copy answered (p99 printed, no bar).

Local tests. `tests/it/tree_groups.rs`: (1) `a_member_made_before_its_first_point_is_recovered` (made, written,
killed, reopened: `is_member`, and the recovery point holds it); (2) `a_compaction_keeps_a_member_no_point_recorded`;
(3) `a_member_made_and_gone_before_a_kill_is_not_in_the_recovery_point`; (4)
`member_calls_run_on_their_groups_worker_in_order` (not the caller's thread; FIFO); (5)
`a_held_group_holds_only_its_own_worker` (the test holds A's call: B's job answers, A's after the drop); (6)
`a_rename_between_two_groups_makes_a_point_in_each`; (7) `a_clients_end_closes_its_member_opens_with_a_point`; (8)
`a_member_is_not_presented_as_a_tracked_entry`. `tree_view.rs`: (9)
`a_member_call_waits_on_its_group_not_on_the_views_thread` (unanswered while the test holds the group; a tracked write
in that view answers); (10) `a_member_is_served_from_the_area_and_recorded_at_its_points` (answered from the worker;
one listing entry, an area inode); (11) `renames_and_links_across_forms_fail_with_exdev` (nothing changed); (12)
`a_member_made_then_killed_is_reported_after_reopen`; (13) `a_views_end_waits_for_its_member_calls`. A test waits on a
channel, `recv_timeout` only as a hang guard.

**Mutation probes** (each must fail the tests named). `Entry::Member` not appended (1, 2, 12, the e2e's first-point
seed); the fold ignores it (1); the checkpoint drops `members` (2); the copy errs on a gone member (3); `member_then`
runs `job` inline (4, 9); one worker per tree (5); a cross-group rename points one group (6); `unbind` leaves member
opens (7); the session presents a member (8, 10); `is_member` reads the shape only (12); a rename across forms passed
through (11); the view's end not waiting (13); the reader restoring the database alone (the e2e's hot-journal point).

**Commands.** `forms-pages.md` §0.6 for `agentfs-engine` and `agentfs-fuse`; `cargo nextest run -p agentfs-engine
--features failpoints`; `cargo nextest run -p agentfs-conformance --test baseline` (unchanged: no group, no new byte);
`bash -n` and `shellcheck` on the script; `python3 -m py_compile ci/trees-groups.py`. CI only: the tracer (FUSE,
docker), every other `ci/e2e-trees*.sh`, phase 1's mounts.

## 4. DB2d: groups replayed and measured

**Goal.** The model's group calls replay on the real library and on real mounts and agree with a fresh model after
every call; conformance reads `pieces/`; a power cut at each replayed fsync keeps every acknowledged commit; bars 1-6
and the 1 GiB and `auto_vacuum=FULL` runs reported.

```rust
// crates/agentfs-model/src/calls.rs
pub enum RecordedCall { …, Group(crate::groups::Call) }          // each group call World::group_calls makes, in order
pub trait TreeCalls { …
    fn open_member(&mut self, c: &Caller, path: &str) -> Result<Self::Open, CallError>;   // O_CREAT|O_RDWR
    fn member_write(&mut self, h: Self::Open, at: u64, bytes: &[u8]) -> Result<(), CallError>;
    fn member_truncate(&mut self, h: Self::Open, len: u64) -> Result<(), CallError>;
    fn member_fsync(&mut self, h: Self::Open) -> Result<(), CallError>;
    fn close_member(&mut self, h: Self::Open) -> Result<(), CallError>;
    fn unlink_member(&mut self, c: &Caller, path: &str) -> Result<(), CallError>;
    fn rename_member(&mut self, c: &Caller, from: &str, to: &str) -> Result<(), CallError>;  // errno EXDEV across forms
    fn link_member(&mut self, c: &Caller, from: &str, to: &str) -> Result<(), CallError>;    // always errno EXDEV
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupShown { pub writer: String, pub members: BTreeMap<String, Vec<u8>> }
pub trait History<T: ?Sized> { …
    /// Group `group` as tree `t`'s head holds it; `None` before any point.
    fn group(&mut self, system: &T, t: TreeId, group: &str) -> Result<Option<GroupShown>, CallError>;
}
// crates/agentfs-conformance: Library (TreeSession::member, MemberAt), Mounted (syscalls), EngineHistory::group
// (pieces/ in index order, cut to lines/'s length, envelope-3 read), Invariants::after: after every group call,
// the system's group equals the fresh model's.
```

**Owns.** `crates/agentfs-model/src/{calls.rs,world.rs,world/points.rs}` (group calls recorded and replayed only),
`crates/agentfs-conformance/{src/**,tests/**}`, `crates/agentfs-model/VERIFYING.md` (Phase 1),
`ci/power-loss-trees*.sh`, `.github/workflows/{phase-1.yml,image.yml}` (a `groups` leg, `trees-groups-bars`),
`ci/trees-groups.py` and `ci/e2e-trees-groups.sh` (`bars`), `docs/performance.md`.

**Acceptance.** Local: conformance's regression tier with the `groups` regression seeds replayed on the library; a
`git_history` test on a library-built repository (every index, ceil(length/4096) pieces, the last partial, one shared
zero blob for a hole, an emptied member without a folder, `envelope-3` only where `pieces/` is). CI: those seeds on
mounts (phase 1); the power-loss `groups` leg (`delete` and WAL at `FULL`: at each replayed fsync mark the reopened
volume's latest point holds every row committed before it and passes `integrity_check`); bars 1-6 (100 MiB, 1,000
points, per point and per transaction), a miss a warning; the 1 GiB and `auto_vacuum=FULL` figures; a member write's
round trip p50/p99 (§1.2's cost); 64-way folders only if bar 1 or 4 misses. The model's digest must not move (CI's
`ci/model-digest.sh check`); if it does, erratum and STOP (goldens are recorded only through `ci/model-docker.sh`).

**Probes.** `Library::member_fsync` reports no `synced` (a G3 seed's mismatch); `EngineHistory::group` drops the last
partial piece (the `git_history` test); it reads the database alone (a hot-journal seed); the power-loss check taking
the latest point without its fsync mark (a planted `Recording::member_synced` that skips `durable_all`, on a scratch
branch: CI-only).

**Commands.** §0.6 for `agentfs-model` and `agentfs-conformance`; conformance's regression tier. NOT RUN here: the
model through `ci/model-docker.sh` (no docker). CI only: phase 1's mounts, power loss, the bars.

## 5. DB3: amendments to forms-pages §6 (the rest of §6 binds)

- **Seam** (§6 had none): DB3a, the library (the opaque verdict, `queue::Key::Group`, `AtPoints::forking`,
  `Pieces::assemble`, takes, syncs and `Tree::install` of members, `TakeRecord.forms` and `.kept`, the views'
  invalidation of a member's area inode after a take writes it); DB3b, the consumer (Hermes example, `ci/hermes`,
  `hermes.yml`'s CSI job, `ci/e2e-csi-forks.sh`'s group landing, runbook, docs moved, pages deleted, full model run).
- **`TakeRecord.forms`** (the R2 review erratum's "owned by DB2", empty in `takes.rs`) is DB3a's. `docs/performance.md`
  moves to DB2d; the full model run stays at DB3b's end.
- **A take or sync writing a member** holds its gate (`Groups::hold`) once no member is open, so only that group's
  worker waits; DB3a owns `crates/agentfs-fuse/src/**` for the invalidation only.
- **A fork's point** covers the shape's and the made members (§3.1), gates in `GroupKey` order before the actor's
  lock. A member made in a fork and not yet pointed lands only after its group's next point there.

## 6. End goals, each with its slice (updates forms-pages §0.4)

Principle 1 for members (a made name journaled, a kill's recovery point, a power cut at fsync): DB2c (§1.1, tests 1-3,
12, the tracer) and DB2d (power loss). Only the group's calls wait, within a view too: DB2c (§1.2, tests 4, 5, 9).
Restorable at every point with every member: DB2c (the tracer), DB2d (conformance). The model's rules on the real
library and mounts, and the bars: DB2d. Groups whole in forks and landing, Hermes, the pages deleted: DB3a, DB3b.
Not in this cut (orchestrator's beads, errata "agentfs-ei0"): ei0's model scenarios and digest lines, and removing
`File::object` from the referee. Owner questions: none (§1's are design choices).
