# DB2 re-cut: the rest of database groups, and DB3 amended (frozen, code architect, 2026-12-01, review round 1)

Re-cuts what DB2b left (errata "2026-12-01, DB2b"; 849634f). `forms-pages.md` §0 binds; §5.1-§5.6 where not changed
here; §6 as amended in §5. Precedence: OWNER-GUIDANCE.md, frozen code, this page, forms-pages.md, the design pages. A
contradiction is an erratum (`.claude/errata.md`) and STOP. Commit only your owned paths, named in the commit; every
command FOREGROUND, one Bash call, long timeout. "(review n)" names the review round's finding n a line answers.
**Built** (836b6ec, 849634f): the vocabulary, `AtPoints`, `Pieces`, `Value::Opaque`, Rules' lines, points copied off
the actor's lock with the group's gate held, `pieces/`, `envelope-3`, the group's lag, the recovery point, `MemberCall`.
**Left**: the two gaps (§1), the views (EINVAL today), the tracer, conformance and the model's group calls, power loss,
the bars, `docs/guarantees.md`, then DB3.

## 1. The two gaps, decided (design choices, revisable; none is the owner's policy)

### 1.1 A group is adopted whole, by one durable record (gap 1; review 1, 2, 7, 8)
**Decision.** Adoption is a group's, never a name's. A tree's group is *adopted* while its shape holds a member of it or
the fold holds its `Entry::Group { tree, group, form, by }`: a journal record, not a step (no commit, no lag), appended
**and made durable** before the group's first file, made by the first create or rename onto one of its names while none
is taken (no area file, no tracked entry). In an adopted group every regular area file at its names is a member, known
or not: the area is the truth for presence, so no member's create, rename or unlink is journaled, the recovery point
copies them all and `member_object` mints for a name no point recorded (both as built). A group not adopted while a name
of it is taken (an `x.db` left by `*.db -agentfs`, a tracked `x.db` of another form) is not adoptable: its new names are
made unadopted (`Untracked`) and said at each open as `tree Unadopted`; moving all its files out and back in adopts it
whole. The record carries the form (a later change of Rules does not move the group). The fold keeps one entry per
`(tree, group)`, dropped at a `Point` of the group (the shape decides from there; a point with no member leaves it
fileless and unadopted, and the next create adopts it again) and at its tree's `Change::Drop`.

| Option | Why not chosen |
|---|---|
| A record per member name made (`Entry::Member`, the first cut) | A group half adopted: an unadopted `x.db` beside a member `-journal` fails every point (review 1); renames not journaled (2); a lifecycle per name (7); a record per transaction with a power-cut window before its file (8) |
| A step `Change::Create` per member | A commit per rollback transaction against "A makes sense" (one point per rollback transaction, 2026-12-01), and a change to rule 16 this container cannot run (no docker) |
| At recovery, adopt every area file at a group's names | A kill would adopt what a clean stop does not (the documented adoption rule) |

Principle 1 holds as R16 approved it: members are recorded at points, the recovery point included, and an adopted group
is known at every open, after a kill or a power cut, its record durable before its first file. No member's presence
rests on a later record, so FSYNCDIR's order stays as built (review 8). Cost: one journal fsync per adoption.

