#!/usr/bin/env python3
"""SQLite through a tree view, and its points read back from history (docs/trees.md,
"Members and points"). ci/e2e-trees-groups.sh runs it; standard library only.

    trees-groups.py load --db PATH --journal delete|wal --sync FULL|OFF --log FILE
                         [--writers N] [--rows N] [--autocheckpoint N] [--blob BYTES] [--seed S]
    trees-groups.py figures --db PATH --other DIR --log FILE --transactions N --blob BYTES
    trees-groups.py check --git-dir DIR [--rev REV] --receipts DIR --db LABEL=PATH:SYNC...
                          [--recovered PHASE=REV]... [--probe alone|drop]
    trees-groups.py bars --db PATH --name PATH --journal delete|wal --git-dir DIR --metrics FILE
                         [--size BYTES] [--points N] [--auto-vacuum FULL] [--against JSON]
                         [--figures-only] [--no-vacuum] [--output JSON] [--seed S]
    trees-groups.py power --git-dir DIR [--rev REV] --area DIR --recovery-log FILE --returned FILE
                          --db KIND=PATH:JOURNAL:SYNC... [--adopted KIND=PATH]...
    trees-groups.py power-self-test

`load` commits numbered rows to table `t` of the database at PATH, one row
per transaction (`BEGIN IMMEDIATE`, the next number, `COMMIT`), and appends
`<n> <writer>` to FILE, outside the mount, once each COMMIT has returned.
With `--writers 2` two processes, each with its own connection, take turns
of one to three transactions (seeded), handing the turn over a pipe. With
`--rows 0` it writes until the mount fails it (a kill) and exits 0 then;
otherwise it writes that many rows and any error exits 1. `--blob` sets each
row's payload (random bytes; 4 MiB makes a 4 MiB transaction).

`figures` runs a `delete`, FULL load of `--transactions` rows of `--blob`
bytes in a child process, whose points copy megabytes, and times calls on
tracked files meanwhile: a 4 KiB write to an open file in --other, and a
create, a rename and an unlink of a file in the database's directory and in
--other (the directory wait, docs/trees.md). It prints each call's p50, p99
and maximum in ms; no figure has a bar.

`check` reads every `Point by` commit reachable from REV (default `root`).
At each it restores every member of every database named (its pieces in
index order, cut to its `lines/` leaf's length; a `-journal` or `-wal` beside
its database) into a scratch directory and requires `PRAGMA integrity_check`
to say `ok` and table `t` to hold rows 1..k. It then requires, from the logs
under --receipts (`<label>.<phase>.log`):

  - every row a FULL database's writers logged is the last row of a point
    of that database's group (a point whose commit changes its members);
  - each turn of a database written by two processes starts after a point
    holding the last row of the turn before;
  - for each `--recovered PHASE=REV` (REV the root once a reopen after a
    kill had made its recovery points, before any writer resumed): REV's
    history holds a `Point by agentfs` that the phase before did not, and
    every database at REV holds every row logged in phases up to PHASE;
  - a database first written in phase 1 at OFF has a recovery point as its
    group's first point (the kill before any first point);
  - each point names one writer: its subject's and its one `Agentfs-Writer`.

`bars` measures the database groups' bars (docs/performance.md) on one database of 4 KiB pages
at FULL, `--size` bytes (default 100 MiB) filled in 4 MiB transactions, then
`--points` (default 1,000) transactions of about 20 changed pages each, at
the database's PATH in a mounted view and NAME in its tree, with history in
--git-dir and the mount's --metrics-output at --metrics (it waits for the
mount to be at rest, ci/tree-git-test-lib.sh's tree_at_rest, before each
reading). Each bar is printed with its figure per point and per
transaction and `ok` or `MISS`. A miss is a warning (exit status 0), but a
sampled moment of bar 6 that differs is a point that does not hold what the
view showed, and exits 1:

  1. the history the points added (as built: the bytes git holds for the
     objects they added, wherever the engine's roll-ups put them; after a
     repack: a mirror repacked whole) against their changed pieces' bytes, at most 2x plus 8 KiB a point as built, 1.0x plus 8 KiB after
     the repack;
  2. with `--against` the delete run's output, WAL's bar 1 at most 2x it;
  3. a ~20-page transaction's COMMIT round trip, which holds its point,
     p50 and p99 under 50 ms;
  4. that repack (`git repack -adf` under the engine's 64m limits) under
     512 MiB and 60 s;
  5. a thin pack of the last 100 points (`git pack-objects --revs --thin`,
     a stand-in for agentfs-transport's push) at most 1.5x the history they
     added;
  6. every member of 20 sampled moments read through the view byte-identical
     to the head's point read from history, and, with every other row
     deleted, a VACUUM's points at most 1.2x the zlib-compressed database
     (2.5x in WAL mode).

It also prints a member's 4 KiB write round trip and a write with its
fsync, p50 and p99 (no bar). `--figures-only` prints the figures with no
verdict: the 1 GiB and `auto_vacuum=FULL` runs. `--no-vacuum` leaves out the
VACUUM (the 1 GiB run: its rewrite would not fit the job's filesystem).

`power` judges one image of ci/power-loss-trees.sh's `groups` leg, reopened
(recovered) at REV: RETURNED holds the receipts known returned before the
cut, `<KIND> <n>` once a database's n-th COMMIT returned (or, for an
--adopted KIND, once its first file was created). Every writer's point
restores (integrity_check, rows 1..k). A recovery point (`Point by agentfs`)
holds the files as the database left them, and restores once a commit of
that database had returned. Before one had, SQLite may have left a file that
is not yet a database (a new WAL database's first page, synced before any
commit, is zeros after a cut in ext4's unwritten-extent window): a head that
is such a recovery point must then equal the area's files byte for byte
(no call has run since the recovery), and is said in a `power:` line; an
earlier recovery point must restore. For each database:

  - the head (its latest point, a recovery point perhaps) holds every row
    committed before the cut, and a point by a writer (not a recovery
    point) holds the last of them, so the point was durable when its
    COMMIT returned. In `delete` mode at FULL SQLite does not sync the
    `-journal`'s unlink, its commit and the point inside it: the last
    commit may be lost with them, and every row before it is required;
  - once its first file was created, its group is adopted: the recovery
    log says no `tree Unadopted` of it, and where the area holds the
    database the head records it.

It prints `power: ...` lines and exits 1 on any failure.

`power-self-test` runs `power` on planted images, with no device: a recovery
point at the head as SQLite left it with no commit returned passes; the same
point with a commit returned, one differing from the area by a byte, and a
writer's point that does not restore are refused.

It prints the points per logged transaction of each database (a rollback
journal's: 1, but for a close's or a new client's point) and exits 1 on any
failure. The two probes break the reader on purpose and must make it fail:
`alone` restores each database without its `-journal` or `-wal`, `drop`
forgets one point per logged transaction.
"""
import argparse
import functools
import json
import multiprocessing
import os
import random
import resource
import shutil
import sqlite3
import statistics
import subprocess
import sys
import tempfile
import time
import zlib
from pathlib import Path

