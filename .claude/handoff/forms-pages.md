# Storage forms and database groups: slice pages (frozen, code architect, 2026-11-30)

Design frames, both approved by the owner on 2026-11-30 (`OWNER-GUIDANCE.md`):
`docs/target-architecture/future/storage-forms.md` (the Form, Trigger, Store, Recorded, Serving and Value contracts;
slices R0, R1, R2) and `docs/target-architecture/future/database-groups.md` (R16 to R16.4; slices 1 to 3, here DB1 to
DB3). Branch `claude/bold-hopper-72ixu2`. The skeleton commit ("feat(forms): storage-form contracts skeleton") holds
the R milestone's public surface as compiling code: the crate `agentfs-forms`, `agentfs_contracts::forms` and
`agentfs_referee::Value`. Every `unimplemented!` names the slice that fills it. Engine-internal signatures
(`pub(in crate::tree_actor)`) are frozen on these pages only: as code without callers they would be dead code. The
DB slices' new arms (`When::Points`, `Keep::Pieces`, `Serving::Reported`, `Due::Point`, `Value::Opaque`) are frozen
here and written as code at DB2's start, by the slice that grows them with every consumer (co-change).

An implementer reads section 0 and its own slice. Frozen code wins over this page; a contradiction is an erratum
(append to `.claude/errata.md` and STOP), never a local edit. Siblings share the checkout: commit only your owned
paths, named in the commit (`git add -A -- <owned> && git commit -m '<msg>' -- <owned>`). Run every command
FOREGROUND, one Bash call, long timeout; never background a test run.

## 0. Shared

### 0.1 What this builds on

| Source | Words (the owner's) | Kind |
|---|---|---|
| OWNER-GUIDANCE 2026-11-30 | "A, lines first": R0, R1, R2, then database groups, then the deploy on a CSI claim | guidance |
| OWNER-GUIDANCE 2026-11-30 | "yes, im good with this proposal": R16 to R16.4 approved; piece size fixed at 4 KiB, no key; secrets beside the databases stay `-agentfs` | guidance (R16..R16.4 enter the ledger as `approved`) |
| storage-forms.md R1, database-groups.md R1 (2026-11-09) | a design page lives only until its slices are built | requirement |
| storage-forms.md R2, database-groups.md R2 (2026-11-20, "A") | what the workload saved wins over history's rebuild; the commit flagged | requirement |
| OWNER-GUIDANCE 2026-11-21 | close does not wait for the disk; fsync keeps its POSIX promise ("A"); "My biggest concern right now is latency" | guidance |
| OWNER-GUIDANCE 2026-11-13 | "a test suite should run in seconds to minutes, not hours": regression tier per slice, the full sweep once | guidance |

### 0.2 New terms

All are the design pages' terms ("form", "trigger", "store", "serving", "receipt", "opaque value", "group",
"member", "group kind", "point", "piece"). Added here:

| Term | Meaning | Why needed | Could be |
|---|---|---|---|
| `TriggerState` | the dispatch's state for one `When` (lines: none; points: one per group) | `Trigger::State` differs per trigger, so `Triggers` holds an enum | `Trigger::State` |
| `Answered` | what `record_due` did: nothing due (a receipt), a close begun (today's `CloseStart`), a point (DB2) | the close's two halves stay as today | the design's `Recorded` return |
| `Place` | a store's entry: folder, the hashed name, and the path within it (a piece's index) | `pieces/<aa>/<bb>/<path>/<i>` hashes `<path>` only | the design's `path: &str` |
| `Leaf` | a `lines/` leaf decoded: identity, `FileValue`, metadata | one codec for every store's leaf | the design's "leaf codec" |
| baseline | R0's golden text: commit tree ids, `lines/` leaves, step changes as JSON | proves R1 and R2 change no byte | storage-forms.md's "fixed journal" |

### 0.3 Decisions (design choices, revisable; each settles a parked item or a gap)

