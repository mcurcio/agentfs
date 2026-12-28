# The tree engine's storage forms: `agentfs-forms`

A tracked file of a tree view has a form: when a step records it and how
history keeps it. `agentfs-forms` holds the forms' two contracts, pure and
`no_std` outside its tests: the triggers (`when`), which answer what a call
makes due, and the stores (`keep`), which keep a file in history. The tree
engine ([`agentfs-engine`](engine.md)) is its one user. The crate `agentfs`
does not re-export it, so it is not part of the library's consumer API
([the library](agentfs.md)). [Architecture](../architecture.md#agentfs-forms)
maps every module.

Most tracked files have one form, `Form::LINES`: recorded at the last
close of a write-open (`When::Close`) and kept as lines, a blob and a line map
(`Keep::Lines`). A file under a nested repository's `.git`, or one
`info/attributes` marks `-merge` or `binary`, has `Form::WHOLE`: recorded at
the same close and kept whole (`Keep::Whole`), one blob per version and an
opaque value, never aligned by lines
([nested repositories](../trees.md#nested-repositories)). A database group's member has a third, recorded at its
group's points (`When::Points`) and kept as pieces (`Keep::Pieces`): Rules
place it for `agentfs.commit=fsync` and `agentfs.group`, and the engine
records its points, and the views serve a member from the tree's untracked
area and report its calls to the engine
([members and points](../trees.md#members-and-points)). History keeps both
as [trees](../trees.md#what-a-commit-holds) describes.

## Rules' answer: the form

`agentfs_contracts::forms` holds the vocabulary, beside the Rules domain that
answers it:

| Type | What it is |
|---|---|
| `Form { when, keep }` | A tracked file's form. `Form::LINES` is directories', links' and every file's Rules do not place otherwise; `Form::WHOLE` (`Close`, `Whole`) a file kept whole's |
| `When` | When a step records the file: `Close`, at the last close of a write-open; `Points(Group)`, at its group's points |
| `Keep` | How history keeps it: `Lines`, `Whole` or `Pieces` |
| `Group`, `GroupKind`, `Role` | A group's kind (`Sqlite`: the database, `-wal`, `-journal`, `-mj*`; `One`: the file alone) and `GroupKind::role(main, path)`, a name's part in the group whose main file is `main` (`-shm` is none) |
| `Serving` | Where a name's bytes live between steps: `Journal` (close-to-open, through the journal), `Untracked` (the tree's untracked area) or `Reported` (a member: a file of the untracked area whose calls the view reports) |

`RuleSet::place` answers `Placement::Tracked(form)` for a name it records
([engine](engine.md#rules-and-the-untracked-area)). The tree keeps the form it
answered for the object's life, whatever the rules say later. A record stores
it as `{"when":"close","keep":"lines"}` and skips it where it is
`Form::LINES`, so the journal, the checkpoint and the built log of a volume of
lines files hold the bytes they held before forms existed.

The views never see a form. `SessionGuard::serving(path, kind, facts)` gives
the `Serving` of a tracked entry's form, else of Rules' placement of a new
name, and `agentfs_forms::serving(&form)` is the one mapping (`When::Close`:
`Serving::Journal`). A check in `agentfs-repo` refuses any source under
`crates/agentfs-fuse/src` that names `Form`, `When`, `Keep`,
`Placement::Tracked` or `agentfs_forms` in its code (a type the file declares
itself is its own).

## The triggers

`Trigger` has one method per event, each asked at a fixed moment of its call:

| Method | Asked |
|---|---|
| `writing` | before a write or a truncate changes the file's bytes or length; of a member, also before an unlink or a rename, as a write of `0..0` |
| `wrote` | after a write's bytes took effect, before the call returns (`zeroes_first`: it began at offset 0 with a zero byte) |
| `opened` | after a write-open was made (`first`: no other write-open of the file, of a member of its group, was left; `journal_hot`: what the caller read of the group's `-journal`) |
| `truncated` | after a truncate took effect, before the call returns |
| `synced` | after an FSYNC, an `msync(MS_SYNC)` or an `O_SYNC` write, before the call returns |
| `closed` | at a write-open's release (`last`: no other write-open of the file is left) |
| `unlinked` | after a name of the file is gone: an unlink, or a rename over it (`last`: of a member, no write-open of its group is left) |
| `renamed` | after a rename of the file's name took effect (a directory's rename asks for every file under it; `across`: a member's name moved between two groups) |
| `forking` | at a fork of the file's tree, before the fork's step is recorded |
| `stopping` | at the volume's stop, before its last step |
| `recovering` | at open, when the journal left write-opens, before any call is served |

Each answers a `Due`: `Nothing`, `Save`, the close's save, or `Point`, a
group's point (`PointPlan`: the group's main path as its `GroupKey`, each
member's written ranges since the last point or `None` for all, the
`PointReason` and the writer the point names). `AtClose`, the trigger of
`When::Close`, answers `Save` at `closed` and `Nothing` at every other event.
`Triggers` is the one dispatch: each method takes a `TriggerState`, which is
its `When`, so a state and a trigger cannot disagree. A write-open's state is
`TriggerState::new(when)`, `None` for a member, whose state is its group's,
made once by `TriggerState::group`. Each event carries a member's facts
(`Member`: its path, its group's main path, its `Role`), `None` for any other
file.

`AtPoints`, the trigger of `When::Points`, keeps one `GroupState` per group:
whether a member changed since the last point, the written ranges by object,
the bytes written, the writer, and whether the `-journal` is in use, a
rollback transaction in flight as SQLite judges it. At the group's first
write-open it is in use when the journal is not empty and its first byte is
not zero (SQLite's hot journal test; the engine reads that byte in the
untracked area and hands it over as `journal_hot`, so the trigger reads no
bytes). Then it enters use at a write to the journal, and leaves use at its
unlink, its cut to nothing, or a write that leaves its first byte zero: that
is the transaction's commit in `delete`, `truncate` and `persist` mode and
under EXCLUSIVE locking. With no write-open of the group left it is not in
use. Its table:

| Event | Point |
|---|---|
| `truncated` of the `-journal` to zero, `unlinked` of the `-journal`, `wrote` of its first byte zero, while in use | always (`JournalGone`): a rollback commit, after it took effect |
| `synced` of any member | if a member changed, unless the `-journal` is in use (`Synced`): a rollback transaction makes one point, when its journal leaves use |
| `closed` with `last`, `unlinked` with `last` | if a member changed (`LastClose`) |
| `writing` by another writer than the writer of the group's change since its last point | if a member changed, before the write, the unlink or the rename, even while in use (`OtherWriter`) |
| `writing` past `POINT_AFTER` (64 MiB; a test's own through `Triggers::with_point_after`) since the last point | if a member changed and the `-journal` is not in use, before the write (`Bytes`) |
| `renamed` into or out of the group's names | across two groups always; within one unless the `-journal` is in use (`Renamed`) |
| `forking` | if a member changed and the `-journal` is not in use (`Fork`): the fork starts from the last point, what SQLite recovers to |
| `stopping` | if a member changed (`Stop`) |
| `recovering` | always, every member whole (`Recovery`), named by the volume. A group the rules now leave out ends with a `Recovery` point of no member, made by the open itself |

A point due records nothing where the group is as history holds it: a save of
nothing commits nothing. Before it appends anything the engine compares the
group's files in the tree's untracked area with its last point, off the
actor's lock and with the group's gate held: the same members (each the same file, not only the same name),
and each member's mode, owner, length and the pieces its calls wrote
(every piece at a first point and at a recovery; `Store::holds`). So a program
that opens a WAL database to read it, whose last close makes and unlinks a
log, or writes the bytes that are there, adds no commit. Any difference, a
read that fails, or a last point not built yet makes the point.

A cut or an extension of a member counts as written from its new length on,
so a member cut and grown back is copied as it reads, with its zeros.

A point due is owed until it is said made (`Triggers::point_made`: recorded,
or found to be what the last one holds). One still owed at the group's next
ask never began or was dropped on the way, and is due again.

The first point after an open that found the group changed, and the next after
`Triggers::point_lost` (a copy that failed, or a point owed), copies every member whole, and so does a point of a
member renamed since the last point (its pieces are kept by path).
The trait is sealed: a new form is a new `When` or `Keep` arm and a module, and
the compiler lists every match that must answer it.

## The one asker

`tree_actor/due.rs` is the only engine source that names `Triggers`,
`TriggerState` or `Due` (a check in `agentfs-repo`). It keeps one state per
write-open, made at its first ask from the object's form. Every call asks
there at its event's moment and hands the `Due` straight to `record_due`, the
one consumer: `Nothing` appends nothing and mints no receipt, so a write's
ask takes no lock beyond the actor's and copies nothing of its writer;
`Save` begins RELEASE's close (its `CloseBegun` record first), the
only way a close begins. A save due anywhere but a release is refused
(`Error::Invalid`). `Point` begins the group's point (`point_begin`:
`Answered::Point`), which the caller compares with the last off the lock with
the group's gate held and, where it differs, opens (its first record), copies
and records (`Recording::copy_point`). A group's state
is one per group, made at its first member's ask and shared by every member's
calls; a member is numbered when a call first reports it. The calls' bytes and errnos are those of the engine before
forms: a golden text of a volume's history and journal
(`crates/agentfs-engine/tests/it/forms_baseline.txt`) and of every
conformance trace (`crates/agentfs-conformance/tests/baseline.txt`) holds them.

## The receipt

`tree_actor::Recorded` is proof the journal appended through a record. Its
field is private and only the journal mints one: an append
(`journal_record`, `append_record`), and `Durability::last()` (the last record
appended, records an earlier process appended among them). Every wait for
the disk takes one: `Durability::make_durable(through)`, the deferred waits behind
`durable_then` and `durable_all_then`, and `TreeActor::durable_through(open)`,
which asks `synced` and gives the receipt of every record appended so far.
The compactor's wait for its built point waits on `Durability::last()` and
proves the built point durable, so it is no way to wait on less.

What the compiler holds is narrow: no call can wait on a record number of
its own choosing, lower than what it must cover. It does not prove that a
call appended its own record: a call that skipped its append still gets
`Durability::last()`'s receipt, and `make_durable` clamps any wait to the
last record appended, as it did before the receipt. That a change is
appended before its call returns is held by the call paths and their tests
([recording comes first](../guarantees.md#recording-comes-first)).

An append fails with a `RecordError`: `Stopped`, `TooLarge` or `Io`, an
`ENOSPC` among them; the call answers `Error::Stopped`, `Error::TooLarge` or
`Error::Io` with the errno as before.

## The stores

`Store` is how history keeps a file, one implementation per `Keep`: `Lines`,
most tracked files', `Whole`, a file kept whole's, and `Pieces`, a member's. `Stores` is the one dispatch: `store(keep)` for a
value's or a form's store, `of_value` for the store of a decided value's
kind, `remove_gone` for a name gone from a tree (every store removes its
entries for it) and `check_out`, every store's files of a commit. A store
answers for one file:

| Method | What it does |
|---|---|
| `derive(event, prior, after, changed, diff)` | The file's value after step `event`, from the recorded bytes `after` alone: what the workload saved wins over a rebuild. `prior` is `Fresh` (none, or another store's), `Same` (the file's own value and bytes) or `Replaced` (a rename over a fresh file: the replaced file's); `changed` is `Appended`, `Ranges` or `Unknown` |
| `empty()` | The value of a file with no bytes saved: what an object holds from its create to its first save |
| `lay_out(name, value, after, entries)` | The file's entries in a commit, through the `Entries` port |
| `lay_out_over_base(name, value, after, entries)` | The file's entries over those of the commit this one builds on, which `Entries::carry` keeps: what a commit that lists the whole tree lays out, and what any commit lays out for a file whose bytes the engine no longer holds (`after` is `None`) |
| `remove(name, prior, entries)` | The entries of a name that is gone, whatever `prior` holds |
| `check_out(to, checkout)` | The store's files of commit `to` in a tree's private checkout; the port owns what the checkout holds now and writes only what differs |
| `bytes(value, name, commit)` | One file's bytes at a commit |
| `holds(value, name, commit, file, within)` | Whether a commit keeps exactly `file`'s bytes for the file: a point's check that a member is unchanged since its group's last. `within` names the ranges that may differ, `None` every byte. `Pieces` compares piece by piece, reading one at a time; `Lines` compares its blob |
| `assemble(decided, sources)` | A value the landing rules decided, as the parts of its sources' bytes it is made of, in file order |
| `extent(written)` | The bytes a point copies for these written ranges |

`Lines` derives with no diff when the bytes only extend the prior (new line
versions after the old ones, today's append) and from no prior; any other
change, and a rename over a fresh file, is one histogram alignment through
the `Differ` port. It lays a file out as one blob at its name in `files/`,
checks `files/` out whole, reads a file's blob back, and assembles a take's
file with `agentfs_lines::pieces`. Its `extent` is the written ranges as they
are.

`Whole` keeps a file as one blob per version at its name in `files/`
(`keyed-files/` for a path git refuses: the engine places every entry) and
an opaque value, each save a version written over the last, as a member's
is. It never diffs or aligns. It reads a file's blob back, checks out
nothing of its own (the lines store checks `files/` out whole, these files
in it), and `assemble` gives the decided version as the one source that
holds it, its bytes whole in one part: a landing, a sync or a collision
takes one side's bytes. A version no source holds is `Format`.

`Pieces` keeps a member as pieces of `PIECE` (4096) bytes at fixed offsets,
each a blob at `pieces/<aa>/<bb>/<path>/<i>`, `<i>` the index as eight hex
digits in four folders (`00/00/63/ff`), and an opaque value: each step a
version written over the last. Its `extent` rounds the written ranges out to
whole pieces. A layout writes only what the step changed: the pieces its
written ranges touch, every index past the old length (a hole's zero pieces
one shared blob), the last piece after a cut; it deletes the pieces past the
new length, and an empty member has no folder. A step of unknown change (no
prior, a recovery, a value read back) replaces the folder whole. It reads no
piece it does not write and never diffs. `bytes` reads every piece in index
order; `check_out` writes nothing (a member is a file of the untracked area);
`assemble` gives the decided version as the one source that holds it, its
bytes whole in one part and its length as its record (a member is won or lost
whole, never merged inside); a version no source holds is `Format`. The edits of one layout apply in order: the folder's deletion
before its pieces. Over the base, a step of ranges keeps the base's folder
and writes only what it changed, a step of unknown change needs no base, and
a member whose bytes are not given is its base's folder, nothing written.

A `FileValue` is a file's value: the landing value the rules judge
(`landing()`, an `agentfs_referee::Value`) and the store's own record
(`Kept`: none for lines or whole, the length for pieces), both private inside; only
the forms crate makes a `Kept`. `FileValue::taken` makes one from a take's
decided value, kept by the store of the value's kind; an opaque value is
refused (`OtherStore`), as its record holds the length the value does not:
`FileValue::taken_kept(value, kept)` takes the record a take carries
(`FileValue::kept`, serialized as the leaf's fourth element).
`keep::leaf` is the one codec of a file's `lines/` leaf for every store:
`[identity, line map, meta]` for lines, today's bytes; a member's is
`[identity, opaque value, meta, {"pieces": {"piece": 4096, "length": n}}]`,
another piece size refused; a file kept whole's
`[identity, opaque value, meta, {"whole": {}}]`. A path git refuses has its
leaf wrapped by the engine as `{"path": ..., "leaf": ...}` under
`keyed-lines/` ([trees](../trees.md#what-a-commit-holds)); the leaf inside
is byte for byte the codec's.

The engine implements the ports in `tree_actor/history/ports.rs`, the one
engine source that names the line maps' alignment and versions:
`AlignDiffer` (git's histogram diff of two images written to the state
area's `align/`), `FeedEntries` (a layout fed to the batch's packer, each blob
once; a carried entry resolved against the commit's first parent, and a
batch that cannot carry one fails), `GitCommit` (a commit read back, each blob once by its id) and
`PrivateCheckout` (a tree's checkout under `trees/<tree>/`). The builder
derives every create, symlink, save, replace and rename over a fresh file
through `Stores`, a prior of another store being `Fresh`; an object with no
save holds its form's store's `empty` value. History lays out and removes
(`remove_gone`) and checks out (`Stores::check_out`) through it; a take
reads each source file's bytes with its store's `bytes` (`file_of` gives
the value and the name, never a blob), and its parts are the decided
value's store's `assemble`; R6.1 asks `Value::shows_the_same`. A check in
`agentfs-repo` refuses any engine source but the ports that names `LineMap`,
`.histogram(`, `align_bytes_with`, `agentfs_lines::pieces` or `Versions::of`
in its code; any that names the identifier `When`, `Keep` or `Kept` (an
alias's `use` included); and any that writes `Value::Lines`, `LINES.keep`
or `no_lines`. A take records the form of each member it adds or moves,
Rules' answer for its new name (`TakeRecord.forms`), and the store's record
of each member it leaves (`TakeRecord.kept`), from which the builder
installs a taken member; both are skipped when empty, so a take of lines
files keeps its bytes. A lines file runs the
alignments it ran before the stores (`forms_stores`, by
`tree_actor::alignments`, a count of test builds), and its history keeps the
bytes of the golden texts above.

## `Ranges`

`Ranges` is one file's byte ranges, sorted, disjoint and non-empty, adjacent
ranges joined, so two sets of the same bytes are equal: what a step changed.

## A third form

The forms are a closed set, compiled in: every reader of history must know
every store, so a form is never a plug-in. A new form is a new `When` or
`Keep` arm and a module, and the compiler lists every match that must answer
it. What else it costs depends on what it is:

| If the new form is | Edits beyond its own module |
|---|---|
| chosen by a path attribute, kept as pieces at close | none: Rules answer `Form { when: Close, keep: Pieces }` |
| chosen by a path attribute, with a new store inside the commit | none: one `Keep` arm and one `Store` module |
| chosen by a file's size or content | Rules placing a name again as it grows, and an actor step moving a file between forms |
| kept outside the commit (git-lfs) | a port for objects pushed beside the commit, in Replication and the transport |
| a trigger that needs a new kind of step | a new `Due` arm, in the actor, the journal, history's check and the commit message |

A form never changes for a file once placed: a change of the attributes
applies to new names only. A member moves only onto a member's name,
and only a member moves there (`EXDEV` otherwise, as across the untracked
area); a file of lines or kept
whole keeps its form under any name, so git's `index.lock` renamed onto
`index` stays whole. Every store's leaf keeps the name `lines/`.