PIECE = 4096
SUFFIXES = ("", "-journal", "-wal")


# ---------------------------------------------------------------- writers


def connect(path, journal, sync, autocheckpoint):
    con = sqlite3.connect(path, isolation_level=None, timeout=60)
    # synchronous first: a new database's first write is then already at it.
    con.execute(f"PRAGMA synchronous={sync}")
    if journal == "wal" and con.execute("PRAGMA page_count").fetchone()[0] == 0:
        # A new database turned to WAL from rollback mode writes its first
        # page through a -journal, whose unlink is a point; from MEMORY it
        # makes no file, so at OFF its group has no point until a close.
        con.execute("PRAGMA journal_mode=MEMORY")
    mode = con.execute(f"PRAGMA journal_mode={journal}").fetchone()[0]
    if mode != journal:
        raise RuntimeError(f"{path}: journal_mode is {mode}, not {journal}")
    if autocheckpoint:
        con.execute(f"PRAGMA wal_autocheckpoint={autocheckpoint}")
    con.execute("CREATE TABLE IF NOT EXISTS t(n INTEGER PRIMARY KEY, writer TEXT NOT NULL, pad BLOB NOT NULL)")
    return con


def commit_row(con, writer, pad):
    con.execute("BEGIN IMMEDIATE")
    n = con.execute("SELECT coalesce(max(n), 0) + 1 FROM t").fetchone()[0]
    con.execute("INSERT INTO t VALUES (?, ?, ?)", (n, writer, pad))
    con.execute("COMMIT")
    return n


def logged(log, n, writer):
    # One O_APPEND write per row: a line is whole or absent.
    os.write(log, f"{n} {writer}\n".encode())


def writer_main(args, index, inbox, outbox):
    """One writer process: waits for the turn, commits a turn's rows, hands it on.
    The token is the rows left (-1: until an error) or None: stop."""
    name = f"{Path(args.db).stem}-{index}"
    rng = random.Random(f"{args.seed}-{index}")
    log = os.open(args.log, os.O_WRONLY | os.O_APPEND | os.O_CREAT, 0o644)
    con = None
    status = 0
    while True:
        left = inbox.recv() if inbox else (args.rows or -1)
        if left is None or left == 0:
            break
        try:
            if con is None:
                con = connect(args.db, args.journal, args.sync, args.autocheckpoint)
            turn = rng.randint(1, 3) if inbox else (left if left > 0 else 1 << 62)
            if left > 0:
                turn = min(turn, left)
            for _ in range(turn):
                n = commit_row(con, name, os.urandom(args.blob))
                logged(log, n, name)
                if left > 0:
                    left -= 1
        except Exception as e:  # noqa: BLE001: any failure hands the stop on
            print(f"{name}: stopped: {e!r}", file=sys.stderr, flush=True)
            # A kill ends a load of --rows 0 through the mount's errors.
            status = 0 if args.rows == 0 and isinstance(e, (sqlite3.Error, OSError)) else 1
            left = None
        if outbox:
            outbox.send(left)
        if not inbox or left is None or left == 0:
            break
    if con is not None:
        try:
            con.close()
        except sqlite3.Error as e:
            print(f"{name}: close: {e}", file=sys.stderr, flush=True)
    return status


def run_writer(args, index, inbox, outbox):
    sys.exit(writer_main(args, index, inbox, outbox))


def load(args):
    if args.writers == 1:
        return writer_main(args, 0, None, None)
    ctx = multiprocessing.get_context("fork")
    pipes = [ctx.Pipe(duplex=False) for _ in range(args.writers)]
    procs = []
    for i in range(args.writers):
        inbox = pipes[i][0]
        outbox = pipes[(i + 1) % args.writers][1]
        procs.append(ctx.Process(target=run_writer, args=(args, i, inbox, outbox)))
    for p in procs:
        p.start()
    pipes[0][1].send(args.rows or -1)
    for inbox, outbox in pipes:
        inbox.close()
        outbox.close()
    status = 0
    for p in procs:
        p.join()
        status = status or p.exitcode
    return status


# ---------------------------------------------------------------- figures


def quantiles(samples):
    """p50, p99 and the maximum, in ms: a load of few transactions makes few
    points, so a directory's waits may sit above p99 and show only in the max."""
    ordered = sorted(samples)
    at = lambda q: ordered[min(len(ordered) - 1, int(q * len(ordered)))]  # noqa: E731
    return round(at(0.5) * 1000, 3), round(at(0.99) * 1000, 3), round(ordered[-1] * 1000, 3)


