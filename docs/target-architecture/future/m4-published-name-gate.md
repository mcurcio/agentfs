# M4's gate: how a volume's refs sit on a remote, and the root's published name

**Proposed, not built.** This page asks the owner three questions that milestone M4 of [one engine](one-engine.md)
needs answered before it is built. The commit that lands M4 deletes this page and [root branch name](root-branch-name.md),
and moves the behaviour into [remotes](../../remotes.md), [configuration](../../configuration.md) and [trees](../../trees.md).

**Layer:** **Domain: [Replication](../domains/replication.md)'s names and identity on a remote** · System · Service
(skipped: one process) · Module · Interfaces · Implementation (M4's code architect, after the answers).

| # | Question (M4 row item) | Asked as | Recommended |
|---|---|---|---|
| 1 | Where the root shows, the prefix's form, and whether a volume's name may change (3, 4) | general guidance | the root always under the prefix, plus a plain branch where a name is set; the prefix is the volume's name, fixed at create, checked against its UUID |
| 2 | Which key sets the published name, and what a remote gets when none is set (1) | general guidance | a per-remote agentfs key beside `agentfsPush`; none set: the prefix only |
| 3 | What a rename of the published name does to the old branch on each remote (2) | absolute requirement | left, never deleted by agentfs |

## Today, and what binds

The recording engine pushes `refs/heads/agentfs/<volume>` and its namespace `refs/agentfs/<volume>/`
([remotes](../../remotes.md#shared-repositories)); volume names must be unique within a repository
([names](../../remotes.md#names)). Tree volumes push nothing yet: each remote is logged as not built. Every tree commit
carries `Agentfs-Volume` and `Agentfs-Volume-Id` ([trees](../../trees.md#volume-identity-and-trailers)).

**Requirements.** R1, the owner's M4 request, 2026-11-29: "Principles that bind: 5 (a failed push raises an alarm and
is retried; the filesystem keeps working), 6 (any remote, or none; several volumes may share one repository), 7 (never
rewrite history or force-push; a divergence is saved and an alarm raised)." Principle 3 (git idioms) is background.

The owner's guidance (`OWNER-GUIDANCE.md`; none of it a requirement):

| Date | His words |
|---|---|
| 2026-10-15 | "i dont want to invent new protocols where they might already exist" |
| 2026-10-16 | "Go", to "one branch per worktree, for good" (a moved volume is a new volume started from the old branch) |
| 2026-10-17 | "Remotes can come and go. It's not a error to have zero remotes" |
| 2026-11-02 | "the git history to remain compatible across minor versions, and only break on a major version change" |
| 2026-11-08 | "The root of the agentfs tree may mirror to GitHub for resiliency and observability — and might support PRs of its own — but we must ensure that a remote like GitHub cannot introduce conflicts" ("Let's call it guidance for now") |
| 2026-11-11 | "refs/heads/main should not be special or hardcoded. Consumers will configure the name of the root branch." |
| 2026-11-12 | "why must the branch named be fixed at creation time?"; picked "A": a UUID per volume, refs under a prefix of its own (worded by the agent) |
| 2026-11-19 | picked "A": Hermes is first deployed on a CSI claim |

| New term | Meaning | Why needed | Existing term it could be |
|---|---|---|---|
| **published name** | the plain branch a remote lists the root under, such as `main` | the owner's "name of the root branch" | root branch name ([root branch name](root-branch-name.md)) |
| **prefix** | the part of a ref's name on a remote that says which volume it belongs to | several volumes per repository | the volume's namespace ([remotes](../../remotes.md#shared-repositories)) |
| **release major** | the first number of agentfs's version; history stays compatible within it | 2026-11-02 | the major in [Replication](../domains/replication.md) (RP5) |

The M4 row's "mirror" is a remote; Replication's "replica" is one ref on one remote. No third word is needed.

## The proposed shape

```text
one shared remote: vol-a (published name main), vol-b (none set), old (a recording volume, pushing until M9)

refs/heads/main                               vol-a's root as a plain branch: what a forge lists and CI sees
refs/agentfs/vol-a/v1/root                    vol-a's root, always (v1: the release major)
refs/agentfs/vol-a/v1/collisions/<commit>     each losing change, created once
refs/agentfs/vol-a/v1/rows/...                volume, fork and client events
refs/notes/agentfs/vol-a/v1/verify            notes on saves history could not check
refs/notes/agentfs/vol-a/v1/verify-evidence   the evidence behind them
refs/agentfs/vol-b/v1/...                     vol-b: the same, and nothing under refs/heads
refs/heads/agentfs/old                        the recording engine's branch, as today
refs/agentfs/old/{inbox,status,diverged,...}  its namespace: no leaf is named v1, so a tree volume named
                                              old (after the upgrading runbook) lands beside it, not in it
```

Leaf names are the code architect's. A diverged plain branch has nothing to save (the prefix holds the tip), so it
only alarms; settlement is judged on the prefix's ref, so it never holds up a release (principle 5).

### Question 1: where the root shows, the prefix's form, and whether a volume's name may change (general guidance)

**Which layout should M4 lean to?** Asked together: a prefix built from the name moves if the name changes.

Where the root shows. Every CSI claim of one class shares one profile file, so a name set there is every claim's name:

| Option | Gives | Costs | Touches |
|---|---|---|---|
| a. only a plain `refs/heads/<name>` | a forge lists `main` | two volumes with one name (any CSI class that sets one) share the root's only ref: all but the first never publish their root; none set needs a default | 6, 7 |
| b. only under the prefix | never meets another volume | a forge lists nothing; the published name has no use | 6 |
| **c. under the prefix always, plus a plain branch where a name is set** (recommended) | the record never meets another volume; a forge lists `main` where asked | two refs per root; a name in a shared CSI profile publishes the first claim's root, the rest alarm; a protected forge branch refuses agentfs's push until the forge allows it; a pull request merged on the forge's branch stops that branch for good (agentfs never forces), while the record goes on under the prefix | 5, 6, 7 |
| d. a branch per volume, `refs/heads/agentfs/<vol>/<name>` | a forge lists it; never meets | the forge shows `agentfs/vol-a/main`, not `main`; git refuses it beside a recording branch `refs/heads/agentfs/<vol>` of the same name, a push failure that never clears | 6 |

The prefix's form, and the volume's name. A name is set by its launcher and refused if it differs at the same location
([trees](../../trees.md#volume-identity-and-trailers)); the CSI driver's names contain the claim's unique PV name:

| Option | Gives | Costs | Touches |
|---|---|---|---|
| **A. the name, fixed at create; the UUID in the remote tip's trailer says whose refs they are** (recommended) | readable; iac and producers address a volume by the name they set; a reused name or a volume re-created after lost state raises "held by volume `<uuid>`", not a bare divergence | the second holder publishes nothing under the prefix until given a new name, which makes it a new volume; a misnamed volume stays misnamed; unique names stay an operator rule for sidecars and Docker | 6, 7 |
| B. the name, which may change | renames | a rename starts a second set of refs (no objects sent again) and freezes the old; producers must switch address at the same moment | 6, 7 |
| C. the UUID | never shared; names change freely | unreadable; iac must read back a UUID assigned at create; a re-created volume publishes silently beside the old | 6 |
| D. both, `<name>/<uuid>` | readable and never shared | a rename still moves refs; a re-created volume publishes silently beside the old | 6 |

Under every option the release major is a level of the prefix (Replication's RP5, serving 2026-11-02). Your answer
fixes the layout M4 builds; it cannot be undone on remotes, since old refs are never deleted. Under (c), M4 changes
[git model §4](../git-model.md#4-refs-what-lives-where)'s root row, which today says "under its published name, in the
volume's own prefix".

### Question 2: the published name's key, and none set (general guidance)

**Which kind of key should name the plain branch?** Tree volumes read the operator's settings from `<state>/config` at
every boot, apart from the repository's own config, so git itself never applies any key there
([configuration](../../configuration.md#tree-volumes-the-operator-settings-file)).

| Option | Gives | Costs | Touches |
|---|---|---|---|
| **A. per remote, beside `agentfsPush`: `remote.<name>.agentfsRootBranch = main`** (recommended; name illustrative) | each remote its own name (`main` on a forge, none on a shared in-cluster server); agentfs's meaning under agentfs's name; settable from an include | a new key, where principle 3 prefers git's own | 3, 6 |
| B. git's `remote.<name>.push = root:main` | git's syntax | git's meaning is "push only these"; here it would add one ref beside the prefix, in a file git never applies, and today's docs say it is ignored: invented configuration in git's clothing | 3 |
| C. reuse `agentfs.branch` / `--branch` | no new key | two meanings until M9; fixed at `init` and refused in includes, against 2026-11-12 | 3 |

Weighed and rejected: git's `remote.<name>.mirror` (it forces and deletes, principle 7); one global key (one name on
every remote, so volumes sharing a server meet). **None set (a design choice):** that remote gets the prefix only. A
forge then lists no branch for the volume. Your answer picks the key M4 documents in [configuration](../../configuration.md).

### Question 3: a rename of the published name (absolute requirement)

**Must this always hold, even when it leaves a stale branch behind:** "When the published name changes, agentfs never
deletes the branch under the old name on any remote"? Under (c) the record is under the prefix either way.

| Option | Gives | Costs | Touches |
|---|---|---|---|
| **A. Yes: left, never moved again** (recommended) | agentfs never deletes what others read; the publisher's pushes carry no deletions, checkable at compile time | a stale branch readers may take for current; the operator removes it with the host's own tools, because `runbooks_push_only_the_namespace` forbids a runbook from writing a branch (or that check gains a delete-only exception) | 7 |
| B. No: deleted if it still holds what agentfs last pushed there | a tidy remote | agentfs's push record becomes authority for a deletion; a forge may close pull requests based on it | 7 |

A new name already present on a remote with other history is a divergence: an alarm, the branch untouched.

## Canonical shape

- **Domain.** Replication gains the published name and the prefix; each ref pictured is one replica.
- **Patterns.** Create or fast-forward only, judged against what the remote reports, as today's
  [claim](../../remotes.md#when-a-push-is-rejected); hidden ref namespaces, as forges' `refs/pull/<n>/head`. git's own
  namespaces ([gitnamespaces](https://git-scm.com/docs/gitnamespaces)) were weighed for the prefix: forges do not serve them.

## Design rules (design choices)

1. **The record is under the prefix, in two namespaces:** `refs/agentfs/<prefix>/` and `refs/notes/agentfs/<prefix>/`.
   The plain branch is one extra ref.
2. **The publisher only creates or fast-forwards.** A ref another writer moved is left and alarmed. The patch queue's
   own refs (today it force-pushes `status` and deletes `inbox/<n>`) are M6's, which states its rule.
3. **Identity in history, names at the edge.** The published name never enters history. On a remote the name is the
   address; the UUID in each commit's trailer says whose refs they are.

## Costs and deferrals

- Two refs per root where a name is set; a CSI class that sets one serves one claim's plain branch.
- A protected forge branch, or one with a merged pull request, stops being updated, with a standing alarm.
- With none set, a forge reader sees no branch; with one set, files sit at `files/<aa>/<bb>/<path>` (picked 2026-11-13).
- Stale branches after a rename, and no volume rename, each left to the operator until real use asks.
- Parked for the code architect: hosts that may refuse refs outside `refs/heads/`; ref growth on shared remotes.

## What M4 builds once these are answered

- Mirrors on the tree model: Replication's attempts, started by a tree's moves, retried, never blocking a save.
- The publisher: the root's plain branch, by the key question 2 picks.
- Each volume's refs under its prefix, with the major, in the form question 1 picks.
- History a remote's reader can read: commits pushed as recorded, with their line maps, not stripped (stripping would
  give each remote other commit ids), which answers [line map and renames](line-map-and-renames.md)'s "pushed or stripped".
- Today's SSH and HTTP transports, credentials and fast-forward claim, re-homed under Replication, not rewritten.
- The crates `agentfs-replication` (rank `domain`, `no_std`) and `agentfs-transport` ([crate split](crate-split.md)).
