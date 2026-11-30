# Storage forms and database groups: slice pages (frozen, code architect, 2026-11-30, review round 1)

Design frames, both approved by the owner on 2026-11-30 (`OWNER-GUIDANCE.md`):
`docs/target-architecture/future/storage-forms.md` (the Form, Trigger, Store, Recorded, Serving and Value contracts;
slices R0, R1, R2) and `docs/target-architecture/future/database-groups.md` (R16 to R16.4; slices 1 to 3, here DB1 to
DB3). Branch `claude/bold-hopper-72ixu2`. The skeleton commits hold the R milestone's public surface as compiling
code: the crate `agentfs-forms`, `agentfs_contracts::forms` and `agentfs_referee::Value`. Every `unimplemented!` names
the slice that fills it. Engine-internal signatures are frozen on these pages only (as code without callers they
would be dead code). The DB slices' new arms are frozen here and written as code at DB2's start, by the slice that
grows them with every consumer (co-change). Section 7 answers the adversarial review, finding by finding.

An implementer reads section 0 and its own slice. Frozen code wins over this page; a contradiction is an erratum
(append to `.claude/errata.md` and STOP), never a local edit. Commit only your owned paths, named in the commit
(`git add -A -- <owned> && git commit -m '<msg>' -- <owned>`). Run every command FOREGROUND, one Bash call, long
timeout; never background a test run.

## 0. Shared

### 0.1 What this builds on

| Source | Words (the owner's) | Kind |
|---|---|---|
| OWNER-GUIDANCE 2026-11-30 | "A, lines first": R0, R1, R2, then database groups, then the deploy on a CSI claim | guidance |
| OWNER-GUIDANCE 2026-11-30 | "yes, im good with this proposal": R16 to R16.4; piece size fixed at 4 KiB, no key; secrets beside the databases stay `-agentfs` | guidance (R16..R16.4 enter the ledger as `approved`) |
| storage-forms.md R1, database-groups.md R1 (2026-11-09) | a design page lives only until its slices are built | requirement |
| storage-forms.md R2, database-groups.md R2 (2026-11-20, "A") | what the workload saved wins over history's rebuild; the commit flagged | requirement |
| OWNER-GUIDANCE 2026-11-21 | close does not wait for the disk; fsync keeps its POSIX promise ("A"); "My biggest concern right now is latency" | guidance |
| OWNER-GUIDANCE 2026-11-13 | "a test suite should run in seconds to minutes, not hours": regression tier per slice | guidance |
| OWNER-GUIDANCE 2026-11-02 | "i would like for the git history to remain compatible across minor versions, and only break on a major version change" | guidance |

### 0.2 New terms

The design pages' terms ("form", "trigger", "store", "serving", "receipt", "opaque value", "group", "member", "group
kind", "point", "piece") plus:

| Term | Meaning | Why needed | Could be |
|---|---|---|---|
| `TriggerState` | the dispatch's state for one file or group; it is its `When` | `Trigger::State` differs per trigger | `Trigger::State` |
| `Answered` | what `record_due` did: nothing due (a receipt), a close begun, a point begun (DB2) | a close and a point each finish off the lock | the design's `Recorded` return |
| `Asking` | the actor's triggers and their states, in `tree_actor/due.rs`, the one module that asks and records | one home for "every call asks, only `record_due` consumes" | the actor's fields |
| group gate | each group's lock, outside the actor's: one member call at a time, and a point's copy | the copy must not hold other files' calls | the untracked area's fork hold |
| `Place` | a store's entry: folder, the hashed name, the path within it (a piece's index) | `pieces/<aa>/<bb>/<path>/<i>` hashes `<path>` only | the design's `path: &str` |
| `Leaf` | a `lines/` leaf decoded | one codec for every store's leaf | the design's "leaf codec" |
| baseline | R0's golden text: commits, parents, masked messages, leaves, every journal record, the checkpoint and built log | proves R1 and R2 change no byte | storage-forms.md's "fixed journal" |

### 0.3 Decisions (design choices, revisable; each settles a parked item or a review finding)

