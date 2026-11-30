# Storage forms: the recording layer's interfaces

**Proposed, not built.** How a tracked file is recorded and stored becomes two contracts of the tree engine's
recording layer, with today's lines and the database groups' pieces as their implementations. The commit that lands
the last slice deletes this page and moves the behaviour into [trees](../../trees.md) and the
[library pages](../../library/agentfs.md).

**Layer: Module** (Domain · System · Service · **Module** · Interfaces · Implementation), below the accepted
[database groups](database-groups.md) page: a new crate, two contracts, who owns what, each contract sketched with
its error union. Exact signatures are the Interfaces step, frozen by the code architects in each slice.

**What you are asked:** one choice, general guidance.

| # | Question | Recommended |
|---|---|---|
| Q1 | Is lines moved behind the contracts before the database-groups tracer, or after it? | A: before |

**What changed since your last look:** "one interface or two" is decided (two); the receipt comes from the journal's
one append for every step; views no longer see a form; a form follows its name; the third form's limits are stated.

The owner, 2026-11-30: "this needs a design pass. it sounds like we need some new interfaces for the recording layer,
and then the "lines" and "pieces" strategies can become implementations of those interfaces".

## Today

```text
 view call ─▶ call path (actor) ─▶ journal ─▶ builder ─▶ commit ─▶ checkout, takes ─▶ landing rules
                 │                               │          │            │                  │
                 │ ✗ no place to say             │ lines:   │ lines:     │ lines: files/    │ lines:
                 │   "a point is due"            │ 5 arms,  │ files/,    │ tree checkout,   │ File.lines,
                 │                               │ link arm │ 4 decoders │ take record      │ sync's last_lines
 Rules ─ Placement::Tracked ─▶ ✗ dropped: no record holds a file's form; FUSE decides its half from Rules itself
```

"Lines" is spread over the builder, the commit layout, the tree's paired maps, the checkout, take and the landing
rules' names. Pieces would add a second copy of each, and a trigger lines never needed.

## Requirements and background

**Requirements** (asked as absolute and answered yes): **R1** (2026-11-09) this page lives only until its slices are
built. **R2** (2026-11-20) asked which version wins "when the history builder's rebuild of a saved file disagrees with
what the workload saved": "A", what the workload saved, the commit flagged. Applying it to a point is database
groups' design choice, not his words.

**Background** (guidance; [OWNER-GUIDANCE.md](../../../OWNER-GUIDANCE.md)): principle 1 ([AGENTS.md](../../../AGENTS.md));
close not waiting for the disk, fsync keeping its POSIX promise ("A", 2026-11-21); "My biggest concern right now is
latency" (2026-11-21); database groups ("yes, im good with this proposal", 2026-11-30); "It's all event driven" (2026-10-24).

