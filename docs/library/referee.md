# The tree engine's landing rules: `agentfs-referee`

`agentfs-referee` holds the tree views' landing rules: how a fork's change
lands in its upstream and what a sync shows the fork. It is pure. It reads
history only through its `Landed` port, writes nothing and gives back plans,
which the tree engine ([`agentfs-engine`](engine.md)) carries out in its
queue takes. The engine is its one user. The crate `agentfs` does not
re-export it, so it is not part of the library's consumer API
([the library](agentfs.md)).

The rules are those of the git model
([git-model.md](../target-architecture/git-model.md), §6 to §8) and of the
model's rules 13 to 15 for metadata, directories and links
(`crates/agentfs-model/MODEL.md`). [Landing directories, metadata and
links](engine.md#landing-directories-metadata-and-links) says what they
decide for those entries. [Architecture](../architecture.md#agentfs-referee)
maps every module.

## What it decides

| Call | What it answers |
|---|---|
| `land(upstream, base, incoming, prior)` | One change (`incoming`, made on `base`) into the upstream's head: a `Decision`, the snapshot the upstream gets and the change's collisions. A change lands whole or not at all; `prior` holds the upstream history's earlier decisions |
| `undecided(fork, upstream, landed)` | The fork's versions and records the upstream has not decided (`Undecided`), asked of history through `landed` |
| `sync(upstream, fork, undecided, last)` | A sync: the upstream's snapshot with the fork's undecided versions kept (`Synced`); `last` holds the upstream's last value of each file it ended that the fork keeps. It decides nothing. `Synced::unruled` names the first entry the rules do not decide, which the engine refuses to show (`Error::Unruled` there) |
| `ended_files(upstream, undecided)` | The files the upstream ended that the fork keeps under an undecided name, whose last values the engine passes to `sync` |
| `touches(before, after)` | A step's lock keys: every file whose name, value or metadata differ, each path it had or has, every directory that changed; a member's change is its group's key alone (`queue::Key::Group`) |
| `queue::group(path)` | The lock key of the group a member name belongs to: its main path as the coarsest group kind names it, since a member's leaf does not name its kind. A real group is never split; two groups one kind would join share a key and only wait for each other |
| `consulted(base, incoming)` | The upstream's keys a landing reads beside its own (rule 14): a later step that touches one refuses the take |
| `with_directories(keys)` | Those keys with the key of every directory above each name, the root left out |
| `queue::eligible`, `queue::cut` | The queue's order (P1) and the `Cut` a prefix sync takes to, which stops at the first change an open file holds |

The values they read and return are the crate's too: `EventNumber` (a step's
journal number), `LineVersion` (`"<event>:<index>"`, ordered as its text so
no stored byte depends on the type; `NotALineVersion` for any other text),
`Versions` (a step's new line versions in order), `Lines` (a file's line map,
`agentfs_lines::LineMap<LineVersion>`), `MergeFileIdentity` and `NameHistory`
with its `NameVersions`. A tree as the rules read it is a `Snapshot` of
`File`s, name histories and directories, each entry's metadata the shared
kernel's `agentfs_contracts::meta::Meta`. A `File` holds its object, its
`value` and its metadata. A file's `Value` is what the rules judge:
`Value::Lines`, a line map merged line by line, or `Value::Opaque`, a
database group member's value, one version won or lost whole (`Opaque`: the
step that wrote it and its `OpaqueHistory`, each version and the one it was
written over; `descends_from` walks it). It is stored flattened under its
kind's key, so a lines file's JSON is `{"object":…,"lines":…,"meta":…}`, the
bytes it had before values. `Value::shows_the_same` is R6.1's fast-forward
test: the same runs of line versions, whatever each was written over; for an
opaque value, the same version.

