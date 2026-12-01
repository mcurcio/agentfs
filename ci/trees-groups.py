#!/usr/bin/env python3
"""SQLite through a tree view, and its points read back from history (docs/trees.md,
"Members and points"). ci/e2e-trees-groups.sh runs it; standard library only.

    trees-groups.py load --db PATH --journal delete|wal --sync FULL|OFF --log FILE
                         [--writers N] [--rows N] [--autocheckpoint N] [--blob BYTES] [--seed S]
    trees-groups.py figures --db PATH --other DIR --log FILE --transactions N --blob BYTES
    trees-groups.py check --git-dir DIR [--rev REV] --receipts DIR --db LABEL=PATH:SYNC...
                          [--recovered PHASE=REV]... [--probe alone|drop]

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
import shutil
import sqlite3
import statistics
import subprocess
import sys
import tempfile
import time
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
    args = parser.parse_args()
    return {"load": load, "figures": figures, "check": check}[args.command](args)


if __name__ == "__main__":
    sys.exit(main())