**Goals** (from the brief that started this pass; proposed, not the owner's words):

| Goal | Delivered by |
|---|---|
| lines and pieces implement the same contracts | `Trigger` (`AtClose`, `AtPoints`), `Store` (`Lines`, `Pieces`) |
| a third form is a new implementation | [a third form](#a-third-form): for some; the rest's edits stated |
| no form leaks; pure logic; one owner per module | the forms crate's privacy and `no_std` rank; `Serving`; the module table |
| principle 1 enforced by the contract; R2 | `Recorded` (design rule 1); `Store::derive` reads only recorded bytes |
| lines unchanged in result | slices R0 to R2 |

**New terms**

| Term | Meaning | Why needed | Could be |
|---|---|---|---|
| form | a tracked file's pair: when it is recorded, how history keeps it | one answer from Rules | your "strategy" |
| trigger | the "when" half: at its last close, or at its group's points | the actor's question | database groups' "Trigger" |
| store | the "how kept" half: derived, laid out, checked out, read back | the builder's question | Rules' "store hints" |
| serving | where a name's bytes live between steps: journal, reported plain file, untracked | all the views need | the views' "half" |
| receipt | `Recorded`: proof the journal appended through a record | durability waits on it alone | a record number |
| opaque value | a value the landing rules judge as one version, won or lost whole | their second kind | [large files](large-and-binary-files.md)' "opaque unit" |

## The proposed shape

```text
 view call ─▶ views (FUSE) ── session.serving(name) ─▶ Journal · Reported · Untracked
                │ the call; for a reported file: write range, fsync, close, unlink, rename
                ▼
 actor ── Triggers.<event>(form) ─▶ agentfs-forms (pure) ─▶ Due: nothing · save · point
   │ record_due(Due); a call's frames; namespace steps; takes
   ▼
 journal.append(step) ─▶ Recorded ─▶ Durability.make_durable(Recorded)        (the one maker)
   │ steps
   ▼
 builder ── Stores.derive · lay_out · remove ─▶ agentfs-forms (pure, over ports)
   │ format.rs: fan-out, names/, dirs/, the lines/ leaf, the envelope
   ▼
 History ── Stores.check_out · bytes · assemble ─▶ take, sync ─▶ landing rules: Value::Lines · Value::Opaque
```

| Module | Takes | Gives | Never |
|---|---|---|---|
| Rules | `info/attributes` | `Placement::Tracked(Form)`; refuses pairs it cannot build | reads a file; judges a trigger |
| triggers (`forms::when`) | a call's facts, the file's `Form` | a `Due` | appends, copies, fsyncs, reads bytes, locks |
| stores (`forms::keep`) | images and blobs through ports; the prior value; what changed | a `FileValue`, its entries, checkout, parts | reads the journal, writes a commit, runs a process |
| session (engine) | a name | `Serving`: from the object's form, else Rules' | anything else |
| actor | a `Due` | the step: a save, or a point copied under its group's hold | decides when a step is due; knows a store |
| journal | every step | the one append, `Recorded`; Durability over it | names a form, but as a stored value |
| builder, `format.rs` | steps | commits: fan-out, `names/`, `dirs/`, the `lines/` leaf, envelope | derives a value; names a store's folder |
| History | commits | checkouts through `Stores`; verify's replay of saves (R2's flag) | branches on a form |
| landing rules | `Value::Lines` or `Value::Opaque` | decisions, as today | names a form or a store |
| views (FUSE) | `Serving` | the call routed; a reported file's calls reported | names a form; asks Rules |

## Canonical shape

**Domain.** Rules' answer gains the form ([Rules domain](../domains/rules.md#2-database-groups-size-and-store-hints)
already holds groups and store hints). The landing rules gain the opaque value, in the [git model](../git-model.md) at
database groups' slice 1.