| Item | Decision |
|---|---|
| Crate and rank | `crates/agentfs-forms`, rank `forms` = `{ uses: [line-identity, shared-kernel, landing-rules], no_std = true }`; `engine` and `tests` use it, `umbrella` does not. `ci/check-deps.sh` builds it alone and refuses git2, libc, rustix, OpenTelemetry and `agentfs-lines`' `io` |
| Vocabulary | `Form`, `When`, `Keep`, `Serving` in `agentfs_contracts::forms` (Rules, a `domain` crate, cannot use rank `forms`). `Trigger`, `Due`, `Triggers`, `Store`, `Stores`, `FileValue`, `Kept`, ports, the leaf codec in `agentfs-forms`. `Value` in `agentfs_referee` |
| Sealed, closed set | `Trigger` and `Store` sealed (`agentfs_forms::sealed`). A new form is a `Keep` or `When` arm and a module; the compiler lists every match |
| Dispatch | `Triggers` (one method per event, given a `&mut TriggerState`, which is its `When`: a mismatch cannot be built) and `Stores::store(Keep) -> &dyn Store`. Every store answers every method (`Lines::extent` is the written ranges as they are), since the contracts admit any trigger with any store |
| Event moments | each `Trigger` method states its moment (frozen in `when.rs`): `writing` before the bytes or length change; `truncated`, `synced`, `closed`, `unlinked`, `renamed` after the call's effect and before it returns; `forking` at the fork's step before its base is recorded; `stopping` before the stop's last step; `recovering` at open after an unclean stop, before any call. A tracked lines file's "effect" is its appended step |
| One asker | `tree_actor/due.rs` holds `Asking` and every `TreeActor::on_*` method: each asks `Triggers` and passes the `Due` straight to `record_due`, private to that module. `Triggers`, `TriggerState` and `Due` are named in no other engine source (the forms-only check, R1) |
| `Recorded` | `pub struct Recorded(RecordNo)`, re-exported beside `Durability` (which is public); private field; constructor `pub(in crate::tree_actor::journal)`: minted by an append, by `Durability::last`, and by the journal's readers for records an earlier process appended (recovery, the compactor's and builder's built point). Compile time, by visibility |
| `RecordError` | `{ Stopped, TooLarge, Io(io::Error) }`; DB2 adds `Copy(io::Error)`. ENOSPC stays an `Io` (today's errno path); maps to `Error::Stopped`, `Error::TooLarge`, `Error::Io` |
| One close path | `TreeActor::release(handle) -> Result<Answered>` (in `due.rs`) asks `closed` and records; `TreeActor::close`, `Recording::start_close_with` and every test that called `close_begin` call it. `close_begin` becomes `record_due`'s private save arm |
| Stored form | `form` (`#[serde(default = "Form::lines", skip_serializing_if = "Form::is_lines")]`) on `Change::Create`, `Change::Link`, `Change::Replace`, the checkpoint's and built log's object state; `TakeRecord` gains `#[serde(default, skip_serializing_if = "Vec::is_empty")] forms: Vec<(MergeFileIdentity, Form)>`, each file the take adds or moves whose form is not `LINES`. Not on `Change::Rename`: a rename never changes a form (next row) |
| Rename and link across forms | DB1's answer, recommended: EXDEV, as across the untracked area, for a rename between forms and for `link(2)` of a member or onto a member's name (a second name would take unreported writes). If DB1's model shows EXDEV breaks an approved rule, DB1 stops with the owner question |
| Leaf codec | in forms (`keep::leaf`). Lines: today's `[identity, lines, meta]`. Any other store: four elements, `[identity, value, meta, kept]`, the fourth naming the store and carrying its record; pieces: `{"pieces": {"piece": 4096, "length": n}}`, the opaque value second. Reconciles database-groups.md (piece size and length in the leaf) with storage-forms.md (a fourth element names the store); D's docs carry the four-element shape |
| `Store::derive` | takes the step's `EventNumber` (`Versions::of(event)`) |
| `shows_the_same` | on `agentfs_referee::Value`: its one caller (R6.1 in `history/take.rs`) holds referee snapshots of `Value` |
| `Differ` | returns `agentfs_lines::Error` (`LineMap::align`'s closure must) |
| `BlobId`, `PortError`, `Kept` | as the skeleton: a batch-scoped blob token; the engine's error boxed and taken back out; `Kept` private inside, pieces' record decided by DB2 |
| Links and directories | always `Form::LINES` (`RuleSet::place` for `NewKind::Dir` and `NewKind::Symlink`) |
| `-shm` | DB2: `RuleSet::place` puts `<main>-shm` in the untracked area, `Untracked::Rebuilt` |
| The point's copy | never under the actor's lock. A member's call holds its group gate (taken before the actor's lock; lock order: group gates in `GroupKey` order, then the actor; an `AreaWrite` never across the actor) from before its report to after its file operation and its point. A due point is begun under the actor's lock (`Answered::Point(PointStart)`), copied off it in batches of at most 1 MiB read through the untracked area, each batch appended as `Entry::PointBytes` in its own short hold, then the `Point` step in one more. Other files' calls run between the holds; only the group's calls wait, at its gate. Same pattern as `SaveToDecide` and `ActorGuard::unlocked` |
| Lag | `LagGate` keys its unbuilt steps and overlays by `(TreeId, Option<GroupKey>)`. `admit(tree)` judges the tree's own key only, so no file waits for a group's points; a member's writing call waits on `History::admit_group(tree, group)` with its group gate held, so only the group waits. Cost: a tree's whole builder backlog may pass the lag limit through points (bounded by each group's own limit) |
| Points' byte trigger | `agentfs_forms::when::at_points::POINT_AFTER: u64 = 64 << 20`: database-groups.md's placeholder constant, a design choice, no key. Not the owner's (his Q2 answer fixed the piece size only) |
| Piece size | `agentfs_forms::keep::pieces::PIECE: u64 = 4096` (the owner's Q2 "A") |
| Format version | `envelope-3` on exactly the commits whose tree holds `pieces/`; every other commit stays `envelope-2`. A volume with no group writes today's bytes; an older agentfs refuses only the commits that hold a member (owner question 0.8 b) |
| Recovery point | only after an unclean stop: a clean stop's last step is the stop's point, so `recovering` is not asked |
| No view sees a form | an `agentfs-repo` check (R1): no `crates/agentfs-fuse/src` code names `Form`, `When`, `Keep`, `Placement::Tracked` or `agentfs_forms` |
| Source checks read code | the R1 and R2 checks strip comments first (`rust_code`, the other half of `docs.rs`'s `rust_comments` scanner) and match calls, not words: `LineMap`, `.histogram(`, `align_bytes_with`, `agentfs_lines::pieces`, `Versions::of`, `Due::`, `Triggers`, `TriggerState`, `When::`, `Keep::`. A fixture plants each, one in a comment that must pass |

### 0.4 End goals, each with the slice that delivers it

| Goal (page) | Slice |
|---|---|
| lines and pieces implement the same contracts (storage-forms) | R1 (`AtClose`), R2 (`Lines`), DB2 (`AtPoints`, `Pieces`) |
| a third form is a new implementation (storage-forms) | R2 (`Stores`, sealed `Store`, closed `Keep`); R1 and DB3 (`docs/library/forms.md`'s third-form table) |
| no form leaks; pure logic; one owner per module (storage-forms) | skeleton (rank, `no_std`, check-deps); R1 (`Serving`, the views' check, one asker); R2, DB2 (the forms-only check) |
| principle 1 enforced by the contract; R2 (storage-forms) | R1 (`Recorded`, `record_due`, `due.rs`); R2 (`derive` from recorded bytes only) |
| lines unchanged in result (storage-forms) | R0 (baseline); R1, R2 (baseline unchanged, conformance, counted alignments) |
| the model is touched first (database-groups) | DB1 |
| restorable at every point; principle 1 (database-groups) | DB2 |
| groups whole in forks and landing; the first consumer (database-groups) | DB3 |
| each design page deleted when built (R1 of both) | DB3's last commit |
| the first real deploy on a CSI claim | not a slice: a live change through iac's PR, the owner's; DB3's Hermes CSI run in CI is the evidence |

### 0.5 Slice order

```text
 R0 ── R1 ── R2 ──┬── DB2 (tracer) ── DB3
 DB1 (own worktree, lands after R2) ┘
```

Lines first (the owner's "A"); within each lane, the imported package first. DB1 runs in its own worktree
(`git worktree add ../agentfs-db1 -b db1`), because `agentfs-conformance` depends on `agentfs-model` and R1 and R2's
acceptance runs conformance: a half-edited model in the shared checkout would judge them. DB1 lands rebased onto R2's
head, its gates re-run there, before DB2 starts. Docs travel with each slice. No D slice: DB3's commit deletes both
design pages (AGENTS.md "Design docs"). Each slice has one pre-declared split seam, used only if one pass cannot
clear it, never another.

| Id | Title | depends_on | concurrent_with | Seam |
|---|---|---|---|---|
| R0 | Baseline on today's code | none | DB1 | none |
| R1 | Rules' answer, triggers and the receipt (lines) | R0 | DB1 | R1a Rules' answer (placement, stored form, `serving`, views' check) / R1b triggers and receipt (`due.rs`, `Recorded`, `release`) |
| R2 | Stores and the landing value (lines) | R1 | DB1 | R2a referee `File.value`, `last`, take's callers / R2b `Stores`, leaf codec, ports, `Tree.files` |
| DB1 | Model and ledger | none (lands after R2) | R0, R1, R2 | none |
| DB2 | Groups on one tree (the tracer) | R2, DB1 | none | DB2a vocabulary and pure crates / DB2b engine, views, conformance, CI |
| DB3 | Forks, landing, Hermes; design pages deleted | DB2 | none | none |

### 0.6 Gates every slice runs (AGENTS.md "Local gates")

```sh
. ~/.devenv 2>/dev/null; cargo fmt --all --check
cargo clippy -p <each crate touched> --all-targets -- -D warnings
cargo nextest run -p <each crate touched>      # add --features failpoints where the slice touches failpoints
cargo nextest run -p agentfs-repo              # every slice: ranks, module map, crate paths, docs
```

A change to `docs/configuration.md` also runs the three reference tests AGENTS.md lists. Only CI runs FUSE, root,
kind, docker, power loss, the release figures and `phase-1.yml`'s mounts; a slice is done when `ci` and `image` are
green on its pushed SHA.

### 0.7 Parked items, each owned

| Item (page) | Owner |
|---|---|
| rename and link across forms (storage-forms "Deferred") | DB1 (0.3) |
| this layout's trees, the engine's point time, libgit2's push (database-groups "Not measured") | DB2 bars 1, 3, 5 |
| a smart-HTTP server | DB2: the tracer also pushes through `ci/git-http-server.sh` |
| over 100 MiB; `auto_vacuum` | DB2: one 1 GiB run and one `auto_vacuum=FULL` run, figures reported, no bar |
| 64-way folders | DB2, measured only if bar 1 or 4 misses |
| other page sizes | not planned: the owner's Q2 fixed 4 KiB; its cost is stated on the page |
| lines at points; a form changing mid-life; a merge rule per form | not planned (storage-forms) |

### 0.8 Open owner questions (each general guidance; none blocks R0 to R2 or DB1)

- **a. Rollback mode's points.** In `delete` mode at `FULL`, SQLite fsyncs the `-journal` (once or twice), fsyncs
  the database, then unlinks the journal: the approved trigger table makes three or four points per transaction, each
  with a hot journal but the last. A: an fsync while the group's `-journal` is hot makes no point (the unlink,
  truncate or zeroed header is the commit): one point per transaction, G3 scoped to "outside a hot journal".
  B: as approved. Recommended A (latency). DB1 models both and measures points per transaction; DB2 builds B unless
  the owner has answered A by DB2's `AtPoints`.
- **b. `envelope-3` and older readers.** A volume with no group is unchanged; an older minor version refuses the
  commits that hold a member. Recommended: acceptable, as no existing history changes (the 2026-11-02 guidance).

## 1. R0: Baseline on today's code

**Goal.** A golden text that R1 and R2 must leave byte-identical, written and passing on today's code before R1.

**Signatures** (engine, test builds only; `crates/agentfs-engine/src/tree_actor/baseline.rs`, new, declared
`#[cfg(any(test, feature = "test-util"))] pub mod baseline;`):

```rust
/// The trailer names and JSON field names whose values the clock or the pod fills: `*` in the text.
pub const MASKED: &[&str];
/// The volume's history and journal as one text, after `settle`. Blocks, each line sorted within its block:
/// `commit <n> <tree-oid> parents=<n>,<n> refs=<ref>,…` for every commit reachable from every ref (row chains
/// and built refs included), numbered by an order of content alone (generation, then tree id, then masked
/// message), never by dates; `message <n> <line>` for each message line, masked; `leaf <ref> <path> <json>` for
/// every `lines/` leaf at each tip; `entry <record> <json>` for every journal record in the segments, masked,
/// a `Bytes` tail as its length and git blob id; `checkpoint <json>`; `built <json>` per built-log entry.
///
/// # Errors
/// The repository's or the journal's read.
pub fn text(recording: &Recording) -> Result<String, Error>;
```

**The script** (`tests/it/forms_baseline.rs`; one volume, writer `w`, fixed `Attrs`, `settle` after each step so
record numbers are fixed): create `a` with three lines; append; rewrite the middle line; create `b`, rename a fresh
`c` over it; a symlink; `mkdir d`, a file in it, chmod; an `O_TMPFILE` open, write, `link` (`Change::Link`); an
unlink; a fork, the fork and the upstream each changing a different line of `a` (the landing take assembles both
sides); a sync; a whole-file replace; every file rewritten; one close through `Recording::close_with` and one through
`TreeActor::close`; the volume dropped with a close pending (no stop) and reopened (recovery), then one more save; a
compaction forced through `CompactGate` (the checkpoint). The test builds the text twice, from two fresh volumes,
and asserts them equal before comparing with the golden.

**The traces** (`crates/agentfs-conformance/tests/baseline.rs`): every trace under `tests/rules/` and
`tests/regressions/`, replayed on the library as `rules.rs` replays it, settled after every call; each trace's text
run twice, then its git blob id compared with `tests/baseline.txt` (`<trace> <blob id>`). A trace R0 cannot make
stable by masking clock and pod fields is listed there as `unstable <trace> <why>` and named in R0's report.

**Owns.** `crates/agentfs-engine/src/tree_actor/baseline.rs` (new), `crates/agentfs-engine/src/tree_actor/mod.rs`
(the `mod` line), `crates/agentfs-engine/tests/it/{forms_baseline.rs,forms_baseline.txt,main.rs}`,
`crates/agentfs-conformance/tests/{baseline.rs,baseline.txt}` (new), `docs/architecture.md` (the module's row).

**Acceptance.** Both tests pass on today's code; the golden has every kind of step of the script, a take with two
parents, a `Link` change, the checkpoint, built-log lines and a recovery's records. No bless switch: a golden change is
a hand edit, and R1 and R2 never edit a golden.

**Mutation probes** (each must fail): rename-over-fresh appending instead of aligning (`history/builder.rs`, the
`is_fresh` arm); the leaf's tuple reordered; a field added to `Change::Create`'s JSON; the take's file list sorted
differently; `Agentfs-Cause` dropped from a message; a take commit's second parent dropped.

**Commands.** `cargo nextest run -p agentfs-engine --test it forms_baseline::`; `cargo nextest run -p
agentfs-conformance --test baseline`; 0.6 for `agentfs-engine agentfs-conformance`. CI: nothing beyond `ci`.

**Model full run.** No.

## 2. R1: Rules' answer, triggers and the receipt (lines only)

**Goal.** Rules answers a form; a tracked object keeps its form; the views ask the session where a name is served;
every call asks `Triggers` through `due.rs`, and only `record_due` consumes a `Due`; every durability wait takes a
`Recorded`. Behaviour, bytes and errnos unchanged.

**Signatures.** Frozen code: `agentfs_contracts::forms::{Form, When, Keep, Serving}`, `agentfs_forms::{when::*,
serving, Ranges}`. R1 fills `Form::lines`, `Form::is_lines`, `TriggerState::{new, when}`, every `Triggers` method,
`AtClose` (`closed` gives `Due::Save`, every other method `Due::Nothing`), `serving` (`When::Close` gives
`Serving::Journal`), `Ranges::insert`.

```rust
// agentfs-rules, set.rs (the crate gains a dependency on agentfs-contracts)
pub enum Placement {
    /// In the tree: recorded, with this form. Every tracked name is `Form::LINES` until DB2.
    Tracked(agentfs_contracts::forms::Form),
    Untracked(Untracked),
}

// engine: tree_actor/journal/durable.rs; re-exported beside Durability in tree_actor/mod.rs
/// Proof the journal appended through a record. Minted only in `tree_actor::journal`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Recorded(RecordNo);
impl Recorded {
    pub(in crate::tree_actor::journal) const fn new(through: RecordNo) -> Self;
    pub const fn record(self) -> RecordNo;
}
impl Durability {
    /// The receipt of the last record appended: FSYNCDIR, a read-only fsync, `Due::Nothing`.
    pub fn last(&self) -> Recorded;
    pub fn make_durable(&self, through: Recorded) -> Result<RecordNo, DurableError>;   // was RecordNo
    pub(in crate::tree_actor) fn then(&self, through: Recorded, then: Then);            // was RecordNo
}
// tree_actor/journal/commit_point.rs: both give the receipt where they gave the number
pub(in crate::tree_actor) fn journal_record(&mut self, entry: Entry, tail: &[u8]) -> Result<(Recorded, FramePos), RecordError>;
pub(in crate::tree_actor) fn append_record(&mut self, entry: Entry, tail: &[u8]) -> Result<(Recorded, FramePos), RecordError>;

// tree_actor/mod.rs
#[derive(Debug, thiserror::Error)]
pub(in crate::tree_actor) enum RecordError {
    #[error("actor stopped after a recording failure")] Stopped,
    #[error("journal record too large")] TooLarge,
    #[error(transparent)] Io(#[from] io::Error),
}
impl From<RecordError> for Error { /* Stopped→Stopped, TooLarge→TooLarge, Io(e)→Io(e) */ }
/// What `record_due` did.
pub(in crate::tree_actor) enum Answered {
    Nothing(Recorded),     // nothing new: wait on what is appended
    Closing(CloseStart),   // `Due::Save`: today's close_begin, its CloseBegun the receipt
}

// tree_actor/due.rs (new): the one module that asks Triggers and the one consumer of a Due
pub(in crate::tree_actor) struct Asking { /* Triggers; a TriggerState per write-open */ }
impl TreeActor {
    pub(in crate::tree_actor) fn on_writing(&mut self, handle: u64, what: Written) -> Result<Answered, Error>;
    pub(in crate::tree_actor) fn on_truncated(&mut self, handle: u64, to: u64) -> Result<Answered, Error>;
    pub(in crate::tree_actor) fn on_synced(&mut self, handle: u64) -> Result<Answered, Error>;
    /// RELEASE: asks `closed`, then records. The one close path (TreeActor::close, start_close_with, tests).
    pub(in crate::tree_actor) fn release(&mut self, handle: u64) -> Result<Answered, Error>;
    pub(in crate::tree_actor) fn on_unlinked(&mut self, object: u64, by: &WriterAt) -> Result<Answered, Error>;
    pub(in crate::tree_actor) fn on_renamed(&mut self, object: u64, by: &WriterAt) -> Result<Answered, Error>;
    /// Every state of `tree`'s files and groups asked; lines: all `Nothing`.
    pub(in crate::tree_actor) fn on_forking(&mut self, tree: TreeId) -> Result<Vec<Answered>, Error>;
    pub(in crate::tree_actor) fn on_stopping(&mut self) -> Result<Vec<Answered>, Error>;
    pub(in crate::tree_actor) fn on_recovering(&mut self) -> Result<Vec<Answered>, Error>;
    /// Private to due.rs.
    fn record_due(&mut self, of: DueOf<'_>, due: Due) -> Result<Answered, Error>;
    /// The receipt an FSYNC of `open` waits on (was `&self -> Result<RecordNo>`): `on_synced`.
    pub fn durable_through(&mut self, open: u64) -> Result<Recorded>;
}
struct DueOf<'a> { handle: Option<u64>, by: &'a WriterAt }   // due.rs, private

// tree_actor/tree.rs: Shape keeps each object's form; checkpoint and built log store it (0.3 serde)
pub(super) fn form_of(&self, object: u64) -> Option<Form>;
// tree_actor/journal/mod.rs: `form` on Change::Create, Change::Link, Change::Replace; `forms` on TakeRecord

// crates/agentfs-engine/src/session.rs
impl SessionGuard<'_> {
    /// Where `path`'s bytes are served: its tracked entry's form when the tree has one, else Rules'
    /// placement of a new `kind` (`Tracked(f)` → `agentfs_forms::serving(&f)`, `Untracked(_)` → `Serving::Untracked`).
    pub fn serving(&self, path: &str, kind: NewKind, facts: PathFacts) -> Serving;
}
```

Calls that ask (each at its 0.3 moment): a write and a truncate (`on_writing`; `on_truncated` after a truncate), FSYNC,
`msync(MS_SYNC)` and an `O_SYNC` write (`durable_through`), RELEASE (`release`), unlink, rename, fork, stop, an open
after an unclean stop. `Recording::durable_all` waits on `Durability::last()`. `agentfs-fuse`'s `half` asks `serving`.

**Owns.** `crates/agentfs-contracts/src/forms.rs`; `crates/agentfs-forms/src/{when.rs,when/at_close.rs,ranges.rs,lib.rs}`;
`crates/agentfs-rules/{Cargo.toml,src/set.rs,src/lib.rs,tests/hermes_example.rs}`;
`crates/agentfs-engine/{Cargo.toml,src/session.rs,src/tree_actor/**,tests/**}` but `history/format.rs`,
`history/take.rs`, the R0 goldens and `tree_actor/baseline.rs`; `crates/agentfs-fuse/src/tree_view.rs`;
`crates/agentfs-cli/tests/cli/deploy_examples.rs`; `crates/agentfs-repo/tests/repo/{crates.rs,docs.rs}` (the
views' check, the one-asker check, `rust_code`); `docs/library/engine.md` (`Placement`, `serving`, `Recorded`);
`docs/library/forms.md` (new: the contracts and lines as built), `docs/README.md`, `docs/SUMMARY.md`;
`docs/architecture.md` (rows); `Cargo.lock`.

**Acceptance.** Both R0 tests pass with their files untouched; conformance's regression tier passes with no fixture
or trace edit; engine, rules, fuse and CLI tests pass with only `Placement::Tracked` → `Tracked(_)` edits in
assertions and `close_begin` → `release` in tests; an `Io(ENOSPC)` reaches a call as ENOSPC (the enospc test
unchanged). Release figures within their bars.

**Mutation probes.** `AtClose::closed` gives `Due::Nothing` (R0 and the save tests fail); `durable_through` returns the
open's first record's receipt (an fsync-after-chmod test fails; CI's power-loss leg); the stored form serialized for
`LINES` (R0); `serving` returns `Untracked` for `When::Close` (fuse and CLI tests); `use
agentfs_contracts::forms::Form;` in a fuse source, and `Due::Save` in `call_path.rs` (the checks' fixtures).

**Commands.** 0.6 for `agentfs-contracts agentfs-forms agentfs-rules agentfs-engine agentfs-fuse agentfs-cli
agentfs-conformance agentfs-repo`; `cargo nextest run -p agentfs-engine --features failpoints`. CI only: FUSE mounts,
`ci/power-loss-trees.sh`, phase 1 mounts, release figures.

**Model full run.** No (no rule changes; the model uses only `agentfs-align`).

## 3. R2: Stores and the landing value (lines only)

**Goal.** The builder derives and lays out every file through `Stores`; History checks out and reads bytes through
it; takes assemble through it; one leaf codec; the landing rules read `File.value`. Same bytes, same alignments.

**Signatures.** Frozen code: `agentfs_forms::{keep::*, ports::*, Part}`, `agentfs_referee::Value`. R2 fills `Lines`,
`Stores`, `Kept::keep`, `FileValue::taken`, `keep::leaf::{encode, decode}`, `Folder::name`. In `agentfs-referee`:

```rust
pub struct File<L = Lines> {
    pub object: u64,
    #[serde(flatten)]     // writes `"lines": …` as today
    pub value: Value<L>,  // was `pub lines: L`
    pub meta: Meta,
}
impl Value { pub fn shows_the_same(&self, other: &Self) -> bool; }   // skeleton; body: R2
pub fn sync(upstream: &Snapshot, fork: &Snapshot, undecided: &Undecided,
            last: &BTreeMap<MergeFileIdentity, Value>) -> Result<Synced>;   // was `last_lines`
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
impl Differ for AlignDiffer<'_> { … }
pub(in crate::tree_actor) struct FeedEntries<'a> { /* the file's Arc<FileBytes>, the batch's edits, BlobId table */ }
impl Entries for FeedEntries<'_> { … }
pub(in crate::tree_actor) struct GitCommit<'a> { /* repo, commit, blob-image cache by oid */ }
impl Commit for GitCommit<'_> { … }
pub(in crate::tree_actor) struct PrivateCheckout<'a> { … }
impl Checkout for PrivateCheckout<'_> { … }
// tree_actor/history/format.rs
pub(in crate::tree_actor) fn file_of(repo: &TreeGit, commit: Oid, identity: MergeFileIdentity)
    -> Result<Option<(FileValue, Oid)>>;                  // was (Lines, Oid)
impl From<StoreError> for Error { /* Port(e): downcast back; Lines(e) → Error::Lines(e); Format → Error::Format */ }
```

The builder's `saved_lines`, `align`, the symlink, create and rename-over-fresh arms become one
`Stores::store(form.keep).derive(..)` each (`Prior::Same` with `Changed::Appended` when `only_extends`, else
`Changed::Unknown`; `Prior::Replaced` over a fresh file; `Prior::Fresh` for a create and a link; a prior whose
`keep()` is not the form's is `Prior::Fresh`, so the two records of a store cannot disagree). `format::edits` calls
`lay_out` and `remove`; `read_snapshot` and `file_of` call `leaf::decode`; `take.rs`'s `agentfs_lines::pieces` becomes
`Stores::assemble`; R6.1 calls `Value::shows_the_same`.

**Owns.** `crates/agentfs-forms/src/{keep.rs,keep/lines.rs,keep/leaf.rs,ports.rs,lib.rs}`, `crates/agentfs-referee/src/**`,
`crates/agentfs-engine/{Cargo.toml,src/tree_actor/**,tests/**}` but the R0 goldens and `baseline.rs`,
`crates/agentfs-repo/tests/repo/crates.rs` (the forms-only check), `docs/library/referee.md` (`File.value`, `last`),
`docs/library/engine.md`, `docs/library/forms.md` (stores), `docs/architecture.md` (rows), `Cargo.lock`.

**The forms-only check** (`agentfs-repo`, comments stripped): no code of `agentfs-engine/src` but
`tree_actor/history/ports.rs` names `LineMap`, `.histogram(`, `align_bytes_with`, `agentfs_lines::pieces` or
`Versions::of`; none names `When::` or `Keep::`; DB2 adds `pieces/`. A fixture plants each.

**Acceptance.** As R1, and: alignment calls (a test counter on `AlignDiffer`) equal before and after for R0's script
and `tree_line_rules`; R2's flag still passes (`tree_verify`); R0's take JSON unchanged. If `flatten` breaks byte
identity or a release figure, write `File`'s serde by hand in the referee (an R2 choice, no erratum).

**Mutation probes.** `Lines::derive` ignores `Changed::Appended` (the count fails); `derive` given the replayed bytes
(the R2 flag test); the leaf codec writing a fourth element for lines (R0); `flatten` dropped (R0's take JSON);
`Value::shows_the_same` comparing ancestors (the R6.1 test); `LineMap` in `builder.rs` (the check's fixture).

**Commands.** 0.6 for `agentfs-forms agentfs-referee agentfs-engine agentfs-conformance agentfs-repo`;
`ci/check-deps.sh`. CI only: as R1.

**Model full run.** No.

## 4. DB1: Model and ledger

**Goal.** The rules enter the ledger and the model before any engine code (VERIFYING.md, "The procedure", all six
steps).

**Changes.** `rules-ledger.md`: R16 to R16.4 `approved` with the owner's 2026-11-30 answer; R1.1 and rule 12 scoped to
the tracked half. `MODEL.md`: rule 16, group kinds, `fsync`, the triggers table with each event's moment (0.3), G1 (a
point equals the byte oracle's members at its moment), G2 (no commit holds part of a group or a `-shm`), G3 (a
member's fsync or `-journal` unlink is covered by a point before it returns), G4 (a point names one writer); rename
and link across forms (0.3: EXDEV); both answers of 0.8 a as `Policies` settings, B the default, with the points per
transaction each gives. `git-model.md`: §3 the point step, §6 members and pieces, §7 a group as one version, §8 its
sync, §12 recovery's point, §15 G1..G4, §16 costs.

**Signatures.** Model-internal: World methods for a group's calls (member write, truncate, fsync, `-journal` unlink,
last close, rename into or out of a group, link of a member) and the point step; `check.rs` invariants
`named("g1_point_is_one_instant")` … `named("g4_point_one_writer")`. No `calls::TreeCalls` method (conformance
implements it; the group calls join it in DB2 with their library replay).

**Owns** (in its worktree). `crates/agentfs-model/**` but `src/calls.rs`, `docs/target-architecture/rules-ledger.md`,
`docs/target-architecture/git-model.md`.

**Acceptance.** `r16_*` scenarios each assert an outcome (which point, which commit holds which member's bytes, a hot
journal restored beside its database); the second generator, seeded; the full sweep (seeds 1..64, then
`ci/model-digest.sh check --all`, 500 seeds) green, and `ci/regression-seeds.py` choosing the second generator's
regression seeds by set cover over it; the first generator's digests unchanged; `cargo nextest run -p agentfs-model
--test ledger`; the planted corpus gains one bug per G1..G4, each caught on the regression tier; an adversarial model
review (VERIFYING.md step 4, a reviewer outside the design) and one fix pass; after the rebase onto R2,
conformance's regression tier unchanged.

**Mutation probes.** The corpus's four new bugs (a point missing the `-wal`; a `-shm` in a point; a point after the
fsync returned; a point naming two writers).

**Commands.** Through `ci/model-docker.sh` (skill `model-runs`): `cargo nextest run -p agentfs-model`,
`AGENTFS_MODEL_SWEEP=1 cargo nextest run -p agentfs-model`, `ci/model-digest.sh check --all`, `ci/regression-seeds.py`,
`planted/run.py --only <the new bugs>`; then 0.6 for `agentfs-model agentfs-conformance agentfs-repo` on the rebased
head. Read every long run's status unpiped.

**Model full run.** Yes: the model's own sweep at 500 seeds (VERIFYING.md "When to run what": a rule change). The
library's 500-seed replay is DB3's.

## 5. DB2: Groups on one tree (the tracer)

**Goal.** `*.db* agentfs.commit=fsync agentfs.group=sqlite` records each trigger as one point: every member's written
pieces copied at one moment while only the group's calls wait, one commit before the call returns, durable before an
fsync returns; restorable at every point with every member; recovery after an unclean stop makes a point.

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

The event structs grow the facts `AtPoints` needs (the path, the role); the actor is their only constructor.

### 5.2 The engine

```rust
// tree_actor/groups.rs (new): each group's gate, outside the actor's lock
pub(in crate::tree_actor) struct Groups { /* Mutex<BTreeMap<(TreeId, GroupKey), Gate>>, Condvar */ }
/// One member call's hold of its group, from before its report to after its file operation and point.
pub(in crate::tree_actor) struct GroupHeld<'a> { /* drop opens the gate */ }
impl Groups {
    /// Waits for the gate, then for the group's own lag (`History::admit_group`). Never with the actor locked.
    pub(in crate::tree_actor) fn hold(&self, tree: TreeId, group: &GroupKey, history: &History)
        -> Result<GroupHeld<'_>, Error>;
}
// tree_actor/mod.rs
pub(in crate::tree_actor) enum Answered { Nothing(Recorded), Closing(CloseStart), Point(PointStart) }
pub(in crate::tree_actor) enum RecordError { Stopped, TooLarge, Io(io::Error), Copy(io::Error) }
/// A point begun under the lock: its plan, its id (its first record's number), each member's path and extent.
pub(in crate::tree_actor) struct PointStart { … }
impl TreeActor {
    pub(in crate::tree_actor) fn point_bytes(&mut self, start: &PointStart, batch: &[u8]) -> Result<(), RecordError>;
    pub(in crate::tree_actor) fn point_finish(&mut self, start: PointStart) -> Result<Recorded, RecordError>;
}
// call_path.rs
pub(in crate::tree_actor) const COPY_BATCH: u64 = 1 << 20;
impl Recording {
    /// The copy off the lock, with `held`: batches read through the untracked area, each appended in its own
    /// hold, then the step. Failpoints `tree.point_copy` (between batches), `tree.point_before_step`.
    pub(in crate::tree_actor) fn copy_point(&self, held: &GroupHeld<'_>, start: PointStart) -> Result<Recorded, Error>;
}
// tree_actor/journal/mod.rs
Entry::PointBytes { point: u64 }   // a batch of point `point`'s copy, in its tail; skipped when no Point names it
Change::Point { tree: String, group: String, by: WriterAt, members: Vec<PointMember>, reason: PointReason }
pub(super) struct PointMember { pub object: u64, pub path: String, pub len: u64, pub ranges: Vec<(u64, u64)> }
// history/lag.rs: unbuilt steps and overlays keyed by (TreeId, Option<GroupKey>); History::admit_group
// history/message.rs: `envelope-3` exactly where the commit's tree holds `pieces/`; reads both; `Point by <writer>`

// crates/agentfs-engine/src/session.rs: the views' member calls (Serving::Reported)
impl TreeSession {
    /// Holds `path`'s group for one call. The view does the file operation through its `AreaWrite` between
    /// the reports, never with the actor locked.
    pub fn member(&self, path: &str) -> Result<MemberCall<'_>>;
}
impl MemberCall<'_> {
    pub fn writing(&mut self, handle: u64, what: Written) -> Result<()>;   // before; may copy a point
    pub fn truncated(&mut self, handle: u64, to: u64) -> Result<()>;      // the rest after the effect
    pub fn synced(&mut self, handle: u64) -> Result<()>;                  // waits for its point's durability
    pub fn closed(&mut self, handle: u64, last: bool) -> Result<()>;
    pub fn unlinked(&mut self) -> Result<()>;
    pub fn renamed(&mut self, to: &str) -> Result<()>;
}
```

The copy's failure fails the triggering call (EIO): no `Point` step is appended, the `PointBytes` already appended
are never read (as chunk records no step follows are today) and the compactor drops them, the gate is released, and
the next point copies all. A call that makes points of several groups (fork, stop) takes their gates in `GroupKey`
order before the actor's lock.

### 5.3 Owns

`crates/agentfs-contracts/src/forms.rs`, `crates/agentfs-forms/**`, `crates/agentfs-referee/src/**`,
`crates/agentfs-rules/{src/**,tests/**}`, `crates/agentfs-engine/{src/**,tests/**}`, `crates/agentfs-fuse/src/**`,
`crates/agentfs-model/src/{calls.rs,world.rs}` (the group calls in `TreeCalls` and their `World` implementation only),
`crates/agentfs-conformance/{src/**,tests/**}` (library replay; `git_history.rs` reads `pieces/`, every index, the
length), `crates/agentfs-repo/tests/repo/crates.rs` (`pieces/`), `ci/e2e-trees-groups.sh` (new),
`ci/trees-groups.py` (new), `ci/power-loss-trees.sh`, `.github/workflows/image.yml` (the tracer's job),
`docs/configuration.md` (`agentfs.commit`, `agentfs.group`), `docs/trees.md` (members, points, "What a commit holds"
with `pieces/`, the four-element leaf and `envelope-3`), `docs/guarantees.md` (members), `docs/library/{forms,engine,
referee}.md`, `docs/architecture.md` rows, `Cargo.lock`.

### 5.4 Acceptance (through the real artifact)

The tracer: three SQLite writers committing numbered rows (`delete` at `FULL`, WAL at `FULL` with
`wal_autocheckpoint=10`, WAL at `OFF`) on a tree volume; the view host killed at a seeded moment, reopened, pushed to a
bare remote and through `ci/git-http-server.sh`; every point restored with every member of its group (a hot
`-journal` beside its database), opened by SQLite and passing `integrity_check` with rows 1..k; every returned commit
held by a point (`OFF` excepted); points per transaction counted for each mode. The power-loss leg covers each
replayed fsync. Bars 1..6 at 100 MiB, 1,000 points, both journal modes, each per point and per transaction
(rollback mode under 0.8 a's B: three or four points per transaction, bar 3 per point); one 1 GiB and one
`auto_vacuum=FULL` run reported. Other files within their release bars. With the failpoints: a copy stopped at
`tree.point_copy` and at `tree.point_before_step`, the volume reopened, leaves no point, its batches unread, and the
recovery point copies all. A member's write in one group, while a point of another group or another file's save is
copied, is not held (a gate test with a held copy). Unit: `AtPoints` against the trigger table row by row, each at
its moment; `Pieces` against fake ports (exact bytes; truncate; holes; one zero blob; empty member; no whole read).

### 5.5 Mutation probes (each must fail)

No point at the `-journal`'s unlink, or at fsync; the unlink's point asked before the unlink; the `-wal` late or left
out; no recovery point; `-shm` recorded; the point appended after the fsync returns; every piece hashed (a counter on
`put_image`); stale pieces after a truncate; a hole's pieces missing; a partly written piece read after the hold; the
copy under the actor's lock (the gate test); the reader restoring the database alone (the tracer's hot-journal point);
`serving` gives `Journal` for `When::Points`.

### 5.6 Commands

0.6 for every crate in 5.3; `cargo nextest run -p agentfs-engine --features failpoints`; `ci/check-deps.sh`;
conformance's regression tier; the model's regression tier through `ci/model-docker.sh`. CI only: the tracer and bars
(`image.yml`), FUSE, power loss, phase 1 mounts.

### 5.7 Model full run, concurrency, split

No full run (DB3). Concurrent with nothing. Split (only if one pass cannot clear it): DB2a, 5.1's vocabulary and the
pure crates with the engine's and views' new arms refusing (`Error::Invalid`, never reached: Rules still refuse the
attributes); DB2b, Rules' acceptance, the engine, the views, conformance, CI, the docs. Each green alone.

## 6. DB3: Forks, landing, Hermes; design pages deleted

**Goal.** After its point a group is one unit: one lock key, one version that lands, syncs and loses whole, the
upstream winning; a fork starts from a point taken at its step; Hermes records its databases on a claim; both design
pages deleted, their behaviour in the library and human docs.

**Signatures.** `agentfs_referee`: the opaque verdict in `verdicts.rs` (an `Opaque` version lands when the upstream's is
the one it was written over, else the upstream wins and the fork's stays in history); `Undecided { …, pub opaque:
BTreeMap<MergeFileIdentity, Opaque> }`; `Version::Opaque`, `CollisionKind::Opaque` after their present arms;
`queue::Key::Group(String)` from `touches`. `agentfs_forms`: `AtPoints::forking` gives a point; `Pieces::assemble`.
Engine: `TakeRecord` gains `#[serde(default, skip_serializing_if = "Vec::is_empty")] kept: Vec<(MergeFileIdentity,
Kept)>`; a take or sync writing a member waits until no member is open, then writes it from its pieces, holding the
group's gate; `Tree::install` reads a member's `Kept` from its commit.

**Owns.** `crates/agentfs-referee/src/**`, `crates/agentfs-forms/src/**`, `crates/agentfs-engine/{src/**,tests/**}`,
`crates/agentfs-conformance/**` (landing traces), `crates/agentfs-rules/tests/hermes_example.rs`,
`crates/agentfs-cli/tests/cli/deploy_examples.rs`, `deploy/examples/hermes/{attributes,exclude,README.md}`
(databases `agentfs.commit=fsync agentfs.group=sqlite` and let through the allowlist; `.env`, `auth.json`, sessions,
logs, checkpoints stay `-agentfs`), `ci/hermes/lib.sh` (databases recorded and restorable, secrets never),
`ci/e2e-hermes-kind.sh`, `ci/e2e-csi-forks.sh` (a group landing), `docs/deployment.md` (§10),
`docs/runbooks/recovery-and-undo.md` (the reader: every member of a group, one command; adopting a database; two
attached databases are two groups), `docs/performance.md` (the tracer's bars), `docs/library/{referee,forms}.md`
(opaque values, the third-form table), `docs/target-architecture/README.md`, `docs/README.md`, `docs/SUMMARY.md`,
`docs/target-architecture/future/{storage-forms,database-groups}.md` (deleted), `docs/architecture.md` rows,
`crates/agentfs-model/tests/regression-seeds.txt` only if the cover moves. Done check: `grep -rln 'state\.db\|\.db
-agentfs\|storage-forms\|database-groups' --exclude-dir=target .` outside `.claude/` names no stale claim.

**Acceptance.** A fork's point lands whole when the upstream's group is unchanged; both changed: the upstream's wins,
the fork's in history, a collision recorded; a landing writing a member waits for its last close (the landing stall,
accepted: "it seems low risk for them to be indefinitely delayed", 2026-11-04); Hermes on a CSI claim (`hermes.yml`'s
CSI job) restarts onto a new host with its database at its last point passing `integrity_check`, and the sidecar,
fence and docker jobs pass with the new `lib.sh`. The full run, once: a manual `phase-1.yml`, plus
`planted/run.py --sweep` through `ci/model-docker.sh`; floors met. The mdBook build and `agentfs-repo` green with
both pages gone.

**Mutation probes.** A group as per-file lock keys; a merge inside a member; the fork winning a both-changed group; no
point at a fork; Hermes' `attributes` recording `.env` (the e2e's no-secret check fails).

**Commands.** 0.6 for each crate owned; `cargo nextest run -p agentfs-cli --bin agentfs fork_cmd::`; the model's
regression tier. CI only: `hermes.yml`, `docker.yml`, `image.yml`'s CSI fork job, `docs.yml`, the manual `phase-1.yml`.

**Model full run.** Yes, once, at its end (the library's 500-seed replay).

## 7. Review dispositions (adversarial review of 4d7e113 and f6f0c6a)

| # | Finding | Disposition |
|---|---|---|
| 1 | `Recorded` more private than `make_durable` | Accepted. `pub struct Recorded`, private field, constructor scoped to `tree_actor::journal`; re-exported beside `Durability` (0.3, §2) |
| 2 | R1 does not own `hermes_example.rs` | Accepted. In R1's owned list |
| 3 | the point's copy under the actor's lock; lag per tree | Accepted. Group gates outside the actor, copy in batches off the lock, lag keyed by group (0.3 "The point's copy", "Lag"; §5.2; a gate test and probe) |
| 4 | triggers have no before/after | Accepted. Each method states its moment in `when.rs`; new `truncated` after a truncate; probe "unlink's point asked before the unlink" |
| 5 | R0 too narrow | Accepted. Parents, masked messages, every journal record, checkpoint, built log, `Link`, a two-sided take, unlink, recovery, both close paths, every conformance trace, a determinism check; one close path (`release`) so the `closed` probe bites |
| 6 | rollback mode makes 3 or 4 points per transaction; the reader restores `state.db` alone | Accepted. Owner question 0.8 a; bars per point and per transaction; the reader and tracer restore every member |
| 7 | the model's full sweep deferred on a wrong premise | Accepted. DB1 runs the model's 500-seed sweep and set cover, and an adversarial model review; DB3 the library's |
| 8 | DB1 shares the checkout with R1 and R2 | Accepted. DB1 in its own worktree, landed rebased after R2 |
| 9 | DB2 grows `TreeCalls` without `world.rs` | Accepted. `src/world.rs` (its `TreeCalls` implementation) in DB2's list |
| 10 | DB3 misses Hermes files | Accepted. `exclude`, `hermes_example.rs`, `ci/hermes/lib.sh`, `deploy_examples.rs`, `deployment.md`, a done grep |
| 11 | docs do not travel | Accepted. Each slice owns its docs; D folded into DB3, which deletes both pages |
| 12 | no stored form on a take | Accepted. `TakeRecord.forms`, skipped when empty (0.3) |
| 13 | claimed enforcement missing; the word list false-positives | Accepted. One asker (`due.rs`) and a checked name list; checks strip comments and match calls |
| 14 | `envelope-3` on every commit breaks older readers | Accepted in part. `envelope-3` only where `pieces/` is (departs from database-groups.md: "writes only `envelope-3`"); owner question 0.8 b. No `BREAKING CHANGE`: no existing history changes |
| 15 | the two pages disagree on the member leaf | Accepted. Four elements, the fourth names the store and carries piece size and length (0.3) |
| 16 | copy failure misdescribed; riskiest window untargeted | Accepted. Batches orphaned, never read; failpoints `tree.point_copy`, `tree.point_before_step` and a reopen test |
| 17 | R1 bundled on a wrong reason; no split seams | Accepted. The reason dropped; seams declared for R1, R2, DB2 |
| 18 | `Store::extent` meaningless for `Lines`; `Triggers` fails open | Refuted for `extent`: any trigger may pair with any store (storage-forms' third-form table), so `Lines` answers, the written ranges as they are; a separate point-only trait would make that pairing a compile error. Accepted for `Triggers`: the state is its `When`, so no mismatch can be built (skeleton changed) |
| 19 | two records of a file's store | Refuted: `Form.keep` is Rules' answer for the current name; `FileValue::keep` is the store that wrote a value in history, read where no object state exists. They differ only if a form changes mid-life (not planned); R2's builder treats a prior of another store as `Prior::Fresh` |
| 20 | `POINT_AFTER` credited to Q2 | Accepted. Reworded as database-groups.md's placeholder, a design choice |
| 21 | AGENTS.md lacks `agentfs-forms` | Accepted for Layout (row added). Refuted for principle 10: it names the layers' crates, not the library's inner crates (`agentfs-referee` is absent too) |
| 22 | no parked list; unowned deferrals | Accepted. 0.7 owns each |
| S1 | hard links of members | Accepted. `link(2)` of or onto a member: EXDEV, decided in DB1 (0.3) |
| S2 | recovery reads every member at every restart | Accepted. Only after an unclean stop (0.3) |
| S3 | readers mint receipts | Kept as a recorded decision (0.3): minting stays inside `tree_actor::journal`, by visibility |
