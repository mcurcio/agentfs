# Nested repositories on tree volumes: slice pages (frozen, code architect, 2026-12-03)

Design frame: `docs/target-architecture/future/nested-repositories.md` (approved; the owner answered Q1 to Q3 on
2026-12-03, `OWNER-GUIDANCE.md`). Branch `claude/bold-hopper-72ixu2-nested`. The interface commit holds, as compiling
code with tests: `agentfs_contracts::paths::{TreeName, StoredAt, stored_at, within_git_dir}`,
`agentfs_referee::crossing::{Crossing, crossing}` and `agentfs_engine::operator_settings::{DeletedKey, DELETED_KEYS,
SettingsError::Deleted, OperatorSettings::deleted}`. None is called yet. Engine-internal signatures are frozen on these
pages only: as code without callers they would be dead code under `-D warnings`.

An implementer reads section 0 and its own slice. Frozen code wins over this page; a contradiction is an erratum
(append to `.claude/errata.md` and STOP), never a local edit. Siblings may share the checkout: touch only your owned
paths and commit them by name (`git add -A -- <owned> && git commit -m '<msg>' -- <owned>`), Conventional Commits,
ending with the two trailer lines the run brief gives. Run every command FOREGROUND in one Bash call, under 10
minutes; route long output through `verify-quiet.sh`. Report what was NOT RUN.

## 0. Shared

### 0.1 What this builds on

