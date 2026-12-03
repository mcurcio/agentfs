# Nested repositories: new rules for the owner's approval

Each row below is a new rule for the rules ledger (`docs/target-architecture/rules-ledger.md`), in plain words. None
is in the ledger yet: the ledger's check fails on a `proposed` rule, and a rule is never added as `proposed` and then
built. Each waits for your answer. A yes enters it as `approved` with your words quoted; the slices that build it
(the referee's crossing rules, the model) start only after that.

Background: a nested repository is a git repository inside a tree volume, such as a skill cloned with `git clone`.
Its `.git` folder holds git's own files: `objects/` (each saved version of a file, compressed, never changed once
written), refs (which commit each branch points at), `HEAD`, the index (what `git add` staged), and short-lived
lock files (`index.lock`) and temporary files (`objects/ab/tmp_obj_...`) git writes and then renames into place.

```
 fork (a copy of the volume a client works in)        upstream (the tree it came from)
 ┌──────────────────────────────┐   landing →       ┌──────────────────────────────┐
 │ r/.git/objects/  new objects │ ───────────────►  │ new objects added (union)    │
 │                  gc deletes  │ ─────── ✗ ──────  │ deletes never arrive         │
 │ r/.git/index.lock, tmp_obj_* │ ─────── ✗ ──────  │ never arrive                 │
 │ r/.git/refs, HEAD, index     │ ───────────────►  │ arrive whole; a clash: yours │
 └──────────────────────────────┘   ← sync          └──────────────────────────────┘
```

| ID | The rule, in plain words | Why | Kind of answer |
|---|---|---|---|
| R17 | Every file of a nested repository is recorded like any other file, its `.git` included: each call is in the journal before it returns, each close a save. | Your words, 2026-12-03: "for the love of god, i want to record everything", and on how: "Whatever delivers the fastest operations". | yes or no (general guidance) |
| R17.1 | A file inside a `.git`, or one `info/attributes` marks `-merge` or `binary`, is kept whole: each save is one version that lands, syncs and loses whole, the upstream winning a clash, as a database's version does (R16.2). It is never merged line by line. | Git's files are binary or rewritten whole; merging them by lines would corrupt them. | yes or no (general guidance) |
| R17.2 | History records a renamed file's content before its rename: a save of the file begun before the rename (or of any file under a renamed folder) is committed just ahead of the rename. The rename still returns at once; history waits for the save. | Git writes `index.lock`, closes it, and renames it onto `index`. Without this rule, history can show the rename first and the content after, so a commit there holds an `index` that names objects not yet in it. | yes or no (general guidance) |
| R17.3 | A delete of a file under a `.git`'s `objects/` never lands in the upstream and never syncs into a fork: each tree prunes its own objects. | Objects never change once written, so keeping every tree's objects is safe; a `git gc` in one tree must not delete objects another tree's refs still name. Cost: the upstream keeps every object any fork made; nothing prunes them. | yes or no (general guidance) |
| R17.4 | A lock file (`*.lock`) anywhere in a `.git`, and a temporary file under its `objects/` (git's `tmp_*` and `git repack`'s `.tmp-*`), never lands and never syncs. A fork and its upstream need not agree on them. | They belong to one running git command in one tree. Because deletes under `objects/` never cross (R17.3), a temporary file that crossed would stay in the upstream forever. The design named `tmp_*`; `.tmp-*` is added here because `git repack` writes it. | yes or no (general guidance) |

What changes beside the rules, for the record (not new rules):

- The model's check that a fork and its upstream end up the same (convergence) stops comparing the files R17.3 and
  R17.4 name. Each such exception in the check cites the rule, as the ledger requires.
- How history stores a path git refuses (`.git`, `.GIT`, `git~1`): under a key, with the path written inside, so a
  remote's `git fsck` accepts it. This is storage, a design choice, not a rule: it changes nothing a tree shows or what
  lands. It is described in `git-model.md` §4.
