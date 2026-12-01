# The tree engine's storage forms: `agentfs-forms`

A tracked file of a tree view has a form: when a step records it and how
history keeps it. `agentfs-forms` holds the forms' two contracts, pure and
`no_std` outside its tests: the triggers (`when`), which answer what a call
makes due, and the stores (`keep`), which keep a file in history. The tree
engine ([`agentfs-engine`](engine.md)) is its one user. The crate `agentfs`
does not re-export it, so it is not part of the library's consumer API
([the library](agentfs.md)). [Architecture](../architecture.md#agentfs-forms)
maps every module.

Every tracked file today has one form, `Form::LINES`: recorded at the last
close of a write-open (`When::Close`) and kept as lines, a blob and a line map
(`Keep::Lines`). The triggers and the receipt below are built. The stores'
dispatch is a skeleton, built by the remaining slices of
[storage forms](../target-architecture/future/storage-forms.md); history keeps
lines files as [trees](../trees.md) describes.

## Rules' answer: the form

`agentfs_contracts::forms` holds the vocabulary, beside the Rules domain that
answers it:

| Type | What it is |
|---|---|
| `Form { when, keep }` | A tracked file's form. `Form::LINES` is every tracked file's, directories' and links' |
| `When` | When a step records the file: `Close`, at the last close of a write-open |
| `Keep` | How history keeps it: `Lines` |
| `Serving` | Where a name's bytes live between steps: `Journal` (close-to-open, through the journal) or `Untracked` (the tree's untracked area) |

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
| `writing` | before a write or a truncate changes the file's bytes or length |
| `truncated` | after a truncate took effect, before the call returns |
| `synced` | after an FSYNC, an `msync(MS_SYNC)` or an `O_SYNC` write, before the call returns |
| `closed` | at a write-open's release (`last`: no other write-open of the file is left) |
| `unlinked` | after a name of the file is gone: an unlink, or a rename over it |
| `renamed` | after a rename of the file's name took effect (a directory's rename asks for every file under it) |
| `forking` | at a fork of the file's tree, before the fork's step is recorded |
| `stopping` | at the volume's stop, before its last step |
| `recovering` | at open, when the journal left write-opens, before any call is served |

Each answers a `Due`: `Nothing`, or `Save`, the close's save. `AtClose`, the
trigger of `When::Close`, answers `Save` at `closed` and `Nothing` at every
other event. `Triggers` is the one dispatch: each method takes a
`TriggerState`, which is its `When`, so a state and a trigger cannot disagree.
The trait is sealed: a new form is a new `When` or `Keep` arm and a module, and
the compiler lists every match that must answer it.

## The one asker

`tree_actor/due.rs` is the only engine source that names `Triggers`,
`TriggerState` or `Due` (a check in `agentfs-repo`). It keeps one state per
write-open, made at its first ask from the object's form. Every call asks
there at its event's moment and hands the `Due` straight to `record_due`, the
one consumer: `Nothing` appends nothing and answers the receipt of what is
appended; `Save` begins RELEASE's close (its `CloseBegun` record first), the
only way a close begins. A save due anywhere but a release is refused
(`Error::Invalid`). The calls' bytes and errnos are those of the engine before
forms: a golden text of a volume's history and journal
(`crates/agentfs-engine/tests/it/forms_baseline.txt`) and of every
conformance trace (`crates/agentfs-conformance/tests/baseline.txt`) holds them.

## The receipt

`tree_actor::Recorded` is proof the journal appended through a record. Its
field is private and only the journal mints one: an append
(`journal_record`, `append_record`), `Durability::last()` (the last record
appended), and the journal's readers for records an earlier process appended
(the compactor's and the builder's built point). Every wait for the disk takes
one: `Durability::make_durable(through)`, the deferred waits behind
`durable_then` and `durable_all_then`, and `TreeActor::durable_through(open)`,
which asks `synced` and gives the receipt of every record appended so far.
So no call can wait for a record the journal does not hold, and the
compiler holds it ([recording comes first](../guarantees.md#recording-comes-first)).

An append fails with a `RecordError`: `Stopped`, `TooLarge` or `Io`, an
`ENOSPC` among them; the call answers `Error::Stopped`, `Error::TooLarge` or
`Error::Io` with the errno as before.

## `Ranges`

`Ranges` is one file's byte ranges, sorted, disjoint and non-empty, adjacent
ranges joined, so two sets of the same bytes are equal: what a step changed.
