# Runbook: restoring a nested repository from history

A tree volume records a git repository nested in it as it is written, its
`.git` included ([trees](../trees.md#nested-repositories)). Each history
commit holds the repository as it stood after one of git's calls: a clone,
a commit, a `git gc`. This runbook brings a repository back by laying it
out from a history commit with `git` alone, into a fresh directory, and
checking it with `git fsck`, with the volume mounted. `agentfs revert`
refuses a commit that changes a nested repository's objects or locks
([recovery](recovery-and-undo.md)).

The same procedure reads any tree file out of history; what is particular
to a nested repository is that git refuses to hold a path named `.git` in a
tree, so its git directory's files are **keyed entries**
([what a commit holds](../trees.md#what-a-commit-holds)):

| Entry | Holds |
|---|---|
| `files/<aa>/<bb>/<path>` | a file git accepts the path of (the repository's working files), in git's own mode |
| `keyed-files/<aa>/<bb>/<key>` | the bytes of a file under a `.git` (a link's: its target) |
| `keyed-lines/<aa>/<bb>/<key>` | JSON `{"path": <path>, "leaf": [identity, value, meta, ...]}`: the file's path, and its kind and mode in `meta` |
| `dirs/<aa>/<bb>/<key>` | JSON `{"path": <path>, "kind": "dir", "mode": ..., ...}` of one directory |

`key` is the whole `git hash-object --stdin` of the path, and `aa` and
`bb` its first four hex digits. Throughout:

```sh
H=/path/to/history.git        # the history: <state>/history.git, or a fetch from a remote (below)
VOL=demo                      # the volume's name
REPO=skills/web               # the nested repository's path in the tree
MOUNT=/data                   # where the workload sees the tree (step 5)
```

Needs `git`, `jq` and `tar`.

## 1. Get the history

On the node, the volume's own history is `<state>/history.git`, its root
the branch `root`: read it in place (nothing below writes to it). From a
remote, fetch the volume's prefix into an empty repository
([remotes](../remotes.md#the-layout-on-a-remote)):

```sh
git init -q --bare /tmp/history.git && H=/tmp/history.git
git --git-dir "$H" fetch <remote-url> "refs/agentfs/$VOL/v0/root:refs/heads/root"
```

## 2. Find the commit

Every change to a file is a commit, so a repository's `HEAD` or branch
changes at each of git's commits and checkouts. List the commits that
changed the branch `main` of the nested repository, newest first:

```sh
p="$REPO/.git/refs/heads/main"
k=$(printf %s "$p" | git hash-object --stdin)
d=$(printf %s "$k" | sed 's#^\(..\)\(..\).*#\1/\2#')
git --git-dir "$H" log --format='%H %ad %s' --date=iso root -- "keyed-lines/$d/$k"
```

After a `git gc` the branch is in `.git/packed-refs` instead: use that path.
Any commit of the root after the repository's `git init` finished is a
consistent repository: git writes its objects before the refs that name
them, and history records a renamed file's content before its rename.

## 3. Lay it out

Into an empty directory `OUT`: the directories, from their records; the
files git accepts the paths of, from `files/`; then each keyed entry, its
bytes from `keyed-files/` and its mode from its leaf. The whole tree comes
out at that commit, the nested repository with it:

```sh
COMMIT=<commit>
OUT=$(mktemp -d)
```

<!-- ci: lay-out -->
```sh
git --git-dir "$H" ls-tree -r --name-only "$COMMIT" -- dirs/ |
  while read -r record; do
    git --git-dir "$H" cat-file blob "$COMMIT:$record" | jq -r .path
  done |
  while read -r dir; do mkdir -p "$OUT/$dir"; done
git --git-dir "$H" archive "$COMMIT" files/ | tar -x -C "$OUT" --strip-components=3
git --git-dir "$H" ls-tree -r --name-only "$COMMIT" -- keyed-lines/ |
  while read -r leaf; do
    key=${leaf#keyed-lines/}
    json=$(git --git-dir "$H" cat-file blob "$COMMIT:$leaf")
    path=$(printf '%s' "$json" | jq -r .path)
    kind=$(printf '%s' "$json" | jq -r '.leaf[2].kind')
    mkdir -p "$OUT/$(dirname "$path")"
    if [ "$kind" = symlink ]; then
      ln -s "$(git --git-dir "$H" cat-file blob "$COMMIT:keyed-files/$key")" "$OUT/$path"
    else
      git --git-dir "$H" cat-file blob "$COMMIT:keyed-files/$key" >"$OUT/$path"
      chmod "$(printf '%s' "$json" | jq -r '.leaf[2].mode')" "$OUT/$path"
    fi
  done
```

`ci/e2e-nested-git.sh` runs this block as written, on a remote's history
after the volume's host was killed in a loop of `git commit` and a
`git gc` (the `nested-git` job of `ci.yml`).

What the block does not do:

- **Owners and directory modes.** Files and directories are the caller's,
  directories in the default mode. The records hold both (`uid`, `gid`,
  `mode`) for a caller that needs them.
- **Database members.** A file recorded as a group's member
  ([members and points](../trees.md#members-and-points)) has pieces, not a
  `files/` entry: read it with
  [recovery-and-undo](recovery-and-undo.md#8-restoring-a-database-on-a-tree-volume).
  A keyed member (a `.git` file an operator's `agentfs.commit=fsync` names)
  has no `keyed-files/` entry and stops the block with git's error.
- **A name holding a newline** is not laid out.

## 4. Check it

```sh
git -C "$OUT/$REPO" fsck --full
git -C "$OUT/$REPO" log --oneline -5
```

`fsck` is clean on every commit of the root after the repository's
`git init` finished. A lock (`index.lock`,
`refs/heads/main.lock`) or a temporary object (`objects/??/tmp_obj_*`,
`objects/pack/tmp_pack_*`) in the layout is git's own, from a call in
flight at that commit. Remove it before using the repository: git
refuses to write while `index.lock` or a ref's `.lock` is there.

## 5. Put it back

Stop the program that uses the repository. Copy the laid-out repository
into the mount under a new name, then rename it over the old one, so no
reader meets a repository half copied:

```sh
cp -a "$OUT/$REPO" "$MOUNT/$REPO.restored"
rm -rf "$MOUNT/$REPO" && mv "$MOUNT/$REPO.restored" "$MOUNT/$REPO"
```

Each file copied in is recorded as written. This step is not run by a
test.