| Item | Decision |
|---|---|
| Crate and rank | `crates/agentfs-forms`, rank `forms` = `{ uses: [line-identity, shared-kernel, landing-rules], no_std = true }`, listed after `landing-rules`; `engine` and `tests` use it; `umbrella` does not (not consumer API, like the landing rules). `ci/check-deps.sh` builds it alone and refuses git2, libc, rustix, OpenTelemetry and `agentfs-lines`' `io` in what it links |
| Where the vocabulary lives | `Form`, `When`, `Keep`, `Serving` in `agentfs_contracts::forms` (Rules, a `domain` crate, cannot use rank `forms`; the views get `Serving` from it). `Trigger`, `Due`, `Triggers`, `Store`, `Stores`, `FileValue`, `Kept`, the ports, the leaf codec in `agentfs-forms`. `Value` in `agentfs_referee` (`values.rs`) |
| Sealed, closed set | `Trigger` and `Store` are sealed (`agentfs_forms::sealed::Sealed`, crate-private module). A new form is a new `Keep` or `When` arm and a module; the compiler lists every match |
| Dispatch | `Triggers` (one method per event, given a `When` and a `&mut TriggerState`) and `Stores::store(Keep) -> &dyn Store`. No engine code matches `When` or `Keep` |
| Names | the design's `AtClose`, `AtPoints`, `Lines`, `Pieces`. Inside forms, the referee's line map is imported as `agentfs_referee::Lines as Map`; "piece" is told apart by module: `agentfs_forms::keep::pieces` (4 KiB units), `agentfs_forms::Part` (= `agentfs_lines::Piece`, a part of a source image), the engine's file-map pieces |
| `Recorded` | `pub(in crate::tree_actor) struct Recorded(RecordNo)`, minted only inside `tree_actor::journal` (its constructor `pub(in crate::tree_actor::journal)`): by an append, by `Durability::last`, and by the journal's readers for records an earlier process appended (recovery, the compactor's built point). Every durability wait takes one. Compile time, by visibility |
| `RecordError` | `{ Stopped, TooLarge, Io(io::Error) }`; DB2 adds `Copy(io::Error)`. ENOSPC stays an `Io` (today's errno path, byte for byte), not the design's `NoSpace` arm. `From<RecordError> for Error` maps to `Error::Stopped`, `Error::TooLarge`, `Error::Io` |
| The close | `record_due(Due::Save)` is today's `close_begin`; `SaveToDecide::finish` still decides and appends the `Save` step off the lock. The receipt of a close is its `CloseBegun` record's |
| Stored form | `form` with `#[serde(default = "Form::lines", skip_serializing_if = "Form::is_lines")]` on `Change::Create`, `Change::Link`, `Change::Replace` and the object state the checkpoint and built log carry. Not on `Change::Rename`: a rename never changes a form (next row) |
| Rename across forms | DB1's answer, recommended: EXDEV, as across the untracked area. Decision rule: if DB1's model shows EXDEV breaks an approved rule, DB1 stops with the owner question (VERIFYING.md "Fix passes"); DB2 then adds `form` to `Change::Rename` |
| Leaf codec | in forms (`keep::leaf`), not `format.rs`: decoding picks a store from the leaf's fourth element, which `History` must not branch on (design rule). `format.rs` keeps the leaf's path, fan-out, `names/`, `dirs/` and the envelope |
| `Store::derive` | takes the step's `EventNumber` (new line versions are numbered by it, `Versions::of(event)`): a gap in the sketch |
| `shows_the_same` | moved from `Store` to `agentfs_referee::Value::shows_the_same`: its one caller (R6.1's fast-forward test in `history/take.rs`) holds referee snapshots of `Value`, never a `FileValue` |
| `Differ` | returns `agentfs_lines::Error`, not `PortError`: `LineMap::align`'s diff closure must return it, and today's errnos stay |
| `BlobId` | the port's token for a blob of the commit being laid out (a stored oid or a fast-import mark), valid in that batch only. Stores pass it back to `put_blob` in the same `lay_out`; `Kept` never holds one. No hashing on the builder's path |
| `PortError` | `Box<dyn core::error::Error + Send + Sync>` inside; the engine boxes its `Error` and `From<StoreError> for Error` takes it back out (`into_inner` + downcast), so a store failure reads as today's error |
| `Kept` | private enum; R2: empty (lines). DB2 decides what pieces keep (their length and piece size at least) and its serde; `FileValue::taken(value, kept)` builds a take's file value |
| Links and directories | always `Form::LINES`: `RuleSet::place` gives `Tracked(Form::LINES)` for `NewKind::Dir` and `NewKind::Symlink` whatever the attributes. So the design's `RulesError` "a group on a link" never arises; `RulesError` judges attribute text only (DB2) |
| `-shm` | DB2: `RuleSet::place` puts a sqlite group's `<main>-shm` in the untracked area, `Untracked::Rebuilt` ("a group's -shm, which SQLite rebuilds") |
| Points' byte trigger | `agentfs_forms::when::at_points::POINT_AFTER: u64 = 64 << 20`, a constant, no key (the page's placeholder kept, as Q2 kept the piece size fixed) |
| Piece size | `agentfs_forms::keep::pieces::PIECE: u64 = 4096`, a constant (Q2 "A"); each member's leaf records it |
| Folders | the design's 8 hex digits in four folders of two; 64-way folders are not built (the bar's "tries" is a measurement only if bar 1 or 4 misses) |
| Lag | a member's write calls `admit(tree)` as a new-work call does; a point's copy holds only its group's calls; nothing holds another file's call for a point |
| No view sees a form | a test, not compile time: `Form` is in `agentfs-contracts`, which `agentfs-fuse` uses. R1's `agentfs-repo` check refuses `Form`, `When`, `Keep`, `Placement::Tracked` and `agentfs_forms` in `crates/agentfs-fuse/src` |
| The skeleton | R milestone only (0, top). DB arms are frozen in 4 and 5 and written by DB2 with their consumers |

### 0.4 End goals, each with the slice that delivers it