| Prior art | What it proves | Used here as |
|---|---|---|
| git attributes: `filter=` (clean, smudge), `merge=` with built-in `text` and `binary` drivers | a path attribute picks the store; merging needs few kinds, not one per format | Rules picks `Form`; `Value::{Lines, Opaque}` |
| [Strategy](https://refactoring.guru/design-patterns/strategy), [Template Method](https://refactoring.guru/design-patterns/template-method) | the fixed algorithm calls the strategy, never the reverse | the actor and builder call triggers and stores |
| RocksDB's log with pluggable table formats; Postgres table access methods (counterexample: each logs itself) | the core owns the log and its fsync; a plug-in that logs must remember to | `Due` returned; `append` the one maker of receipts |
| [LiteFS](https://fly.io/docs/litefs/how-it-works/), Litestream; ZFS and Btrfs extents | a database commit is a page set caught at its journal's delete or an fsync; bytes are ranges, apart from how kept | `AtPoints`, `Pieces`; the file map as input |
| Sealed traits, private constructors ([Rust API guidelines](https://rust-lang.github.io/api-guidelines/future-proofing.html)) | a required step is a value one place makes | `Recorded`; sealed traits |

## Design rules (design choices)

1. **A form decides; the journal records.** Triggers and stores return values. Only the journal's one append makes a
   `Recorded`, for every step, and every wait for the disk takes one.
2. **A file's form is Rules' answer for its current name,** asked whenever a name is placed (a create, a rename, a
   take that adds or moves a name) and kept in the object's state. That state is the one source; history's leaf only
   names the store it was written with.
3. **The landing rules see two kinds of file value:** lines that merge, or one opaque version that wins whole.

## The contracts

Sketches, not compiled. `agentfs-forms` is a `no_std` rank `forms` using `line-identity` (without `io`),
`shared-kernel` and `landing-rules`, used by `engine` ([ranks](../../architecture.md#ranks)).

**Rules' answer** (`agentfs-contracts`):

```rust
/// A tracked file's form: Rules' answer for its name. Directories and links are always `LINES`.
pub struct Form {
    pub when: When, // the trigger half
    pub keep: Keep, // the store half
}
pub enum When {
    Close,         // at the last close of a write-open: every tracked file today
    Points(Group), // at its group's points (database groups)
}
pub enum Keep {
    Lines,  // a blob and a line map: merged line by line
    Pieces, // fixed 4 KiB pieces: one version wins whole
}

/// Where a name's bytes live between steps; the views' only answer.
pub enum Serving {
    Journal,   // close-to-open through the journal (`When::Close`)
    Reported,  // an ordinary file whose calls the engine is told (`When::Points`)
    Untracked, // the untracked area
}
// agentfs-rules: `Placement::Tracked(Form)`, was a unit variant. `RulesError` gains lines at points
// and a group on a link (the volume refuses to open, as today).
```

**When a step is due** (`agentfs_forms::when`; the actor is its one caller). Pure and total, so no error union:

```rust
/// One named method per event. Sealed: `AtClose`, `AtPoints`.
pub trait Trigger: Sealed {
    /// Per file or per group. In memory only: after a restart `recovering` gives a full point.
    type State: Default;
    fn writing(&self, s: &mut Self::State, w: &Write) -> Due;     // before a write or truncate
    fn synced(&self, s: &mut Self::State, f: &Synced) -> Due;     // fsync, fdatasync, an O_SYNC write
    fn closed(&self, s: &mut Self::State, c: &Closed) -> Due;     // a release; the group's last
    fn unlinked(&self, s: &mut Self::State, u: &Unlinked) -> Due; // e.g. a `-journal`'s commit
    fn renamed(&self, s: &mut Self::State, r: &Renamed) -> Due;   // into, out of, within a group
    fn forking(&self, s: &mut Self::State) -> Due;                // a fork made of the tree
    fn stopping(&self, s: &mut Self::State) -> Due;
    fn recovering(&self, s: &mut Self::State) -> Due;             // first event after a restart
}

#[must_use = "a due step is recorded by `record_due`"]
pub enum Due {
    Nothing,          // the answer waits on what is already appended
    Save,             // the close's save, as today
    Point(PointPlan),
}
pub struct PointPlan {
    pub group: GroupKey,                       // the group's main path
    pub written: Option<Vec<(u64, Ranges)>>,   // each member's written bytes; `None` = all
    pub reason: PointReason,                   // the trigger, for the subject and telemetry
}
pub struct Triggers { /* private */ } // the one dispatch on `When`: the same methods, given a `&Form`
pub fn serving(form: &Form) -> Serving; // the one mapping; the session calls it
```

**The receipt** (the journal and the actor; views and stores never name a record number):

```rust
/// Proof the journal appended through a record. Private field; only `append` makes one.
pub(crate) struct Recorded(RecordNo);

impl Journal {
    /// The one appender of every step: frames, saves, points, namespace steps, takes, forks.
    fn append(&mut self, step: Step<'_>) -> Result<Recorded, RecordError>;
    fn last(&self) -> Recorded; // FSYNCDIR, a read-only fsync, `Due::Nothing`
}
impl TreeActor {
    /// The one consumer of a `Due`; a point's `Stores::extent` copied first while its group's calls wait.
    fn record_due(&mut self, by: WriterAt, due: Due) -> Result<Recorded, RecordError>;
}
impl Durability {
    fn make_durable(&self, through: Recorded) -> Result<(), DurableError>;
    fn then(&self, through: Recorded, then: Then);
}
/// Folds into the engine's `Error`; no new errno.
pub enum RecordError {
    Stopped,         // an earlier journal fsync failed: EIO, sticky
    NoSpace,         // the state area is full: ENOSPC, nothing appended
    TooLarge,        // a record past the journal's limit: EFBIG
    Copy(io::Error), // a point's copy failed: its errno, nothing appended, the hold released
}
```

**How history keeps a file** (`agentfs_forms::keep`; builder, History and take call `Stores`, the dispatch on `Keep`):

```rust
/// Pure over the engine's ports. Sealed: `Lines`, `Pieces`.
pub trait Store: Sealed {
    /// The bytes a point copies for these written ranges (pieces: rounded out to 4 KiB).
    fn extent(&self, written: &Ranges) -> Ranges;
    /// The value after a step, from the recorded bytes only (R2): never a rebuild's.
    fn derive(&self, prior: Prior<'_>, after: &dyn Image, changed: Changed<'_>,
              diff: &mut dyn Differ) -> Result<FileValue, StoreError>;
    /// Its entries for one name; by the value's ids, so a rewrite reads no bytes.
    fn lay_out(&self, name: &str, value: &FileValue, after: &dyn Image,
               out: &mut dyn Entries) -> Result<(), StoreError>;
    /// Its entries for a name that is gone or moved away.
    fn remove(&self, name: &str, prior: &FileValue, out: &mut dyn Entries);
    /// Its files on disk for the views (lines: the `files/` checkout, as today).
    fn check_out(&self, to: &dyn Commit, from: Option<&dyn Commit>,
                 out: &mut dyn Checkout) -> Result<(), StoreError>;
    /// One file's bytes: a take, a sync, a rebase.
    fn bytes(&self, value: &FileValue, name: &str, at: &dyn Commit) -> Result<Box<dyn Image>, StoreError>;
    /// A decided value as a value of this store and parts of its sources' bytes.
    fn assemble(&self, decided: &Value, sources: &[(&FileValue, &dyn Image)])
        -> Result<(FileValue, Vec<Part>), StoreError>;
    /// Rule 6.1's fast-forward test: the same content, any ancestry.
    fn shows_the_same(&self, a: &FileValue, b: &FileValue) -> bool;
}

pub enum Prior<'a> {
    Fresh,                                   // no prior, or another store's (a rename across forms)
    Same(&'a FileValue, &'a dyn Image),      // the file's own last value
    Replaced(&'a FileValue, &'a dyn Image),  // a rename over a fresh file: the replaced one's
}
pub enum Changed<'a> {
    Appended,           // today's `only_extends`
    Ranges(&'a Ranges), // a point's copy, or a save's layout
    Unknown,            // a first point, a recovery
}
/// The builder stops, as today: none reaches a call, which returned at its append.
pub enum StoreError {
    Format,                      // a value or entry it cannot read: damaged history
    OtherStore,                  // given another store's value
    Lines(agentfs_lines::Error), // the line map's own
    Port(PortError),             // the engine's port: git, disk, the diff process
}

/// Ports the engine implements, each failing with `PortError`. `put_image` uses the engine's blob cache.
pub trait Differ   { fn histogram(&mut self, old: &dyn Image, new: &dyn Image) -> Result<Vec<Hunk>>; }
pub trait Entries  { fn put_image(&mut self, f: Folder, path: &str, i: &dyn Image, r: Range) -> Result<BlobId>;
                     fn put_blob(&mut self, f: Folder, path: &str, id: BlobId);
                     fn delete(&mut self, f: Folder, path: &str); }
pub trait Commit   { fn blob(&self, f: Folder, path: &str) -> Result<Option<Box<dyn Image>>>; }
pub trait Checkout { fn tree(&mut self, f: Folder) -> Result<()>; // a whole folder
                     fn file(&mut self, name: &str, i: &dyn Image) -> Result<()>; }

/// A file's value. Fields private: the engine stores and passes it, never reads inside.
pub struct FileValue { landing: Value, kept: Kept }
impl FileValue {
    pub fn landing(&self) -> &Value; // for the snapshots handed to the landing rules
    pub fn keep(&self) -> Keep;      // the store it was written with
}
/// A store's own ids (lines: none; pieces: each piece's blob). Public type, private inside, serde.
pub struct Kept(/* private */);
```

**The landing rules** (`agentfs-referee`, unchanged rank; the opaque arms come with database groups' slice 3):

```rust
pub struct File<L = Lines> {
    pub object: u64,
    #[serde(flatten)]     // writes `"lines": …` as today, or `"opaque": …`
    pub value: Value<L>,
    pub meta: Meta,
}
#[serde(rename_all = "lowercase")]
pub enum Value<L = Lines> {
    Lines(L),             // merged line by line, as today
    Opaque(Opaque),       // one version, won or lost whole; no store's ids
}
pub struct Opaque {
    pub version: EventNumber,
    pub history: OpaqueHistory, // each version and the one it was written over
}
// `sync`'s `last_lines` becomes `last: &BTreeMap<MergeFileIdentity, Value>`; `Undecided` gains
// `opaque`; `Version` and `CollisionKind` gain `Opaque` after their present arms.
```

**What is stored**, skipped for lines so today's bytes stay: `form` in `Change::Create`, `Change::Rename`, the
checkpoint's and built log's object state; `kept` (an opaque file's ids) in `TakeRecord`; a fourth element, the store,
in a non-lines `lines/` leaf.

## What the workload sees when it fails

| Case | The call | History |
|---|---|---|
| a step cannot be appended: full, too large, or after a failed journal fsync | ENOSPC, EFBIG, or EIO for every later call | unchanged |
| a point's copy fails | the triggering call (fsync, `-journal` unlink, close) fails: EIO | no point; the next copies all |
| a store cannot derive or lay out | nothing: it returned at its append | the build stops, as today |
| a save's replay differs from its record (R2) | nothing | built from the record, commit flagged, as today |

## Lines and pieces as implementations

| Contract | Lines (today, moved) | Pieces (database groups) |
|---|---|---|
| `Trigger` | `AtClose`: `closed` gives `Save`, every other method `Nothing` | `AtPoints`: the [trigger table](database-groups.md#when-a-point-is-made) |
| `derive` | append on `Appended`, else one alignment through `Differ`; a link's target as one line | the pieces in `Ranges`, all on `Unknown`; past a truncate cut |
| `lay_out`, `remove` | the `files/` blob | [`pieces/`](database-groups.md#how-history-stores-a-point), by kept ids |
| `check_out` | `Checkout::tree(files)`, as today | nothing: a member's file is its bytes |
| `bytes`, `assemble` | the blob; parts by line | the pieces in index order; each piece a part |

The builder's derivation and link arms become `Stores::derive`; the tree's two maps become one,
`files: OrdMap<u64, Arc<TreeFile { bytes, value }>>`; the four decoders, one leaf codec.

## A third form

[Large and binary files](large-and-binary-files.md) sketches "a file past a size, or one that is not text", in a
large-file store.

| If it is | New implementation only? | Edits beyond it |
|---|---|---|
| selected by a path attribute, kept as pieces at close | yes: Rules maps it to `Form { when: Close, keep: Pieces }` | none |
| selected by a path attribute, a new store inside the commit | yes: one `Keep` arm, one `Store` module | none; the compiler lists each match |
| selected by size or content, as that page sketches | no | a form change mid-life: Rules re-placing on size; an actor step moving a file between forms |
| kept in git-lfs, outside the commit | no | a port for objects pushed beside the commit (Replication, transport) |
| a trigger needing a new kind of step | no | a new `Due` arm edits the actor, journal, verify and `message.rs` |

## How the guarantees are enforced

| Guarantee | How | Strength |
|---|---|---|
| durability waits only on appended records | `Durability` takes `Recorded`, which only `Journal::append` makes | construction time |
| a due step is recorded before the answer | only `record_due` consumes a `Due`; `#[must_use]` | lint, denied in CI |
| each call gets the right `Due`; a write's frames journaled first | the model's G1–G4, trigger tables, conformance, the tracer's probes | test |
| a form never appends, copies or fsyncs; it stays pure | no dependency on the engine; `no_std`, built alone by `ci/check-deps.sh` | compile time (rank) |
| no engine code reads a value; no view sees a form | private fields; FUSE gets `Serving` | compile time |
| only forms name `pieces/`, line maps or alignment | an `agentfs-repo` check beside `only_the_service_composes_the_domains` | test |
| a group's attributes are whole | `RuleSet::build` refuses pairs it cannot build | construction time |

## Slices

| # | Slice | Proof |
|---|---|---|
| R0 | **Baseline, on today's code**: a fixed journal (creates, appends, rewrites, a rename over a fresh file, links, a fork's take, a whole-tree rewrite) replayed to its commit tree ids, `lines/` leaves and take record JSON | a test, passing before R1 |
| R1 | **Triggers and the receipt, lines only**: `Form` (only `LINES`), `Placement::Tracked(Form)`, `Serving`; the forms crate with `Trigger`, `AtClose`, `Triggers`, `Due`; `append`, `Recorded`; the stored form | R0 unchanged; conformance phase 1, regression tier, no fixture edit; release figures |
| R2 | **Stores, lines only**: `Store`, `Lines`, `FileValue`, `Kept`, the ports, the leaf codec; the referee's `Value` (lines alone) and `sync`'s `last`; `Tree.files`; take record | as R1, and the same alignment calls, counted |

The model's digests cannot move (it uses only `agentfs-align`); R0 and the conformance replay are the proof
([VERIFYING.md](../../../crates/agentfs-model/VERIFYING.md)).

| Database-groups slice | With this page |
|---|---|
| 1. Model and ledger | also decides a rename across forms (smallest answer: EXDEV, as across the untracked area) |
| 2. Groups on one tree (the tracer) | `When::Points`, `AtPoints`, `Pieces`, `Due::Point` in actor and journal, `Value::Opaque` with landing and sync refused, `envelope-3` |
| 3. Forks, landing, Hermes | the opaque verdict, `Undecided.opaque`, a group's lock key |

### Q1 (general guidance): move lines first, or build pieces first?

You picked database groups before the first deploy on a CSI claim (2026-11-30); A puts R0 to R2 ahead of the tracer.
The answer orders the beads.

```text
 A  R0 ─ R1 ─ R2 ─ DB2 tracer ─ DB3 ─▶ deploy      pieces written once, on the final contracts
 B  DB2 ─ DB3 ─▶ deploy ─ R0? ─ R1 ─ R2            pieces written on today's code, then moved
```

| Option | What it gives | What it costs | What you would see |
|---|---|---|---|
| **A. Lines first (recommended)** | pieces built once; lines proven unchanged first | R1, R2: about ten modules each (placeholder: together about the tracer's size) | the deploy later by that |
| B. Pieces first, lines moved after | the deploy sooner | pieces written twice; R0 no longer on untouched code; two shapes meanwhile | the deploy sooner, a larger move after |

## Costs and deferrals

- **A new crate and rank**: a manifest, the ranks table and map, a library page; the landing rules' note gains `forms`.
- **The landing rules' field moves**: `File.lines` becomes `value`, its JSON key kept by `flatten`, which parses take
  records through serde's buffer (slower).
- **Latency**: every call asks `Triggers` (a match, for lines); a member's write is one engine call before it lands,
  where an untracked write makes none. The tracer's bar 3 and the [release bars](../../performance.md) judge it.
- **`lines/` keeps its name for every store's leaf**, and "piece" gains a fourth meaning in code, told apart by module.
- **A closed set**: forms are compiled in, because every reader of history must know every store.

**Deferred:** lines at points; a form changing when the attributes change or a file grows; a rename across forms
(database groups' slice 1). **Not planned:** a merge rule per form.

## Reconcile with existing code

| Code | Today | Change | Cost |
|---|---|---|---|
| [`agentfs-rules`](../../../crates/agentfs-rules/src/set.rs), [`agentfs-contracts`](../../../crates/agentfs-contracts/src/lib.rs), [`untrack.rs`](../../../crates/agentfs-engine/src/tree_actor/untrack.rs) | `Placement::Tracked` carries nothing; untrack compares `== Tracked` | `Form`, `Serving`; untrack matches `Tracked(_)` | small |
| [`tree_view.rs`](../../../crates/agentfs-fuse/src/tree_view.rs) | the half from `rules().place` | `session.serving` | small |
| [`call_path.rs`](../../../crates/agentfs-engine/src/tree_actor/call_path.rs), [`recording/`](../../../crates/agentfs-engine/src/tree_actor/recording/mod.rs), [`tree_actor`](../../../crates/agentfs-engine/src/tree_actor/mod.rs) | `durable_through`, `durable_all` read `appended()` | each call asks `Triggers`; waits take `Recorded`; `recorded_name` gives the form | medium |
| [`journal/`](../../../crates/agentfs-engine/src/tree_actor/journal/mod.rs), [`durable.rs`](../../../crates/agentfs-engine/src/tree_actor/journal/durable.rs) | no form | `form`, `kept`, skipped for lines; `append` gives `Recorded` | small |
| [`builder.rs`](../../../crates/agentfs-engine/src/tree_actor/history/builder.rs), [`format.rs`](../../../crates/agentfs-engine/src/tree_actor/history/format.rs) | derivation, link and `is_fresh` alignment arms; deletes and decoders by name | `Stores` calls; identity and the leaf stay | medium |
| [`history/mod.rs`](../../../crates/agentfs-engine/src/tree_actor/history/mod.rs); [`verify.rs`](../../../crates/agentfs-engine/src/tree_actor/history/verify.rs) | checks out `files/` | `Stores::check_out`; verify unchanged (a point has nothing to replay) | small |
| [`tree.rs`](../../../crates/agentfs-engine/src/tree_actor/tree.rs), [`take.rs`](../../../crates/agentfs-engine/src/tree_actor/history/take.rs), [`takes.rs`](../../../crates/agentfs-engine/src/tree_actor/takes.rs) | paired maps; line maps assembled in place | one map; `Stores::assemble`, `shows_the_same` | small |
| [`agentfs-referee`](../../../crates/agentfs-referee/src/lib.rs), [`undecided.rs`](../../../crates/agentfs-referee/src/undecided.rs) | `File.lines`; `sync`'s `last_lines` | `Value<L>`; `last`; opaque arms in DB slice 3 | medium |

*History: 2026-11-30, first draft; revised after adversarial review.*