### 1.2 Member calls run on their group's own worker (gap 2; review 3, 4, 5, 11, 13)
**Decision.** Beside each group's gate, a FIFO queue and one named worker (`tree-group`) per `(TreeId, GroupKey)`, a
serial executor per key (an actor per entity; this repo's save worker). A submit with none running starts one; it ends
when its queue is empty and its group has no write-open (the last `closed`'s event): threads bounded by groups with a
member open. `member_then(at, job)` resolves the group in a short actor hold and queues `job`, run with the call held
(gate, then the group's lag); the view answers the kernel from it. Every call that changes a member or may make a point
goes there; reads, `getattr`, `lookup`, `readdir`, a read-only open, `flush`, a setattr without a size stay on the
view's thread. A rename across two groups runs on the first's worker (`GroupKey` order) holding both gates. One
contract (review 13): `Err`, `job` dropped unrun for the caller to answer; `Ok`, `job` run once on the worker, never
inline. Lock order in a job (review 11): gates, the actor, the view's handles; no `MemberCall` method under a view lock.
Cost: a hand-off per member call (DB2d reports its round trip) and a thread per group with an open.

**What a worker waits on (review 4).** Its gate (held otherwise only by a cross-group rename's worker, the stop, DB3's
takes and forks) and its group's lag: waits every call of the group makes anyway, in order. The disk is not the group's
wait: `synced` appends and returns; the view answers the fsync by `durable_all_then` (the waiting primitive). No gate's
holder waits for its group's worker (a take waits for the idle event first, §5). The owner, 2026-11-23, to "resumed
work run on named workers that never block": "I agree with the background worker thread. That and putting all the
conditions and waits in the same oolong seem like it will cover many edge cases." My reading, not his words: the hazard
was "core duties and resumed work run on whichever thread happens to pass"; this worker has one duty, its record-number
waits on the primitive. If he means no wait at all, the continuation row is the alternative.

| Option | Why not chosen |
|---|---|
| One member worker per view | Two groups in one view would wait on each other |
| `n_threads > 1` for the views | Every call concurrent: the view's ordering (RELEASE before a later OPEN, the handles' lock order) re-proved everywhere for one feature |
| Continuations on the waiting primitive over a shared pool (`admit_then`'s shape; no job waits) | The copy (up to 64 MiB of reads) still needs a thread that is neither the view's nor the gate thread, so a pool anyway; a gate no thread holds, released from callbacks: machinery for waits only the group's calls feel |
| A thread per waiting call | No arrival order, and a spawn per SQLite write |

**The kernel's directory lock (review 3): a cost stated, not removed.** Linux holds a directory's lock through a CREATE,
MKNOD, UNLINK or RENAME in it, and shared for a lookup of an uncached name (the views' TTLs are zero). A member's such
call holds it while queued and while making a point (a rollback commit's point is inside the `-journal`'s UNLINK), so
other files' creates, renames, unlinks and first lookups in that directory wait too, for a delta copy (whole only at a
group's first point or after a failed copy); reads, writes and opens of names looked up do not. Removing it means
answering a commit before its point, against principle 1. The owner weighed this class on 2026-11-23 ("that delete and
its directory wait": "The "wait" option sounds like a safe and sensible default for a baseline"). DB2c's tracer
measures it; docs/trees.md advises a database in its own directory.

## 2. Slice order: DB2c, DB2d, DB3 (DB3a, DB3b)

Package depth first, nothing concurrent (DB2d replays DB2c's API). Seams only if one pass cannot (docs travel: review 12).

| Id | Section | depends_on | Seam (each half green alone) |
|---|---|---|---|
| DB2c | §3 | DB2b | DB2c1 engine (§3.1), with docs/trees.md's adoption, recovery and journal lines and the runbook; views still EINVAL / DB2c2 views, e2e, the rest of the docs |
| DB2d | §4 | DB2c | DB2d1 model calls and conformance / DB2d2 power loss, bars, `performance.md` |
| DB3 | §5 (amends forms-pages §6) | DB2d | DB3a library / DB3b consumer, docs, pages deleted, the full model run |

## 3. DB2c: members served through the views (the tracer)

**Goal.** A SQLite database on a tree view recorded at its points through the mount, each change answered after its
point; a kill at any moment reopens with a recovery point; a group adopted whole; only its calls wait in agentfs.

### 3.1 Engine (`agentfs-engine`)
```rust
// tree_actor/journal/mod.rs: not a step; appended and made durable before the group's first file (§1.1)
Entry::Group { tree: String, group: String, form: Form, by: WriterAt }
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::tree_actor) struct AdoptedGroup { pub tree: String, pub group: String, pub form: Form }
// Checkpoint and Folded: one per (tree, group); removed at a Point of the group and at the tree's Change::Drop
#[serde(default, skip_serializing_if = "Vec::is_empty")] pub groups: Vec<AdoptedGroup>,      // Checkpoint
pub(in crate::tree_actor) groups: BTreeMap<(TreeId, GroupKey), Form>,                      // Folded
// tree_actor/due.rs
pub(in crate::tree_actor) enum Adoption { Adopted(Form), Adopts(Form), Taken }
impl TreeActor {
    /// Adopted, adopted by a first file at `path`, or not adoptable; `Error::Invalid` for a name of no group.
    pub(in crate::tree_actor) fn adoption(&self, tree: TreeId, path: &str) -> Result<Adoption>;
    /// Appends `Entry::Group`; the caller makes it durable before the file is made.
    pub(in crate::tree_actor) fn on_group_adopted(&mut self, tree: TreeId, group: &GroupKey, form: Form,
        by: &WriterAt) -> Result<RecordNo>;
}
// MemberOpen gains `object: u64`, fixed at the open; reports through a handle use it, never the path (a RELEASE after
// its file's UNLINK reports `closed`: review 6). `held_groups`, `on_forking`: the shape's and the folded groups; one
// group's failed recovery is said, the open goes on. `unadopted()` skips adopted groups, names non-adoptable ones'.
// tree_actor/groups.rs: each group's gate, queue and worker
pub(crate) type GroupJob = Box<dyn FnOnce() + Send + 'static>;
impl Groups {
    /// Behind the group's earlier jobs, its worker started if none runs; never inline. `Err(job)` after `close`.
    pub(in crate::tree_actor) fn submit(&self, tree: TreeId, group: &GroupKey, job: GroupJob) -> Result<(), GroupJob>;
    pub(in crate::tree_actor) fn open_began(&self, tree: TreeId, group: &GroupKey);
    pub(in crate::tree_actor) fn open_ended(&self, tree: TreeId, group: &GroupKey);  // none left, queue empty: it ends
    /// No more jobs for `tree`'s groups (`None`: all); runs what is queued; joins each worker but the caller's.
    pub(in crate::tree_actor) fn close(&self, tree: Option<TreeId>);
}
impl Recording {   // call_path.rs
    /// The group whose worker runs a call at `at` (a rename of two groups: the first in GroupKey order).
    pub(crate) fn member_worker(&self, tree: TreeId, at: MemberAt<'_>) -> Result<GroupKey, Error>;
    pub(crate) fn submit_member(&self, tree: TreeId, group: &GroupKey, job: GroupJob) -> Result<(), Error>; // Stopped
    /// A client's end (`Sessions::unbind`, unlocked): each of `by`'s member opens closed by a job on its worker.
    pub(crate) fn end_member_opens(&self, tree: TreeId, by: &WriterAt);
}
// Recording's drop: `Groups::close(None)` before `make_all_durable` and `shut_down` (review 5). `close(Some(fork))` after
// a fork's drop step, unlocked; `drop_fork` is `Error::Busy` while the fork has a member write-open (review 7).
// session.rs (re-exported where TreeSession is)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemberAt<'p> { Name(&'p str), Rename { from: &'p str, to: &'p str } }
pub type MemberJob = Box<dyn for<'c> FnOnce(Result<MemberCall<'c>>) + Send + 'static>;
impl TreeSession {
    pub fn member(&self, at: MemberAt<'_>) -> Result<MemberCall<'_>>;   // was `member(path)`; `at`'s gates, then the lag
    /// `Ok`: `job` runs once on the group's worker, in arrival order, with the call held or its error. `Err`
    /// (`Invalid`: no group, or not adoptable; `Stopped`): `job` is dropped unrun and the caller answers.
    pub fn member_then(&self, at: MemberAt<'_>, job: MemberJob) -> Result<()>;
}
impl MemberCall<'_> {
    /// A free name, in this order by construction (review 10): `Entry::Group` durable when this file adopts its group;
    /// asked as a write of `0..0` (another writer's change makes its point first; an empty member is pointed); the
    /// area's file (`O_CREAT|O_EXCL|O_RDWR`); its write-open's handle. `Exists`: a taken name; `Invalid`: not adoptable.
    pub fn create(&mut self, mode: u32, owner: FileOwner) -> Result<(OwnedFd, u64)>;
    /// The area's unlink of `at`'s name, then its report (a point if due).
    pub fn unlink(&mut self) -> Result<()>;
    /// `at`'s rename: `to`'s group adopted first when this adopts it, the area's rename, then its report (a point in
    /// each group it leaves or joins). `Error::Invalid` for a `Name` call or a group not adoptable.
    pub fn rename(&mut self) -> Result<()>;
    pub fn synced(&mut self, handle: u64) -> Result<()>;   // a point if due, appended; no disk wait (`durable_all_then`)
    // opened, writing, truncating, truncated, closed: as built (849634f); unlinked, renamed(to): removed.
}
impl SessionGuard<'_> {
    /// A name of an adopted group, present or free, or a free name of a group a file there would adopt; `false` for
    /// a group not adoptable (its names `Untracked`, unadopted).
    pub fn is_member(&self, path: &str) -> bool;
    // `node`, `node_at`, `children`: a member's name answers as not the tracked half's (NotFound, unlisted).
}
```

### 3.2 Views (`agentfs-fuse`, private, frozen as named)
`enum Half { Tracked, Untracked, Member }`: `half()` asks `is_member`, then a tracked node, then the area (`Reported`
without `is_member`: `Untracked`). `enum Open { …, Member { area: AreaOpen, handle: u64, sync: bool } }`. On the
worker: `create`/`mknod` (`create`; `mknod` then `closed`; `Exists` without `O_EXCL` opens), a write-open (`opened`;
`O_TRUNC`: `truncating(0)`, `ftruncate`, `truncated(0)`), `write` (`writing`, `pwrite`, `synced` when `sync`), a sized
`setattr`, `fsync` (`fsync(2)`, `synced`), `release` (`closed`), `unlink`, a rename of two members; `synced` answered
by `durable_all_then` once the call drops; a `member_then` `Err` on the view's thread (EINVAL, `Stopped` EIO). A rename
with a member on one side only, a `link(2)` of or onto a member: `EXDEV`, nothing changed. A view's end waits, after its
session ends and before `HostEvent::ViewEnded`, for every member job it queued (as `SaveWorker::drain`).

**Owns.** `crates/agentfs-engine/{src/**,tests/**}`, `crates/agentfs-fuse/src/**`, `ci/e2e-trees-groups.sh` and
`ci/trees-groups.py` (new), `image.yml` (job `trees-groups`), `docs/trees.md` ("Members and points" with adoption and
the directory wait, "The journal"), `docs/guarantees.md` (files changed in place, crash and power loss, tree views),
`docs/runbooks/recording-failures.md` (`tree PointFailed`, `tree StopFailed`, a group's `tree Unadopted` and adopting
it whole, a `tree-group` worker that does not answer; review 14), `docs/library/{engine,filesystem}.md`, architecture.

**Acceptance (the real artifact).** The tracer (CI, `image.yml` `trees-groups`, ext4, as `ci/e2e-trees-tracer.sh`):
`*.db* agentfs.commit=fsync agentfs.group=sqlite`; `python3` writers commit numbered rows through the mount, each row
logged outside it once its `COMMIT` returned (`delete` at `FULL` by two processes taking turns; WAL at `FULL`,
`wal_autocheckpoint=10`; WAL at `OFF`); the host `docker kill`ed at a seeded moment (`AGENTFS_GROUPS_SEED`), one class
before any first point (a new database at `OFF`), one in a copy (the job's `--features failpoints` build over the
image's binary, `AGENTFS_FAILPOINTS=tree.point_copy=kill@<n>`, a 4 MiB transaction); reopened, resumed, stopped, pushed
to a bare remote and through `ci/git-http-server.sh`. Checks (review 9): every `Point by` commit restored with every
member (`pieces/` cut to `lines/`'s length; a hot `-journal` beside its database) passes `integrity_check` with rows
1..k; **every commit a `FULL` writer logged is the last row of a point of its group** (forms-pages §5.4); the recovery
point holds every row logged before the kill; each point names one writer, each `delete` turn starts after a point;
points per transaction printed (rollback: 1); no `tree Unadopted`. Printed p50/p99, no bar (review 3): a tracked file's
write in the view during a copy; a tracked file's create, rename and unlink in the database's directory and another.

Tests (`tests/it/tree_groups.rs`) and the probe each must fail: (1) `a_group_adopted_before_its_first_point_is_recovered`
(`Entry::Group` not appended or not folded); (2) `a_compaction_keeps_an_adopted_group` (the checkpoint drops it); (3)
`a_member_made_and_gone_before_a_kill_is_not_in_the_recovery_point` (the copy errs on a gone member); (4)
`member_calls_run_on_their_groups_worker_in_order` (`job` run inline); (5) `a_held_group_holds_only_its_own_worker` (one
worker per tree); (6) `a_rename_between_two_groups_makes_a_point_in_each` (one group pointed); (7)
`a_clients_end_closes_its_member_opens_with_a_point` (`unbind` leaves them); (8)
`a_member_is_not_presented_as_a_tracked_entry`; (14) `a_group_is_adopted_whole` (beside an unadopted `x.db`, a new
`x.db-journal` stays unadopted, no point; moved out and in, all members); (15)
`a_member_renamed_onto_a_free_name_then_killed_is_recovered`; (16) `an_adoption_is_durable_before_its_first_file`; (17)
`the_stops_point_follows_every_member_call` (a job held mid-call; groups not closed first); (18)
`a_release_after_its_members_unlink_reports_closed` (a close looked up by path); (19)
`a_dropped_forks_groups_leave_the_fold` (the open after); (20) `member_then_refused_drops_its_job_unrun`; (21)
`a_groups_worker_ends_with_its_last_open`. `tree_view.rs`: (9) `a_member_call_waits_on_its_group_not_on_the_views_thread`
(`job` inline); (10) `a_member_is_served_from_the_area_and_recorded_at_its_points`; (11)
`renames_and_links_across_forms_fail_with_exdev` (an unadoptable group's name too); (12)
`a_member_made_then_killed_is_reported_after_reopen` (`is_member` reads the shape only); (13)
`a_views_end_waits_for_its_member_calls`. The tracer's probes: the reader restoring the database alone; a point dropped
per transaction. Tests wait on channels, `recv_timeout` only as a hang guard.

**Commands.** §0.6 for `agentfs-engine` and `agentfs-fuse`; `cargo nextest run -p agentfs-engine --features failpoints`;
`-p agentfs-conformance --test baseline` (unchanged); `-p agentfs-repo`; `bash -n`, `shellcheck`, `py_compile`. CI
only: the tracer (FUSE, docker), every other `ci/e2e-trees*.sh`, phase 1's mounts.

## 4. DB2d: groups replayed and measured

**Goal.** The model's group calls replay on the library and on mounts and agree with a fresh model after every call;
conformance reads `pieces/`; a power cut at each replayed fsync keeps every acknowledged commit; bars 1-6 reported.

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
// agentfs-conformance: Library (TreeSession::member, MemberAt, MemberCall's create, unlink and rename: review 10),
// Mounted (syscalls), EngineHistory::group (pieces/ in index order, cut to lines/'s length, envelope-3 read),
// Invariants::after: after every group call, the system's group equals the fresh model's.
```

**Owns.** `crates/agentfs-model/src/{calls.rs,world.rs,world/points.rs}` (group calls recorded and replayed only),
`crates/agentfs-conformance/{src/**,tests/**}`, `VERIFYING.md` (Phase 1), `ci/power-loss-trees*.sh`, `phase-1.yml` and
`image.yml` (a `groups` leg, `trees-groups-bars`), `ci/trees-groups.py`, `ci/e2e-trees-groups.sh` (`bars`), performance.md.

**Acceptance.** Local: conformance's regression tier with the `groups` seeds replayed on the library; a `git_history`
test on a library-built repository (every index, ceil(length/4096) pieces, the last partial, one shared zero blob for a
hole, an emptied member without a folder, `envelope-3` only where `pieces/` is). CI: those seeds on mounts (phase 1);
the power-loss `groups` leg (`delete` and WAL at `FULL`: at each replayed fsync mark the reopened volume's latest point
holds every row committed before it and passes `integrity_check`; a new database's group adopted at every mark after its
first file); bars 1-6 (100 MiB, 1,000 points, per point and per transaction), a miss a warning; the 1 GiB and
`auto_vacuum=FULL` figures; a member write's round trip p50/p99; 64-way folders only if bar 1 or 4 misses. The model's
digest must not move (`ci/model-digest.sh check`), else erratum and STOP (goldens only through `ci/model-docker.sh`).
Probes: `Library::member_fsync` without `synced` (a G3 seed); `EngineHistory::group` dropping the last partial piece
(`git_history`) or reading the database alone (a hot-journal seed); a member fsync answered before `durable_all_then`
(scratch branch, CI-only power-loss leg). Commands: §0.6 for `agentfs-model` and `agentfs-conformance`; conformance's
regression tier. NOT RUN here: the model through `ci/model-docker.sh` (no docker). CI only: mounts, power loss, bars.

## 5. DB3: amendments to forms-pages §6 (the rest of §6 binds)

- **Seam:** DB3a, the library (the opaque verdict, `queue::Key::Group`, `AtPoints::forking`, `Pieces::assemble`,
  takes, syncs and `Tree::install` of members, `TakeRecord.forms` (the R2 erratum's "owned by DB2") and `.kept`, the
  views' invalidation of a member's area inode after a take); DB3b, the consumer (Hermes example, `ci/hermes`,
  `hermes.yml`'s CSI job, `ci/e2e-csi-forks.sh`'s group landing, runbook, docs moved, pages deleted, the full model run
  with a `journal_mode=persist` scenario: the R0-R2 erratum's "its model run", review 14).
- **A take or sync writing a member** waits for the group's idle event (no write-open, an empty queue: what ends its
  worker), then holds its gate before `Lands::with` locks the actor; DB3a owns `agentfs-fuse` for the invalidation only.
- **A fork's point** covers the shape's and the folded groups, gates in `GroupKey` order before the actor's lock; under
  the lock it checks it holds the tree's whole adopted set, else goes round again after the new adoption's record.
- **The Hermes example** adopts its databases whole: its migration Job moves each one's files out and back in.

## 6. End goals, each with its slice (updates forms-pages §0.4)

Principle 1 for members: DB2c (§1.1; tests 1-3, 12, 14-16; the tracer), DB2d (power loss). Only the group's calls wait,
within a view too: DB2c (§1.2; tests 4, 5, 9); the directory wait measured and brought to the owner: DB2c's report. The
stop after every member call: DB2c (17). Every returned commit a restorable point: DB2c (tracer), DB2d (conformance). The
model on the library and mounts, the bars: DB2d. Groups in forks and landings, Hermes, pages deleted, `persist`: DB3.
Runbook: DB2c. Not in this cut (errata "agentfs-ei0"): ei0's model scenarios, `File::object` out of the referee. Owner
questions: none before building; §1.2's reading of "never block" is open to his correction.