def timed(samples, call, *a):
    start = time.monotonic()
    out = call(*a)
    samples.append(time.monotonic() - start)
    return out


def figures(args):
    db_dir = Path(args.db).parent
    other = Path(args.other)
    other.mkdir(parents=True, exist_ok=True)
    load_args = argparse.Namespace(db=args.db, journal="delete", sync="FULL", log=args.log, rows=args.transactions,
                                   autocheckpoint=0, blob=args.blob, seed=args.seed, writers=1)
    ctx = multiprocessing.get_context("fork")
    child = ctx.Process(target=run_writer, args=(load_args, 0, None, None))
    child.start()
    took = {f"{call} {where}": [] for call in ("create", "rename", "unlink") for where in ("db_dir", "other")}
    took["write during a copy"] = []
    held = os.open(other / "figures-written", os.O_CREAT | os.O_WRONLY, 0o644)
    page = os.urandom(4096)
    i = 0
    # Until the load's last transaction has returned: its exit is the event.
    while child.is_alive():
        i += 1
        timed(took["write during a copy"], os.pwrite, held, page, (i % 256) * 4096)
        for where, d in (("db_dir", db_dir), ("other", other)):
            a, b = d / f"figures-{i}", d / f"figures-{i}.moved"
            fd = timed(took[f"create {where}"], os.open, a, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o644)
            os.close(fd)
            timed(took[f"rename {where}"], os.rename, a, b)
            timed(took[f"unlink {where}"], os.unlink, b)
    child.join()
    os.close(held)
    report = {name: dict(zip(("p50_ms", "p99_ms", "max_ms"), quantiles(s)), count=len(s))
              for name, s in took.items() if s}
    for name, figure in report.items():
        print(f"figure: a tracked file's {name}: p50 {figure['p50_ms']} ms, p99 {figure['p99_ms']} ms, "
              f"max {figure['max_ms']} ms ({figure['count']} calls, no bar)", flush=True)
    if args.output:
        Path(args.output).write_text(json.dumps(report, indent=2) + "\n")
    if child.exitcode != 0:
        print(f"the figures' load exited {child.exitcode}", file=sys.stderr)
        return 1
    return 0 if report else 1


# ---------------------------------------------------------------- history


@functools.lru_cache(maxsize=None)
def fanned(path):
    oid = subprocess.run(["git", "hash-object", "--stdin"], input=path.encode(), check=True,
                         capture_output=True).stdout.decode().strip()
    return f"{oid[:2]}/{oid[2:4]}/{path}"


