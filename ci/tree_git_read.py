#!/usr/bin/env python3
"""Read workload bytes from an immutable published tree commit.

The one CI reader of a tree commit's format (docs/trees.md, "What a commit
holds"); ci/tree-git-test-lib.sh's `tree_git_file` is its shell twin."""
import hashlib
import re
import subprocess
import time

# Every envelope (`envelope-2`, `-3` where a tree holds a member, `-4` where
# it holds a keyed entry) keeps a file's bytes at the same places.
ENVELOPE = re.compile(rb"Agentfs-Format: envelope-[0-9]+")


def key(name):
    """`git hash-object --stdin` of the name."""
    data = name.encode()
    return hashlib.sha1(b"blob %d\0" % len(data) + data).hexdigest()


def fanned(name):
    """`<aa>/<bb>/<name>`: where a commit keeps a file (docs/trees.md), `aa` and
    `bb` hex digits 1-2 and 3-4 of `git hash-object --stdin` of the name."""
    hexa = key(name)
    return f"{hexa[:2]}/{hexa[2:4]}/{name}"


def keyed(name):
    """`<aa>/<bb>/<key>`: where a commit keeps a file whose path git refuses
    (a nested repository's own files), under its path's whole key."""
    hexa = key(name)
    return f"{hexa[:2]}/{hexa[2:4]}/{hexa}"


def is_envelope(message):
    """Whether a commit message (bytes) says one of the envelope formats."""
    return any(ENVELOPE.fullmatch(line) for line in message.splitlines())


def entry(repo, commit, path):
    """Where the commit keeps the file `path`'s bytes: `files/<aa>/<bb>/<path>`,
    or `keyed-files/<aa>/<bb>/<key>` when its leaf is keyed (a path is held
    one way only), in any envelope; the path itself in a legacy root."""
    def git(*args):
        return subprocess.run(["git", "--git-dir=" + str(repo), *args],
                              stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
    message = git("show", "-s", "--format=%B", commit)
    message.check_returncode()
    if not is_envelope(message.stdout):
        return path
    if git("cat-file", "-e", f"{commit}:keyed-lines/{keyed(path)}").returncode == 0:
        return "keyed-files/" + keyed(path)
    return "files/" + fanned(path)


def read_once(repo, ref, path):
    def git(*args):
        return subprocess.check_output(["git", "--git-dir=" + str(repo), *args],
                                       stderr=subprocess.DEVNULL)
    commit = git("rev-parse", ref).strip().decode("ascii")
    return git("show", commit + ":" + entry(repo, commit, path))


def read(repo, ref, path, want=None, timeout=60.0):
    """The bytes of `path` at `ref`. History is built behind the calls
    (docs/trees.md), so with `want` this reads again until it holds `want` or
    `timeout` seconds pass, and returns the last read."""
    deadline = time.monotonic() + timeout
    while True:
        try:
            got = read_once(repo, ref, path)
        except subprocess.CalledProcessError:
            got = None
        if want is None or got == want or time.monotonic() >= deadline:
            if got is None:
                return read_once(repo, ref, path)
            return got
        time.sleep(0.1)