**Members (R16.2, R16.3).** A point writes every member of its group, so a
group's members in a snapshot share one version, and one change (a commit)
holds at most one point. At a landing a member's opaque value lands when the
upstream's is the one it was written over (at any remove), is dropped when
the upstream holds it or one written over it, and otherwise loses to the
upstream's, recorded as `CollisionKind::Opaque` naming both
`Version::Opaque { file, version }`: the fork's point stays in history only.
A member the upstream ended loses by name; the fork's removal of a member
whose upstream value its writer never saw loses too. Any loss makes the whole
change lose (rule 3e), so a group, and a change holding the points of two
groups (a rename across them), lands or loses whole. `undecided` lists the
fork's members whose point the upstream has not decided (`Undecided::opaque`);
a sync shows such a group as the fork holds it, every member and only those
(the upstream's other members of it hidden, and a removal kept), and every
other member as the upstream holds it. No member is merged inside.

**Kept whole and the crossing rules (R17.1 to R17.4).** A file kept whole
([nested repositories](../trees.md#nested-repositories)) has an opaque value
too, and lands, syncs and loses as a member does, file by file, with no
group. Before their rules run, `land` and `sync` apply the crossing rules of
a nested repository's git directory: `crossing::crossing(path, is_git_dir)`
answers a `Crossing` for a path, pure and from the path alone, given which
directories are bare repositories:

| `Crossing` | Paths in a git directory | A landing and a sync |
|---|---|---|
| `Crosses` | every other path, and every path outside one | as any file |
| `KeepsDeletes` | under `objects/` | its writes cross; its delete never lands, and a sync keeps the fork's file the upstream ended and shows ended a file the fork ended (the fork's prune stays its own) |
| `Never` | a lock (`*.lock`) anywhere in it; `tmp_*` and `.tmp-*` under `objects/` | taken out of both sides: neither its writes nor its delete cross, a sync hides the upstream's and keeps the fork's |

A git directory is a directory named exactly `.git`
(`agentfs_contracts::paths::within_git_dir`, the one test the Rules
domain's kept-whole placement uses too), or a bare repository: a directory
holding a file `HEAD`, a directory `objects/` and a directory `refs/` in
either snapshot judged (`dirs` records it, or a live file is under it), the
tree's root among them. The innermost one above a path judges it, so a
submodule's `.git/modules/<name>` judges its own files. A lock renamed onto a path that crosses lands as a new file
there, as git's `index.lock` onto `index`.

## Its port and its errors

`Landed` is the rules' one question to history: whether the save numbered
`save` is in the upstream's history (`landed`), and whether the commit that
wrote the fork's value of a record is (`record_landed`). Its error is the
caller's, an associated type that the rules' own error converts into, so a
failure reading history crosses `undecided` intact. The engine implements it
over its git store, asking git once per commit.

The rules' own failures are one enum, `agentfs_referee::Error`:

| Variant | Meaning | The engine's error |
|---|---|---|
| `Format` | The history read is not one the rules wrote: a live name with no file, a version recorded twice differently | `Error::Format` |
| `Ancestry(Broken)` | An ancestry that is not a forest: `Cycle` or `Missing` | `Error::Format` |
| `Lines(agentfs_lines::Error)` | A line map the rules built or read is not valid | `Error::Lines`, the same value |

## Purity, checked

The crate's rank, `landing-rules`, is marked `no_std = true` in the
workspace manifest ([ranks](../architecture.md#ranks)), as is `domain`:

- **The compiler.** Outside its tests the crate is `no_std`
  (`#![cfg_attr(not(test), no_std)]`): code that names `std`, and so the file
  system, a process or the network, does not compile. Its collections and
  strings come from `alloc`.
- **The repository's checks.** `the_pure_ranks_are_no_std` in agentfs-repo
  requires that line of each library of a pure rank, and no `extern crate
  std` in its sources. The spawn check reads its sources too: they start no
  process.
- **What it links.** Its line maps come without their I/O half:
  `agentfs-lines`' default feature `io` (file images and the diff calls that
  take a spawner) is off. `ci/check-deps.sh` builds the crate's library
  alone, so no other package turns `io` on, and refuses git2, libgit2-sys,
  libc, rustix, OpenTelemetry or that feature in what it links
  ([development](../development.md#build-settings) lists what these checks
  do not read).

## Tests

Its tests are its own: the rules' cases (renames against edits, deletes,
rename-overs, unfinished lines, names falling back through a chain, the
stored text of maps, name histories and collisions), with bytes saved into
maps through git's histogram diff. `cargo nextest run -p agentfs-referee`
builds and runs them in seconds, without the engine
([build settings](../development.md#build-settings)).