class History:
    def __init__(self, git_dir):
        self.git_dir = git_dir
        self.batch = subprocess.Popen(["git", "--git-dir", git_dir, "cat-file", "--batch"],
                                      stdin=subprocess.PIPE, stdout=subprocess.PIPE)

    def git(self, *a):
        return subprocess.run(["git", "--git-dir", self.git_dir, *a], check=True,
                              capture_output=True).stdout.decode()

    def object(self, name):
        """An object's bytes, or None where there is none."""
        self.batch.stdin.write(name.encode() + b"\n")
        self.batch.stdin.flush()
        header = self.batch.stdout.readline().decode().split()
        if header[-1] == "missing":
            return None
        size = int(header[2])
        data = self.batch.stdout.read(size)
        self.batch.stdout.read(1)
        return data

    def member(self, commit, path):
        """Member `path`'s bytes at `commit` from its pieces alone, or None."""
        leaf = self.object(f"{commit}:lines/{fanned(path)}")
        if leaf is None:
            return None
        kept = json.loads(leaf)[3]["pieces"]
        assert kept["piece"] == PIECE, kept
        length = kept["length"]
        folder = f"pieces/{fanned(path)}/"
        listed = self.git("ls-tree", "-r", "-z", commit, "--", folder).split("\0")
        pieces = []
        for line in filter(None, listed):
            info, name = line.split("\t", 1)
            index = int(name[len(folder):].replace("/", ""), 16)
            pieces.append((index, info.split()[2]))
        pieces.sort()
        if [i for i, _ in pieces] != list(range(-(-length // PIECE))):
            raise Failure(f"{commit[:12]} {path}: pieces {[i for i, _ in pieces][:8]}... for length {length}")
        data = b"".join(self.object(oid) for _, oid in pieces)
        return data[:length]


class Failure(Exception):
    pass


def rows_at(scratch, files, probe):
    """Restores one database's members into `scratch` and returns its rows'
    writers in order, after integrity_check; [] for an empty database."""
    shutil.rmtree(scratch, ignore_errors=True)
    scratch.mkdir(parents=True)
    for suffix, data in files.items():
        if probe == "alone" and suffix:
            continue
        (scratch / f"db{suffix}").write_bytes(data)
    con = sqlite3.connect(scratch / "db", isolation_level=None)
    try:
        verdict = con.execute("PRAGMA integrity_check").fetchall()
        if verdict != [("ok",)]:
            raise Failure(f"integrity_check: {verdict[:3]}")
        if not con.execute("SELECT 1 FROM sqlite_master WHERE name = 't'").fetchone():
            return []
        rows = con.execute("SELECT n, writer FROM t ORDER BY n").fetchall()
    finally:
        con.close()
    if [n for n, _ in rows] != list(range(1, len(rows) + 1)):
        raise Failure(f"rows are not 1..{len(rows)}")
    return [w for _, w in rows]


def check(args):
    history = History(args.git_dir)
    dbs = {}
    for spec in args.db:
        label, _, rest = spec.partition("=")
        path, _, sync = rest.rpartition(":")
        dbs[label] = {"path": path, "sync": sync, "names": [fanned(path + s) for s in SUFFIXES]}
    logs = {label: {} for label in dbs}
    for log in sorted(Path(args.receipts).glob("*.log")):
        label, _, phase = log.stem.rpartition(".")
        if label in logs:
            logs[label][int(phase)] = [(int(n), w) for n, w in (line.split() for line in log.read_text().splitlines())]
    failures = []

    def fail(message):
        print(f"FAIL: {message}", flush=True)
        failures.append(message)

    commits = history.git("log", "--reverse", "--format=%H%x00%P%x00%s%x00%(trailers:key=Agentfs-Writer,valueonly,separator=%x01)",
                          args.rev).strip("\n").split("\n")
    points = []  # (sha, writer, {label: (last row, rows' writers)}, {label: changed})
    scratch = Path(tempfile.mkdtemp(prefix="trees-groups-"))
    try:
        for entry in commits:
            sha, parents, subject, writers = entry.split("\0")
            if not subject.startswith("Point by "):
                continue
            by = subject[len("Point by "):]
            named = [w for w in writers.strip().split("\x01") if w]
            if named != [by]:
                fail(f"{sha[:12]}: subject names {by!r}, Agentfs-Writer {named}")
            changed = history.git("diff-tree", "-r", "--name-only", "--no-commit-id", *(parents.split()[:1] or ["--root"]),
                                  sha).split("\n")
            held = {}
            touched = {}
            for label, db in dbs.items():
                files = {}
                for suffix in SUFFIXES:
                    try:
                        data = history.member(sha, db["path"] + suffix)
                    except Failure as e:
                        fail(str(e))
                        data = None
                    if data is not None:
                        files[suffix] = data
                touched[label] = any(c == "lines/" + n or c.startswith("pieces/" + n + "/")
                                     for c in changed for n in db["names"])
                if "" not in files:
                    continue
                try:
                    held[label] = rows_at(scratch / label, files, args.probe)
                except (Failure, sqlite3.Error) as e:
                    fail(f"{sha[:12]} ({subject}): {db['path']} restored: {e}")
            points.append((sha, by, held, touched))
        print(f"{len(points)} points restored", flush=True)

        for label, db in dbs.items():
            own = [(sha, by, len(held[label])) for sha, by, held, touched in points if touched[label] and label in held]
            if args.probe == "drop":
                seen, kept = set(), []
                for p in own:
                    if p[2] in seen:
                        kept.append(p)
                    seen.add(p[2])
                own = kept
            last_rows = {k for _, _, k in own}
            rows = [r for phase in sorted(logs[label]) for r in logs[label][phase]]
            commits_logged = len(rows)
            if db["sync"] == "FULL":
                missed = [n for n, _ in rows if n not in last_rows]
                if missed:
                    fail(f"{db['path']}: {len(missed)} logged commits are no point's last row: {missed[:10]}")
                turns = [a for (a, wa), (_, wb) in zip(rows, rows[1:]) if wa != wb]
                if len({w for _, w in rows}) > 1:
                    late = [n for n in turns if n not in last_rows]
                    if late:
                        fail(f"{db['path']}: turns started with no point after row {late[:10]}")
                    print(f"{db['path']}: {len(turns)} turns, each after a point", flush=True)
            by_writer = [p for p in own if p[1] != "agentfs"]
            ratio = len(by_writer) / commits_logged if commits_logged else 0
            per = {}
            for _, _, k in by_writer:
                per[k] = per.get(k, 0) + 1
            spread = sorted(per.get(n, 0) for n, _ in rows) or [0]
            print(f"points per transaction: {db['path']} ({db['sync']}): {ratio:.2f} "
                  f"({len(by_writer)} writers' points, {commits_logged} logged transactions; "
                  f"median {statistics.median(spread)}, max {spread[-1]})", flush=True)
            first = next((by for _, by, _ in own), None)
            if 1 in logs[label] and db["sync"] == "OFF" and first != "agentfs":
                fail(f"{db['path']}: its group's first point is by {first}, not a recovery point")

        for spec in args.recovered:
            phase, _, rev = spec.partition("=")
            phase = int(phase)
            before = history.git("log", "--format=%H %s", rev).splitlines()
            recovery = [line for line in before if line[41:] == "Point by agentfs"]
            if not recovery:
                fail(f"phase {phase}: no recovery point at {rev[:12]}")
            for label, db in dbs.items():
                logged_rows = [n for p, rows in logs[label].items() if p <= phase for n, _ in rows]
                if not logged_rows:
                    continue
                files = {s: d for s in SUFFIXES if (d := history.member(rev, db["path"] + s)) is not None}
                try:
                    held = rows_at(scratch / label, files, args.probe) if "" in files else []
                except (Failure, sqlite3.Error) as e:
                    fail(f"phase {phase}: {db['path']} at the recovery: {e}")
                    continue
                if len(held) < max(logged_rows):
                    fail(f"phase {phase}: {db['path']}'s recovery holds rows 1..{len(held)}, "
                         f"{max(logged_rows)} were logged before the kill")
                else:
                    print(f"phase {phase}: {db['path']}'s recovery holds rows 1..{len(held)}, "
                          f"every one of the {len(logged_rows)} logged ({max(logged_rows)} the last)", flush=True)
    finally:
        shutil.rmtree(scratch, ignore_errors=True)
    if failures:
        print(f"{len(failures)} failures", flush=True)
        return 1
    print("every point restores and every logged commit is a point's last row", flush=True)
    return 0


# ---------------------------------------------------------------- power


def power(args):
    history = History(args.git_dir)
    returned = {}
    for line in Path(args.returned).read_text().splitlines():
        kind, _, n = line.partition(" ")
        if n:
            returned[kind] = max(returned.get(kind, 0), int(n))
    adopted = dict(spec.split("=", 1) for spec in args.adopted)
    dbs = {}
    for spec in args.db:
        kind, _, rest = spec.partition("=")
        path, journal, sync = rest.rsplit(":", 2)
        dbs[kind] = {"path": path, "journal": journal, "sync": sync, "names": [fanned(path + s) for s in SUFFIXES]}
    failures = []

    def fail(message):
        print(f"FAIL: {message}", flush=True)
        failures.append(message)

    commits = history.git("log", "--reverse", "--format=%H%x00%s", args.rev).strip("\n").split("\n")
    scratch = Path(tempfile.mkdtemp(prefix="trees-groups-power-"))

    head = history.git("rev-parse", args.rev).strip()
    head_subject = history.git("log", "-1", "--format=%s", head).strip()

    def as_left(kind, files):
        """Whether the head's members of `kind` are the area's files byte for byte."""
        for suffix in SUFFIXES:
            name = Path(args.area) / (dbs[kind]["path"] + suffix)
            if files.get(suffix) != (name.read_bytes() if name.exists() else None):
                return False
        return True

    judged = {}

    def restored(sha, kind, what):
        """The database's rows at `sha`, None where it holds no database."""
        if (sha, kind) in judged:
            return judged[sha, kind]
        judged[sha, kind] = None
        files = {}
        for suffix in SUFFIXES:
            try:
                data = history.member(sha, dbs[kind]["path"] + suffix)
            except Failure as e:
                fail(f"{what}: {e}")
                return None
            if data is not None:
                files[suffix] = data
        if "" not in files:
            return None
        try:
            judged[sha, kind] = len(rows_at(scratch / kind, files, None))
        except (Failure, sqlite3.Error) as e:
            # A recovery point holds the files as the database left them. With
            # no commit of it returned before the cut, SQLite may have left a
            # file that is not yet a database (a new WAL database's first page,
            # synced before any commit, read back as zeros after the cut). At
            # the head, with no call since the recovery, the area holds those
            # files: the point must equal them.
            if (sha == head and head_subject == "Point by agentfs" and returned.get(kind, 0) == 0
                    and as_left(kind, files)):
                print(f"power: {dbs[kind]['path']}: recovery point as SQLite left it, not a database "
                      f"(no commit returned): {e}", flush=True)
            else:
                fail(f"{what}: {dbs[kind]['path']} restored: {e}")
        return judged[sha, kind]

    try:
        by_writer = {kind: 0 for kind in dbs}
        points = 0
        for entry in filter(None, commits):
            sha, subject = entry.split("\0")
            if not subject.startswith("Point by "):
                continue
            points += 1
            for kind in dbs:
                rows = restored(sha, kind, f"{sha[:12]} ({subject})")
                if rows is not None and subject != "Point by agentfs":
                    by_writer[kind] = max(by_writer[kind], rows)
        log = Path(args.recovery_log).read_text()
        for kind, db in dbs.items():
            committed = returned.get(kind, 0)
            # SQLite's own FULL in rollback mode: the last commit's unlink is not synced.
            required = max(committed - 1, 0) if (db["journal"], db["sync"]) == ("delete", "FULL") else committed
            held = restored(head, kind, f"the head {head[:12]}") or 0
            if held < required:
                fail(f"{db['path']}: the head holds rows 1..{held}, {committed} commits returned, {required} required")
            if by_writer[kind] < required:
                fail(f"{db['path']}: writers' points hold rows 1..{by_writer[kind]}, {required} required")
            first = next((k for k, path in adopted.items() if path == db["path"]), kind)
            if returned.get(first, 0) > 0:
                said = [line for line in log.splitlines() if "tree Unadopted" in line and f"path={db['path']}" in line]
                if said:
                    fail(f"{db['path']}: not adopted after its first file: {said[0]}")
                if (Path(args.area) / db["path"]).exists() and history.object(f"{head}:lines/{db['names'][0]}") is None:
                    fail(f"{db['path']}: in the area, not recorded at the head")
            print(f"power: {db['path']} ({db['journal']}, {db['sync']}): {committed} commits returned; the head "
                  f"holds rows 1..{held}, writers' points 1..{by_writer[kind]}", flush=True)
        print(f"power: {points} points judged", flush=True)
    finally:
        shutil.rmtree(scratch, ignore_errors=True)
    return 1 if failures else 0


def power_self_test(args):
    """`power` on planted images, with no device: a recovery point that is not
    a database passes only as the area's files with no commit returned."""
    import contextlib
    import io
    zeros = bytes(PIECE)
    cases = [
        # (what, point's subject, returned, w.db at the point, w.db in the area, a FAIL must say)
        ("a recovery point as SQLite left it, no commit returned", "Point by agentfs", "", zeros, zeros, None),
        ("a recovery point that is not a database, GW 1 returned", "Point by agentfs", "GW 1\n", zeros, zeros,
         "restored: file is not a database"),
        ("a recovery point one byte off the area", "Point by agentfs", "", zeros, b"\1" + zeros[1:],
         "restored: file is not a database"),
        ("a writer's point that is not a database, no commit returned", "Point by GW", "", zeros, zeros,
         "restored: file is not a database"),
        ("a writer's point that is not a database, GW 1 returned", "Point by GW", "GW 1\n", zeros, zeros,
         "restored: file is not a database"),
    ]
    refused = accepted = 0
    for what, subject, returned, point, area, why in cases:
        with tempfile.TemporaryDirectory(prefix="trees-groups-power-self-test-") as tmp:
            tmp = Path(tmp)
            tree, git_dir = tmp / "tree", tmp / "history.git"
            leaf = tree / "lines" / fanned("w.db")
            leaf.parent.mkdir(parents=True)
            leaf.write_text(json.dumps([None, None, None, {"pieces": {"piece": PIECE, "length": len(point)}}]))
            for i in range(-(-len(point) // PIECE)):
                piece = tree / "pieces" / fanned("w.db") / f"{i:08x}"
                piece.parent.mkdir(parents=True, exist_ok=True)
                piece.write_bytes(point[i * PIECE:(i + 1) * PIECE])
            git = ["git", "--git-dir", str(git_dir), "--work-tree", str(tree), "-c", "user.name=t",
                   "-c", "user.email=t@t", "-c", "commit.gpgsign=false"]
            subprocess.run(["git", "init", "-q", "--bare", str(git_dir)], check=True)
            subprocess.run([*git, "add", "-A"], check=True)
            subprocess.run([*git, "commit", "-q", "-m", subject], check=True)
            subprocess.run([*git, "branch", "root"], check=True)
            (tmp / "area").mkdir()
            (tmp / "area" / "w.db").write_bytes(area)
            (tmp / "returned").write_text(returned)
            (tmp / "recovery.log").write_text("")
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                status = power(argparse.Namespace(
                    git_dir=str(git_dir), rev="root", area=str(tmp / "area"),
                    recovery_log=str(tmp / "recovery.log"), returned=str(tmp / "returned"),
                    db=["GW=w.db:wal:FULL"], adopted=[]))
            said = out.getvalue()
        failed = [line for line in said.splitlines() if line.startswith("FAIL")]
        if why is None and status == 0:
            accepted += 1
            print(f"power self-test: {what}: accepted", flush=True)
        elif why is not None and status == 1 and any(why in line for line in failed):
            refused += 1
            print(f"power self-test: {what}: refused ({failed[0]})", flush=True)
        else:
            print(f"power self-test: {what}: exit {status}, expected {'a FAIL: ' + why if why else 'a pass'}",
                  flush=True)
            print(said, end="", flush=True)
            return 1
    print(f"power self-test: {accepted} images accepted, {refused} planted images refused", flush=True)
    return 0


# ---------------------------------------------------------------- bars

KIB = 1024
MIB = 1024 * KIB
# The engine's limits for git's own packing (docs/performance.md, "Database
# groups, bars"): what a repack of a volume's history may hold in memory.
REPACK_LIMITS = ("-c", "pack.windowMemory=64m", "-c", "pack.deltaCacheSize=16m",
                 "-c", "core.bigFileThreshold=64m", "-c", "core.packedGitLimit=128m")
ROW = 3500  # bytes a row's payload: about one 4 KiB page
FILL = 1024  # rows a fill transaction: 4 MiB
CHANGED = 18  # rows a measured transaction updates: about 20 pages with its b-tree's
SAMPLES = 20


def at_rest(metrics, windows=10):
    """tree_at_rest, given up to `windows` of its 60 s: a 1 GiB fill's
    history takes longer than one to build."""
    lib = Path(__file__).resolve().parent / "tree-git-test-lib.sh"
    for _ in range(windows - 1):
        if subprocess.run(["bash", "-c", '. "$1" && tree_at_rest "$2"', "_", str(lib), metrics]).returncode == 0:
            return
    subprocess.run(["bash", "-c", '. "$1" && tree_at_rest "$2"', "_", str(lib), metrics], check=True)


def object_bytes(git_dir):
    """The bytes history holds as built: loose objects and packs."""
    counts = dict(line.split(": ") for line in History(git_dir).git("count-objects", "-v").splitlines())
    return (int(counts["size"]) + int(counts["size-pack"])) * KIB


def point_commits(history, rev_range):
    return [line.split(" ", 1)[0] for line in history.git("log", "--format=%H %s", rev_range).splitlines()
            if line.split(" ", 1)[1].startswith("Point by ")]


def changed_piece_bytes(history, rev_range):
    """Every changed piece's bytes, summed over the points of `rev_range`."""
    raw = history.git("log", "--raw", "-z", "--no-abbrev", "--format=", "--first-parent", rev_range, "--", "pieces/")
    new = []
    fields = raw.split("\0")
    i = 0
    while i < len(fields):
        if fields[i].startswith(":"):
            parts = fields[i][1:].split()
            if parts[4][0] in "AM":
                new.append(parts[3])
            i += 2
        else:
            i += 1
    if not new:
        return 0
    out = subprocess.run(["git", "--git-dir", history.git_dir, "cat-file", "--batch-check=%(objectsize)"],
                         input="\n".join(new).encode(), check=True, capture_output=True).stdout.decode()
    return sum(int(n) for n in out.split())


def disk_bytes(history, rev_range):
    """The bytes git holds for the objects `rev_range` added, as built."""
    objects = history.git("rev-list", "--objects", *rev_range.split()).split("\n")
    oids = "\n".join(o.split(" ", 1)[0] for o in objects if o)
    out = subprocess.run(["git", "--git-dir", history.git_dir, "cat-file", "--batch-check=%(objectsize:disk)"],
                         input=oids.encode(), check=True, capture_output=True).stdout.decode()
    return sum(int(n) for n in out.split())


def repacked(git_dir, scratch):
    """A mirror of `git_dir` repacked whole under the engine's limits: its
    bytes, the repack's seconds and its peak resident memory.

    The mirror is fetched, not copied: agentfs is running and may repack
    `git_dir`, and a local clone copies its objects directory file by file,
    so a pack replaced mid-copy fails it. `--no-local` makes upload-pack read
    the refs once and send the objects they reach, a consistent snapshot.
    Objects no ref reaches are not sent, so the bytes are the refs' history
    only (a copy kept any loose unreachable object through the repack)."""
    mirror = Path(scratch) / "mirror.git"
    shutil.rmtree(mirror, ignore_errors=True)
    subprocess.run(["git", "clone", "-q", "--mirror", "--no-local", git_dir, str(mirror)], check=True)
    start = time.monotonic()
    subprocess.run(["git", "--git-dir", str(mirror), *REPACK_LIMITS, "repack", "-adfq"], check=True)
    took = time.monotonic() - start
    # The largest child's so far: the repack, unless an earlier one was larger.
    peak = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss * KIB
    size = object_bytes(str(mirror))
    shutil.rmtree(mirror, ignore_errors=True)
    return size, took, peak


def members_identical(history, view_db, name):
    """Every recorded member read through the view equals the head's point."""
    head = history.git("rev-parse", "root").strip()
    for suffix in SUFFIXES:
        path = Path(view_db + suffix)
        through = path.read_bytes() if path.exists() else None
        recorded = history.member(head, name + suffix)
        if through != recorded:
            return f"{name}{suffix}: {len(through or b'')} bytes through the view, {len(recorded or b'')} at {head[:12]}"
    return None


def bars(args):
    rng = random.Random(args.seed)
    history = History(args.git_dir)
    con = sqlite3.connect(args.db, isolation_level=None, timeout=60)
    con.execute("PRAGMA page_size=4096")
    if args.auto_vacuum:
        con.execute(f"PRAGMA auto_vacuum={args.auto_vacuum}")
    con.execute("PRAGMA synchronous=FULL")
    mode = con.execute(f"PRAGMA journal_mode={args.journal}").fetchone()[0]
    if mode != args.journal:
        raise RuntimeError(f"journal_mode is {mode}, not {args.journal}")
    con.execute("CREATE TABLE IF NOT EXISTS t(n INTEGER PRIMARY KEY, pad BLOB NOT NULL)")
    rows = max(args.size // 4096, CHANGED)
    start = time.monotonic()
    for first in range(1, rows + 1, FILL):
        con.execute("BEGIN IMMEDIATE")
        con.executemany("INSERT INTO t VALUES (?, ?)",
                        ((n, os.urandom(ROW)) for n in range(first, min(first + FILL, rows + 1))))
        con.execute("COMMIT")
    filled = time.monotonic() - start
    at_rest(args.metrics)
    base = history.git("rev-parse", "root").strip()
    scratch = Path(tempfile.mkdtemp(prefix="trees-groups-bars-"))
    report = {"journal": args.journal, "bytes": rows * 4096, "fill_s": round(filled, 1)}
    failures = []
    try:
        packed0 = repacked(args.git_dir, scratch)[0] if not args.figures_only else 0
        commits = []
        sampled = []
        every = max(args.points // SAMPLES, 1)
        for i in range(1, args.points + 1):
            changed = rng.sample(range(1, rows + 1), CHANGED)
            t0 = time.monotonic()
            con.execute("BEGIN IMMEDIATE")
            con.executemany("UPDATE t SET pad = ? WHERE n = ?", ((os.urandom(ROW), n) for n in changed))
            con.execute("COMMIT")
            commits.append(time.monotonic() - t0)
            if i % every == 0:
                at_rest(args.metrics)
                differs = members_identical(history, args.db, args.name)
                sampled.append(differs)
                if differs:
                    failures.append(f"bar 6: {differs}")
        at_rest(args.metrics)
        head = history.git("rev-parse", "root").strip()
        span = f"{base}..{head}"
        points = point_commits(history, span)
        changed = changed_piece_bytes(history, span)
        n = max(len(points), 1)
        per_tx = len(points) / args.points
        added = disk_bytes(history, f"{head} ^{base}")
        report.update(points=len(points), transactions=args.points, points_per_transaction=round(per_tx, 3),
                      changed_piece_bytes_per_point=changed // n, built_bytes_per_point=added // n)
        p50, p99, worst = quantiles(commits)
        report.update(commit_p50_ms=p50, commit_p99_ms=p99, commit_max_ms=worst)
        if not args.figures_only:
            packed1, repack_s, repack_rss = repacked(args.git_dir, scratch)
            report.update(repacked_bytes_per_point=(packed1 - packed0) // n, repack_s=round(repack_s, 1),
                          repack_rss_mib=repack_rss // MIB)
            last = min(100, len(points))
            if last:
                thin = subprocess.run(["git", "--git-dir", args.git_dir, "pack-objects", "--revs", "--thin",
                                       "--stdout", "-q"], input=f"{head}\n^{points[last - 1]}~1\n".encode(),
                                      check=True, capture_output=True).stdout
                report.update(push_last_points=last, push_bytes=len(thin),
                              push_added_bytes=disk_bytes(history, f"{head} ^{points[last - 1]}~1"))
        # A member's own round trips: a 4 KiB write, and a write with its fsync.
        rt = Path(args.db).with_name("round-trip.db")
        fd = os.open(rt, os.O_CREAT | os.O_RDWR, 0o644)
        writes, synced = [], []
        page = os.urandom(4096)
        for i in range(1000):
            timed(writes, os.pwrite, fd, page, rng.randrange(1024) * 4096)
        for i in range(100):
            t0 = time.monotonic()
            os.pwrite(fd, page, rng.randrange(1024) * 4096)
            os.fsync(fd)
            synced.append(time.monotonic() - t0)
        os.close(fd)
        report.update(member_write_p50_ms=quantiles(writes)[0], member_write_p99_ms=quantiles(writes)[1],
                      member_fsync_p50_ms=quantiles(synced)[0], member_fsync_p99_ms=quantiles(synced)[1])
        # A VACUUM's points against the database compressed: every other
        # row deleted first, so it moves half the pages.
        if not args.no_vacuum:
            con.execute("DELETE FROM t WHERE n % 2 = 0")
            at_rest(args.metrics)
            before_vacuum = history.git("rev-parse", "root").strip()
            con.execute("VACUUM")
            at_rest(args.metrics)
            compressed = len(zlib.compress(Path(args.db).read_bytes()))
            report.update(vacuum_bytes=disk_bytes(history, f"root ^{before_vacuum}"),
                          vacuum_compressed_bytes=compressed)
    finally:
        con.close()
        shutil.rmtree(scratch, ignore_errors=True)

    def bar(number, figure, limit, holds):
        verdict = "" if args.figures_only else (" ok" if holds else " MISS")
        print(f"bar {number}: {figure} ({limit}){verdict}", flush=True)
        if not holds and not args.figures_only:
            report.setdefault("missed", []).append(number)

    label = f"{args.journal}, {report['bytes'] // MIB} MiB" + (f", auto_vacuum={args.auto_vacuum}" if args.auto_vacuum else "")
    print(f"bars ({label}): {report['points']} points for {args.points} transactions "
          f"({report['points_per_transaction']} a transaction), filled in {report['fill_s']} s", flush=True)
    changed_pp, built_pp = report["changed_piece_bytes_per_point"], report["built_bytes_per_point"]
    bar(1, f"as built {built_pp} bytes a point, {round(built_pp * per_tx)} a transaction, "
           f"for {changed_pp} changed piece bytes a point", "at most 2x plus 8 KiB a point",
        built_pp <= 2 * changed_pp + 8 * KIB)
    if "repacked_bytes_per_point" in report:
        rp = report["repacked_bytes_per_point"]
        bar(1, f"after a repack {rp} bytes a point, {round(rp * per_tx)} a transaction",
            "at most 1.0x plus 8 KiB a point", rp <= changed_pp + 8 * KIB)
    if args.against:
        theirs = json.loads(Path(args.against).read_text())
        bar(2, f"{built_pp} bytes a point as built, {theirs['built_bytes_per_point']} in delete mode",
            "at most 2x bar 1", built_pp <= 2 * max(theirs["built_bytes_per_point"], 1))
    bar(3, f"a {CHANGED}-row transaction's COMMIT p50 {report['commit_p50_ms']} ms, p99 {report['commit_p99_ms']} ms, "
           f"max {report['commit_max_ms']} ms", "under 50 ms", report["commit_p99_ms"] < 50)
    if "repack_s" in report:
        bar(4, f"a full repack {report['repack_s']} s, {report['repack_rss_mib']} MiB resident",
            "under 60 s and 512 MiB", report["repack_s"] < 60 and report["repack_rss_mib"] < 512)
    if "push_bytes" in report:
        bar(5, f"the last {report['push_last_points']} points' thin pack {report['push_bytes']} bytes, "
               f"{report['push_added_bytes']} added", "at most 1.5x",
            report["push_bytes"] <= 1.5 * report["push_added_bytes"])
    identical = sum(1 for d in sampled if d is None)
    bar(6, f"{identical} of {len(sampled)} sampled moments byte-identical through the reader", "every one",
        identical == len(sampled))
    vacuum_limit = 2.5 if args.journal == "wal" else 1.2
    if "vacuum_bytes" in report:
        bar(6, f"a VACUUM's points {report['vacuum_bytes']} bytes, the database compressed "
               f"{report['vacuum_compressed_bytes']}", f"at most {vacuum_limit}x",
            report["vacuum_bytes"] <= vacuum_limit * report["vacuum_compressed_bytes"])
    print(f"figure: a member's 4 KiB write p50 {report['member_write_p50_ms']} ms, p99 "
          f"{report['member_write_p99_ms']} ms; with its fsync p50 {report['member_fsync_p50_ms']} ms, p99 "
          f"{report['member_fsync_p99_ms']} ms (no bar)", flush=True)
    if args.output:
        Path(args.output).write_text(json.dumps(report, indent=2) + "\n")
    for f in failures:
        print(f"FAIL: {f}", flush=True)
    # A sampled moment that differs is a point that does not hold what the
    # view showed: a failure, not a missed bar.
    return 1 if failures else 0


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    p = sub.add_parser("load")
    p.add_argument("--db", required=True)
    p.add_argument("--journal", choices=["delete", "wal"], required=True)
    p.add_argument("--sync", choices=["FULL", "OFF"], required=True)
    p.add_argument("--log", required=True)
    p.add_argument("--writers", type=int, default=1)
    p.add_argument("--rows", type=int, default=0)
    p.add_argument("--autocheckpoint", type=int, default=0)
    p.add_argument("--blob", type=int, default=64)
    p.add_argument("--seed", default="0")
    p = sub.add_parser("figures")
    p.add_argument("--db", required=True)
    p.add_argument("--other", required=True)
    p.add_argument("--log", required=True)
    p.add_argument("--transactions", type=int, required=True)
    p.add_argument("--blob", type=int, required=True)
    p.add_argument("--seed", default="0")
    p.add_argument("--output")
    p = sub.add_parser("check")
    p.add_argument("--git-dir", required=True)
    p.add_argument("--rev", default="root")
    p.add_argument("--receipts", required=True)
    p.add_argument("--db", action="append", required=True)
    p.add_argument("--recovered", action="append", default=[])
    p.add_argument("--probe", choices=["alone", "drop"])
    p = sub.add_parser("bars")
    p.add_argument("--db", required=True)
    p.add_argument("--name", required=True)
    p.add_argument("--journal", choices=["delete", "wal"], required=True)
    p.add_argument("--git-dir", required=True)
    p.add_argument("--metrics", required=True)
    p.add_argument("--size", type=int, default=100 * MIB)
    p.add_argument("--points", type=int, default=1000)
    p.add_argument("--auto-vacuum", choices=["FULL"])
    p.add_argument("--no-vacuum", action="store_true")
    p.add_argument("--against")
    p.add_argument("--figures-only", action="store_true")
    p.add_argument("--output")
    p.add_argument("--seed", default="0")
    p = sub.add_parser("power")
    p.add_argument("--git-dir", required=True)
    p.add_argument("--rev", default="root")
    p.add_argument("--area", required=True)
    p.add_argument("--recovery-log", required=True)
    p.add_argument("--returned", required=True)
    p.add_argument("--db", action="append", required=True)
    p.add_argument("--adopted", action="append", default=[])
    sub.add_parser("power-self-test")
    args = parser.parse_args()
    return {"load": load, "figures": figures, "check": check, "bars": bars, "power": power,
            "power-self-test": power_self_test}[args.command](args)


if __name__ == "__main__":
    sys.exit(main())