| Goal (page) | Slice |
|---|---|
| lines and pieces implement the same contracts (storage-forms) | R1 (`Trigger`, `AtClose`), R2 (`Store`, `Lines`), DB2 (`AtPoints`, `Pieces`) |
| a third form is a new implementation (storage-forms) | R2 (`Stores`, sealed `Store`, closed `Keep`); D (the table in the library page) |
| no form leaks; pure logic; one owner per module (storage-forms) | skeleton (rank, `no_std`, check-deps); R1 (`Serving`, the views' check); R2 and DB2 (the forms-only names check) |
| principle 1 enforced by the contract; R2 (storage-forms) | R1 (`Recorded`, `record_due`, `#[must_use]`); R2 (`derive` from recorded bytes only) |
| lines unchanged in result (storage-forms) | R0 (baseline); R1, R2 (baseline unchanged, conformance, counted alignments) |
| the model is touched first (database-groups) | DB1 |
| restorable at every point; principle 1 (database-groups) | DB2 |
| groups whole in forks and landing; the first consumer (database-groups) | DB3 |
| each design page deleted when built (R1 of both) | D |
| the first real deploy on a CSI claim | not a slice: a live change through iac's PR, the owner's; DB3's Hermes CSI run in CI is the evidence for it |

### 0.5 Slice order

```text
 R0 ── R1 ── R2 ──┬── DB2 (tracer) ── DB3 ── D
 DB1 ─────────────┘
```

Lines first (the owner's "A"); within each lane, the package others import first (forms and the referee before the
engine). DB1 touches only the model, the ledger and git-model.md, so it runs beside R0 to R2. Split or merged only
on a compile-unit seam: R1 keeps Rules' answer and the receipt together (the stored form needs the placed form);
docs (D) are their own slice after DB3, as both design pages die together (storage-forms' opaque arms are DB3's).
DB2 is the tracer and may span more than two packages; if one pass cannot clear it, split at the pre-declared
seam in 5.9, never elsewhere.

| Id | Title | depends_on | concurrent_with | Goal |
|---|---|---|---|---|
| R0 | Baseline on today's code | none | DB1 | a golden text of today's history and journal for a fixed script |
| R1 | Rules' answer, triggers and the receipt (lines) | R0 | DB1 | `Placement::Tracked(Form)`, `Serving` to the views, `Triggers` asked at every call, `Recorded` for every wait |
| R2 | Stores and the landing value (lines) | R1 | DB1 | the builder, History and takes call `Stores`; `File.value`; baseline unchanged |
| DB1 | Model and ledger | none | R0, R1, R2 | R16..R16.4 approved, rule 16 and G1..G4 in the model, git-model.md |
| DB2 | Groups on one tree (the tracer) | R2, DB1 | none | points, pieces, `envelope-3`, recovery; the tracer and its bars |
| DB3 | Forks, landing, Hermes | DB2 | none | groups whole in landing and sync; a fork's point; Hermes on a claim; the full model run |
| D | Docs moved, design pages deleted | DB3 | none | trees.md, library pages, runbook reader; both pages deleted |

### 0.6 Gates every slice runs (AGENTS.md "Local gates")

```sh
. ~/.devenv 2>/dev/null; cargo fmt --all --check
cargo clippy -p <each crate touched> --all-targets -- -D warnings
cargo nextest run -p <each crate touched>      # add --features failpoints where the slice touches failpoints
cargo nextest run -p agentfs-repo              # every slice: ranks, module map, crate paths
```

A change to `docs/configuration.md` also runs the three reference tests AGENTS.md lists. Only CI runs FUSE, root,
kind, docker, power loss (`ci/power-loss-trees.sh`), the release figures (`image.yml`) and `phase-1.yml`'s mounts:
each slice lists which of those prove it, and a slice is done when `ci` and `image` are green on its pushed SHA.

## 1. R0: Baseline on today's code

**Goal.** A golden text that R1 and R2 must leave byte-identical: today's commit tree ids, `lines/` leaves and step
changes for one fixed script. Written and passing on today's code before R1 starts.

**Signatures it introduces** (engine, `test-util` only, `crates/agentfs-engine/src/tree_actor/mod.rs`):

```rust
impl TreeActor {
    /// Each step's change as the journal holds it, in record order: the JSON text of its `change`
    /// field, read back from the journal's segments. Test builds only.
    #[cfg_attr(feature = "test-util", visibility::make(pub))]
    pub(crate) fn recorded_changes(&self) -> Result<Vec<String>>;
}
```

**The script** (one `TreeActor`, writer `w`, fixed `Attrs`, no clock in the text): create `a` with three lines;
append a line; rewrite the middle line; create `b`, write it, and rename a fresh `c` over it (the rename-over-fresh
alignment); a symlink `l -> a`; `mkdir d`, a file in it, chmod it; a fork, a save in the fork, its landing take;
then a sync of the fork; a whole-file replace of `a`; finally every file rewritten (the whole-tree rewrite). Then
`settle`.

**The text** (one line each, sorted within each block): `commit <ref> <n> <tree-oid>` for every commit reachable
from every ref, numbered by a first-parent walk from the oldest; `leaf <ref> <path> <blob text>` for every
`lines/` leaf at each tip; `change <n> <json>` for each of `recorded_changes`. Commit ids, dates and the pod's time
are left out.

**Owns.** `crates/agentfs-engine/tests/it/forms_baseline.rs` (new), `crates/agentfs-engine/tests/it/forms_baseline.txt`
(new, the golden, read with `include_str!`), `crates/agentfs-engine/tests/it/main.rs` (one `mod` line),
`crates/agentfs-engine/src/tree_actor/mod.rs` (`recorded_changes` only).

**Acceptance.** The test passes on today's code and its text has at least one `commit` line per kind of step in
the script, one take's `change` with `"lines"` keys, and the symlink's leaf. A second run gives the same text
(no time, no temp path in it). There is no bless switch: a golden change is a hand edit, and R1 and R2 never edit
the golden.

**Mutation probes** (each must fail the test): rename-over-fresh appending instead of aligning
(`history/builder.rs`, the `is_fresh` arm); the `lines/` leaf's tuple reordered; one field added to `Change::Create`'s
JSON; the take's file list sorted differently.

**Commands.** `cargo nextest run -p agentfs-engine --test it forms_baseline::`, then the 0.6 gates for
`agentfs-engine`. CI: nothing beyond `ci`.

**Model full run.** No.

## 2. R1: Rules' answer, triggers and the receipt (lines only)

**Goal.** Rules answers a form; a tracked object keeps its form; the views ask the session where a name is served,
never Rules; every call asks `Triggers`, and only `record_due` consumes a `Due`; every durability wait takes a
`Recorded` only the journal mints. Behaviour, bytes and errnos unchanged.

**Signatures.** Frozen code (skeleton): `agentfs_contracts::forms::{Form, When, Keep, Serving}` and
`agentfs_forms::{when::*, serving, Ranges}`. R1 fills their bodies: `Form::lines`, `Form::is_lines`,
`TriggerState::new`, every `Triggers` method, `AtClose` (`closed` gives `Due::Save`, every other method
`Due::Nothing`), `serving` (`When::Close` gives `Serving::Journal`), `Ranges`.

Changed in `agentfs-rules` (`set.rs`; the crate gains a dependency on `agentfs-contracts`):

```rust
pub enum Placement {
    /// In the tree: recorded, with this form. Every tracked name is `Form::LINES` until DB2.
    Tracked(agentfs_contracts::forms::Form),
    Untracked(Untracked),
}
```

Engine (`pub(in crate::tree_actor)` unless shown):

```rust
// tree_actor/journal/durable.rs
/// Proof the journal appended through a record. Minted only in `tree_actor::journal`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::tree_actor) struct Recorded(RecordNo);
impl Recorded {
    pub(in crate::tree_actor::journal) const fn new(through: RecordNo) -> Self;
    pub(in crate::tree_actor) const fn record(self) -> RecordNo;
}
impl Durability {
    /// The receipt of the last record appended: FSYNCDIR, a read-only fsync, `Due::Nothing`.
    pub(in crate::tree_actor) fn last(&self) -> Recorded;
    pub fn make_durable(&self, through: Recorded) -> Result<RecordNo, DurableError>;   // was RecordNo
    pub(in crate::tree_actor) fn then(&self, through: Recorded, then: Then);            // was RecordNo
}
// tree_actor/journal/commit_point.rs: both return the receipt where they returned the number
pub(in crate::tree_actor) fn journal_record(&mut self, entry: Entry, tail: &[u8])
    -> Result<(Recorded, FramePos), RecordError>;
pub(in crate::tree_actor) fn append_record(&mut self, entry: Entry, tail: &[u8])
    -> Result<(Recorded, FramePos), RecordError>;

// tree_actor/mod.rs
#[derive(Debug, thiserror::Error)]
pub(in crate::tree_actor) enum RecordError {
    #[error("actor stopped after a recording failure")] Stopped,
    #[error("journal record too large")] TooLarge,
    #[error(transparent)] Io(#[from] io::Error),
}
impl From<RecordError> for Error { /* Stopped→Stopped, TooLarge→TooLarge, Io(e)→Io(e) */ }

/// What called for a `Due`.
pub(in crate::tree_actor) struct DueOf<'a> { pub handle: u64, pub by: &'a WriterAt }
/// What `record_due` did.
pub(in crate::tree_actor) enum Answered {
    Nothing(Recorded),     // nothing new: wait on what is appended
    Closing(CloseStart),   // `Due::Save`: today's close_begin, its CloseBegun the receipt
}
impl TreeActor {
    /// The one consumer of a `Due` (design rule 1).
    pub(in crate::tree_actor) fn record_due(&mut self, of: DueOf<'_>, due: Due) -> Result<Answered, Error>;
    /// The receipt an FSYNC of `open` waits on (was `-> Result<RecordNo>`): `Triggers::synced`, then `record_due`.
    pub fn durable_through(&mut self, open: u64) -> Result<Recorded>;
}
// tree_actor/tree.rs: each object's state carries its form; the checkpoint and built log
// store it with the stored-form serde of 0.3.
pub(super) fn form_of(&self, object: u64) -> Option<Form>;      // on Shape
// tree_actor/journal/mod.rs: `form: Form` (stored-form serde) on Change::Create, Change::Link, Change::Replace

// crates/agentfs-engine/src/session.rs
impl SessionGuard<'_> {
    /// Where `path`'s bytes are served between steps: its tracked entry's form when the tree has one, else
    /// Rules' placement of a new `kind` under `facts` (`Tracked(f)` → `agentfs_forms::serving(&f)`,
    /// `Untracked(_)` → `Serving::Untracked`). The views' one answer.
    pub fn serving(&self, path: &str, kind: NewKind, facts: PathFacts) -> Serving;
}
```

The actor holds one `Triggers` and, per write-open, a `TriggerState::new(form.when)` (memory only). Calls that ask:
write and truncate (`writing`), FSYNC, `msync(MS_SYNC)` and an `O_SYNC` write (`synced`, in `durable_through`),
a write-open's RELEASE (`closed`, in `start_close_with`), unlink (`unlinked`), rename (`renamed`), fork (`forking`),
stop (`stopping`), the first call after recovery (`recovering`). `Recording::durable_all` waits on
`Durability::last()`. `agentfs-fuse`'s `half` asks `serving` and no longer names `Placement`.

**Owns.** `crates/agentfs-contracts/src/forms.rs` (bodies), `crates/agentfs-forms/src/{when.rs,when/at_close.rs,ranges.rs,lib.rs}`
(bodies, unit tests), `crates/agentfs-rules/{Cargo.toml,src/set.rs,src/lib.rs}`,
`crates/agentfs-engine/{Cargo.toml,src/session.rs,src/tree_actor/**}` but `history/format.rs`, `history/take.rs`,
`crates/agentfs-fuse/src/tree_view.rs`, `crates/agentfs-cli/tests/cli/deploy_examples.rs`,
`crates/agentfs-repo/tests/repo/crates.rs` (the views' check), `docs/architecture.md` (rows that change),
`Cargo.lock`.

**Acceptance.** R0's golden unchanged (the test file and `.txt` untouched in the diff); conformance's regression
tier (`cargo nextest run -p agentfs-conformance`) passes with no fixture or trace edit; the engine, rules, fuse and
CLI tests pass with only the `Placement::Tracked` → `Tracked(_)` edits in assertions; a `RecordError::Io(ENOSPC)`
reaches a call as ENOSPC (the existing enospc test unchanged). Release figures (`image.yml`) within their bars.

**Mutation probes.** `AtClose::closed` gives `Due::Nothing` (R0 and saves fail); `durable_through` returns the
open's first record's receipt instead of `last()` (an fsync-after-metadata test fails; CI's power-loss leg fails);
the stored form serialized for `LINES` (R0 fails); `serving` returns `Untracked` for `When::Close` (fuse and CLI
tests fail); the views' check fed `use agentfs_contracts::forms::Form;` in a fuse source (the check's fixture fails).

**Commands.** 0.6 for `agentfs-contracts agentfs-forms agentfs-rules agentfs-engine agentfs-fuse agentfs-cli
agentfs-conformance agentfs-repo`; `cargo nextest run -p agentfs-engine --features failpoints`. CI only: FUSE
mounts, `ci/power-loss-trees.sh`, phase 1 mounts, release figures.

**Model full run.** No (no rule changes; the model's digests cannot move: it uses only `agentfs-align`).

## 3. R2: Stores and the landing value (lines only)

**Goal.** The builder derives and lays out every file through `Stores`; History checks out and reads bytes through
it; takes assemble through it; the leaf has one codec; the landing rules read `File.value`. Same bytes, the same
alignment calls.

**Signatures.** Frozen code (skeleton): `agentfs_forms::{keep::*, ports::*, Part}` and `agentfs_referee::Value`.
R2 fills: `Lines` (every `Store` method), `Stores`, `FileValue::{keep, landing, taken}`, `keep::leaf::{encode,
decode}`, `Ranges` if R1 left any. Changed in `agentfs-referee`:

```rust
pub struct File<L = Lines> {
    pub object: u64,
    #[serde(flatten)]     // writes `"lines": …` as today
    pub value: Value<L>,  // was `pub lines: L`
    pub meta: Meta,
}
impl Value {
    /// R6.1's fast-forward test: the same content, any ancestry (lines: the same runs).
    pub fn shows_the_same(&self, other: &Self) -> bool;     // skeleton; body: R2
}
pub fn sync(upstream: &Snapshot, fork: &Snapshot, undecided: &Undecided,
            last: &BTreeMap<MergeFileIdentity, Value>) -> Result<Synced>;   // was `last_lines: …Lines`
```

Engine:

```rust
// tree_actor/tree.rs: the builder's two maps become one
pub(super) struct TreeFile { pub(super) bytes: FileBytes, pub(super) value: FileValue }
pub(super) struct Tree {
    pub(super) shape: Shape,
    pub(super) files: imbl::OrdMap<u64, Arc<TreeFile>>,   // was `bytes` and `lines`
    pub(super) namespace: imbl::OrdMap<MergeFileIdentity, NameHistory>,
}
// tree_actor/history/ports.rs (new): the engine's side of the forms' ports
pub(in crate::tree_actor) struct AlignDiffer<'a> { /* state area's align/, the repo's spawner */ }
impl Differ for AlignDiffer<'_> { … }                     // today's `align`'s diff closure
pub(in crate::tree_actor) struct FeedEntries<'a> { /* this file's Arc<FileBytes>, the batch's edits, BlobId table */ }
impl Entries for FeedEntries<'_> { … }                    // `files/` via `format::file_path`; known blobs reused
pub(in crate::tree_actor) struct GitCommit<'a> { /* repo, commit, blob-image cache by oid */ }
impl Commit for GitCommit<'_> { … }
pub(in crate::tree_actor) struct PrivateCheckout<'a> { … }
impl Checkout for PrivateCheckout<'_> { … }
// tree_actor/history/format.rs
pub(in crate::tree_actor) fn file_of(repo: &TreeGit, commit: Oid, identity: MergeFileIdentity)
    -> Result<Option<(FileValue, Oid)>>;                  // was (Lines, Oid)
impl From<StoreError> for Error { /* Port(e): downcast back to Error; Lines(e) → Error::Lines(e); Format → Error::Format */ }
```

The builder's `saved_lines`, `align`, the symlink and create arms and the rename-over-fresh arm become one
`Stores::store(form.keep).derive(..)` call each (`Prior::Same` with `Changed::Appended` when `only_extends`, else
`Changed::Unknown`; `Prior::Replaced` for a rename over a fresh file; `Prior::Fresh` for a create and a link).
`format::edits` calls `lay_out` and `remove`; `read_snapshot` and `file_of` call `leaf::decode`; `take.rs`'s
`agentfs_lines::pieces` becomes `Stores::assemble`; its `shows_the_same` compares `Value::shows_the_same`.

**Owns.** `crates/agentfs-forms/src/{keep.rs,keep/lines.rs,keep/leaf.rs,ports.rs,lib.rs}`,
`crates/agentfs-referee/src/**`, `crates/agentfs-engine/{Cargo.toml,src/tree_actor/**}`,
`crates/agentfs-repo/tests/repo/crates.rs` (the forms-only names check), `docs/architecture.md` (rows),
`Cargo.lock`.

**The forms-only names check** (`agentfs-repo`, beside `only_the_service_composes_the_domains`): no source of
`agentfs-engine/src` but `tree_actor/history/ports.rs` names `LineMap`, `histogram`, `align_bytes_with`,
`agentfs_lines::pieces` or `Versions::of`; DB2 adds `"pieces"`. A fixture test plants each.

**Acceptance.** As R1, and: alignment calls counted (`stages`' `Which::Align` runs, or a test counter on
`AlignDiffer`) equal before and after for R0's script and for `tree_line_rules`; R2's flag (a save whose replay
differs is built from its record and flagged) still passes (`tree_verify`); take record JSON in R0 unchanged (the
flatten keeps the key). If `flatten` breaks byte identity or a release figure, write `File`'s serde by hand in the
referee (an R2 choice, no erratum).

**Mutation probes.** `Lines::derive` ignores `Changed::Appended` (the alignment count fails); `derive` given the
replayed bytes (the R2 flag test fails); the leaf codec writes a fourth element for lines (R0 fails);
`#[serde(flatten)]` dropped (R0's take JSON fails); `Value::shows_the_same` compares ancestors (the R6.1
fast-forward test fails); the forms-only check's fixture with `LineMap` in `builder.rs`.

**Commands.** 0.6 for `agentfs-forms agentfs-referee agentfs-engine agentfs-conformance agentfs-repo`;
`ci/check-deps.sh` (forms alone, referee alone). CI only: as R1.

**Model full run.** No.

## 4. DB1: Model and ledger

**Goal.** The rules enter the ledger and the model before any engine code (VERIFYING.md, "The procedure").

**Changes.** `docs/target-architecture/rules-ledger.md`: R16, R16.1, R16.2, R16.3, R16.4 as `approved` with the
owner's 2026-11-30 answer; R1.1 and rule 12 scoped to the tracked half. `MODEL.md`: rule 16, group kinds,
`fsync`, the triggers table, G1 (a point equals the byte oracle's members at one call), G2 (no commit holds part of
a group or a `-shm`), G3 (a member's fsync or `-journal` unlink is covered by a point before it returns), G4 (a
point names one writer); a rename across forms (0.3: EXDEV). `git-model.md`: §3 the point step, §6 members and
pieces, §7 a group as one version, §8 its sync, §12 recovery's point, §15 G1..G4, §16 costs.

**Signatures.** Model-internal (`crates/agentfs-model/src`): World methods for a group's calls (member write,
fsync, `-journal` unlink, last close, rename into or out of a group) and the point step; `check.rs` invariants
G1..G4 named `named("g1_point_is_one_instant")` … `named("g4_point_one_writer")`. **No new `calls::TreeCalls`
method**: the conformance crate implements `TreeCalls` on the library, so the group calls join `TreeCalls` in DB2
with their library replay (co-change). The r16 scenarios and the second generator call World directly.

**Owns.** `crates/agentfs-model/**` (but `src/calls.rs`), `docs/target-architecture/rules-ledger.md`,
`docs/target-architecture/git-model.md`, `crates/agentfs-model/MODEL.md`, `crates/agentfs-model/planted/**`,
`crates/agentfs-model/tests/regression-seeds.txt` (the second generator's lines).

**Acceptance.** The `r16_*` scenarios each assert an outcome (which point, which commit holds which member's
bytes); the second generator, seeded, at its own regression seeds; the first generator's digests unchanged
(`ci/model-digest.sh check`); `cargo nextest run -p agentfs-model --test ledger` green; the planted corpus gains
one group bug per invariant G1..G4, each caught on the regression tier; conformance's regression tier unchanged.

**Mutation probes.** The corpus's four new bugs (a point missing the `-wal`; a `-shm` in a point; a point after the
fsync returned; a point naming two writers).

**Commands.** Through `ci/model-docker.sh` (skill `model-runs`): `cargo nextest run -p agentfs-model`,
`ci/model-digest.sh check`, `planted/run.py --only <the new bugs>`; then 0.6 for `agentfs-model agentfs-repo`.
Read every long run's status unpiped.

**Model full run.** Not here: once, at DB3's end (0.1, the owner's 2026-11-13 words; departs from VERIFYING.md's
"full sweep before a rule change is done", because the rules' library replay exists only after DB3).

## 5. DB2: Groups on one tree (the tracer)

**Goal.** `*.db* agentfs.commit=fsync agentfs.group=sqlite` records each SQLite commit as one point: every member's
written pieces copied at one instant under the group's hold, one commit before the call returns, durable before an
fsync returns; restorable at every point; recovery makes a point.

### 5.1 Vocabulary growth (every consumer in this slice)

```rust
// agentfs_contracts::forms
pub enum When { Close, Points(Group) }
pub enum Keep { Lines, Pieces }
pub enum Serving { Journal, Reported, Untracked }
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Group { pub kind: GroupKind }
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GroupKind { Sqlite, One }   // `One`: `agentfs.commit=fsync` without `agentfs.group`
impl GroupKind {
    /// The member suffixes after the main path (sqlite: "", "-wal", "-journal", "-mj*"); `-shm` is none.
    pub fn role(self, main: &str, path: &str) -> Option<Role>;
}
pub enum Role { Main, Wal, Journal, SuperJournal }

// agentfs_forms::when
pub enum Due { Nothing, Save, Point(PointPlan) }
pub struct PointPlan {
    pub group: GroupKey,                        // the group's main path
    pub written: Option<Vec<(u64, Ranges)>>,    // each member's written bytes; None = all
    pub reason: PointReason,
}
pub struct GroupKey(pub String);
pub enum PointReason { JournalGone, Synced, LastClose, OtherWriter, Fork, Bytes, Renamed, Stop, Recovery }
pub enum TriggerState { Close, Points(<AtPoints as Trigger>::State) }
pub mod at_points { pub const POINT_AFTER: u64 = 64 << 20; pub struct AtPoints; pub struct GroupState { /* private */ } }

// agentfs_forms::keep, ports
pub mod pieces { pub const PIECE: u64 = 4096; pub struct Pieces; }
pub enum Folder { Files, Pieces }

// agentfs_referee
pub enum Value<L = Lines> { Lines(L), Opaque(Opaque) }
pub struct Opaque { pub version: EventNumber, pub history: OpaqueHistory }
pub struct OpaqueHistory(/* each version and the one it was written over */);
// land and sync refuse a snapshot with an Opaque file that differs on both sides: Error::Format until DB3.

// agentfs_rules
pub enum Untracked { …, Rebuilt }          // a group's -shm
pub enum RulesError { …, Group { line: u32, reason: String } }  // agentfs.group without commit=fsync, unknown kind
```

The event structs (`Write`, `Synced`, `Closed`, `Unlinked`, `Renamed`) grow the facts `AtPoints` needs (the path
and the role); the actor is their only constructor, so the growth stays in this slice.

### 5.2 The engine

```rust
// tree_actor/mod.rs
pub(in crate::tree_actor) enum Answered { Nothing(Recorded), Closing(CloseStart), Point(Recorded) }
pub(in crate::tree_actor) enum RecordError { Stopped, TooLarge, Io(io::Error), Copy(io::Error) }
// tree_actor/journal/mod.rs
Change::Point { tree: String, group: String, by: WriterAt, members: Vec<PointMember>, reason: PointReason }
pub(super) struct PointMember { pub object: u64, pub path: String, pub len: u64, pub ranges: Vec<(u64, u64)>, pub chunks: u64 }
// history/message.rs: `envelope-3` written, `envelope-2` and `envelope-3` read; subject `Point by <writer>`
```

`record_due(Due::Point)` copies `Stores::store(Keep::Pieces).extent(written)` of each member through the untracked
half's confined `Dir`, in chunk records, while the group's calls wait, then appends the `Point` step. The copy's
failure fails the triggering call (EIO), appends nothing and releases the hold. Members are served
`Serving::Reported`: ordinary files under the tree's untracked area, each write's range reported to the actor.

### 5.3 Owns

`crates/agentfs-contracts/src/forms.rs`, `crates/agentfs-forms/**`, `crates/agentfs-referee/src/**`,
`crates/agentfs-rules/src/**`, `crates/agentfs-engine/src/**`, `crates/agentfs-fuse/src/**`,
`crates/agentfs-model/src/calls.rs` (the group calls in `TreeCalls`), `crates/agentfs-conformance/src/**` (their
library replay; `git_history.rs` reads `pieces/`, every index and the length), `crates/agentfs-repo/tests/repo/crates.rs`
(`"pieces"`), `ci/e2e-trees-groups.sh` (new), `ci/power-loss-trees.sh`, `ci/trees-groups.py` (new),
`.github/workflows/image.yml` (the tracer's job), `docs/configuration.md` (`agentfs.commit`, `agentfs.group`),
`docs/architecture.md` rows, `Cargo.lock`.

### 5.4 Acceptance (through the real artifact)

The tracer: three SQLite writers committing numbered rows (`delete` at `FULL`, WAL at `FULL` with
`wal_autocheckpoint=10`, WAL at `OFF`) on a tree volume; the view host killed at a seeded moment, reopened, pushed
to a bare remote; every point read back through the design's `git archive` reader passes `integrity_check` with
rows 1..k; every returned commit is held by a point (`OFF` excepted). The power-loss leg covers each replayed
fsync. Bars 1..6 of database-groups.md, at 100 MiB, 1,000 points, both journal modes. Other files within their
release bars. Unit level: `AtPoints` against database-groups.md's trigger table, row by row; `Pieces` against fake
ports: exact bytes, a truncate deletes pieces past the length and rewrites the last, a hole stores each new index,
a zero piece one shared blob, an empty member no folder, no whole member read at a routine point.

### 5.5 Mutation probes (each must fail)

No point at the `-journal`'s unlink, or at fsync; the `-wal` late or left out; no recovery point; `-shm` recorded;
the point appended after the fsync returns; every piece hashed (a counter on `put_image`); stale pieces after a
truncate; a hole's pieces missing; a partly written piece read after the hold; `serving` gives `Journal` for
`When::Points`.

### 5.6 Commands

0.6 for every crate in 5.3; `cargo nextest run -p agentfs-engine --features failpoints`; `ci/check-deps.sh`;
conformance's regression tier; the model's tests (`calls.rs` changed) through `ci/model-docker.sh`. CI only: the
tracer and bars (`image.yml`), FUSE, power loss, phase 1 mounts.

### 5.7 Model full run

No (DB3).

### 5.8 Concurrent with

None. It follows R2 and DB1.

### 5.9 Split rule (only if one pass cannot clear it)

DB2a: 5.1's vocabulary and the pure crates (`agentfs-contracts`, `agentfs-forms`, `agentfs-referee`), with the
engine's and views' new arms refusing (`Error::Invalid`; never reached: Rules still refuse the attributes). DB2b:
Rules' acceptance, the engine, the views, conformance, CI. Each green alone.

## 6. DB3: Forks, landing, Hermes

**Goal.** After its point a group is one unit: one lock key, one version that lands, syncs and loses whole, the
upstream winning; a fork starts from a point taken at its step; Hermes records its databases on a claim.

**Signatures.** `agentfs_referee`: the opaque verdict in `verdicts.rs` (an `Opaque` version lands when the
upstream's is the one it was written over, else the upstream wins and the fork's stays in history);
`Undecided { …, pub opaque: BTreeMap<MergeFileIdentity, Opaque> }`; `Version::Opaque`, `CollisionKind::Opaque`
after their present arms; `queue::Key::Group(String)` (the group's main path) from `touches`. `agentfs_forms`:
`AtPoints::forking` gives a point; `Pieces::assemble` (each piece a part). Engine: `TakeRecord` gains
`#[serde(default, skip_serializing_if = "Vec::is_empty")] kept: Vec<(MergeFileIdentity, Kept)>`; a take or sync
writing a member waits until no member is open, then writes it from its pieces; `Tree::install` reads a member's
`Kept` from its commit, not from the referee snapshot (which holds `Value` only).

**Owns.** `crates/agentfs-referee/src/**`, `crates/agentfs-forms/src/**`, `crates/agentfs-engine/src/**`,
`crates/agentfs-conformance/**` (landing traces), `deploy/examples/hermes/{attributes,README.md}` (databases
`agentfs.commit=fsync agentfs.group=sqlite`; `.env` and `auth.json` stay `-agentfs`, Q3 "A"),
`ci/e2e-hermes-kind.sh`, `ci/e2e-csi-forks.sh` (a group landing), `docs/architecture.md` rows,
`crates/agentfs-model/tests/regression-seeds.txt` only if the cover moves.

**Acceptance.** A fork's point lands whole when the upstream's group is unchanged; both changed: the upstream's
wins, the fork's in history, a collision recorded; a landing writing a member waits for its last close (P1, the
landing stall, accepted: "it seems low risk for them to be indefinitely delayed", 2026-11-04); Hermes on a CSI
claim (`hermes.yml`'s CSI job) restarts onto a new host with its database at its last point passing
`integrity_check`. The full model run, once: a manual `phase-1.yml` (`gh workflow run phase-1.yml`), plus
`ci/model-digest.sh check --all` and `planted/run.py --sweep` through `ci/model-docker.sh`; floors met.

**Mutation probes.** A group as per-file lock keys; a merge inside a member; the fork winning a both-changed
group; no point at a fork; Hermes' `attributes` recording `.env` (the e2e's no-secret check fails).

**Commands.** 0.6 for each crate owned; `cargo nextest run -p agentfs-cli --bin agentfs fork_cmd::` (runbooks
touched in D only); the model's regression tier. CI only: `hermes.yml`, `image.yml`'s CSI fork job, `phase-1.yml`
manual run.

**Model full run.** Yes, once, here at the end.

## 7. D: Docs moved, design pages deleted

**Goal.** Behaviour described where readers look; both design pages deleted in this commit (R1 of both pages).

**Owns.** `docs/trees.md` (members, points, "What a commit holds" with `pieces/` and `envelope-3`), `docs/guarantees.md`
("files changed in place": members), `docs/library/forms.md` (new: the contracts, lines and pieces, the third-form
table), `docs/library/referee.md` (`Value`, opaque), `docs/library/engine.md` (`Recorded`, points), `docs/README.md`
and `docs/SUMMARY.md` (the new page), `docs/runbooks/recovery-and-undo.md` (the one-command reader; adopting a
database: stop, move out and back in; two attached databases are two groups), `docs/performance.md` (the tracer's
bars as release bars), `docs/target-architecture/README.md` (both pages out of the list),
`docs/target-architecture/future/storage-forms.md` and `database-groups.md` (deleted).

**Acceptance.** `cargo nextest run -p agentfs-repo` (links, book, crate paths) and the mdBook build (`docs.yml`);
`cargo nextest run -p agentfs-cli --bin agentfs fork_cmd::` if a runbook it reads changed; no page names either
deleted page. Never fails a code slice.

**Model full run.** No.