| Source | Words (the owner's) | Kind |
|---|---|---|
| OWNER-GUIDANCE 2026-12-03 | "for the love of god, i want to record everything" | guidance |
| OWNER-GUIDANCE 2026-12-03 | "anything that the user configures should be included. agentfs doesnt do any implicit exclusion" | guidance |
| OWNER-GUIDANCE 2026-12-03 | (a) store `.git` under another name: "(a) should be the default option" | guidance |
| OWNER-GUIDANCE 2026-12-03 | Q1, each file as written: "Whatever delivers the fastest operations" | guidance |
| OWNER-GUIDANCE 2026-12-03 | Q2: "Delete the setting" | guidance |
| OWNER-GUIDANCE 2026-12-03 | Q3, no adoption: "agentfs is prerelease, so there aren't any clients using legacy features that we need to worry about" | guidance |
| OWNER-GUIDANCE 2026-11-09 | a design page lives only until its slice is built | requirement |
| OWNER-GUIDANCE 2026-11-13 | "a test suite should run in seconds to minutes, not hours": regression tier only | guidance |
| rules-ledger.md header | no rule may be `proposed`; a new rule goes to the owner first, "never added as `proposed` and then built" | repo rule |

### 0.2 New terms

| Term | Meaning | Why needed | Could be |
|---|---|---|---|
| tree name (`TreeName`) | a path a tree view may hold: `RepoPath`'s rules but any `.git` spelling allowed | a nested `.git` is recorded; `RepoPath` must keep meaning "git accepts it" | `RepoPath` with a flag (rejected: one type, two meanings) |
| keyed entry | a file's `files/`, `lines/` or `pieces/` entry for a path git refuses, stored under `keyed-<top>/<aa>/<bb>/<key>`, `key` the path's whole Git blob id, the path in the keyed `lines/` leaf's JSON | git's fsck refuses any tree entry named `.git` | a `dirs/` record (the same keying) |
| kept whole (`Keep::Whole`) | one blob per version in `files/`, the landing value opaque: lands, syncs and loses whole, never aligned by lines | `.git` files and binary files cannot merge by lines | the opaque value of a database member, without pieces |
| crossing (`Crossing`) | how a file at a path crosses between a fork and its upstream: `Crosses`, `KeepsDeletes`, `Never` | git's objects union; locks and temporary objects are one process's | none |
| built ahead | a save the builder commits just before the rename of its file, read ahead of its own record | history must hold a renamed file's content before its rename | none |
| `Envelope` | the `Agentfs-Format` trailer a tree commit needs: `envelope-2`, `-3`, `-4` | a keyed entry is a third layout | `with_pieces`' boolean |

### 0.3 Decisions (design choices, revisable)

| Item | Decision |
|---|---|
| The key | The design sketched `StoredAt::Keyed { key: ObjectHash, path }`. The key is the layout's, computed by the engine's one hash (`format.rs`' `dir_key`/`fanout`); `agentfs-contracts` decides only *whether* a path is keyed (`stored_at`), and has no hash dependency |
| Keyed folders | `keyed-files/`, `keyed-lines/`, `keyed-pieces/`: `keyed-<top>/<aa>/<bb>/<key>` (`<key>/<i>` for a piece). `aa`, `bb`: `fanout(path)`; `key`: `dir_key(path)`. One function places every file entry: `format::entry_path` |
| Keyed leaf | `{"path":"<tree name>","leaf":<the leaf exactly as agentfs_forms::keep::leaf::encode wrote it>}`. Only `keyed-lines/` holds a path; `keyed-files/` and `keyed-pieces/` are found by the same key |
| Canonical | a keyed entry whose path git accepts, a named entry whose path git refuses, a path in both `lines/` and `keyed-lines/`, a key or fan-out that does not match the path: `Error::Format` on read |
| Format trailer | `envelope-4` exactly where the tree holds a keyed entry; else `envelope-3` exactly where it holds pieces; else `envelope-2`. Ordered: `envelope-4` may hold pieces. Kept-whole leaves need no trailer of their own: an older reader refuses their fourth element (`StoreError::Format`), it cannot misread it |
| "Under a `.git`" | the first component exactly `.git` (`within_git_dir`), as git names its directory on Linux. Keying uses every spelling (`is_dotgit`), as fsck does |
| Kept-whole value | `Value::Opaque` (the referee is unchanged for it): a whole file is judged as a database member is, per file. Its lock key is `queue::group(path)`, so `refs/heads/x-wal` waits with `refs/heads/x` (extra waiting, never a wrong landing) |
| The engine never names `Keep` | `crates/agentfs-repo`'s `DISPATCH_ONLY` forbids `When`/`Keep` in engine sources: the engine asks `FileValue::needs_record()` and `Form::WHOLE` is chosen by Rules only |
| Model before library | VERIFYING.md says encode in the model first. Conformance (`phase-1.yml`, every push) replays every model scenario on the library, so a model scenario with a `.git` path is red until the library records `.git`. Slice 6 (model) lands after slices 3 to 5; the owner's approval of the rows (`nested-ledger-rows.md`) gates slices 4 and 6 |
| `agentfs.nested` | deleted for tree volumes (operator settings). The recording engine's `[agentfs]` key in `agentfs-core` is left as it is (out of the design's scope; see the notes) |

### 0.4 Slice order and why

```
S1 keyed entries (tracer: storage) ─► S2 renames ordered ─► S3 kept whole ─┐
S4 crossing rules (referee; own worktree, after the owner's yes) ──────────┤
                                                                          ▼
                                                          S5 rules flip ─► S6 model + ledger + conformance
                                                                       └─► S7 agentfs.nested deleted + Hermes
                                                         S1..S7 ─────────► S8 CI tracer, runbook, docs
```

S1 is the tracer: the thinnest end-to-end path through the riskiest seam (a path git refuses, through every history
reader, onto a remote's fsck). S1, S2 and S3 all edit `agentfs-engine`, so they run in sequence (one checkout builds one
engine). S4 is `agentfs-referee` only and may run beside S1 to S3 in its own worktree (in a shared checkout its edits
would break the engine's build under a sibling). S5 flips the rules only once storage (S1), history order (S2), the
form (S3) and the crossing rules (S4) are in force, so no commit records a `.git` wrongly. S6 replays on the library
(above). S7 deletes the key only once nested repositories are recorded. S8 depends on every slice.

### 0.5 Gate commands (every slice)

```sh
. ~/.devenv 2>/dev/null   # the no-root toolchain, where present
cargo fmt --all --check
cargo clippy -p <each owned crate> --all-targets -- -D warnings
/root/.claude/plugins/cache/mcurcio-skills/workflow/c42ecd7773b3/scripts/verify-quiet.sh cargo nextest run -p <each owned crate>
/root/.claude/plugins/cache/mcurcio-skills/workflow/c42ecd7773b3/scripts/verify-quiet.sh cargo nextest run -p agentfs-repo
```

`agentfs-engine`'s whole package may exceed 10 minutes: run it per test program
(`cargo nextest run -p agentfs-engine --lib`, then `--test it`, then the rest) and say which ran.

---

## S1. Keyed entries, the format trailer and tree names (tracer)

**Owned:** `crates/agentfs-contracts/src/paths.rs`; `crates/agentfs-engine/src/tree_actor/recording/mod.rs` (`name`
only); `crates/agentfs-engine/src/tree_actor/history/{format.rs,ports.rs,message.rs,mod.rs,builder.rs,take.rs,
verify.rs}`; `crates/agentfs-engine/src/tree_actor/{tree.rs,baseline.rs}`; `crates/agentfs-engine/tests/it/{tree_actor.rs,
tree_rules.rs,tree_keyed.rs (new),main.rs or mod list}`. **Deps:** none. **Gates:** 0.5 with
`-p agentfs-contracts -p agentfs-engine`; the engine's `forms_baseline` test must stay byte-identical.

Behaviour: a tree records a path with any `.git` spelling git refuses (`.GIT`, `git~1`, `a\.git\b`, ...) as keyed
entries. An exact `.git` component is still placed untracked by Rules (`Untracked::GitDir`) until S5, so the engine
test that expected `Error::Name` for `.git` now expects `Error::Untracked`; `.GiT` and `git~1` are now recorded.

```rust
// agentfs_contracts::paths (committed)
pub struct TreeName(/* private */);
impl TreeName {
    pub fn new(path: impl Into<String>) -> Result<Self, PathError>; // never PathError::DotGit
    pub fn as_str(&self) -> &str;
    pub fn components(&self) -> impl Iterator<Item = &str>;
    pub fn file_name(&self) -> &str;
}
impl From<RepoPath> for TreeName; impl TryFrom<String> for TreeName; impl From<TreeName> for String;
pub enum StoredAt { Named(RepoPath), Keyed(TreeName) }
pub fn stored_at(path: &TreeName) -> StoredAt;          // total; Keyed exactly where RepoPath::new says DotGit
pub fn within_git_dir(path: &str) -> Option<&str>;      // S3, S4, S5 use it

// tree_actor/recording/mod.rs
/// A path a tree may name: a tree name (`TreeName`'s rules: any `.git`
/// spelling allowed), each component at most 255 bytes.
/// Errors: Error::Name (shape), Error::NameTooLong.
pub(in crate::tree_actor) fn name(path: &str) -> Result<()>;

// tree_actor/history/format.rs
/// Where a file's entry of top folder `top` (`files`, `lines`, `pieces`)
/// lives for tree name `name`: `<top>/<aa>/<bb>/<name>` where git accepts
/// `name`, `keyed-<top>/<aa>/<bb>/<key>` where it refuses it (`stored_at`),
/// `key` = `dir_key(name)`, `aa`/`bb` = `fanout(name)`. The one placement of
/// every file entry; `names/` and `dirs/` are unchanged.
pub(in crate::tree_actor) fn entry_path(top: &str, name: &str) -> String;
pub(in crate::tree_actor) fn lines_path(name: &str) -> String; // = entry_path("lines", name)
/// A keyed leaf's bytes: `{"path":<name>,"leaf":<leaf>}`, `leaf` verbatim.
fn keyed_leaf(name: &str, leaf: &[u8]) -> Result<Vec<u8>>;
/// A keyed leaf read back: its tree name and the leaf's bytes.
/// Error::Format for a path git accepts, or bytes no builder wrote.
fn read_keyed_leaf(bytes: &[u8]) -> Result<(String, Vec<u8>)>;
/// What a private checkout holds: the `files/` tree and the `keyed-lines/`
/// tree it was written from, each the empty tree where the commit has none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tree_actor) struct CheckedOut { pub files: Oid, pub keyed_lines: Oid }
/// The checkout a commit's files make (replaces `files_tree`).
pub(in crate::tree_actor) fn checked_out(repo: &TreeGit, commit: Oid) -> Result<CheckedOut>;

// tree_actor/history/ports.rs
fn place_path(at: Place<'_>) -> String; // = format::entry_path(at.folder.name(), at.name) + "/" + within
// PrivateCheckout: `previous: Option<CheckedOut>`, `files: Option<CheckedOut>`;
// `Checkout::tree(Folder::Files)` checks out `files/` (libgit2, against `previous.files`) and
// then each keyed file: every key added or changed in `keyed-lines/` since `previous.keyed_lines`
// written from `keyed-files/<same key>` at `checkout_path(root, tree, path)`, every key gone removed
// at the path its old leaf names.
pub(in crate::tree_actor) fn files(&self) -> crate::tree_actor::Result<CheckedOut>;

// tree_actor/history/mod.rs
pub(in crate::tree_actor) fn checkout(repo: &TreeGit, root: &Path, tree: TreeId, head: Oid,
    previous: Option<CheckedOut>) -> Result<CheckedOut>;   // builder's `checked_out` maps hold CheckedOut

// tree_actor/history/message.rs (replaces `PIECES` and `with_pieces`)
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::tree_actor) enum Envelope {
    /// `Agentfs-Format: envelope-2`: lines files only.
    Lines,
    /// `envelope-3`: the tree holds a member's pieces.
    Pieces,
    /// `envelope-4`: the tree holds a keyed entry (and may hold pieces).
    Keyed,
}
impl Envelope { pub(in crate::tree_actor) fn trailer(self) -> &'static str; }
/// `message` with its `envelope-2` line replaced by `envelope`'s.
pub(in crate::tree_actor) fn with_envelope(message: &str, envelope: Envelope) -> String;
/// Any of the three: every commit but the Root.
pub(in crate::tree_actor) fn is_envelope(message: &[u8]) -> bool;

// tree_actor/tree.rs (replaces `holds_pieces`; O(1): the shape's names keep a count of keyed names,
// updated at each insert and remove by `stored_at`)
pub(super) fn envelope(&self) -> Envelope;
```

Every reader goes through `entry_path`/`lines_path` or walks both `lines/` and `keyed-lines/`: `read_snapshot`,
`file_of`, `meta_of`, `GitCommit::read`, the checkout, `baseline.rs`' leaf lines (add `keyed-lines/` leaves, so a
future baseline with one is complete; today's golden text does not change), and every `hashed(Folder::..)` call
(`grep -n 'hashed(' crates/agentfs-engine/src`).

Acceptance:
1. A file, a directory and a link at each of `r/.GIT/config`, `git~1/x`, `a\.git\b` are recorded; the built commit
   holds `keyed-files/<aa>/<bb>/<key>` and `keyed-lines/<aa>/<bb>/<key>` (the link's target in `keyed-files/`), the
   leaf's `path` is the tree name; `git fsck --full --strict` of `history.git` is clean; the commit says
   `Agentfs-Format: envelope-4`; a later commit after the keyed names are gone says `envelope-2` again.
2. After a reopen (from the checkpoint, and from history with the journal compacted), a fork's take, a landing back
   into the root, and a sync, each keyed file reads back its bytes, mode and name.
3. A rename from a keyed name to a named one and back moves the entries between the folders; no stale entry is left.
4. `.git` and `d/.git` are refused as `Error::Untracked` (S5 changes this), `"../a"`, `"a//b"`, `""` as `Error::Name`.
5. `forms_baseline` unchanged byte for byte.

Mutation probes: (a) `entry_path` returns `hashed(top, name)` for every name: acceptance 1's fsck fails
(`hasDotgit`). (b) `is_envelope` rejects `envelope-4`: acceptance 2's reopen fails with `Format`. (c) the checkout
skips keyed files: acceptance 2's read after reopen fails. (d) `read_snapshot` skips `keyed-lines/`: the take loses
the file.

## S2. History builds a rename after its file's earlier saves

**Owned:** `crates/agentfs-engine/src/tree_actor/history/builder.rs`, `crates/agentfs-engine/src/tree_actor/journal/
readback.rs` (only if the look-ahead reader lives there), `crates/agentfs-engine/tests/it/tree_rename_order.rs` (new)
and its `mod` line; `ci/trees-figures.py`, `ci/trees-budget.json`, `docs/performance.md` (the new figure's rows).
**Deps:** S1 (same file, `builder.rs`). **Gates:** 0.5 with `-p agentfs-engine`; `python3 ci/trees-figures.py
--self-test --budget ci/trees-budget.json` and `--self-test-warn` (exit codes unchanged: 1 and 0).

Behaviour (design item 2): a rename still returns at once and its file's pending save lands live after it. In history,
each save of the renamed file begun before the rename (its `CloseBegun` record precedes the rename's step), and for a
directory rename each such save of every file beneath it, is committed just ahead of the rename's commit, in close
order, at its old name.

```rust
// builder.rs (private to the builder)
struct BuildState {
    // ... as today, plus:
    /// Closes begun whose save step is not applied yet, by file: the handles in close order.
    begun: imbl::OrdMap<(TreeId, u64), imbl::Vector<u64>>,
    /// Records already applied ahead of their place: a save step built ahead of a rename,
    /// and the `Entry::Bytes` records its layout reads. Passed over when reached in order.
    ahead: imbl::OrdSet<RecordNo>,
}

impl JournalReader {
    /// The frames of each handle's save step and the `Entry::Bytes` records just before it
    /// (`SaveOutcome::Saved { chunks }` of them), read forward from the reader's position
    /// through `through` (never past the durable mark), without moving the cursor.
    /// `Ok(None)` where any handle's save step is not durable yet.
    fn saves_ahead(&self, handles: &[u64], through: RecordNo) -> Result<Option<Vec<Frame>>>;
}
```

Rules the builder keeps (each an invariant with a test):
- **Build ahead.** At a `Change::Rename` whose file (or any file under the directory) has `begun` handles, the builder
  first applies each such handle's save frames, in close order, then the rename. A save's commit carries its own
  `Agentfs-Event` and date (its record's), its value is derived with its own event number, and it is the commit
  `owners` records for it (verify notes attach to it).
- **Wait.** Where `saves_ahead` answers `None`, the batch ends before the rename (built point = rename's record - 1) and
  the builder waits for the next durable advance: an event, never a timer. Lag counts it.
- **No built point between.** A batch that builds a save ahead of a rename ends at or after that save's own record,
  past `MAX_BATCH_STEPS` if need be. Otherwise the actor's move onto the built point would hand it a saved map that
  already holds a save still pending live, and the pending save's calls would apply twice.
- **Reached in order.** At a save step in `ahead`: no commit; `heads[seq]` is the tree's head at that point (which
  holds the save); its pointer changes resolve to that head, never to the commit built ahead (the branch never moves
  back); its `Entry::Bytes` records are passed over.
- **Every begun close ends in one save step** (`SaveOutcome::Saved`, `Unchanged`, `OrphanDropped` or
  `AnonymousDropped`), live and at recovery. If the code shows a begun close with no save step (a dropped fork's open,
  say), the builder stops waiting at the record that ends it (a `Change::Drop` of its tree); if no such record exists,
  STOP with an erratum.
- **Recovery never waits for the builder** before it appends the saves of abandoned opens.

Release figure `atomic_save` in `ci/trees-figures.py`: 200 times, write a 4 KiB temporary file, close it, rename it onto
one target (git's lock-then-rename); report p50 and p99 of one loop and `drain_s` (until history is built). A bar in
`ci/trees-budget.json` that warns, never gates; its row in `docs/performance.md`.

Acceptance:
1. A close of `a.tmp` begun, `a.tmp` renamed to `a`, then the save landed: the commit before the rename's holds `a.tmp`
   with the saved bytes (`git log --name-status`: `A a.tmp`, then `R a.tmp -> a`); the tree's head holds `a` with them.
2. The same under a directory: `d/f`'s save begun, `d` renamed to `e`: `d/f`'s content is committed before the rename.
3. Two saves of one file begun before its rename are built in close order, both ahead.
4. While the save is pending and the builder has built up to the rename, another client reads the old bytes and the own
   client reads the file once (an append-mode open's bytes appear once, never twice).
5. Drop the actor with the rename on record and the save not appended; reopen: recovery appends the save and history
   holds it before the rename.
6. The branch never moves back: after the save's own record is built, the head is the rename's descendant.

Mutation probes: (a) build in record order (no look-ahead): acceptance 1 fails. (b) end a batch strictly at
`MAX_BATCH_STEPS` between a rename and its save (shrink the cap in a test build): acceptance 4 sees the bytes twice.
(c) resolve the late save step's pointers to its early commit: acceptance 6 fails.

## S3. The kept-whole storage form

**Owned:** `crates/agentfs-contracts/src/forms.rs`; `crates/agentfs-forms/src/keep.rs`, `keep/whole.rs` (new),
`keep/leaf.rs`; `crates/agentfs-rules/src/set.rs` (the `-merge` placement only), `crates/agentfs-rules/src/lib.rs`;
`crates/agentfs-engine/src/tree_actor/history/{format.rs,take.rs}`, `crates/agentfs-engine/src/tree_actor/tree.rs`
(install), `crates/agentfs-engine/tests/it/tree_whole.rs` (new) and its `mod` line; `docs/architecture.md` (the
`keep/whole.rs` row the module-map test requires). **Deps:** S2 (one engine at a time). **Gates:** 0.5 with
`-p agentfs-contracts -p agentfs-forms -p agentfs-rules -p agentfs-engine`.

Why four crates: `Keep` grows a variant, and the co-change rule puts every consumer with it (forms' dispatch, Rules,
the engine's record keeping). The engine part is small: three call sites.

Behaviour: a new file `info/attributes` marks `-merge` (or `binary`, git's macro `-diff -merge -text`) is kept whole.

```rust
// agentfs_contracts::forms
pub enum Keep { Lines, Pieces, /// One blob per version, never aligned by lines: its value opaque. Whole }
impl Form {
    /// A file kept whole, recorded at its last close: `{"when":"close","keep":"whole"}`.
    pub const WHOLE: Self = Self { when: When::Close, keep: Keep::Whole };
}

// agentfs_forms::keep::whole
/// `Keep::Whole`'s store: the file's bytes as one blob at `files/` (or `keyed-files/`), its value
/// `Value::Opaque`: a fresh file's first version is the step's event (`Opaque::first`), a save's is
/// written over the prior's (`Prior::Same` and `Prior::Replaced` alike). `extent` is the written
/// ranges as they are; `check_out` writes nothing (Lines checks out `files/` whole, whole files in
/// it); `assemble` takes the one source whose value shows the decided version, whole.
#[derive(Clone, Copy, Debug, Default)]
pub struct Whole;
impl Store for Whole { /* every method of the sealed trait */ }

// agentfs_forms::keep
enum KeptBy { Lines, Pieces(pieces::Record), Whole }
impl FileValue {
    /// Whether the landing value alone does not name the file's store (pieces, whole): the
    /// engine keeps the record beside it (`Records`, `TakeRecord.kept`). Replaces the engine's
    /// `length().is_some()` tests; `length()` stays the member's alone.
    pub fn needs_record(&self) -> bool;
}
impl Stores {
    /// The store of a decided value: lines for a lines value; for an opaque value, the store of the
    /// source whose value shows it (`Value::shows_the_same`). Replaces `of_value`.
    /// Errors: StoreError::OtherStore where no source shows an opaque value.
    pub fn of_decided(&self, decided: &Value, sources: &[&FileValue]) -> Result<&dyn Store, StoreError>;
}
// `FileValue::taken_kept` accepts (Value::Opaque, KeptBy::Whole).
// leaf: `[identity, opaque value, meta, {"whole":{}}]` (`pieces::Stored`'s untagged sibling).

// agentfs_rules::RuleSet::place: a tracked new *file* is `Form::WHOLE` where `info/attributes` unsets
// `merge` for it; else as today. Git's built-in `[attr]binary -diff -merge -text`: if gix-attributes'
// buffer-only parse does not define it, `OperatorRules::parse` defines it first, as git does.
```

Engine: `format::read_snapshot` and `take.rs` keep a record where `value.needs_record()`; `Tree::install`'s member
branch stays `length()`'s, and a record without a length is the file's value over its mapped bytes
(`(map(..), value)`). The engine still never names `Keep` or `When` (`agentfs-repo`'s `DISPATCH_ONLY`).

Acceptance:
1. `*.bin binary` and `x.dat -merge`: a new `a.bin` is recorded with form whole (its `Create` record says so), one
   blob per save in `files/`, its leaf four elements ending `{"whole":{}}`; `a.txt` stays lines; `a.bin` made before
   the rule and reopened stays lines.
2. A fork and the root both save `a.bin`: the landing loses whole, the upstream's bytes win, the fork's commit kept
   under its collision ref; a fork's save over an unchanged upstream lands whole; a sync shows the fork's undecided
   whole file.
3. A rename of a whole file onto another (`x.lock` onto `x`) lands as one opaque value written over the replaced one.
4. Reopen and checkout read a whole file back; a keyed whole file (`r/.GIT/x` marked `binary`) too.
5. forms unit tests: derive, lay_out, remove, bytes, assemble, leaf round trip; `needs_record` true for pieces and
   whole, false for lines.

Mutation probes: (a) `Whole::derive` returns a lines value: acceptance 2's landing merges lines instead of losing
whole. (b) `needs_record` false for whole: acceptance 2's take fails `OtherStore` or rebuilds it as lines.
(c) the rule ignores `binary`: acceptance 1 records `a.bin` as lines.

## S4. The crossing rules in the referee

**Owned:** `crates/agentfs-referee/src/{lib.rs,crossing.rs,undecided.rs}`. **Deps:** the owner's yes to R17.3 and
R17.4 (`nested-ledger-rows.md`); none in code. Runs in its own worktree when S1 to S3 run beside it. **Gates:** 0.5
with `-p agentfs-referee`.

Behaviour (design item 3). Committed: `pub mod crossing { pub enum Crossing { Crosses, KeepsDeletes, Never }; pub fn
crossing(path: &str) -> Crossing }`. `land` and `sync` apply it, privately, before their rules run; no public
signature changes.

```rust
// crossing.rs (private helpers)
/// The change `base` → `incoming` with what never crosses taken out: each file whose path in `base`
/// or `incoming` is `Never` keeps `base`'s file and name (absent where `base` lacks it); each file live
/// in `base` at a `KeepsDeletes` path whose name ended in `incoming` keeps `base`'s file and name.
pub(crate) fn landing(base: &Snapshot, incoming: &Snapshot) -> Snapshot;
/// What a sync shows of the upstream: its `Never` files hidden (the fork keeps its own as it holds
/// them), and each file the fork holds live at a `KeepsDeletes` path whose name the upstream ended
/// kept as the fork holds it.
pub(crate) fn syncing(upstream: &Snapshot, fork: &Snapshot) -> (Snapshot, Snapshot);
```

`land(upstream, base, incoming, prior)` judges `landing(base, incoming)`; `sync` judges the pair `syncing` gives;
`undecided` is unchanged (a `Never` file's versions stay the fork's own; a fork's drop needs every save to have reached
the referee, not landed, so it is unaffected). `touches` is unchanged.

Acceptance (referee unit tests, one per rule):
1. A fork deletes `r/.git/objects/ab/cd`: the landing keeps the upstream's; the upstream deletes one the fork holds:
   the sync keeps the fork's.
2. A fork's `r/.git/index.lock`, `r/.git/objects/ab/tmp_obj_1` and `r/.git/objects/pack/.tmp-1-pack-x.pack` never
   land; the upstream's never show in a fork after a sync; the fork's own stay.
3. A new object, a ref, `HEAD` and the index cross as any file; a delete outside `objects/` (a ref) crosses.
4. A rename of `index.lock` onto `index` in the fork lands as the file at `index` (the change is judged on its
   snapshots: `index.lock` is absent from both).

Mutation probes: (a) `crossing` answers `Crosses` for `objects/`: acceptance 1 fails. (b) drop the `.tmp-` case:
acceptance 2's repack file lands. (c) `landing` keeps an ended name of a `KeepsDeletes` file only when `base` lacks it:
acceptance 1 fails.

## S5. Rules: nested repositories recorded

**Owned:** `crates/agentfs-rules/**`; `crates/agentfs-engine/src/tree_actor/{mod.rs,untrack.rs,due.rs}`,
`crates/agentfs-engine/src/session.rs`, `crates/agentfs-engine/tests/it/tree_rules.rs`, `crates/agentfs-engine/tests/
it/tree_actor.rs` (the `.git` case only); `crates/agentfs-fuse/src/tree_view.rs`, `crates/agentfs-fuse/src/tree_view/
untracked.rs`. **Deps:** S1, S3, S4. **Gates:** 0.5 with `-p agentfs-rules -p agentfs-engine -p agentfs-fuse`
(`agentfs-fuse`'s root-only test fails in a container without capabilities: name it NOT RUN, CI runs it).

Why three crates: `PathFacts` and `Untracked` lose variants and `RuleSet::build` a parameter; every consumer is a
deletion.

```rust
// agentfs_rules
pub use set::{NewKind, PathFacts, Placement, RuleSet, RuleTexts, RulesError, Untracked}; // `Nested` gone
pub struct PathFacts { /// The directory the name is made in is itself untracked.
    pub parent_untracked: bool }                                           // `inside_repository` gone
pub enum Untracked { UnderUntrackedDir, Special, NeverRecord, Ignored { pattern: String }, Rebuilt } // `GitDir`, `InsideRepository` gone
impl RuleSet {
    /// Errors as today.
    pub fn build(texts: &RuleTexts) -> Result<Self, RulesError>;           // `nested` gone
    /// Where a new name lives, first match wins: an untracked parent; a FIFO or socket (git's
    /// fsmonitor socket among them); `-agentfs`; `info/exclude`; a group's member or `-shm`;
    /// else tracked: a file within a git directory (`within_git_dir`) or with `merge` unset is
    /// `Form::WHOLE`, any other name `Form::LINES`. Pure and total.
    pub fn place(&self, path: &str, kind: NewKind, facts: PathFacts) -> Placement;
}
// engine: `read_rules` calls `RuleSet::build(&texts)`; `untrack.rs` drops its `inside_repository` walk;
// fuse: `TreeView::half` builds `PathFacts { parent_untracked }`; `Untracked::inside_repository` deleted.
```

Acceptance:
1. `r/.git` (a directory), `r/.git/HEAD`, `r/.git/objects/ab/cdef` and `r/.git/index` are tracked, files whole;
   `r/src/main.rs` (in the clone's working tree) is lines; a FIFO at `r/.git/fsmonitor--daemon.ipc` is untracked.
2. `.git/` in `info/exclude` keeps every `.git` out and `r/src/main.rs` in.
3. A gitfile (`r/.git` as a file) is tracked, whole.
4. The fuse view's `half(".git", Dir)` is tracked; the test that put a repository's files in the area is rewritten.
5. `crates/agentfs-rules/tests/hermes_example.rs`: nested repositories are recorded; only `-shm` stays out.

Mutation probes: (a) keep the `.git` arm: acceptance 1 fails. (b) return `Form::LINES` within a git directory:
acceptance 1's form check fails. (c) judge `info/exclude` before `-agentfs`: an existing rules test of the order fails.

## S6. The model, the ledger rows and conformance

**Owned:** `crates/agentfs-model/**` (MODEL.md, VERIFYING.md if a command changes), `crates/agentfs-conformance/src/
{git_history.rs,invariants.rs}`, `docs/target-architecture/rules-ledger.md`, `docs/target-architecture/git-model.md`.
**Deps:** S1, S3, S4, S5, and the owner's yes to every row of `nested-ledger-rows.md` (the rows enter the ledger as
`approved` with his answer quoted, never `proposed`). **Gates:** 0.5 with `-p agentfs-model -p agentfs-conformance`;
`cargo nextest run -p agentfs-model --test ledger`; the planted corpus is NOT RUN in a container without the
docker daemon (say so; VERIFYING.md "Planting bugs" is the reviewer's).

Model (VERIFYING.md "The procedure"):
- Rules R17.1 (a file under a `.git` or marked `-merge`: one opaque version, rule 16's R16.2 judgement per file),
  R17.3 and R17.4 (`crossing`, reimplemented in the model: it depends on no agentfs crate), each with scenarios named
  `r17_*` and MODEL.md rows. R17.2 (history order) is the library's builder order: the model saves at close and
  already holds it; its scenario `r17_2_a_renamed_files_content_is_in_history_before_the_rename` checks the order the
  conformance replay reads from git.
- Convergence (`check.rs`) excepts `Never` paths, and `KeepsDeletes` files one side deleted: `// excuse:` lines citing
  R17.3 and R17.4.
- A new generator, `random_interleavings_nested` (git's calls: objects via `tmp_obj` then rename, ref via `.lock` then
  rename, index rewrite, `gc` deletes under `objects/`), with its own line in `tests/regression-seeds.txt`
  (`ci/regression-seeds.py --only nested`). Existing generators' draws do not change, so the other cover lines stay.
- git-model.md §4: keyed entries beside `files/` and `lines/`; §7: the crossing rules and kept-whole files.
Conformance: `git_history.rs` reads `keyed-files/`, `keyed-lines/` (path from the leaf) and a whole leaf
(`{"whole":{}}`: bytes from `files/`, never a member); `invariants.rs` keeps the same exceptions as the model, citing the
rules.

Acceptance: every new row's tests exist and pass; the regression tier passes; the ledger test passes; conformance
replays the new scenarios on the library green (CI `phase-1.yml`).
Mutation probes: (a) the model's crossing lets a delete under `objects/` land: `r17_3_*` fails. (b) the model merges a
whole file by lines: `r17_1_*` fails. (c) remove the convergence excuse: the nested generator fails at its seeds.

## S7. `agentfs.nested` deleted; Hermes' checkpoints kept whole

**Owned:** `crates/agentfs-engine/src/operator_settings.rs`; `crates/agentfs-cli/src/launcher/settings.rs` (its
tests), `crates/agentfs-cli/tests/cli/deploy_examples.rs`; `crates/agentfs-csi/src/params.rs` (the two messages that
say tree volumes keep nested repositories untracked, and their tests); `deploy/examples/hermes/{config,attributes,
README.md}`; `ci/hermes/k8s/csi-driver/hermes.config`; `ci/e2e-hermes-kind.sh` (its comment); `docs/configuration.md`;
`docs/deployment.md`. **Deps:** S5. **Gates:** 0.5 with `-p agentfs-engine -p agentfs-cli -p agentfs-csi`, plus
`cargo nextest run -p agentfs-core --test config_reference`, `cargo nextest run -p agentfs-cli --bin agentfs
reference_tests plan_reads_only_env_vars`, `cargo nextest run -p agentfs-csi --bin agentfs-csi reference_tests`.

```rust
// operator_settings.rs (committed: DeletedKey, DELETED_KEYS, SettingsError::Deleted, deleted)
impl OperatorSettings {
    /// As today, and refuses settings that set a deleted key at any value, naming the key:
    /// no `OperatorSettings` exists with one, so every mount and host refuses it before staging.
    /// Errors: SettingsError::Read, SettingsError::Deleted.
    pub fn read(state: &Path) -> Result<Self, SettingsError>;
    // `deleted` becomes private (called by `read` only).
}
// `classify` loses its `agentfs.nested = exclude` arm and its test rows.
```

`deploy/examples/hermes/config` loses `nested = exclude` and its comment; `deploy/examples/hermes/attributes` gains
`checkpoints/** binary` with a comment (Hermes' checkpoints are bare repositories: kept whole, never merged by
lines); `docs/configuration.md` "Tree volumes: the operator settings file" says `agentfs.nested` refuses the mount
(the message), and drops "`agentfs.nested = exclude` ... which tree volumes build" (the recording engine's
`[agentfs]` row stays: `agentfs-core` still reads it); `docs/deployment.md` §10 and its other two mentions.

Acceptance: `agentfs mount` (the launcher's `at_boot`) with `[agentfs] nested = exclude` exits 1 before staging,
naming `agentfs.nested`; the Hermes example reads clean (no `not built` line for nested) and places
`checkpoints/c1/objects/ab/cd` and `checkpoints/c1/HEAD` whole and `config.yaml` lines.
Mutation probes: (a) `read` skips `deleted`: the at_boot test passes a config it must refuse. (b) drop the
`checkpoints/** binary` line: the example's placement test fails.

## S8. The tracer in CI, the runbook and the docs

**Owned:** `ci/e2e-nested-git.sh` (new), `.github/workflows/ci.yml` (one job), `docs/runbooks/nested-repositories.md`
(new), `docs/SUMMARY.md`, `docs/README.md`, `docs/trees.md`, `docs/recording.md` (tree-volume mentions only),
`docs/library/{forms.md,referee.md,engine.md,domains.md}`, `docs/architecture.md` (prose rows for the changed modules),
`docs/target-architecture/README.md`, `docs/target-architecture/future/nested-repositories.md` (deleted),
`AGENTS.md` (the `ci.yml` row), `OWNER-GUIDANCE.md` (only the bracketed notes of 2026-12-03 entries that name the
deleted page, if `agentfs-repo` flags them). **Deps:** S1 to S7. **Gates:** 0.5 with `-p agentfs-repo`;
`bash -n ci/e2e-nested-git.sh`; `shellcheck` where installed; the job itself is CI-only (FUSE): NOT RUN locally.

The tracer (design "What happens next"), `ci/e2e-nested-git.sh`, a job `nested-git` in `ci.yml` on `ubuntu-24.04` beside
the FUSE mount jobs: init a tree volume with a bare `file://` remote and a short push interval; mount; in the view,
`git init r` and loop `git commit` (a file changed each time, a `git gc` once mid-loop); after several pushes have
landed, `kill -9` the mount process; with no reopen, from the remote's history lay out the last pushed commit and at
least three mid-loop history commits, each into a fresh directory, using the runbook's procedure; `git -C <dir>/r fsck
--full` is clean on each and `git -C <dir>/r log` is a prefix of the loop's commits. Exit non-zero on any failure.

The runbook (`docs/runbooks/nested-repositories.md`): restoring a nested repository from a tree volume's history (no
`restore` on trees yet): find the commit, lay out `files/` and the keyed entries (each `keyed-lines/` leaf's `path`, its
bytes from `keyed-files/<same key>`, its mode from the leaf's meta), fsck. The procedure is one fenced `sh` block between
`<!-- lay-out:begin -->` and `<!-- lay-out:end -->`; the CI script extracts and runs exactly that block, so the runbook is
the tested artifact.

Docs: move every behaviour of the design page into `docs/trees.md` (a section "Nested repositories": recorded as
written, kept whole, the crossing rules, keyed entries in "What a commit holds", the rename order in "Pending saves" and
"History trails the files", the placement order in "Rules and the untracked area", the costs in "Limits"), the library
pages (forms: `Keep::Whole` and the whole store; referee: crossing; engine: keyed entries and `envelope-4`; domains:
the Rules order), `docs/recording.md` where it speaks of tree volumes; delete the design page and its rows in
`docs/target-architecture/README.md` and `docs/SUMMARY.md`; the runbook's rows in `docs/SUMMARY.md` and
`docs/README.md`; `AGENTS.md`'s `ci.yml` row names the nested git tracer.

Acceptance: `agentfs-repo` passes (links, the book's pages, the module map); the CI job is green on the pushed SHA.
Mutation probe: in a scratch copy, make the runbook's block skip `keyed-files/`: the CI job's fsck fails (missing
objects): run in CI on a throwaway branch only if the run brief allows; else NOT RUN, named.
