# Performance

What recording costs, measured. agentfs makes the call that ends a change
(a `close` after a write, `unlink`, `rename`, ...) wait until the change
is durable (see [recording](recording.md)): the content is frozen into `pending/` and a
journal record is appended and `fsync`ed. Hashing, compression, commits
and pushes come afterwards, off the workload's path. This page gives the
cost of both parts for the recording engine, the budget its figures set,
and the figures of tree views held to that budget.

Unless a section says otherwise, the numbers below are from CI runs of
the recording engine's benchmark ([The recording
benchmark](#the-recording-benchmark)) on GitHub's `ubuntu-24.04` runner, 4 vCPUs (AMD EPYC 7763),
16 GiB, kernel 6.17, FUSE passthrough on for files opened read-only and,
in these runs, also for files opened for writing (see
[Writes through the daemon](#writes-through-the-daemon)), each filesystem a fresh 20 GiB loop device on
the runner's disk, no remotes configured (so no pushes). They come
from a shared machine; runs on a different CPU were up to about 1.7
times slower in `fsync`-bound results and up to four times faster in
commit catch-up (see [Run to run](#run-to-run)). The
loop device puts every `fsync` through a second filesystem, so
`fsync`-bound numbers are likely somewhat higher than on a dedicated
disk. 
## Summary

- **A small file's change costs 1.3–1.9 ms in the engine and 1.8–3.3 ms
  through FUSE** at the median (4 KiB, XFS–ext4, the most on an Intel
  ext4 runner). Most of it is the journal's `fsync`; a plain close costs
  7–36 µs.
- **On XFS the step does not depend on the file's size.** Freezing a
  16 MiB file takes 0.44 ms, the same as 64 KiB, and closing a clean
  1 GiB file through a mount takes 3 ms. A 1 GiB file with dirty pages
  takes 2.6 s, because the reflink waits for writeback.
- **On ext4 the freeze is a copy**: 44 ms for 16 MiB, 3.1–4.4 s for a clean
  1 GiB file and 5.7–8.8 s for a dirty one. Use XFS (or btrfs) for volumes
  that hold large files; ext4 is fine for small ones.
- **Workloads of many small files run 13–220 times slower** than in a
  plain directory (whose times vary threefold between runners): about
  2.1–3.2 ms per file for a `git clone`, 1.8–2.9 ms per created file,
  0.8–1.7 ms per removed file.
- **A file written and closed at once is recorded once.** RELEASE
  compares the file with the copy its close froze. See
  [Known costs](#known-costs).
- **A directory rename is one record** however many files it holds: 24
  ms through a mount for 100,000 files (see [recording](recording.md)).
- **Excluded paths still pay FUSE**: about 0.5–0.7 ms per small file
  written into an excluded `node_modules/`, against 0.01–0.04 ms in a
  plain directory, and nothing is recorded.
- **Commits keep up with ordinary work but not with bulk creation**:
  100,000 new files make about 100,000 records, which the history caught
  up with in about 7.7 minutes on AMD runners and 2.6–3.6 minutes on
  Intel ones; committing a 1 GiB file takes 23–29 s (hashing and
  compressing it). None of it delays the workload.
## The synchronous step, without FUSE

`cargo bench -p agentfs-core --bench record_step`
([source](../crates/agentfs-core/benches/record_step.rs)) times the
engine's part of a boundary, `Recorder::record`, on a real volume with
the commit loop running, so FUSE is not included. Microseconds:

| Case | XFS p50 | XFS p99 | ext4 p50 | ext4 p99 |
|---|---|---|---|---|
| freeze 4 KiB | 266 | 946 | 934 | 3098 |
| freeze 64 KiB | 452 | 836 | 1017 | 2189 |
| freeze 1 MiB | 452 | 692 | 1608 | 18837 |
| freeze 16 MiB | 440 | 549 | 44331 | 65023 |
| record close 4 KiB, 1 thread | 1265 | 3572 | 1851 | 5663 |
| record close 4 KiB, 8 threads | 2853 | 5007 | 3136 | 6121 |
| record close 1 MiB | 1800 | 4050 | 2881 | 6543 |
| record close 16 MiB | 1438 | 2713 | 31291 | 95173 |
| record unlink | 453 | 836 | 840 | 2041 |

- *freeze* is `PendingStore::freeze` alone, of a clean file: XFS
  reflinks, ext4 copies and `fsync`s the copy.
- *record close* is the whole step: path rules, claims, the record-time
  checks, the freeze, the journal append and its group-commit `fsync`.
  The first case (4 KiB, 500 calls) also warms the volume up, so the
  "1 thread" row is the steadier number for a small file.
- With 8 threads closing at once each call takes about twice as long,
  but 8 complete in that time: the journal's group commit shares one
  `fsync` among them, so throughput is 3.5 (XFS) to 4.7 (ext4) times one
  thread's.
- *record unlink* journals a removal and freezes nothing.

## Workloads through a mount

The recording benchmark ran each workload in a recording mount of a
fresh volume and, as the baseline, in a plain directory on the same
filesystem, with the page cache dropped first. After each it waited
until `agentfs status` showed no backlog ("catch-up") and checked the
history against the backing tree.

This table is from two runs. Both XFS jobs ran on AMD EPYC 7763 and
both ext4 jobs on Intel (Xeon Platinum 8370C, then Xeon 6973P-C). Each
cell is the median of 3 runs in a job, except close4k, create, mvdir
and rm (1 run). Where the two jobs differ, the cell gives both:

| Workload | XFS plain | XFS agentfs | ext4 plain | ext4 agentfs | Catch-up (XFS; ext4) | Records |
|---|---|---|---|---|---|---|
| close4k: write 4 KiB and `close`, 2,000 times over 50 files (p50) | 32–36 µs | 1.76–1.77 ms | 7–12 µs | 1.76–3.29 ms | 0.7 s; 0.6–0.8 s | 2,000 |
| clone: `git clone` of git.git v2.47.0 (4,524 files) | 0.76–0.78 s | 11.9–12.1 s | 0.59–0.69 s | 9.4–14.3 s | 0.4–0.7 s; 0.4 s | 4,524–4,525 |
| npm: 30,000 small files into an excluded `node_modules/` | 1.08–1.10 s | 20.2 s | 0.30–0.45 s | 14.5–18.5 s | 0 s | 0 |
| create: 100,000 files of 64 bytes | 3.6–3.7 s | 225–229 s | 1.3–1.9 s | 176–292 s | 461–464 s; 157–217 s | 100,004–100,009 |
| mvdir: `mv` of the directory holding those 100,000 files | 0.5 ms | 24 ms | 0.8 ms | 23 ms | 7.9 s; 3.4 s | 1 |
| rm: `rm -rf` of those 100,000 files | 5.7 s | 76–77 s | 1.1–1.3 s | 98–173 s | 0.2 s | 100,000 |
| bigclose, fsynced: `close` of a 1 GiB file after `fsync` | 0 | 3 ms | 0 | 3.06–4.37 s | 29 s; 23–29 s | 1 |
| bigclose, dirty: `close` of a 1 GiB file just written | 0.10 s | 2.63–2.65 s | 0.30–0.41 s | 5.73–8.75 s | 29 s; 24–29 s | 1 |

*Records* is per run: one per change boundary (a close after a write, a
file removed, a directory renamed).

For comparison, copying the 1 GiB file and `fsync`ing the copy in the
plain directory took 2.6–5.6 s (clean) and 5.1–10.5 s (dirty), the most
on the Xeon 6973P-C: ext4's freeze is that copy.

What the numbers mean:

- **Closes of small files** cost the step plus FUSE's round trips:
  about 0.5 ms more through a mount than in the engine alone. The
  RELEASE after the close reads the file and its frozen copy back to
  compare them, after `close` has returned, and records nothing when
  they match.
- **A git clone** writes each working-tree file once and closes it: one
  boundary, and one record, per file. Creating a file records nothing by
  itself. Its `.git` directory is never recorded (measured with the
  deleted `nested=working-tree`, which recorded the same files as today's
  default; [recording](recording.md#nested-repositories)); the 55–82
  commits per clone came out at the
  default `commitWindow` of 200 ms.
- **Excluded paths** (`info/exclude`) are decided at once and nothing is
  frozen or journaled (the benchmark checked that the workload added no
  records), but every operation still goes through the daemon: `create`,
  `open`, `flush` and `release` round trips. Keep large dependency trees
  (`node_modules/`, build output) out of the mount altogether when that
  cost matters, not just excluded.
- **Bulk creation** outpaces the commit loop: creating 100,000 files took
  3–5 minutes and made about 100,000 records, and committing them took
  about 7.7 more minutes on the AMD runners (2.6–3.6 on the Intel ones),
  during which `agentfs status` showed the backlog shrinking. The catch-up is bound by the 1,100–1,450 commits, each
  writing the trees of a directory that grows to 100,000 entries, more
  than by the records in them. The journal holds the records durably
  meanwhile, and the workload was never slowed by it.
- **A directory rename** is one record however many files are beneath
  it (see [recording](recording.md)): 23–24 ms through the mount for 100,000 files,  where recording each file at its new path would make the rename wait
  for 100,000 records. Its commit moves the index entries and writes the trees
  (3.4–7.9 s here), and the reconciliation that follows it walks the
  moved tree's metadata, which here records nothing.
- **Removals** are cheaper than creations (nothing frozen), and each is
  one journaled `fsync`ed record: no RELEASE follows an `unlink`.
- **A 1 GiB commit** is a loose object written by hashing and
  zlib-compressing the frozen copy, 23–29 s. The dirty variant makes
  one record too, so its catch-up matches the fsynced variant's.

## Known costs

### Racy closes, and how they stay single records

Change detection compares the inode's stamp (size, mtime, ctime, mode)
with the one taken before the last freeze (see [recording](recording.md)). File timestamps
come from a coarse clock, so a write in the same clock tick as the
freeze would not move the stamp. git's racy-timestamp rule covers that:
when the recorded stamp is within twice the clock's resolution (at least
1 ms, typically 8 ms) of the time the freeze started, the next boundary
looks at the file again even if the stamp is unchanged.

A program that writes a file and closes it right away (an editor's save,
`git clone`, a compiler, `cp`) always lands in that window, and the
RELEASE that follows the last close a moment later is the only backstop
for a write through a shared memory mapping in the same tick, which
reaches the file without the daemon seeing it and leaves the stamp
unchanged. A second record of every such file would double the work: about 200,000
records for 100,000 new files, a second freeze and journal `fsync` for
each, and a 1 GiB file just written frozen, hashed and compressed twice.
So a racy record keeps its frozen copy open, and a boundary that would
record only because of the racy rule compares the file with that copy.
It records nothing when the bytes are equal, the file still has the one
name the copy was recorded at, and the copy is still the last state
journaled at that path; otherwise it records, as before. What that
costs:

- **Reading both files** at RELEASE, after `close` has returned, mostly
  from the page cache: far less than a second freeze (a 1 GiB copy on
  ext4) and the commit loop's second hash and compression.
- **One descriptor per racy file** between its FLUSH and its RELEASE.
- **A front's RELEASE asks its history service** whether the copy is
  still the last state (`StillLast`, no `fsync`): one gRPC round trip
  over the node-local socket, about 50 to 70 µs on CI
  ([below](#a-fronts-round-trip-to-its-history-service)).
- **Anything in doubt records**: an unreadable file, a second name, a
  path the journaling side no longer remembers (it keeps the last write
  of each path for 60 s), or a history service too old to answer.
  `agentfs.fuse.racy_rechecks{outcome}` counts skipped and recorded
  outcomes.

The benchmark checked that close4k and create made one record per
boundary (plus 1 % and 10 of slack for the sweep), and that renaming the
directory of 100,000 created files was one record and left every file in
the history at its new path.

### Writes through the daemon

A file opened for writing never gets kernel passthrough (see
[library/filesystem](library/filesystem.md)): under passthrough a shared
mapping does not hold the FUSE file open, so a write through it after
the last close would go unrecorded. Every `write` to such a file is a
FUSE round trip through the daemon, as under `--passthrough off`, and a
reader opened while it is open is served by the daemon too. Reads of
files opened read-only keep passthrough. The numbers above were measured
with writes in passthrough, so they understate the cost of writing. That
cost is not measured. It is expected to be small where the record
dominates (a 4 KiB write is one round trip of tens of microseconds
against a boundary of 1.8 ms or more), and largest for workloads that
write much data without recording it, such as npm into an excluded path,
and for the time spent writing a large file before its close.

### Directory renames

A directory rename is journaled as one move (see [recording](recording.md)), so the
`rename` waits for one record, not one per file beneath it. What it
costs instead comes after the call has returned:

- **The reconciliation**: before its next commit pass the commit loop
  walks the moved tree's metadata (no file contents) to find what the
  move alone would get wrong, such as files the rules treat differently
  at the new path or writes that raced the rename, and records those.
  Records journaled after the move are not committed until it is done,
  so a rename of a large tree delays the commits behind it, never the
  workload.
- **The commit** moves every index entry beneath the source and writes
  the trees: 3.4–7.9 s for 100,000 files on CI.

### A front's round trip to its history service

With several pods on one volume (see [library/core](library/core.md)), each pod's mount is a
front that sends every boundary to the volume's history service over
gRPC on a Unix socket, and returns once the service has made it durable.
Measured in CI (`ubuntu-24.04`, kernel 6.17, ext4), medians in
microseconds, passthrough `auto` / `off`:

| Measurement | auto | off |
|---|---|---|
| `grpc.health.v1` round trip (no FUSE) | 148 | 90 |
| record of a 4 KiB file, single process, 1 thread (no FUSE) | 827 | 858 |
| the same through a front | 1099 | 1134 |
| close of a 4 KiB file through a single-process mount | 996 | 961 |
| the same through a front | 1234 | 1253 |

A front's single-thread record costs 1.33 and 1.32 times the
single-process one (1.23 to 1.30 in reruns); with 8 threads the two are
within 22 % (front 2516 and 2470 µs against 2083 and 2028 µs). The
freeze and the journal's `fsync`, which both modes pay, dominate. The round trip varies with the runner from 49 to 148 µs. Several pods on
one volume run only under the CSI driver, and no CI job measures this
round trip.

## Tree views

These figures are for tree views (see [trees](trees.md)). They are observations, not budgets: no figure here is
gated. They come from one run of each case, in a debug build, on one CI
runner (ext4, git 2.47.3, Linux 7.0, `FOPEN_DIRECT_IO`). Two runs of one
mode have differed by up to 2 times, so read a figure as one observation.

| Measurement | Result |
|---|---|
| Journal call cost against plain FUSE | 1,000 `pwrite` calls of 8 bytes at offset 0 on one open descriptor. Plain FUSE (`bindfs -o direct_io`): median 27.0 µs, p99 53.1 µs. Recording mount: median 352.1 µs, p99 607.0 µs. Wall time around the syscall, including FUSE and the journal's `fsync` |
| One hour of journal growth | 501,785 bytes over 3,600 s: 3,592 eight-byte `pwrite` calls (28,736 payload bytes), a pause of one second after each. Logical growth of the journal |
| Line map, 10,000 one-line saves | `metadata.json` 195,687 bytes (19.6 a save). The snapshots are 961,003,746 bytes logical and 241,338,078 as git objects (10,000 distinct blobs). The commits are 3,615,564 bytes logical and 2,251,085 on disk. The repository is 245,688,644 bytes of files and 425,779,200 allocated, with 164 refs. The journal is 15,044,086 bytes after 10,001 saves (1,504 a save). The run took 2,560.9 s and started 390,047 git children (39 a save) |
| Save and take, 1 MiB | Write and close 23.3 ms; actor save 272.9 ms; landing 337.3 ms, of which the sync back is 5.2 ms; both views and an empty queue after 1.27 s |
| Save and take, 100 MiB | Write and close 31.9 s; actor save 25.6 s; landing 288.2 s, of which the sync back is 0.14 s; both views and an empty queue after 339.1 s |
| Waits | One main log held open, five saves of other files in a fork, then a fork save of the log waiting: one wait of 740.9 s in all. The five independent saves became visible after 238 to 241 s. Five more opens of the held log took a median 138.8 s (p99 139.0 s). Both views converged 98.7 s after the release. A 100 MiB file was in the tree throughout |
| Held log and compaction | A log held open while another file takes 24 saves of 8 MiB: the journal peaks at 66,149,414 bytes, drops to 745 bytes at each of 2 compactions, and ends at 49,611,545. The held file's one line is all a compaction keeps. The 24 saves took 115.5 s |
| 1,000 saves | 95.7 s; git children a save stay flat at 39.0 between saves 100 and 1,000 |

### Large files in the tree

These figures were measured before file maps and line maps without bytes,
while every save stored every file again and a line map held every byte;
they are kept as the history of the problem. A save now costs its own file
(see [Tree views, release build](#tree-views-release-build)); a take still
expands its files' line maps line by line and reads the files it merges.

- A 100 MiB file took 339.1 s to converge in both views. A 1 MiB file
  took 1.27 s, so 100 times the bytes cost 267 times the time.
- Other files paid for it. Five saves of unrelated small files took 238 to
  241 s each to become visible while the large file was queued, and each
  new open of the held log took a median 138.8 s.
- Where the time went, over the whole run (seconds, number of runs):
  `snapshot_read` 1,797.4 (97), `queue_plan` 1,280.6 (48, which encloses
  some of the stages beside it), `objects` 288.6 (19, one rehash and sync
  of the blob on each later save), `judge` 263.0 (14) and `checkout` 24.7
  (38).
- In earlier runs in a debug build under Docker on macOS, the `judge`
  stage grew faster than linearly with the file's lines: 28 s at 32 MiB,
  109 s at 64 MiB, 316 s at 100 MiB.

### Many saves slow each one

Over 10,000 saves the per-save cost rose from tens of milliseconds to
hundreds, because the stages grow with the line map, which is never
pruned. Per-stage totals, in seconds (number of runs): `queue_plan`
1,059.5 (10,001), `snapshot_read` 300.7 (20,003), `align` 281.8 (10,000),
`objects` 458.7 (10,001), `checkout` 148.4 (20,003), `ref_copy` 160.1
(20,004) and `journal_append` 191.1 (50,005, of which `fsync` is 176.7).
Git children per save stay flat at 39, because each queue entry's owners
are read once at open and the sync plan asks git once per commit, not
once per line. About a third of the run is inside `queue_plan` but in none
of its measured parts.

### Landing a patch

A patch lands as a fork's Apply step and a take ([patches](patches.md#landing-a-patch)).
What the landing holds beyond the tree's own state is measured three ways.

**The allocator test** (`crates/agentfs-engine/tests/tree_landing_alloc.rs`,
a debug build, locally): a counting allocator over each phase of a patch's
landing into a warm volume, with the builder held while the actor works so
each phase has one allocating thread; the values a phase defers to the drop
thread drop at its end, and a build's phase ends once the compactor is done
with it, so the figures repeat run to run within a fraction of a percent. A
phase's transient is its peak
of live bytes less the larger of what was live before and after it. The
whole landing's figure is its peak of live bytes, from its plan to its last
build, less what was live before it: the tree's new state is inside it, and
what the landing leaves resident is stated beside it. The allocator counts
Rust's heap only: libgit2's C allocations and the `git` children a build
starts are not in these figures (the kind job below measures them). Bytes:

| Landing | Take record | Largest phase transient | Its phase | Whole landing | Left resident |
|---|---|---|---|---|---|
| 1,000 new files | 334,327 | 1,597,632 (4.8 records) | the Apply step's build | 3,386,770 (10.1 records) | 1,471,501 |
| 10,000 new files | 3,345,727 | 17,470,715 (5.2 records) | the Apply step's build | 35,549,166 (10.6 records) | 14,963,897 |
| 1,000 files all edited | 274,030 | 1,457,108 (5.3 records) | the Apply step's build | 2,723,223 (9.9 records) | 296,533 |
| 10,000 files all edited | 2,695,030 | 15,797,144 (5.9 records) | the Apply step's build | 29,801,029 (11.1 records) | 4,531,615 |
| 100 edited, over 1,000 | 27,729 | 450,530 | the take's build | 683,936 | -11,225 |
| 100 edited, over 10,000 | 27,729 | 1,248,899 | the Apply step's build (a new fork's) | 76,620 | -2,700,634 |

A re-seed's whole landing over 10,000 files peaks below its largest phase:
its new fork's start lets go of 3.5 MB before its build.

What grows with the patch's files: a build's phase holds the commit's edits
and pack for every file the patch adds or edits, about 1.7 KiB a file
(1,764 bytes a new file and 1,593 an edited one between the two sizes), and
the decided take holds its files' paths and values, about twice its record
(7.7 MB at 10,000 new files). The whole landing grows about 3.5 KiB a new
file, of which about 1.6 KiB stays resident in the actor's and the
builder's trees, and 3.0 KiB an edited one.

What grows with the tree: the build of a new fork. Its first built-log
entry moves every object of its tree, and its checkout lays out every file,
both the size of the tree by their formats: about 105 bytes a file of the
tree (1,248,899 bytes over 10,000 files against 305,259 over 1,000). It is a
known cost of today's formats. Every other
phase of a 100-file re-seed over 10,000 files is within 1.45 times the same
re-seed over 1,000 (651,234 bytes against 450,530, both the take's build).

The test's bars: each phase under 7 take records and 2,048 bytes a file
between the two sizes, new or edited; the whole landing under 13 take
records and 4,608 bytes a file; a new fork's build under 160 bytes a file of
its tree; the re-seed's other phases within 1.75 times. The same test on
the release before takes walked two commits fails every bar: a phase held
9.2 to 22.8 take records (the take of 10,000 new files 31.6 MB, of 10,000
edited files 61.3 MB), the whole landing 14.6 to 28.1 records (4,930 bytes a
new file, 7,564 an edited one), a re-seed of 100 over 10,000 files 56.9 MB,
9.8 times the same re-seed over 1,000, and a new fork's build 1,047 bytes a
file of its tree.

**The release figure** (`landing` in the `image` workflow's tree views
figures, [below](#tree-views-release-build)): a patch of 20,000 new files
applied by `agentfs patch apply` to the stopped volume the figures left
(about 50,000 files), in a container of its own. Its figure is that
container's cgroup `anon` (the process and its `git` children together),
sampled every 50 ms from before the process starts, and its seconds; the
peak includes the volume's own state, which the process loads at its start
(bar 256 MiB and 120 s). Its bar warns and never fails. The process's own
RssAnon, sampled from after it started, was 198.9 MiB in 43.2 s on XFS and
197.5 MiB in 51.2 s on ext4; the cgroup's figure is in each `image` run's
report.

**The kind job** (`landing-memory.yml`, `ci/e2e-csi-seed-memory.sh`): a
producer's patch of 120,000 files, then a re-seed of 1,200 of them, landed
on the CSI driver beside a second idle host, with the host keeper's
container under a 1 GiB limit. Its figure is that container's `anon`
(memory.stat) sampled every 50 ms from the pod's start until the home
holds the landing. The kernel has no high-water mark of anonymous memory
alone (`memory.peak` counts page cache), so a spike under 50 ms can fall
between samples; no out-of-memory kill is the hard bound. The job gates
on the re-seed's bar and on no out-of-memory kill or restart of the
container; the seed's figure is printed and only warns, because most of it
is the tree's resident state. The figures, one run each on GitHub's
`ubuntu-24.04` runner:

| Landing | Before takes walked two commits | With walked takes | Bar |
|---|---|---|---|
| 120,000 new files | 940 MiB, 254 s | 830 MiB, 258 s | 896 MiB (warns) |
| 1,200 of them edited | 960 MiB, 198 s | 397 MiB, 257 s | 512 MiB |

Neither run was killed. The seed's peak stays near the limit: most of it
is the tree's resident state (every file's name, value and line map in the
actor's and the builder's trees), which walked takes do not change. The
re-seed no longer holds the whole tree twice. The job takes 16 to 22
minutes, about 25 with `image_ref`.

## Tree views, release build

The `image` workflow runs seven flat workloads through a tree view of the
built image, on its release build, with the state area on a fresh loop
filesystem: once on ext4 and once on XFS (`ci/e2e-trees-tracer.sh
--figures`, driving `ci/trees-figures.py`). Each figure is held to the
recording engine's budget in `ci/trees-budget.json`. `create`, the
many-file workload, is gated (`"gate": true`): when it misses its bar the
script prints an `::error::` line, writes the report, and exits 1, and the
tracer fails once the rest of its checks have run. Every other missed bar
prints a warning and never fails the job. `trees-figures.py --self-test`
checks the gate itself, with no view: a `create` one file short of its bar
must exit 1, and the tracer runs it before the figures.

| Workload | What it does | Deadline | Bar |
|---|---|---|---|
| `close_4k` | Rewrites and closes a 4 KiB file 200 times | 60 s | p50 3.5 ms and p99 10 ms, finished |
| `create` | Creates one-line files in the root, up to 50,000 | 300 s | 50,000 created: the engine's 100,000 in 600 s, over half the time |
| `close_64m` | Writes a 64 MiB file in 1 MiB blocks and closes it | 120 s | The engine's close of a dirty 1 GiB file (12 s on ext4, 8 s on XFS), unscaled |
| `close_1g` | Writes a 1 GiB file in 1 MiB blocks; times the close and `stat` alone | 300 s | The engine's close of a dirty 1 GiB file: 12 s on ext4, 8 s on XFS |
| `write_1g` | The same run's last 64 writes, against 32 files of 1 MiB written in one write each | 300 s | Median within 1.5 times a 1 MiB file's write |
| `close_frag` | Writes a 64 MiB file, then 200,000 64-byte writes at random offsets in one open, and closes it | 300 s | The longest hold of the volume's actor lock at most 50 ms (read alone, `--only close_frag`) |
| `write_1m` | 1,000,000 sequential 64-byte appends in one open, then the close | 300 s | The view's peak through the save and its build at most 256 MiB over its memory before |
| `atomic_save` | git's lock-then-rename 200 times: writes a 4 KiB `fig-atomic.lock`, closes it and renames it onto `fig-atomic`; each loop timed to the `stat` after its rename | 60 s | p50 7 ms and p99 20 ms a loop (twice `close_4k`'s), and `drain_s` within 60 s: history builds each rename after its file's save ([trees](trees.md#pending-saves)) |
| `restart` | Stops the view and mounts it again on the state the run left (about 50,000 files) | | Mounted within 15 s, peak from start to mount under 256 MiB |
| `long_history` | 2,000 more creates on the restarted view | 120 s | Mean ms a create within 1.2 times `create`'s first 2,000 |

`close_1g` also reports its total. `history_1g`, `memory_1g` and
`memory_create` read the 1 GiB save's build and the view's memory per file
(below). Every bar but `create`'s warns and never fails.

- **Each save is timed to its record.** Every timed save ends with a
  `stat` of the file. The view saves a file on the kernel's release, which
  reaches agentfs just after `close(2)` returns, and it answers requests
  one at a time and in order. So the `stat` returns only once the save is
  recorded: the guarantee each figure carries is "saved before the view
  answers any later request; history built later". No timed save waits
  for the disk: a close makes no fsync (docs/trees.md, "Recording and
  durability"), and no workload calls `fsync`. The builder makes the
  commits behind it, and each workload reports `drain_s`, the time from its
  last save to the built point reaching it (from `--metrics-output`, read at
  each rename of the file into place, its `seq` showing a snapshot taken
  after the workload ended). While
  the lag gate holds the root's creates (docs/trees.md), `create` runs at
  the builder's pace.
- **Each workload has its own deadline.** A workload reports what it
  reached by its deadline: the saves made, or the bytes written. A save the
  deadline catches gets 30 s more. A view still stuck after that has its
  FUSE connection aborted, and the workloads after it are reported as not
  run.
- **Nothing is extrapolated.** A save's cost grows with the files in the
  tree, so `create` reports the cost of a save against the tree's size
  (`cost_by_tree_size`: the median and the largest save in windows ending
  at 1, 2 and 5 times each power of ten), not a total scaled to 100,000.
- **Every memory figure is the sampled peak of RssAnon.** RssAnon is the
  view process's anonymous resident memory (`/proc/PID/status`): what the
  kernel cannot reclaim. Clean file-backed pages, such as git's mapped
  index and pack pages, are not counted (owner, 2026-11-20). A sampler
  thread in `trees-figures.py` reads it every 20 ms from just before a
  workload until that workload's history is built (after `drain_s`), so
  the build is inside the window. A spike shorter than 20 ms can fall
  between two samples. `memory_1g` and `write_1m` report `peak_extra_mib`,
  the peak over the first sample, and `peak_anon_mib`, the peak.
  `memory_create` reports `kib_per_file`, the peak over the first sample
  per file created, and `peak_anon_mib`.
- **`restart` samples the mount.** After the view is stopped and mounted
  again on the figures' state, the tracer starts `trees-figures.py
  --sample-peak` on the new container's process as soon as `docker run -d`
  returns. It stops the sampler at the view's `mounted` line and passes its
  output as `--restart-peak`; `restart`'s `peak_anon_mib` is that peak. The
  first milliseconds, before the container's pid is read, are not sampled.
- **Memory bars warn and never fail.** The numbers in
  `ci/trees-budget.json` (256 MiB, 2 KiB a file) are marks for regressions,
  not targets. The owner, 2026-11-20: "I dont have a number in mind. Im just
  looking to cut waste".
- **Each workload reports the volume lock by kind.** `lock` holds, for
  each kind of work under the volume's lock (compaction's walk, catching
  up with history, drops, closes, takes, fork copies, page images, other:
  [telemetry](telemetry.md#the-volume-lock)), the holds it ran in, its
  time and its longest share of one hold, and the waits to take the lock,
  between the metrics file before the workload and the one written once
  its history is built and history's compactor is done with that build
  (`history.compactor_through`), so a compaction the workload made due is
  inside the window. A longest share is given only
  when the process-wide maximum grew in that workload, so run a workload
  alone (`--only`) to read its own. These figures have no bar and never
  warn or fail.
- **And the other waits a request can meet.** In the same window,
  `gate_wait` gives the lag gate's waits by cause, and `requests` the
  view's FUSE requests by op, with each op's p50 and p99 to a power of two
  ([telemetry](telemetry.md#the-volume-lock)).
- **A probe times another file during a workload** (`--probe`, read
  locally; the tracer does not pass it, because it adds requests beside
  the gated `create`). Beside `create`, `close_1g`, `close_frag` and
  `write_1m`, a thread per view stats, opens and reads a file no workload
  touches every 10 ms, until the compactor is done with the workload's
  build: in the workload's own
  view, and in another view of the volume (`--probe-view`, a fork's
  mount). `probe` gives p50, p99 and the longest of each call in each
  view. A stall in the workload's view alone is that view's one request
  thread; one in both views is the volume's lock.
- **Probe legs time what a pending save leaves waiting** (`--probe` only,
  each alone with `--only NAME`, no bar). `creates_during_close` creates
  4 KiB files beside `close_frag`'s close until its save lands;
  `rename_save` writes a 64 MiB temporary file, closes it and renames it
  over a 64 MiB file, with creates beside it, and checks the real file's
  bytes; `many_closes` overwrites and closes 64 files of 4 MiB twice each
  while `close_frag`'s save is decided, and checks each holds its second
  round; `other_view_close` closes `close_frag`'s file in the workload's
  view and the same file in `--probe-view` at once, probing the other
  view; `pending_open` makes one million 64-byte appends and closes them,
  makes one more append and closes it, then opens the file read-only, an
  open that folds both pending saves, and times that open with the probe
  in both views. Each gives p50, p99 and the longest of its calls, and the
  lock, gate and request figures of its window.
- The report is the job's artifact `trees-figures-<fs>`.

Figures from two runs on GitHub `ubuntu-24.04` runners, each one
observation: before a save moved in process (`image` run 43528919742,
commit c22a820), and after (`image` run 43534355542, commit 5771ad6). A
save now runs one Git child, the line alignment's `git diff`, where it ran
fifteen, and stores only the blobs of the files it changed.

| Workload | ext4 before | ext4 after | XFS before | XFS after |
|---|---|---|---|---|
| `close_4k`, 200 saves in a tree of 23 to 30 files | p50 125.9 ms, p99 149.1 ms | p50 12.7 ms, p99 37.0 ms | p50 106.7 ms, p99 123.3 ms | p50 15.1 ms, p99 21.6 ms |
| `create`, created by the 300 s deadline | 248 | 4,620 | 271 | 4,526 |
| `close_64m` | 28.4 s | 8.0 s | 28.7 s | 10.3 s |

After, `close_64m` meets its bar on ext4 and misses it on XFS; `close_4k`
and `create` miss theirs on both.

Then the call path stopped running git: a save is a journal record, and the
builder makes its commits behind it (`image` run 43567446691, commit
2271669, one observation each):

| Workload | ext4 | XFS |
|---|---|---|
| `close_4k`, p50 | 1.03 ms | 0.46 ms |
| `close_4k`, `drain_s` | 0.50 s | 0.20 s |
| `create`, created by the 300 s deadline | 7,529 | 7,743 |
| `close_64m` | 0.51 s | 0.20 s |

`close_4k` and `close_64m` meet their bars on both filesystems. `create`
misses its bar: the lag gate holds creates to the builder's pace, and the
builder still writes each commit's whole listings, as below.

The cost of one create against the files in the tree (the median save in
each window, ms):

| Files in the tree | ext4 before | ext4 after | XFS before | XFS after |
|---|---|---|---|---|
| about 25 to 45 | 255 to 360 | 19 | 218 to 306 | 23 to 25 |
| about 75 to 125 | 524 to 842 | 20 | 437 to 702 | 25 to 28 |
| about 225 | 1,400 | 21 | 1,186 | 23 |
| about 525 | | 26 | | 27 |
| about 1,025 | | 31 | | 36 |
| about 2,025 | | 45 | | 52 |
| about 4,550 to 4,650 | | 85 | | 85 |

Each commit then wrote the whole files tree, the line map
(`metadata.json`) and the name history (`namespace.json`) of its tree, so
it cost about 14 µs more for each file already in the tree, where it cost
6 to 7 ms. The figures above in this table were taken while the save made
its commit.

Then a commit came to hold each file under two levels of hashed folders and
to rewrite only the changed files' folders (docs/trees.md, "What a commit
holds"), and a new file's first save stopped running `git diff` (`image` run
43580482406, commit c2bf696, one observation each):

| Workload | ext4 | XFS |
|---|---|---|
| `close_4k`, p50 (p99) | 1.48 ms (2.68 ms) | 1.31 ms (3.98 ms) |
| `create`, created by the 300 s deadline | 50,000 in 85.8 s | 50,000 in 79.4 s |
| `create`, `drain_s` | 124.0 s | 112.2 s |
| `close_64m` | 0.28 s | 0.26 s |

All three meet their bars on both filesystems. The builder takes about
4.2 ms a create on ext4 and 3.8 ms on XFS (the run and its drain over
50,000), flat in the tree's size: the median save stays near 1 ms from 1 to
50,000 files. `close_4k`'s p50 is above the previous run's (0.95 ms and
0.45 ms on those runners, commit 3b1ed68); on one machine, the two release
builds measured the same (0.58 to 0.69 ms against 0.68 to 0.70 ms, 200 saves
in a tree of 250 files), so the difference is the runners'.

Then file maps and journal segments: no file's bytes are held in memory, a
write costs its own bytes, and a close compares only what the open touched
(docs/trees.md, "File maps"; `image` run 43587792812, commit f24ed4e, one
observation each):

| Workload | ext4 | XFS |
|---|---|---|
| `close_4k`, p50 (p99) | 1.42 ms (137.9 ms) | 0.91 ms (2.32 ms) |
| `create`, created by the 300 s deadline | 50,000 in 97.7 s | 50,000 in 70.4 s |
| `create`, `drain_s` | 126.3 s | 118.3 s |
| `close_64m` | 0.40 s | 0.47 s |
| `close_1g`, close and `stat` (total with the writes) | 5.44 s (5.85 s) | 5.75 s (6.05 s) |
| `write_1g`, last 64 writes against a 1 MiB file's (ratio) | 0.40 ms against 0.59 ms (0.67) | 0.29 ms against 0.40 ms (0.72) |

`close_1g` was then the fsync of the journal's gigabyte; a close no longer
waits for it (below). That run did not measure the 1 GiB save's history: it had
not finished building within the 180 s the script waits on XFS, and the
builder then held a saved file whole (about 6 GB for a 1 GiB save).

Then line maps without bytes (docs/trees.md, "What a commit holds"): a
save's map is runs of lines, its alignment reads both versions a line at a
time, and git streams blobs over 8 MiB. Two more figures hold the 1 GiB save's
build: `history_1g` (its `drain_s`, at most 60 s, the engine's own 1 GiB commit
of 23 to 29 s with margin) and `memory_1g` (the view's sampled RssAnon peak
through the save and its build, at most 256 MiB over its memory before). The
`memory_1g` figures in the CI tables below were read as the kernel's resident
high-water mark (VmHWM, file pages included), not RssAnon, so they are not
comparable with runs that read RssAnon. On
one 4-CPU container (ext4, release build, a random file written in 1 MiB
writes, `.claude/handoff`'s `mem.py`; a local observation, not CI):

| File | `drain_s` | agentfs peak memory | git children's peak | state area |
|---|---|---|---|---|
| 64 MiB | 2.6 s | 15 MiB | 8 MiB | 193 MiB |
| 256 MiB | 9.7 s | 15 MiB | 146 MiB (mapped pack pages) | 769 MiB |
| 1 GiB | 39.9 s | 17 MiB | 66 MiB | 3,073 MiB |

On CI (`image` run 43600260345, commit c187fe3, one observation each):

| Workload | ext4 | XFS |
|---|---|---|
| `history_1g`, the 1 GiB save's `drain_s` | 40.7 s | 40.6 s |
| `memory_1g`, the view's peak over its memory before | 36.2 MiB | 36.3 MiB |
| `close_1g`, close and `stat` (total with the writes) | 2.45 s (3.08 s) | 2.39 s (2.86 s) |
| `write_1g` (ratio) | 0.82 | 0.82 |
| `close_4k`, p50 (p99) | 1.50 ms (3.05 ms) | 1.41 ms (3.68 ms) |
| `create`, 50,000 created in | 84.3 s | 88.0 s |
| `close_64m` | 0.11 s | 0.10 s |

All meet their bars. The view's own memory before the 1 GiB workload was
about 1 GiB, held for the 50,000 files the `create` workload left (about
20 KiB a file, see `memory_create` below), which is not this figure.

Then file maps without descriptors, compaction that waits only for steps,
and one gate thread per volume (`image` run 43608163463, commit d7666ef, one
observation each):

| Workload | ext4 | XFS |
|---|---|---|
| `close_4k`, p50 (p99) | 1.23 ms (2.55 ms) | 0.74 ms (1.98 ms) |
| `create`, 50,000 created in | 43.5 s | 18.8 s |
| `create`, `drain_s` | 116.8 s | 110.7 s |
| `close_64m` | 0.39 s | 0.11 s |
| `close_1g`, close and `stat` (total with the writes) | 5.43 s (5.87 s) | 3.47 s (3.84 s) |
| `history_1g` | 31.5 s | 32.5 s |
| `memory_1g` | 35.8 MiB | 36.2 MiB |

`close_4k`'s p50 has ranged from 0.46 to 1.50 ms across runs since the call
path stopped running git, with no change to the call path between several of
them: the same code gave 0.66 ms and 1.25 ms on two runners (runs
43595126271 and 43595132223), and 1.23 ms and 0.74 ms on the two jobs of
this run. Its p99 of 137.9 ms in one run (commit f24ed4e) did not recur in
the runs since (1.6 to 4.0 ms). The report names each runner's CPU (`host`),
and one commit's four jobs (f7149c4, `image` runs 43610666059 and
43610532396) show the spread is the runner's CPU, not the code or the
filesystem:

| Runner CPU (4 CPUs each) | Filesystem | `close_4k` p50 (p99) | 50,000 creates in |
|---|---|---|---|
| Intel Xeon 6975P-C | XFS | 0.66 ms (1.78 ms) | 16.1 s |
| Intel Xeon 6975P-C | ext4 | 0.74 ms (1.57 ms) | 17.8 s |
| Intel Xeon Platinum 8370C | XFS | 1.14 ms (2.51 ms) | 41.4 s |
| Intel Xeon Platinum 8573C | ext4 | 1.90 ms (2.68 ms) | 65.8 s |

Compare a figure across runs only on the same CPU.

The 256 MiB row predates bounding `git cat-file`'s pack window; with it the
1 GiB save's children peak at 66 MiB. Before, the same container's 256 MiB
save took 13.8 s with the children at 752 MiB.

The view's memory per file is held by `memory_create`: its sampled RssAnon
peak through the `create` workload and its build, over its RssAnon before,
per file created, at most 2 KiB. About 20 KiB a file once came from libgit2:
the builder packs each batch with `git fast-import`, and one handle kept open
held a cache of delta bases (up to 16 MiB) for every pack it had read. The
handle is now let go after each batch.

What the view holds for a tree, one copy of each fact:

- **The builder's state is a persistent map** (`imbl`, [architecture](architecture.md#technology-choices)).
  A batch applies to a clone that costs O(1) and shares every node the batch
  did not change, so a batch allocates for its own steps, not the volume's,
  and History and the actor take the builder's maps at each built event as
  a snapshot, never a copy.
- **The actor keeps an overlay**, not a second shape: only the names,
  directories, objects and file maps changed since the built point, over the
  builder's shared shape (docs/trees.md, "History trails the files"). The
  `agentfs.overlayLimit` setting bounds it.
- **One record per object and one path string**, shared by every index; the
  built log lives on disk only; line maps have exact capacity.
- **glibc's malloc is capped at two arenas** in each binary
  ([architecture](architecture.md#technology-choices)): memory one thread
  freed no longer stays resident in that thread's own arena.

On one 4-CPU container (ext4, release build; local observations, not CI):

| Figure | Before | After |
|---|---|---|
| `memory_create`, 50,000 files, persistent maps and overlay in place | 2.67 KiB a file (2.61 to 2.70 before the overlay) | 1.64 KiB a file with the arena cap |
| `create`'s RssAnon peak, 50,000 files, default `agentfs.overlayLimit` | | about 81 MiB; with an 8 MiB limit 77.5 MiB, so the overlay is a small part of it |
| Restart after a kill, 100,000 files, built point 400 records past the checkpoint: RssAnon peak (mount) | 370 to 386 MiB (46 to 49 s) | 328 to 333 MiB (38 to 39 s), each tree read once, at the built point |
| `close_frag`: the close of 200,000 random writes | 110.4 s under the actor lock | 0.51 to 0.59 s (two runs), decided with the lock released |
| `write_1m`: peak over memory before | 670 MiB | 774 MiB: a million appends leave the large map's leaves about half full |

`close_frag` and `write_1m` miss their bars and warn:

- **`close_frag`'s longest lock hold is 128 ms** against a bar of 50 ms
  (201 ms before; the table below). Nothing is dropped under the lock any
  more: the map a rebuild replaces is freed on the volume's `tree-drops`
  thread, and the journal compacts on history's compactor (docs/trees.md,
  "History trails the files" and "The journal"). What holds the lock
  longest now is the actor's walk onto the frames a compaction carried,
  with the open's 200,000-piece map in hand (114 ms), then the fork view's
  take of that save (91 ms) and the close's land (55 ms).
- **`write_1m`'s peak is 885 MiB over the view's memory before**, against a
  bar of 256 MiB. A close and the builder now read an open's calls once,
  as a lazy merge, where each copied them into vectors of its own; the
  peak was 893 MiB before that and 885 MiB after (one run each, on the
  container of the table below; the 774 MiB above is another container's),
  so the copies were not where the memory is. An open of a million small appends holds a million pieces:
  sequential writes are not merged into one piece, and a million appends
  leave the large map's leaves about half full. Neither has been measured
  apart from the other.

The volume lock by kind and another file's stall, each workload run alone
on a fresh volume (`trees-figures.py --only W --metrics --probe
--probe-view FORK`, through `agentfs mount --fork-mount FORK -- COMMAND`
on the release build; one 4-CPU container, Intel Xeon at 2.10 GHz, ext4;
one run each; local observations, not CI). "Before" is commit 9eae003:
compaction, and the drop of what a catch-up replaced, ran under the lock
at a call, and a close waited for the disk. "After" is commit 26ddacf:
compaction runs on history's compactor, drops on the `tree-drops` thread,
and a close returns once its calls are in the journal. Each lock cell is
the kind's longest share of one hold, in ms, before → after; "none" is a
kind that held the lock in no hold. No run built a page image or copied a
fork under the lock.

| Workload | compaction | drops | close | take | catch_up | other | Longest lock wait |
|---|---|---|---|---|---|---|---|
| `close_1g` | 1,331 → none | 0.04 → none | 0.28 → 0.30 | 0.35 → 0.34 | 0.06 → 0.08 | 2.9 → 4.2 | **1,331 → 2.3** |
| `write_1m` | 1,142 → none | 245 → none | 62 → 71 | 0.14 → 94 | under 0.1 | 2.5 → 14 | **1,133 → 87** |
| `close_frag` | 201 → 114 | 87 → none | 53 → 55 | 110 → 91 | under 0.1 | 5.9 → 14 | **196 → 128** |
| `create` (50,000) | none | 118 → none | 20 → 17 | 39 → 145 | 134 → 178 | 31 → 63 | 163 → 194 |

After, the `compaction` kind is the actor's walk onto the frames a
compaction carried, not the compaction
([telemetry](telemetry.md#the-volume-lock)).

The probe's calls on another file, in ms, before → after: the longest
call (a stat, an open or a read) in each view, the longest request on the
workload view's one thread, and the lag gate's waits. The probe's stat
took 0.1 to 0.3 ms at p50 in every run, and under 2 ms at p99 in every
run but `create`'s (9 to 12 ms, before and after).

| Workload | Same view: longest call | Other view: longest call | Longest request on the view's thread | Lag gate waits |
|---|---|---|---|---|
| `close_1g` | 1,332 → 35 | 1,331 → 35 | `create` 1,332 (a save behind compaction) → `getattr` 4.2 | none |
| `write_1m` | 1,133 → 860 | 1,134 → 87 | `create` 1,143 (a save behind compaction) → `release` 870 (the close) | none |
| `close_frag` | 366 → 377 | 199 → 124 | `release` 371 → 382 (the close) | none |
| `create` (50,000) | 164 → 195 | 164 → 197 | `create` 165 → `release` 196 | 11 waits, 11 s in all, longest 2.8 s → 18 waits, 36 s in all, longest 7.0 s |

The same pair of runs, for what a save costs:

| Figure | Before | After |
|---|---|---|
| `close_4k`, 200 saves, p50 (p99) | 1.16 ms (4.38 ms) | 0.39 ms (1.88 ms) |
| `close_1g`, close and `stat` | 0.70 s | 0.001 s |
| `create`, 50,000 created in (median save, from 1,000 files on) | 76.3 s (0.84 to 0.99 ms) | 73.4 s (0.16 to 0.52 ms) |
| `create`, `drain_s` | 157 s | 155 s |
| `history_1g`, the 1 GiB save's `drain_s` | 37.2 s | 42.3 s |

- **No call waits for compaction.** Before, compaction held the lock 1.1
  to 1.3 s in each workload that writes a large journal, at the first call
  after history had built the workload's steps, and another view's file
  waited nearly all of it. After, the longest wait for the lock through
  `close_1g` is 2.3 ms and another view's slowest call 35 ms; through
  `write_1m`, 87 ms.
- **Compaction leaves one walk under the lock.** When a compaction carries
  a live open's frames, the actor moves its maps onto them at its next
  built event. That walk took 114 ms in `close_frag`, whose map has
  200,000 pieces, and did not run in the other three workloads.
- **Nothing is dropped under the lock.** The drops took 87 to 245 ms of
  one hold before, and 1.7 s of `create`'s holds in all.
- **A close costs its journal append.** It no longer waits for an fsync,
  so `close_4k`'s p50 fell to a third, and the close of a dirty 1 GiB file
  from the fsync of its gigabyte to 1 ms: those bytes reach the disk at
  the builder's next batch or a program's own `fsync`. Measured another
  way when that change landed (400 saves of 4 KiB as open, write, close
  and stat; release build, local ext4, two runs each): p50 1.12 and 1.22 ms before, 0.41 and 0.36 ms
  after, with `close(2)` alone at 0.55 and 0.59 ms before and 0.04 ms
  after. `close_1g`, `close_64m` and `close_4k` therefore time no disk
  wait, and their bars, the recording engine's fsynced closes, are marks
  for regressions only.
- **The view's one thread stalled its own files as long as a close's
  decision took.** The close of `close_frag` held its view's thread
  382 ms (its `release`) and `write_1m`'s 870 ms, so a stat of another
  file in that view waited as long, while another view waited at most 124
  and 87 ms. A view's save worker now decides the save
  ([pending saves](#pending-saves-off-the-views-thread)).
- **What holds the lock longest now** is a take of a large save (91 to
  145 ms), the catch-up onto a built point in a tree of 50,000 files
  (178 ms), and the land of a close with a large map (55 to 71 ms). The
  take's share rose in `write_1m` and `create` between the two runs; one
  run each does not say why.
- **The lag gate holds only new work.** During `create` it held the
  workload's own saves up to 7.0 s, but the probe, which never writes,
  waited at most 197 ms, about the longest catch-up of the lock (178 ms).
  A write to another file of the same tree would wait at the gate too; the
  probe does not measure that.

One figure of the image run warns after the change, and one warned until
the compaction rule was corrected (the tree views tracer job, one run
each):

- **`restart`'s peak memory is back under its bar: 193 to 224 MiB** on
  ext4 and XFS, against 256 MiB (225 MiB before the change). It read 704
  to 740 MiB for the commits in between, while a compaction that ran
  during a large write left that file's bytes linked after its save, so
  the journal the figure restarts on was 1.45 GB long, not 62 MB.
- **A restart's memory still grows with the journal it reads, not with
  what is live in it.** Mounting reads every linked record after the
  checkpoint into memory before folding it, about 320 bytes a record,
  built or not. Measured locally on ext4, one run each: a 1.45 GB journal
  whose records were all built peaks at 726 to 745 MiB before the mount
  answers and takes about 5 s longer to mount than the 62 MB one; an
  empty tree with one open of 200,000 small appends, all built and under
  the 64 MiB at which a compaction is first due, peaks at 111 MiB where
  the same state compacted peaks at 2.4 MiB. This was so before the change
  as well. The compactor's fold reads the same way.
- **`long_history`'s ratio is 1.30** against 1.2 (0.81 before), and its
  own figure is better: 0.129 ms a create against 0.327. The bar divides
  by `create`'s first 2,000 creates, which fell from 0.406 to 0.099 ms once
  a close stopped waiting for the disk, so the ratio no longer says
  whether a long history slows a create.

### Pending saves, off the view's thread

A view answers a release once the close is begun and its save worker
decides and lands the save ([trees](trees.md#pending-saves)). Each leg and
`close_frag` run alone on a fresh volume with a fork's view
(`trees-figures.py --only W --metrics --probe --probe-view FORK`, release
build, one 4-CPU container shared with other work, Intel Xeon at
2.10 GHz, ext4; local observations, not CI). "Before" is commit 41653b5,
which decided the save on the view's request thread; "after" is commit
cffc114. Two cells for one figure are two runs. All times in ms.

| Figure | Before | After |
|---|---|---|
| `close_frag`: same view, longest probe call | 545 | 121 |
| `close_frag`: other view, longest probe call | 117 | 123 |
| `close_frag`: longest `release` on the view's thread | 552 | 0.4 |
| `creates_during_close`: longest create | 506, 507 | 121, 337 |
| `creates_during_close`: longest `close(2)` of a create | 0.5, 0.4 | 0.1, 0.4 |
| `rename_save`: longest create, and the rename | 2,597 and 2,594 | 2,051 and 2,051 |
| `other_view_close`: other view, longest call | 1,289, 1,225 | 832, 206 |

- **No request waits for another file's decision on the view's thread.**
  A release now holds that thread under a millisecond, so `close_frag`'s
  probe in the same view no longer waits the close's 0.5 s.
- **What a create beside a large save still waits for is the volume's
  lock.** The longest create, 121 and 337 ms, matched the longest wait for
  the lock in its run (106 and 335 ms), held by the actor's walk after a
  compaction (97 ms), a take into the fork (87 to 104 ms) and the save's
  land (91 and 337 ms). Before, a create waited for the whole decision on
  the view's thread, about 0.5 s. A first run of the leg, on a volume where
  the fork was still taking earlier legs' 64 MiB files, waited 971 ms.
- **The rename waits at the lag gate, not for the save.** `rename_save`'s
  rename and the creates beside it waited 2.0 to 2.6 s, before and after,
  all of it at the lag gate (2,048 and 2,593 ms) while history built the
  128 MiB just written. The real file held the renamed file's bytes in
  every run.
- **`many_closes` does not time the stall.** Its `close(2)` is a FLUSH,
  answered before the kernel sends the RELEASE that held the view's thread,
  so its longest `close(2)` (3.6 ms before, 0.1 after, one run each) is
  noise either way; the stall showed as the next open's wait, which the leg
  does not time.
- **A file's saves land in close order under load.** In every run each of
  `many_closes`' 64 files held its second round's bytes once its saves
  landed. One view's save worker lands its saves in the order they began,
  so this leg checks that order on one view; the core's wait between two
  saves of one file decided on different threads is checked by
  `a_queued_close_waits_for_the_earlier_landing`
  (`crates/agentfs-engine/src/tree_actor/call_path.rs`).
- **A client's open of a file with several pending saves folds them off
  the volume's lock, on its own view.** Such an open reads every call of
  those saves back from the journal and replays them, at each open; the
  lock is held only for the snapshot ([trees](trees.md#pending-saves)).
  The `pending_open` leg, run alone on a fresh volume with a fork's view
  (`trees-figures.py --only pending_open --metrics --probe --probe-view
  FORK`, release build, the container above, ext4, two runs each; local
  observations, not CI). "Before" is commit ae45af8, which folded under
  the lock; "after" is the commit that moved the fold off it. All in ms.

  | Figure | Before | After |
  |---|---|---|
  | the open(2) that folds | 1,792, 1,443 | 836, 948 |
  | longest probe call in the fork's view | 1,811, 1,462 | 51, 31 |
  | longest probe call in the opening view | 1,811, 1,462 | 879, 939 |
  | longest `page_image` hold of the lock | 1,792, 1,443 | none |
  | longest wait for the lock | 1,782, 1,434 | 53, 31 |

  The folding open(2) itself is not faster: the fold does the same work,
  only off the lock. The first row's drop is run-to-run spread: a later
  A/B on the same host, alternating runs, gave 1,002 and 1,491 ms at
  commit 773efe0 (under the lock) and 912 and 1,647 ms at c26cb70 (off
  it). The fork's view no longer waits for the fold: its longest call is back
  near the 45 ms it waited before pending saves. The opening view still
  does, because one thread answers its requests in order: a stat of
  another file in that view waits as long as the open. An open of a file
  with one pending save on an unmoved base is its open's view, about
  0.4 ms, with no fold.
- **A close record costs `create` nothing measurable.** Each close's start
  is one more journal append, about 100 bytes and one `write(2)` under the
  lock ([trees](trees.md#the-journal)). The many-file `create` in the
  `image` workflow's tree views tracer (`ci/e2e-trees-tracer.sh --figures`),
  50,000 files, total seconds, two runs each on GitHub `ubuntu-24.04`
  runners: before, commit 4e16030 (`image` runs 45216940719 and
  45216954610), ext4 23.3 and 23.6, XFS 13.4 and 12.9; after, commit
  ae45af8 (runs 45230149331 and 45230161224), ext4 33.3 and 13.8, XFS 36.4
  and 13.9. One run after was faster than both before and one slower, on
  both filesystems, so the spread is the runners', not the record's; every
  run met the bar.
- **Another view still waits for the volume's lock.** When both views close
  a fragmented file at once, the other view's slowest call (a stat) waited
  206 to 832 ms, against 1.2 to 1.3 s before; the lock was held longest by
  the walk after a compaction (114 to 446 ms) and the two saves' lands (145
  to 208 ms). The prediction of at most 124 ms, `close_frag`'s other view
  alone, does not hold with two large saves at once.
- **A pending save's own time** shows as the leg's `landed_s`: 0.1 to
  1.6 s after the last close, against 0.1 to 0.2 s before, when the close
  had been saved before the view answered the stat that starts the wait.
- **The `close` lock kind's longest share rose in one run.** It read 59 to
  337 ms after, against 33 to 196 ms before; one run each does not say
  whether a land under the lock grew or a run met more contention.

## Database groups, bars

A database's files are recorded at points ([trees](trees.md#members-and-points)). `ci/e2e-trees-groups.sh bars`
(the `image` workflow's `trees-groups-bars` job, the release image, ext4) runs `ci/trees-groups.py bars` on one SQLite
database at `synchronous=FULL` through a view, on a volume of its own: 100 MiB of 4 KiB pages filled in 4 MiB
transactions, then 1,000 transactions that each update 18 rows (about 20 pages). Each run is in `delete` mode and in
WAL mode. A missed bar is a warning. A sampled point that differs from what the view showed fails the job.

| # | Bar | What is measured |
|---|---|---|
| 1 | history a point adds at most 2x its changed pieces' bytes plus 8 KiB as built, 1.0x plus 8 KiB after a repack | the on-disk bytes of the objects the 1,000 transactions' points added, wherever the engine's roll-ups put them, against the bytes of every piece those points changed; the repacked figure from a mirror repacked whole before and after |
| 2 | WAL mode at most 2x bar 1 | WAL's as-built bytes a point against `delete`'s |
| 3 | a 20-piece point under 50 ms | a transaction's `COMMIT` round trip, which holds its point and SQLite's own fsyncs, p50 and p99 |
| 4 | a full repack under 512 MiB and 60 s | `git repack -adf` of the mirror under the engine's 64m limits: seconds and the peak resident memory |
| 5 | pushing the last 100 points at most 1.5x the history they added | a thin pack of them (`git pack-objects --revs --thin`, standing in for agentfs-transport's push) against the on-disk bytes of the objects they added |
| 6 | every sampled point byte-identical through the reader; a VACUUM's points at most 1.2x the compressed database (2.5x in WAL mode) | at 20 moments, once history is at rest, each member read through the view against the head's point read from `pieces/`; the on-disk bytes a VACUUM's points added, after every other row is deleted, against the database's zlib size |

The job also prints a member's 4 KiB write round trip and a write with its `fsync`, p50 and p99, and two runs with
figures and no bar: `auto_vacuum=FULL` (200 transactions) and 1 GiB (100 transactions, without the VACUUM, whose
rewrite does not fit the job's 4 GiB filesystem). Each run's JSON is the job's `trees-groups-bars` artifact.

Two CI jobs (the push's and the pull request's `image` runs of one commit, a release image on ext4), each figure as
"first; second":

| Figure | `delete` | WAL |
|---|---|---|
| points a transaction | 1.0; 1.0 | 1.035; 1.035 |
| changed piece bytes a point | 77,824 | 142,156 |
| history a point as built (bar 1: 2x plus 8 KiB) | 69,439; 68,366 | 128,004; 128,018 |
| history a point after a repack (bar 1: 1.0x plus 8 KiB) | 69,400; 69,401 | 125,231; 125,222 |
| WAL as built against `delete` (bar 2: 2x) | | 1.84x; 1.87x |
| `COMMIT` p50 / p99 (bar 3: 50 ms) | 11.1 / 16.8 ms; 10.9 / 16.4 ms | 4.3 / 114.1 ms; 4.3 / 112.6 ms (missed) |
| full repack (bar 4: 60 s, 512 MiB) | 12.1 s, 408 MiB; 12.1 s, 403 MiB | 25.4 s, 553 MiB; 25.4 s, 546 MiB (missed) |
| last 100 points' thin pack against what they added (bar 5: 1.5x) | 6,954,263 / 8,554,446; 6,950,106 / 7,545,124 | 10,647,698 / 11,244,142; 10,652,818 / 11,252,634 |
| sampled moments byte-identical (bar 6) | 20 of 20; 20 of 20 | 20 of 20; 20 of 20 |
| VACUUM's points against the compressed database (bar 6: 1.2x, 2.5x) | 15,824,445 / 45,176,287; 15,824,611 / 45,176,143 | 46,612,228 / 45,176,350; 46,612,410 / 45,176,394 |
| a member's 4 KiB write p50 / p99 | 0.053 / 0.104 ms; 0.051 / 0.082 ms | 0.054 / 0.096 ms; 0.051 / 0.081 ms |
| a member's write and `fsync` p50 / p99 | 1.70 / 16.9 ms; 1.77 / 20.7 ms | 1.79 / 16.0 ms; 1.78 / 15.7 ms |

WAL misses two bars in both jobs. Bar 3: its p50 is 4.3 ms, but about one `COMMIT` in a hundred takes over 100 ms.
Bar 4: the repack's resident memory is about 550 MiB. `auto_vacuum=FULL` (no bar): 1.0 points a transaction; 78,844
and 73,708 bytes a point as built; `COMMIT` p50 / p99 11.1 / 20.0 ms and 10.9 / 19.2 ms; a VACUUM's points
30,551,329 and 30,551,335 bytes against 45,177,425 and 45,177,428 compressed.

A third job, of a later commit, ran on a faster runner. `delete`: `COMMIT` p50 / p99 4.1 / 8.7 ms, repack 9.4 s and
415 MiB. WAL: `COMMIT` 2.0 / 55.2 ms, bar 3 missed again; repack 19.8 s and 403 MiB, bar 4 met. So bar 4's WAL miss
depends on the runner; bar 3's showed in all three jobs. Its 1 GiB run (100 transactions, `delete`): filled in 13.2 s; 1.0
points a transaction; 127,025 bytes a point as built for 77,824 changed piece bytes; `COMMIT` p50 / p99 6.3 / 9.7 ms;
20 of 20 sampled moments byte-identical; a member's 4 KiB write 0.040 / 0.057 ms, with its `fsync` 0.47 / 8.6 ms.
The 1 GiB run took about 3.3 minutes of the job.

## Performance budget

The recording engine's budget is
[`ci/bench-budget.json`](../ci/bench-budget.json). No run checks it: it
is the source of the bars the tree views' release figures are held to
([Tree views, release build](#tree-views-release-build),
`ci/trees-budget.json`). It was **advisory**: a result over budget was a
warning, never a failure, because shared runners are noisy. Each limit is about 1.5 times the slowest of the first three runs
(six jobs, on two CPU types; see [Run to run](#run-to-run)). Workloads
are budgeted in absolute time, not as ratios. Clone and npm run once per
job, so their budgets apply to one sample rather than a median of three,
and a single slow run can warn.

| Budget | Limit | Measured (slowest to fastest of six jobs) |
|---|---|---|
| Engine step, 4 KiB close, p50 | 3.5 ms | 1.3–2.3 ms |
| Engine step, 4 KiB close, p99 | 10 ms | 2.8–5.7 ms |
| Engine step, 4 KiB close with 8 threads, p99 | 12 ms | 4.4–6.6 ms |
| Engine step, unlink, p50 | 2 ms | 0.45–1.2 ms |
| XFS: freeze of 16 MiB, p50 | 1 ms | 0.44–0.58 ms |
| XFS: engine step for 16 MiB, p50 | 3 ms | 1.3–1.6 ms |
| 4 KiB close through FUSE, p50 | 6 ms | 1.8–4.0 ms |
| git clone of 4,524 files | 30 s | 12.5–18.9 s |
| 30,000 small files into an excluded path | 30 s | 17.1–19.0 s |
| 100,000 creates | 600 s | 230–384 s |
| Catch-up after 100,000 creates (about 100,000 records) | 12 min | 2.6–7.7 min |
| Rename of the directory holding them | 0.1 s | 23–24 ms |
| Catch-up after that rename | 15 s | 3.4–7.9 s |
| `rm -rf` of 100,000 files | 270 s | 78–177 s |
| XFS: close of a clean 1 GiB file | 0.5 s | 2–10 ms |
| XFS: close of a dirty 1 GiB file | 8 s | 2.5–5.4 s |
| ext4: close of a clean 1 GiB file | 7 s | 2.8–4.3 s |
| ext4: close of a dirty 1 GiB file | 12 s | 4.9–8.1 s |

The catch-up is bound by the commits' tree writes more than by the
records (see [Workloads through a mount](#workloads-through-a-mount)).
The two rename rows come from four jobs, not six.

## Run to run

Three runs, each with an XFS and an ext4 job, so six jobs; `env.json` in each artifact names the CPU:

| Run | XFS job | ext4 job |
|---|---|---|
| 1 | AMD EPYC 7763 | AMD EPYC 7763 |
| 2 | Intel Xeon 6973P-C | AMD EPYC 7763 |
| 3 | AMD EPYC 7763 | Intel Xeon 6973P-C |

On the same CPU type and filesystem the results agreed within about
20 %. Between the two CPU types they did not:

- **The Intel runners were slower at `fsync` and copies.** Their ext4 job
  closed a small file in 4.0 ms through FUSE (2.3–2.4 ms on AMD), took
  177 s for the `rm -rf` (121–132 s), 7.3–8.1 s for the dirty 1 GiB
  close (5.4 s) and 4.3 s for the clean one (2.9 s); its 16 MiB freeze
  took 80 ms (44–46 ms). That run's close4k took 4,010 µs, which is why the budget
  limits sit above the AMD results.
- **The Intel runners committed much faster**: the catch-up after
  100,000 creates took 119–136 s there and 453–484 s on AMD, and a 1 GiB
  commit 23 s instead of 28 s.
- **The plain-directory baselines moved more than agentfs did**: the
  Intel XFS runner wrote the 30,000 small files in 0.33 s instead of
  1.09 s and created 100,000 files in 1.2 s instead of 3.7 s, so the
  ratios against it rose to 52× and 231×, while agentfs's own times
  moved by 25 % at most.

Compare absolute times across runs and ratios only within one; that is
why the budget is in absolute time, and why its limits cover the slower
CPU. Keying the limits by CPU would make them tighter, but would need
more runs per CPU type than three runs give; it is not done.

The budget is a regression alarm, not a promise about other hardware.
On a dedicated disk with a fast `fsync` the small-file numbers are lower;
on network storage they are higher, by the cost of an `fsync` per change.

## Opening a volume on a network disk

A start reads the history in small pieces all over its packs, through memory maps,
and the kernel reads each missing piece with the disk's whole read-ahead. One
volume of 70,000 files (3.7 GB, its history 4.3 GB in 344 packs) opened on an ext4
loop device with a cold cache; local observations, not CI:

| Read-ahead | Memory limit | Disk | Read | Open after |
|---|---|---|---|---|
| 4 MiB | 2 GiB | as fast as it goes | 720 GB | 308 s |
| 128 KiB | 2 GiB | as fast as it goes | 20 GB | 58 s |
| 4 MiB | 4 GiB | held to 115 MB/s and 1,000 reads a second | 38 GB | 487 s |
| 128 KiB | 4 GiB | held to 115 MB/s and 1,000 reads a second | 7.7 GB | 218 s |

So a volume's own disk has its read-ahead lowered to 128 KiB at each start
([csi.md](csi.md#16-volumes-on-a-disk-of-their-own)). What is left grows with the
tree: every start lays the checkout out again.

The pieces are also scattered, so a start that asks for one and waits before it asks
for the next spends its time waiting. It reads eight at once: the history's folders
when it checks them and when it builds the trees, and the checkout's folders as it
removes the old ones and writes the new. A volume of 4,000 files (210 MB) opened on a
disk that answers a read of up to 16 KiB in 1.2 ms and a larger one in 8 ms, eight at
a time, with a cold cache; one run each, local observations, not CI:

| Reads in flight | Memory limit | Open after |
|---|---|---|
| 1 | none | 36 s |
| 8 | none | 6 s |
| 1 | 250 MiB | 79 s |
| 8 | 250 MiB | 16 s |

The rows with eight also read the journal once at the start; the rows with one read it
twice, which shows only under the memory limit. A disk that answers one read at a time
gains nothing from the eight. They cost memory while they run: each may hold a file of
up to 8 MiB twice, so a whole checkout of such files can take 128 MiB, and took 105 to
119 MiB for 64 files of 7 MiB where one at a time took 14 MiB. A new fork's first
checkout is written the same way while the volume serves.

## The recording benchmark

The recording engine's figures above came from a benchmark workflow,
`bench.yml`, that mounted volumes with the recording launcher. It was
removed with that launcher, so nothing in CI runs it. The tree views'
release figures and the bars they are held to are in [Tree views, release
build](#tree-views-release-build); the many-file `create` is gated there.

The engine bench of the synchronous step still runs, and needs nothing
but a directory on the filesystem to measure:

```sh
AGENTFS_BENCH_DIR=/mnt/xfs/bench cargo bench -p agentfs-core --bench record_step
```

`AGENTFS_BENCH_SIZES` (default `4k,64k,1m,16m`), `AGENTFS_BENCH_N`
(calls per case, default 500), `AGENTFS_BENCH_THREADS` (default `1,8`),
`AGENTFS_BENCH_JSON` (a file to append JSON lines to) and
`AGENTFS_BENCH_EXPECT_FREEZE` (`reflink` or `copy`) configure it.

### Columns of the workload table

- *plain*, *agentfs*: the workload's main metric, median of the runs.
- *Catch-up*: from the end of the workload until `agentfs status`
  showed an empty backlog.
- *Records*: how far the committed journal sequence (`Agentfs-Seq` of the
  branch head) moved: the records journaled during the workload. A last
  record whose commit would change nothing (such as a duplicate committed
  on its own) leaves no commit and does not move the sequence, so this
  can be a little lower than the records journaled.
