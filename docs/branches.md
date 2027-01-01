# Files branches

A files branch is an ordinary branch of one of a tree volume's
[remotes](remotes.md) that shows the volume's live files as plain files, in
one folder. Clone it, edit a file, open a pull request: the commit that
merges it is a change to the live files, and lands while the workload runs.

```ini
[remote "origin"]
	url = https://git.example.com/team/config.git
	agentfsCredentials = /run/secrets/origin
	agentfsFilesBranch = main
	agentfsFilesFolder = config
```

The branch must exist, with at least one commit, and the folder must be free
on it: agentfs never writes over files it did not publish. It keeps that
folder and touches nothing else on the branch.

```text
 workload saves ─▶ live files ─── publish ──▶ main: config/…
                       ▲                         │
                       └── lands, or not at all ─┴◀── a commit by anyone else
```

On Kubernetes, the CSI driver gives a claim its branch from the remote's
object ([a claim's files branch](csi.md#4-install)). With the
[remote chart](helm.md#remotes):

```yaml
name: team-config
config:
  url: https://git.example.com/team/config.git
claimNamespaces: [team]
filesBranch:
  claim: team/data # <namespace>/<claim>
  branch: main
  folder: config
```

It starts with the claim's next pod.

The volume's history is unchanged by it: every save is recorded and mirrored
as before ([the layout on a remote](remotes.md#the-layout-on-a-remote)). The
branch is made from history, by one writer, and names the version it shows.

## What reaches the branch

- **A save** is published once history holds it and the remote's interval has
  passed since the last publish ([below](#when-it-is-read)), unless someone's
  commit is waiting to land ([below](#a-commit-by-someone-else)). Saves made
  meanwhile are published together by the next one, so the branch
  shows the newest files and not every version; history has every version.
- **Files and links** [you choose](#which-files-it-shows), every one unless
  you do, with git's executable bit. Left out: a directory with
  no file in it, a database agentfs keeps by [members and
  points](trees.md#members-and-points), an untracked file, and any path git
  refuses in a tree (a nested repository's `.git`).
- **Never forced.** A publish is a fast-forward of the branch's newest
  commit. When someone's commit arrives first, it is judged first and the
  publish is made again on it.

- **Only when it changes.** A save of files the branch does not show is
  recorded and mirrored, and makes no publish.

A publish's message says what it shows and what became of each commit someone
else made since the last one:

```text
Publish the live files

Agentfs-Place: <branch>:<folder>
Agentfs-Shows: <the version of the volume's history>
Agentfs-Verdict: <commit> landed
```

## Which files it shows

Each `agentfsFilesPattern` is one pattern in `.gitignore`'s syntax, naming
files to show; `!` names files to leave out. With none, every file is shown.

```ini
	agentfsFilesPattern = /app.yaml
	agentfsFilesPattern = skills/
	agentfsFilesPattern = !skills/.cache/
```

- A pattern that matches a folder matches everything in it, and **the last
  pattern that matches a file or a folder above it decides**. `*` first, then
  `!` patterns, shows all but those; without it only what is named is shown.
  Unlike in a `.gitignore`, a later pattern can take back a file in a folder
  an earlier one left out.
- Paths are the volume's, matched case-sensitively: `/app.yaml` is the one at
  its top, `app.yaml` one in any folder.
- It chooses what people see, not what is recorded: history holds every file,
  and every remote that mirrors the volume gets that history. Keep a secret
  out of history with [the recording rules](recording.md#which-paths-are-recorded),
  not here.
- A change of the patterns counts from the host's next start. A file no
  longer chosen leaves the branch's newest commit, not its older ones, and
  stays in the volume. A publish recorded before the change and not yet on
  the branch still goes out first, as it was recorded.

## A commit by someone else

It is a fork's change, made to the files its author saw. agentfs judges the
branch's commits oldest first, along the branch's own line (first parents), so
a merged pull request is one change, whatever commits it holds. Each lands
by the rules that land a fork ([takes](trees.md#takes)), without stopping
the workload:

| The commit | What happens |
|---|---|
| changed lines and files nobody changed live since | All of it lands, beside the live edits: `landed` |
| changed a line or an entry that was changed live too | Nothing of it lands, not even its other files: `held conflict`, with the paths |
| holds a path agentfs cannot record: a submodule, a name that is not UTF-8, a name over 255 bytes, a path over 3,072 bytes or 256 names deep, a link with a target Linux would not make, an untracked path, a database's file, a file in the place of a folder that holds files the branch does not show, a path no `agentfsFilesPattern` chooses, or a file the live files hold otherwise than the commit's author saw it, such as one the branch did not show | Nothing of it lands: `held unsupported`, with the paths |
| changed nothing outside of what is live already | `landed` |
| touched nothing in the folder | It is not agentfs's: no verdict, and its files stay |

A verdict names at most twenty paths.

**A commit waits for a file the workload holds open for writing**, if it
changes that file, as any take does. Until the file is closed nothing else of
the branch is judged and no save is published. One still waiting a whole check
later prints `tree BranchWaiting: <remote> <branch>: <commit> …`.

After a refused commit the next publish puts the live files back in the
folder and says why. The refused change is kept twice: in the volume's
history, under its collision ref ([collisions](trees.md#collisions)), and on
the remote, on the branch `agentfs-retry/<commit>`: the same change, by the
same author, on the commit it was made on.

**To try again**, check out that retry branch, merge the files branch into
it, settle the clash git then shows, and open a pull request from it. Delete
the retry branch when you are done with it: agentfs makes it once and never
removes one. A host that refuses the retry branch (a rule on branch names)
gets the verdict without it.

**A commit made on top of a refused one** is judged against the refused
change, as a fork made of a refused fork is: it lands if its own lines are
free, and the refused change stays refused. One that only takes back a file
the refused commit added lands.

**A branch that merged the files branch and was pushed in its place** (the
branch's own line then no longer passes through the last commit agentfs
settled) is judged as one change, and its verdict names the commits it
brought that touched the folder, the newest twenty of them.

## When it is read

agentfs reads the branch every `agentfsFilesCheck` (30 seconds unless set)
and before each publish. A read is two connections: what the branch is, then
what it lacks here.

Saves are published at most once every `agentfsPushInterval` of the remote, a
minute unless set
([how often a remote is synced](remotes.md#how-often-a-remote-is-synced)). The
publish that carries a merged commit's verdict does not wait.

A crash or a restart at any point goes on from the volume's own record. A
publish is recorded before its push, and sent again until the branch shows
whether it arrived. A commit is settled in the same journal step that lands or
refuses it, so it is never applied twice. A retry branch is made before the
publish that names it, and found there if it is made again. The branch's
repository in the state area, `<state>/branches/<remote>.git`, is a cache.
Losing it costs a fetch, and a publish recorded and not yet on the branch is
made again as it was; a refused commit that the branch no longer holds either is then
told without its retry branch.

The branch is followed once the start's own changes (the [patch
queue](patches.md)) are done, before the workload's first call. On a
remote-backed volume that is once its home holds the start.

At a stop nothing waits for the branch: what is due, or waits for the
interval, is published at the next start.

## On GitHub

A merged pull request can show on its own page whether it is live. Name an
environment, and agentfs keeps one GitHub
[Deployment](https://docs.github.com/en/rest/deployments/deployments) to it
for each change:

```ini
	agentfsGithubEnvironment = production
```

| The change | The Deployment says |
|---|---|
| is on the branch, and agentfs has not settled it yet | `queued`: Not live yet |
| landed | `success`: Live |
| was refused | `failure`: Not live, and why |

The last two link to agentfs's commit that says so. The remote is an
`https://` repository on github.com, ghe.com or a GitHub Enterprise Server,
and its login needs two permissions beside the push: **Deployments: write** and **Pull
requests: read**. GitHub makes the environment at the first Deployment.

- **The branch decides and the Deployment repeats it.** agentfs reads the
  verdicts of the branch's newest 100 changes and tells GitHub what it shows
  otherwise, so what a stop or an outage of GitHub kept from it is told later.
  Nothing of it is kept in the volume. A change that was settled before a
  publish named its branch and folder (`Agentfs-Place`) is not shown.
- **Nothing waits for GitHub.** A commit lands, a save is published and the
  volume stops as without it. A failed call prints `tree StatusFailed:
  <remote> <branch>: <why>; retried` once for each reason, and `tree
  StatusRecovered` once GitHub shows every change.
- **A pull request shows one status**, on its newest commit. Merged by rebase
  it is several changes: one refused makes it a `failure`, one waiting
  `queued`. A `failure` is final: try again with a new pull request.
- **A commit pushed with no pull request** shows its own status once it is
  settled, 30 seconds later than a pull request's, as GitHub may know late
  which one a commit came from.
- **While nothing serves the volume, GitHub shows nothing new.** A merge made
  then is told once the volume is back.
- A Deployment another tool made for the same commit and environment gets the
  same status.
- agentfs knows its own commits by their committer, `agentfs@localhost`:
  someone who may push to the branch could write one that tells a false
  status. What lands does not depend on it.

An SSH or `http://` remote, or one without `agentfsCredentials`, prints `tree
StatusRefused: <remote> <branch>: …` at the start, and the branch is followed
without a status. So is one on a host that is no GitHub: each attempt fails
there, and `tree StatusFailed` says how.

Each change shown costs GitHub a few requests, up to seven, and each start up
to three for each of the newest 100 changes. At GitHub's hourly limit agentfs
waits as long as it asks, at most an hour at a time.

## On a remote-backed volume

A volume whose data sits on a remote (its [home](remotes.md#homes)) has a
files branch too, on its home or on a mirror. The pod may start on another
node at any time, so the home must know what the branch was sent:

- **Nothing is pushed to the branch before the home holds the record of it.**
  A save, a verdict and a retry branch so reach the branch after they reach
  the home, and wait while the home is down or its interval runs.
- **Someone's commit still lands while the home is down.** The branch only has
  to be readable. Its verdict follows once the home answers.
- **After a move the next node goes on** from the home's record: a commit that
  landed is not landed again, and one that arrived in between lands there. The
  publish recorded last is made again, the very same commit, and sent if it
  never arrived. So a push the first node had begun may arrive as late as it
  likes: it is known for agentfs's own.
- **A node that lost the volume leaves the branch**: once it finds that
  another host holds the home's line, it sends nothing more and prints
  `BranchStopped`. What it landed and the home never took is judged again by
  the host that holds the volume.
- **It costs the home two more writes for each publish**, one before the push
  and one after it.

## When it stops

agentfs does nothing to the branch, and says so on stderr, until someone acts.
It reads the branch at every check and goes on by itself once it can:

| `tree BranchStopped: <remote> <branch>: …` | What to do |
|---|---|
| the branch does not exist | Create it with one commit |
| the folder already holds files this volume did not publish | If another volume follows this branch, stop it first: a file taken off the branch is taken from its live files. Then move them, or name another folder |
| the branch was rewritten and no longer holds the last commit this volume settled | Restore the branch; or remove the folder from it, and agentfs starts over with a first publish |
| another host holds the home's line; it follows the branch | Nothing: the volume moved, and its new host follows the branch ([above](#on-a-remote-backed-volume)). This host does not go on |

A failed attempt prints `tree BranchFailed: <remote> <branch>: <why>; retried`
once for each reason, and `tree BranchRecovered` when the branch shows the
live files again. A host that refuses the push (a protected branch, a missing
right) fails this way: let agentfs's login push to the branch directly.
Nothing else waits for it: history is recorded and mirrored all the same.

## Limits

- One files branch per volume. A second remote that names one is left out.
- Not on a CSI fork claim: its source's host serves its views.
- A mode other than the executable bit, an owner and an empty directory
  cannot be said in git, so they cannot be changed from the branch; a new
  file is owned as the folder above it.
- The first publish after a start reads the whole version's list of files.
  Each one after it, and each check of whether one is due, reads what changed
  since, and makes the branch's tree again only when a file it shows changed.
  The names of the files it shows are kept in memory.
- agentfs checks no file's meaning. A change that lands is live, valid for
  the workload or not: check it before the merge.
- A volume that has followed a files branch holds journal records an older
  release cannot read.
- The branch's repository in the state area is never cleaned up; with nothing
  serving the volume, it may be deleted.
