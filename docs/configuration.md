# Configuration reference

Every setting agentfs reads, what it accepts, and what happens when it is
wrong. What the settings do is in [recording](recording.md) (rules, attributes,
commit identities) and [remotes](remotes.md); how to run a mount is in the
[operator guide](operator-guide.md). The Helm charts' values are in their
READMEs, generated from `values.yaml` and checked in CI
([helm.md](helm.md#3-values)).

**This page is checked against the code.** Tests fail when a config key,
operator attribute, flag or environment variable that agentfs reads is
missing here, or when a row names one it no longer has
(`crates/agentfs-core/tests/config_reference.rs`,
`crates/agentfs-cli/src/reference_tests.rs` and the `reference_tests` module
of `crates/agentfs-csi/src/main.rs`; the `docs` CI job). They rely on
these conventions, so keep them when editing:

- each key or attribute is a table row in its section (`[agentfs]`,
  `[agentfs "identity"]`, `[lfs]`, `[remote "<name>"]`, Includes,
  Operator attributes) whose first cell is exactly the key in backticks
  (remote keys without the `remote.<name>.` prefix);
- each flag is a row of a table under "Flags and environment" whose
  first cell starts with the flag in backticks (`` `--state DIR` ``), with
  its variable in backticks in the same row and, in the Commands column,
  each subcommand that takes it in backticks (`` `patch submit` ``) or
  `all` for the global flags;
- every variable is listed in backticks under "Environment variables".

## Where settings live

Settings are git config keys in the history repository's **own** config
file, `<state>/git/config`. Nothing else is read: libgit2's system, XDG,
global and ProgramData config, and its home directory, are cleared once per
process, so `~/.gitconfig`, `url.<base>.insteadOf`, `http.*` and
`~/.ssh/known_hosts` never affect a volume (see [remotes](remotes.md)).

**The one exception: `include.path`.** The repository's config may
include operator-owned fragments, for example a Kubernetes ConfigMap
mounted read-only at `/etc/agentfs/config` (see
[deployment.md](deployment.md)). Their keys count as if they were in
`<state>/git/config`, at the point of the include, so a key after the
include in the own file wins, as in git. The CSI driver sets the entries
from its remote objects and its class ([csi](csi.md)). agentfs is stricter
than git about includes, and every command that opens the volume fails
when one is wrong:

- the path must be absolute (git would resolve a relative one against the
  config file's directory);
- the file must exist and be a readable regular file (git and libgit2
  silently skip a missing include, which would make the operator's
  remotes and settings vanish without a sign);
- a fragment must not set `agentfs.volume` or `agentfs.branch`: the
  volume's identity belongs to its state area, set by `agentfs init`;
- conditional includes (`includeIf.<condition>.path`) are refused;
- `agentfs front` refuses an include under the backing tree or the mount
  point, where the workload could rewrite it, like a credentials file.

The `git` CLI reads the same includes, so `git --git-dir <state>/git
config --list --show-origin` shows where each key comes from.

### Includes

| Key | Type | Default | Meaning and validation |
|---|---|---|---|
| `include.path` | absolute path, repeatable | none | An operator config fragment whose keys count as the repository's own, at the point of the include. Must exist, be a readable regular file, not set `agentfs.volume` or `agentfs.branch`, and (for `front`) be outside the backing tree and the mount point. Set by the CSI driver: the node's copies of the class's remote objects and the volume's `volume.config` |
| `includeIf.<condition>.path` | | | Refused: any conditional include fails every command that opens the volume |

Set them with `git config`:

```sh
git --git-dir /data/state/git config agentfs.pushInterval 30s
```

`serve-history`, its fronts and `run` read the settings when they start;
changing a key takes a restart. `push` (when no daemon runs), `record`,
`flush` and `status` read them at every run; `push` against a running
daemon uses the daemon's settings. The
*files* that remote keys point to (credentials, SSH keys, known_hosts) are
different: they are re-read whenever they change, without a restart.

**Two kinds of mistakes.** An invalid `agentfs.*` setting stops the
volume: every command that opens it fails with the key and the reason. An
invalid `[remote "<name>"]` section never does: that remote is left out
(never pushed, its limit does not apply), `RemoteMisconfigured` is raised
when the volume opens (the `agentfs.remote.misconfigured` gauge, an alarm
on stderr), `agentfs status` lists it as `misconfigured, not pushed`, and
`agentfs push` reports it and exits 1. Recording, committing and the other
remotes carry on.

Durations are `<integer><unit>` with unit `ms`, `s`, `m` or `h` (`200ms`,
`60s`, `5m`). Sizes are integers with git's optional `k`, `m` or `g`
suffix (`512k`, `100m`).

### Deleted keys

A key agentfs no longer has refuses the volume when it is set at any value,
in the config or an include, naming the key, so nothing starts or stops
recording silently. Both engines refuse it from the same table: a tree
volume's `mount` and `host` (`operator settings: <key> is deleted: <why>`,
exit 1 before the volume is staged) and every recording-engine command that
opens the volume (`<key> is deleted: <why>`).

| Key | Deleted from | What to do instead |
|---|---|---|
| `agentfs.nested` | both engines | Nothing: a nested repository's files are recorded like any other files ([recording](recording.md#nested-repositories), [trees](trees.md#nested-repositories)). Name paths in `info/exclude` or mark them `-agentfs` in `info/attributes` to keep them out |

### Tree volumes: the operator settings file

A tree volume (`agentfs init` and `mount`, [trees](trees.md#operator-settings))
keeps the operator's settings in `<state>/config`, git-config syntax,
apart from `<state>/history.git/config`, which the engine rewrites and its
git children read. `agentfs init --include FILE` (repeatable, each an
absolute path that exists) makes the file exactly those `include.path`
lines; without `--include` a re-run keeps them. Every `mount` reads it with
libgit2, which follows the includes, and:

- refuses (exit 1, before the volume is staged) an include under a view's
  mount point, where the workload could change it, a key below set to a
  value it refuses (`operator settings: <key> = "<value>": <expected>`),
  and a [deleted key](#deleted-keys) at any value, in the file or an
  include (`operator settings: agentfs.nested is deleted: a nested
  repository's files are recorded like any other files; name paths in
  info/exclude or mark them -agentfs in info/attributes to keep them
  out`);
- warns `warning: operator settings: include <path> is missing` for an
  include that does not exist (git skips it);
- logs, at every boot, one line per key whose capability tree volumes do
  not build in full: `not built: <key> (<capability>): <meaning>`, with
  `capability` one of `alarms` (a mirrored remote's `remote.<name>.url`:
  its pushes run, and a failed, diverged or refused push is logged on
  stderr, never alarmed), `push` (a left-out remote's `url`, and
  `agentfsPush`,
  `agentfsForkRemote`, `agentfs.pushInterval`, `agentfs.forkRefs`: a
  mirrored remote is pushed to without them),
  `patches` (`agentfs.patchAccept` set to `approval` or `command`, every
  other `agentfs.patch*` key but the two below: the queue runs without
  them; `agentfsPusher.*`, which `serve-git` reads, is quiet), `lfs`
  (`agentfs.lfsThreshold`, `lfs.*`, a remote's LFS keys) and `other` (every
  other key, a remote's `fetch`, `push` and `mirror` among them, but the
  keys below, which tree volumes build).
  The `agentfs.not_built{capability}` gauge counts them ([telemetry](telemetry.md)).
  The mount serves anyway;
- warns `warning: remote <name> is left out: <key> = "<value>": <why>` for
  each remote with a `url` it does not push to: a bad name, a relative
  credential path, a bad `agentfsRootBranch`, `agentfsForkRemote = true`
  (forks' remotes are not built on tree volumes), an `agentfsPush` other
  than `branch` (a tree volume pushes every commit, so a remote limited to
  checkpoints is not pushed to), a proxy the recording engine refuses
  (with a user or password, `https://` or SOCKS; a bad `http.proxy` leaves
  out every remote), or a URL or credential the transport refuses, a
  protocol the `git` program is not let serve (`git://`) among them (the
  URL and proxy shown without their password). A
  section missing a key it needs prints `<key>: <why>`, with no value: an
  SSH remote with neither `agentfsSshKey` nor `agentfsSshAgent` prints
  `remote.<name>.agentfsSshKey: must be set for an ssh remote, or else
  remote.<name>.agentfsSshAgent: an absolute path`. Each line names its key
  once. The volume serves anyway, and that remote's `url` is logged `push`;
- refuses a view at a mount point that is, or holds, a mirrored remote's
  credential file (`agentfsCredentials`, `agentfsSshKey`,
  `agentfsSshKeyPassphrase`, `agentfsSshAgent`, `agentfsKnownHosts`,
  `agentfsCAInfo`): the
  workload could read the secret. `mount` exits 1 before serving, naming
  the remote, key and path; `host` refuses the open (`mount_failed`).

The remotes are read at boot: a change takes effect at the next `mount` or
host start. Each mirrored remote is pushed to in the background, never
delaying a save, and gets one last push within `--push-grace` at a stop
([remotes](remotes.md#tree-volumes)).

`agentfs host` reads the file the same way. The keys tree volumes build:

| Key | Type | Default | Meaning and validation |
|---|---|---|---|
| `agentfs.overlayLimit` | positive size | `32m` | Bounds each tree's overlay: the memory the actor holds for changes history has not built yet, estimated per changed entry ([trees](trees.md#history-trails-the-files)). Over it, a call that starts new work in that tree waits for the builder, as over the lag limit. Read at every mount and host; the last value set wins. A value that is not a positive size (`0`, `-1`, `x`) refuses the mount (exit 1) |
| `remote.<name>.url` | URL or path | none: a section without one is no remote | A remote the volume mirrors: a path, `file://`, `http://`, `https://` or SSH URL, each reached through the `git` program, SSH by OpenSSH; no build feature is needed ([remotes](remotes.md#which-remotes-a-tree-volume-mirrors)). Its pushes run; a failed, diverged or refused push is logged on stderr (`tree PushFailed`, `tree PushDiverged`, `tree PushRefused`, `tree PushHeldBy`, then `tree PushSettled` once it clears), never alarmed: logged `not built: remote.<name>.url (alarms)`. A URL with a password, or an `http(s)` URL with a user, leaves the remote out |
| `remote.<name>.pushurl` | URL or path | `url` | Where pushes go; wins over `url`, as in git |
| `remote.<name>.agentfsRootBranch` | branch name | unset: the volume's refs only | Also push the volume's root to `refs/heads/<value>` on this remote, created or fast-forwarded, never forced. A short branch name by git's rules; `HEAD`, a leading `-`, `refs/...`, `agentfs` and `agentfs/...` leave the remote out. A new value never deletes or moves the branch under the old one ([the published branch](remotes.md#the-published-branch)) |
| `remote.<name>.agentfsFilesBranch` | branch name | unset: no files branch | Keep one folder of `refs/heads/<value>` on this remote equal to the volume's live files, as plain files, and land every commit someone else puts there ([files branches](branches.md)). Needs `agentfsFilesFolder`. A name `agentfsRootBranch` refuses, that key's own branch, `agentfs-retry/...`, or a second remote naming a files branch leaves the remote out |
| `remote.<name>.agentfsFilesFolder` | relative path | none: required with `agentfsFilesBranch` | The folder of the files branch agentfs keeps, such as `config`. Not a path git accepts, or set without `agentfsFilesBranch`: the remote is left out |
| `remote.<name>.agentfsFilesCheck` | duration, at least `1s` | `30s` | How often the files branch is read for others' commits. Another value, or set without `agentfsFilesBranch`: the remote is left out |
| `remote.<name>.agentfsFilesPattern` | pattern, in `.gitignore`'s syntax; may be set many times | unset: every file | Which of the live files the files branch shows, the last pattern that matches a file or a folder above it deciding, `!` leaving out; a commit there that touches another path is refused ([which files it shows](branches.md#which-files-it-shows)). Every value is read, in order. An empty value or a comment, `!` patterns alone, or set without `agentfsFilesBranch`: the remote is left out |
| `remote.<name>.agentfsGithubEnvironment` | name of a GitHub environment, 1 to 255 characters | unset: GitHub is told nothing | Show on GitHub, as a Deployment to this environment, whether each change someone merges to the files branch is waiting, live or refused ([on GitHub](branches.md#on-github)). The remote is then an `https://` repository on GitHub with `agentfsCredentials`; on any other the status alone is left out, with a line on stderr. An empty value, or set without `agentfsFilesBranch`: the remote is left out |
| `remote.<name>.agentfsPushInterval` | duration, or `0` | `1m`; for a home, `0` | The least time between the starts of two syncs of the volume's history to this remote, and, counted apart, of two publishes to its files branch; changes that come meanwhile go together in the next. `0`: a sync after every change. It never delays a save, and a stop or a move does not wait for it to send the history ([how often a remote is synced](remotes.md#how-often-a-remote-is-synced)). Another value leaves the remote out |
| `remote.<name>.agentfsMaxBlobSize` | positive size | no limit | The largest file this remote takes. On a volume's home a call that would make a recorded file larger answers `EFBIG`, and a patch that writes one is held `too_large`; database groups are exempt. It does nothing on a mirror ([a remote's largest file](remotes.md#a-remotes-largest-file)). Another value leaves the remote out |
| `remote.<name>.agentfsMaxPushSize` | positive size | no limit | The largest git pack one push to this remote may send. A larger push is sent in steps under the volume's own refs ([a remote's largest push](remotes.md#a-remotes-largest-push)). Another value leaves the remote out |
| `remote.<name>.agentfsCredentials` | absolute path | none | HTTP and HTTPS only: a token or `username=`/`password=` lines, as for the recording engine ([HTTPS](#https-and-http-remotes)) |
| `remote.<name>.agentfsCAInfo` | absolute path | none: the system's CAs | HTTPS only: a PEM file of the CAs the remote's certificate is checked against (a home, a mirror or the patch remote alike), given to its `git` as `http.<url>.sslCAInfo` through the environment and read at each call ([remotes](remotes.md#http-and-https)) |
| `remote.<name>.agentfsSshKey` | absolute path | none | SSH only: the private key ([SSH](#ssh-remotes)); exactly one of this and `agentfsSshAgent` |
| `remote.<name>.agentfsSshKeyPassphrase` | absolute path | none | SSH only, with `agentfsSshKey`: the key's passphrase |
| `remote.<name>.agentfsSshAgent` | absolute path | none | SSH only: an ssh-agent's Unix socket |
| `remote.<name>.agentfsKnownHosts` | absolute path | none | SSH only, and required there: the known_hosts file the host key is checked against |
| `remote.<name>.proxy` | as `http.proxy`, or empty | `http.proxy` | This remote's HTTP proxy; empty: none ([Proxies](#proxies)) |
| `http.proxy` | `http://host[:port]` or `host[:port]` | unset: no proxy | The proxy of every remote without its own `proxy` |
| `agentfs.loginDir` | absolute path | unset: beside the remote's repository, in the state area | Where agentfs writes the copies `git` and `ssh` read of every remote's login, key and passphrase, a directory per repository. For a state area on a disk that leaves the machine: the CSI driver sets it for a volume on [a disk of its own](csi.md#16-volumes-on-a-disk-of-their-own). A relative path leaves every remote out |
| `agentfs.patchRemote` | a mirrored remote's name, or `none` | the only remote, when exactly one is mirrored; else none | Where each patch run fetches the volume's inbox from (`refs/agentfs/<volume>/v<major>/inbox/*`, into `<state>/inbox.git`; [patches](patches.md)). With none, the patches already in the inbox still run. A name that is no mirrored remote refuses the patch run (logged `tree PatchBlocked`); the volume serves anyway |
| `agentfs.patchFetchTimeout` | duration, or `0`/`off` | `30s` | How long a patch run's fetch (a boot's, `agentfs patch apply`'s, or a served volume's after its patch remote's ref watch moved) waits for the patch remote to list its inbox; the patches listed are then fetched with no time limit but the stall limits. The start of a volume with no home remote waits at most 30 s in all, transfer included, whatever this says; the volume then fetches again while it serves. On timeout or failure it logs `tree PatchFetchFailed` and runs what the inbox holds. A served volume fetches on a thread of its own, one fetch at a time, again after a failure (5 s, doubled to 10 minutes) until one succeeds, and runs its queue live once it ends, so a slow remote never holds the loop's other work. `0` or `off` skips the fetch |
| `agentfs.livePatches` | bool | `false` | Whether the volume takes live patches ([patches](patches.md#live-patches)): `true`, and a patch whose tip carries `Agentfs-Land: live` lands while the volume serves, only as a fast-forward of its parent. Unset or `false`, every live patch is held `not_live` at every run, nothing written, whatever the patch remote let through. The CSI driver writes it into a volume's `volume.config` from its claim's frozen `live-patches` annotation; on any other volume the operator sets it here |
| `agentfs.patchAccept` | `cleanMerge`, `approval` or `command` | `cleanMerge` | `cleanMerge` lands each patch the fork rules land. `approval` and `command` are not built: logged `not built: agentfs.patchaccept (patches)`, and a patch they would accept is held `not_judged`. Any other value refuses the patch run (logged `tree PatchBlocked`) |

A mirrored remote holds the volume's refs under
`refs/agentfs/<volume>/v<major>/` (`root`, collision refs, rows) and its
notes under `refs/notes/agentfs/<volume>/v<major>/`, beside the plain
branch `agentfsRootBranch` names ([the layout](remotes.md#the-layout-on-a-remote)).

## `[agentfs]`

| Key | Type | Default | Meaning and validation |
|---|---|---|---|
| `agentfs.volume` | name | none: required | The volume's name, set by `agentfs init --volume`. Unique within any repository it pushes to; it names the branch and `refs/agentfs/<volume>/*`. Letters, digits, `.`, `_`, `-`, starting with a letter or digit, no `..`, not ending in `.lock` or `.` |
| `agentfs.branch` | branch name | `agentfs/<volume>` | The history branch, set by `agentfs init --branch` |
| `agentfs.respectTreeRules` | boolean | `false` | Whether `.gitignore` and `.gitattributes` tracked in the tree take part in path rules. With `false` they are content only |
| `agentfs.commitWindow` | duration | `200ms` | Records this close in time become one commit |
| `agentfs.pushInterval` | duration | `60s` | How often each remote is pushed; also the base of the failure backoff, which doubles up to `max(pushInterval, 15m)` |
| `agentfs.sweepInterval` | duration, at least `1s` | `30s` | How often the mount records files held open and retries failed records |
| `agentfs.repackInterval` | duration, at least `1m`, or `0`/`off` | `1h` | How often the commit loop (`run`, `serve-history`) repacks the history with `git repack -d --geometric=2`, delta-compressing versions of files changed in place. Needs the `git` CLI; skipped when nothing is loose, and tried again a second later while a push runs; a failure raises `RepackFailed`. git runs with one thread and bounded windows, about 256 MiB, in a cleared environment; commits wait while it runs, and a stop kills it. `0` or `off` never repacks |
| `agentfs.patchRemote` | remote name, or `none` | the only remote, when exactly one is configured; else none | Where the patch queue is fetched from at mount, and the only remote that gets the queue push (status ref, `applied/<n>`, deleted `inbox/<n>`). A name that is not a valid remote means none. With none, patches already in the local inbox still apply. A linked fork does not read this key: its queue is always on its fork remote, so `none` on a source leaves its forks' queues on |
| `agentfs.patchFetchTimeout` | duration, or `0`/`off` | `30s` | How long the history service's start waits for the inbox fetch; on timeout or failure it raises `PatchFetchFailed` and applies what is already fetched. `0` or `off` skips the fetch |
| `agentfs.patchAccept` | `cleanMerge`, `approval` or `command` | `cleanMerge` | The acceptance rule: whether a patch that merges cleanly onto the head may land. `cleanMerge` lands it. `approval` lands it once `refs/agentfs/<volume>/approved/<n>` on the patch remote names its tip; until then it is set aside, awaiting approval, and a replaced patch needs approving again. `command` runs `$GIT_DIR/hooks/patch-accept` without a shell, in an empty environment but `PATH`, with the candidate as JSON on stdin (schema 1: `volume`, `inbox`, `tip`, `base`, `head`, `merged_tree`, `commits`, `paths`, `barrier`): exit 0 lands it, 1 holds it as `refused` (its first line of stderr is the message), 75 sets it aside awaiting the hook; any other status, a signal, the timeout or a hook that cannot start leaves it not judged and raises `PatchRuleFailed`. A set-aside patch is judged again at every run. Any other value fails the volume (`BadChoice`) |
| `agentfs.patchAcceptTimeout` | duration above zero | `60s` | How long the `patch-accept` hook may run; at the timeout its process group is killed and the patch is not judged. `0` is refused (`TooShort`) |
| `agentfs.patchIntegrate` | `merge` or `rebase` | `merge` | How a patch is merged onto the branch head, by the `git` program. `merge` merges the patch's whole diff (`git merge-tree` against its base); `rebase` replays its commits one by one and holds it as a `conflict` at the first that conflicts. Either way it lands as one commit. Both use the merge drivers the operator's `$GIT_DIR/info/attributes` names: a built-in one (`merge=union`) or a `merge.<name>.driver` of the repository's config; the tree's `.gitattributes` never steer a merge. A configured driver whose program is not an executable file (looked up in a fixed `PATH`), or one that is killed or exits above 128, leaves the patch not judged (`merge driver <name>`) and raises `PatchRuleFailed` (rule `merge`); one that exits 1 to 128 is a conflict. The image ships `mergiraf` for a `merge.mergiraf.driver` (docs: its `--git` form). Any other value fails the volume (`BadChoice`) |
| `agentfs.patchNotifyUrl` | an `http://` URL, or `https://` in a build with the `https` feature, with no user or password | unset: no webhook | Where every change of the patch queue's verdicts is POSTed ([patches](patches.md)): after each queue run (at the history service's start) and each judging under a daemon, one notice as `application/json` (schema 1: `schema`, `volume`, `branch`, `head`, `status`, `changes` of `inbox`, `patch`, `from`, `to`, `landed`, and `apply` when it answers an apply call: `{"kind":"landed","landed":[...]}` or `{"kind":"attached","message":...}`), with `Idempotency-Key: <volume>:<status commit>`, no redirects followed. A 2xx is delivered; anything else raises `NotifyFailed`, and the next queue run or apply sends the same changes again (at least once: dedupe on volume, inbox, patch and verdict). The `$GIT_DIR/hooks/patch-notify` hook, when it exists, gets the same notice on stdin, run without a shell in an empty environment but `PATH`; exit 0 is delivered. Under CSI it cannot be set (no `[agentfs]` key can). Another scheme, or a URL carrying userinfo (`user:token@`), fails the volume (`NotifyUrl`, the value echoed with its userinfo as `***`): the token goes in `agentfs.patchNotifyCredentialFile` |
| `agentfs.patchNotifyCredentialFile` | absolute path | unset: no `Authorization` header | A file whose contents (trimmed) the notify webhook sends as `Authorization: Bearer <token>`; read at each notice, and one that cannot be read fails that notice (`NotifyFailed`). A relative path fails the volume (`RelativePath`) |
| `agentfs.patchNotifyTimeout` | duration above zero | `30s` | How long the `patch-notify` hook (its process group is then killed) and the notify webhook may take; past it the notice failed (`NotifyFailed`). `0` is refused (`TooShort`) |
| `agentfs.lfsThreshold` | positive size | unset: no size rule | Content larger than this (strictly `>`) is stored as Git LFS instead of a git blob. Unset, only `agentfs.store=lfs` and `filter=lfs` in `info/attributes` select LFS. Setting it needs an LFS server for every remote (see [Git LFS](#git-lfs)) |
| `agentfs.forkRefs` | `branch` or `hidden` | `branch` | The push target new forks of this volume get (see [forks](forks.md)), written into each fork's identity as `agentfs.fork.pushTarget`: `branch` pushes a fork's history to `refs/heads/agentfs/<fork>` on its fork remote, where CI and pull requests can act on it; `hidden` keeps it at `refs/agentfs/<fork>/history`, never under `refs/heads/`. Read only when a fork is created: changing it moves no fork that exists, so forks already pushing branches keep doing so until they finish or are abandoned. Any other value fails the volume (`BadChoice`). Under CSI it cannot be set: the default applies |

Operator path rules are not config keys: they are `<state>/git/info/exclude`
(git ignore syntax: paths never recorded when new) and
`<state>/git/info/attributes` (`-agentfs` and the other `agentfs.*`
attributes; see [Operator attributes](#operator-attributes)).

The `agentfs.patch*` keys configure the patch queue (see [patches](patches.md)). With
none set, a volume with one remote takes patches from it, lands a patch
that merges cleanly (`cleanMerge`, by `merge`) and notifies no one. A
volume whose integrator approves each patch, rebases, and hears every
verdict change might set:

```ini
[agentfs]
	patchAccept = approval
	patchIntegrate = rebase
	patchNotifyUrl = https://integrator.example/agentfs
	patchNotifyCredentialFile = /run/secrets/agentfs/notify-token
```

Two hooks are files in the state area's git directory, not keys:
`hooks/patch-notify` gets every notice when it exists, and
`hooks/patch-accept` judges each cleanly merged patch with `patchAccept =
command` (missing, every such patch is not judged). Merge drivers are
`merge=<name>` lines in `info/attributes` and git's own
`merge.<name>.driver` keys ([the runbook](runbooks/patch-queue.md#6-configuration)).
Under CSI, a remote object holds a remote's keys, and the class names it.

### Remotes modes

A volume's push sections decide how its history leaves the node (see [remotes](remotes.md)), in one of three modes, which `agentfs status` prints as its
`remotes:` line and telemetry reports as the gauge `agentfs.remotes.mode`
(attribute `mode`, value 1). Zero remotes is never an error and needs
nothing declared: remotes can come and go.

| Mode (`mode`) | When | What happens |
|---|---|---|
| pushed (`pushed`) | one or more valid `[remote "<name>"]` push sections | each is pushed; invalid sections beside them raise `RemoteMisconfigured` |
| none valid (`none_valid`) | push sections, all invalid | nothing is pushed; each raises `RemoteMisconfigured`; never called local-only |
| local-only (`local_only`) | no push section | nothing is pushed and no alarm is raised: `agentfs push` prints `local-only: nothing to push` and exits 0; DeleteVolume keeps the worktree whatever `onDelete` says (an unlinked fork: `onDelete: delete` removes it unpushed); forks publish into its own history |

A section with `agentfsForkRemote = true` is not a push section. A remote
added later gets all the history, with nothing else to change: the
branch, and after it the refs of every fork the volume received while
local-only, create-only (a remote holding one at another commit fails
the push and keeps its value). DeleteVolume waits until every remote
holds them too. A remote removed again makes the volume local-only
again.

A fork of a local-only source with no `agentfsForkRemote` section
publishes into the source's own history: `refs/heads/agentfs/<fork>`
(or its hidden ref), `refs/agentfs/<fork>/change` and `/finish` in the
source's state area, through the source's running daemon when one holds
its lock, else under that lock. Nothing applies it: whatever reads the
source's history does the gating. The fork records where the source is
in `agentfs.fork.sourceState`. An unlinked fork (`agentfs.fork.link =
unlinked`) of such a source records no path: nothing it does reaches
the source.

An unlinked fork of any source never pushes to the source's remotes,
flagged or not: its remotes mode comes from its own remotes file
(`agentfs.fork.remotes`) alone, and without one it is local-only. A
local-only unlinked fork is the one volume whose history is not held:
DeleteVolume with `onDelete: delete` removes it unpushed.

### `[agentfs "identity"]`

Templates for commit identities (see [recording](recording.md)). Variables: `{volume}`,
`{namespace}`, `{pod}`, `{podUid}`, `{node}`, `{replica}`, and in author
templates also `{uid}` and `{gid}`. They come from the pod flags
(`--namespace`/`AGENTFS_NAMESPACE`, `--pod`/`AGENTFS_POD`,
`--pod-uid`/`AGENTFS_POD_UID`, `--node`/`AGENTFS_NODE`,
`--replica`/`AGENTFS_REPLICA`). An unknown variable, an unclosed `{`, or a
rendered identity that is empty or contains `<`, `>` or a newline is an
error.

With several mounts of one volume (see [library/core](library/core.md)), the history service
renders these templates once per front, with that front's pod flags,
and commits each front's changes with its own identity. A template that
does not render for a front's pod flags refuses that front when it
connects. If the templates change across a service restart so that a
record already journaled no longer renders, that record is committed
with the service's own committer, keeping the pod's trailers, and the
`IdentityFallback` alarm says so.

| Key | Default |
|---|---|
| `agentfs.identity.committerName` | `{replica}` |
| `agentfs.identity.committerEmail` | `{podUid}@{volume}.agentfs.invalid` |
| `agentfs.identity.authorName` | `uid-{uid}` |
| `agentfs.identity.authorEmail` | `uid-{uid}@{volume}.agentfs.invalid` |

### `[agentfs "fork"]`

A fork's identity (see [forks](forks.md)), fixed when the fork is created
(`agentfs fork create`, or CSI CreateVolume with a fork class) and written
in the fork's own state-area config, beside `agentfs.volume`. Never set
them by hand, and never in an include: a fragment that sets any of them
fails with `IncludeSetsIdentity`. `source` and `base` are set together,
or neither, and `pushTarget`, `link`, `sourceState` and `remotes` only with them
(`PartialForkIdentity`), and `baseChangeLine` and `sourceIsFork` likewise; a fork's config
must not set `agentfs.branch`.
A fork's history ref is its push target. A linked fork's only push
remote is its fork remote (see `agentfsForkRemote`), or, for a fork of a
local-only source, none: it publishes into the source's history
([Remotes modes](#remotes-modes)). An unlinked fork's push remotes are
the sections of its own remotes file, or none: it is local-only, and it
has no patch queue. A linked fork's patch queue is on its fork remote,
where its own forks roll their changes up; a fork of a local-only source
has none.

| Key | Type | Default | Meaning and validation |
|---|---|---|---|
| `agentfs.fork.source` | name | unset: not a fork | The source volume's name, as `agentfs.volume` |
| `agentfs.fork.base` | full commit id | unset: not a fork | The source branch's head when the fork was created: 40 lowercase hex digits |
| `agentfs.fork.baseChangeLine` | full commit id | unset: the fork's first checkpoint starts its own change line | The source's change-line tip (`refs/agentfs/<source>/change-line`) when the fork was created, written by fork create only when the source had one and base reaches it: the first parent of the fork's first checkpoint. Set without a fork identity, it fails the fork (`PartialForkIdentity`); not a full commit id, `BadForkBase` |
| `agentfs.fork.sourceState` | absolute path | unset: publishes to a fork remote | A linked fork of a local-only source: the source's state area, written at create; the fork publishes into its history there, unless a section sets `agentfsForkRemote`. A relative path fails the fork (`RelativePath`), and so does any value in an unlinked fork (`UnlinkedSourceState`) |
| `agentfs.fork.link` | `linked` or `unlinked` | `linked` | Whether the fork delivers back to its source ([forks](forks.md)), from `fork create --link` or a fork class's `link` at create (written only for `unlinked`), never changed after. `linked`: its finish publishes the change to its fork remote, or into a local-only source's history; it waits and alarms while it cannot reach it, and never delivers anywhere else. `unlinked`: an independent fork that pushes its history ref only to its own remotes (`agentfs.fork.remotes`; none: local-only) and delivers nothing: `fork finish` refuses it (`Unlinked`), it has no `fork status`, and DeleteVolume treats it as any worktree. Any other value fails the fork (`BadChoice`) |
| `agentfs.fork.remotes` | absolute path | unset: an unlinked fork is local-only | An unlinked fork's own remotes (see [forks](forks.md)), from `fork create --remotes FILE` at create (a fork class's `remotes` is not built). The file is read alone at every open: its `[remote "<name>"]` sections are the fork's push remotes, with the same keys and modes as any volume's, and its `lfs.url` and `lfs.pushurl` the fork's (the source's are never read); it may hold nothing else (`ForkRemotesKey`, also for `agentfsForkRemote`), must be a readable file (`ForkRemotesUnreadable`) and must not be inside the backing tree or the mount point (`IncludeExposed`). A relative path fails the fork (`RelativePath`), and so does any value in a linked fork (`LinkedForkRemotes`) |
| `agentfs.fork.sourceIsFork` | boolean | unset: the source is not a fork | `true` when the fork's source was itself a fork at create, written by fork create: the fork's finish rolls its change up into the source's patch queue on the fork remote, as the source's next inbox number, instead of publishing change and finish refs; once the source has finished, it publishes as a top-level fork and raises `ForkParentFinished`. Set without a fork identity, or by an include, it fails the fork (`PartialForkIdentity`, `IncludeSetsIdentity`) |
| `agentfs.fork.pushTarget` | `branch` or `hidden` | `branch` | Where the fork's history is kept and pushed, from the source's `agentfs.forkRefs` at create (written only for `hidden`): `branch` is `refs/heads/agentfs/<fork>`, `hidden` is `refs/agentfs/<fork>/history`. Any other value fails the fork (`BadChoice`) |

### `[agentfs "start"]`

A started volume's start point (see [remotes](remotes.md)): the commit of
another worktree's branch it began from, written once in its own
state-area config when it is created (CSI CreateVolume with a class's
`startFrom`) and never changed. Never set them by hand, and never in an
include (`IncludeSetsIdentity`). All three are set together, or none
(`PartialStartPoint`); they are read as a `startFrom` value is
(`BadStartPoint`). A started volume's own branch is still
`agentfs/<volume>`: it never writes its start branch. At every push to
the start remote, the push lists the start branch and raises
`StartBranchMoved` while it holds commits this volume has not taken in
or accepted ([start-branch-moved runbook](runbooks/start-branch-moved.md)).

| Key | Type | Default | Meaning and validation |
|---|---|---|---|
| `agentfs.start.remote` | name | unset: not started | The start remote: a push section of the volume's own settings |
| `agentfs.start.branch` | branch name | unset: not started | The start branch, without `refs/heads/` (`agentfs/<old volume>`); never a `refs/...` name, never this volume's own branch |
| `agentfs.start.commit` | full commit id | unset: not started | The pinned commit: the start branch's tip or an ancestor of it when the volume was created; 40 lowercase hex digits |

## Operator attributes

A tree volume, which every launcher runs, reads
`<state>/history.git/info/attributes` and accepts only part of this table (**Tree volumes**, below). The recording engine's state area reads
`<state>/git/info/attributes`, which uses git's attribute syntax. `agentfs.store`,
`agentfs.commit`, `agentfs.coalesce`, `agentfs.group` and `agentfs.maxSize`
count only there, never in a tracked `.gitattributes`, whatever
`agentfs.respectTreeRules` says ([recording](recording.md) covers `-agentfs` and `filter=lfs`).

| Attribute | Values | Default | Meaning and validation |
|---|---|---|---|
| `-agentfs` | | | Never record this path's content (a removal of a tracked path is still recorded) |
| `agentfs.store` | `blob` or `lfs` | unset: by size and attributes | Force a git blob or Git LFS; `blob` does not override `filter=lfs` ([Git LFS](#git-lfs)) |
| `agentfs.commit` | `close` or `fsync` | `close` | `fsync` puts the path in the `fsync` class for databases: recorded as a whole group, at `fsync`, by a timer, at the group's last close and at unmount |
| `agentfs.coalesce` | duration, at least `1s` | `30s` | For the `fsync` class: the least time between two captures of a group at `fsync`, and the timer's delay, so the most a change waits. A group uses its members' smallest |
| `agentfs.group` | name | unset: the path alone | For the `fsync` class: paths in one directory with the same group and the same stem (`app.db`, `app.db-wal`, `app.db-journal`) are captured together |
| `agentfs.maxSize` | positive size (`k`, `m`, `g`: powers of 1024) | unset | Any path: content larger than this is refused (`PathRefused`, reason `max_size`), whether stored as a blob or LFS. In a group, it refuses the whole capture |

**Tree volumes** (`agentfs init` and `mount`) read `<state>/history.git/info/exclude`
and `<state>/history.git/info/attributes` when the volume opens
([trees](trees.md#rules-and-the-untracked-area)). They accept `-agentfs`,
`agentfs.commit=fsync` and `agentfs.group=sqlite` of the attributes above
([members and points](trees.md#members-and-points)): `agentfs.commit=fsync`
makes a file a member of a group, recorded at its points, a group of one
without `agentfs.group`; `agentfs.group=sqlite` makes the database's `-wal`,
`-journal` and `-mj*` files its members, and its `-shm` untracked. Both
assign values on a line of their own, never in a macro. Any other
`agentfs.<name>` attribute, `filter=lfs` and `agentfs=<value>` refuse the
volume, before anything is written, with
`info/attributes line N: agentfs.size=x is not built for tree volumes`;
`agentfs.commit` other than `fsync` with `agentfs.commit takes fsync only`;
`agentfs.group` without `agentfs.commit=fsync` on its line, or with another
kind than `sqlite`, with `info/attributes line N: agentfs.group=sqlite
without agentfs.commit=fsync would record part of a group`. Other git
attributes are accepted and change nothing.

Values of `agentfs.commit`, `agentfs.coalesce` and `agentfs.maxSize` are
checked when the volume opens: a bad one fails `front`, `run`, `record`
and the other commands with
`info/attributes line N: agentfs.coalesce=100ms: ...`. Attributes of
other names are not checked, as in git. For SQLite on a tree volume, in
`<state>/history.git/info/attributes`:

```text
*.db* agentfs.commit=fsync agentfs.group=sqlite
```

On the recording engine, in `<state>/git/info/attributes`, the same line may
add `agentfs.coalesce=30s`; a tree volume refuses that attribute (`is not
built for tree volumes`).

## `[lfs]`

git-lfs's own global keys, read from the same config file (never from a
tracked `.lfsconfig`, which is content only). They apply to every remote
and win over the per-remote keys, as in git-lfs; see [Git LFS](#git-lfs).

| Key | Type | Default | Meaning and validation |
|---|---|---|---|
| `lfs.url` | `http(s)://` URL, `file://` URL or path | unset | The LFS endpoint for every remote |
| `lfs.pushurl` | as `lfs.url` | unset | Where LFS uploads go for every remote |
| `lfs.concurrenttransfers` | integer, 1 to 64 | `8` | How many LFS objects each remote's transfer moves at once (see [Transfers](#transfers)) |

A bad value does not stop the volume: every remote is reported as
misconfigured instead.

## `[http]`

git's own proxy key, read from the same config file only. Proxy
environment variables (`HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`,
`NO_PROXY`) are never read; see [Proxies](#proxies).

| Key | Type | Default | Meaning and validation |
|---|---|---|---|
| `http.proxy` | `http://host[:port]` or `host[:port]` | unset: no proxy | The HTTP proxy of every remote that has no `remote.<name>.proxy`. The port defaults to 1080, as in git. A user or password, `https://` and `socks://` proxies and a path are refused, and a bad value makes every remote misconfigured |

## `[remote "<name>"]`

One section per push remote; every section with a `url` is a remote. The
standard git keys are read, plus agentfs's own. `remote.<name>.push`,
`fetch` and every other git key are ignored: pushes send only the volume's
own refs, as explicit refspecs, never forced.

| Key | Type | Default | Meaning and validation |
|---|---|---|---|
| `url` | URL or path | none: required | Where the remote is |
| `pushurl` | URL or path | `url` | Where pushes go; wins over `url`, as in git. Everything below is checked against the push URL |
| `agentfsMaxBlobSize` | positive size | no limit | The largest blob this remote accepts. Checked before each commit; with several remotes the smallest limit applies |
| `agentfsMaxLfsObjectSize` | positive size | no limit | The largest LFS object this remote's LFS server accepts. With several remotes the smallest applies when files are recorded: larger content stored as LFS is refused (`PathRefused`, `lfs_object_too_large`). A push also checks its own remote's limit before uploading (see [Size limit](#size-limit)) |
| `agentfsMaxPushSize` | positive size | no limit | The largest git pack one push to this remote may send, measured before connecting. A larger backlog is pushed in first-parent steps (`PushLimited`); a single commit over it fails as `too_large`. LFS uploads are not counted (see [Push size](#push-size)) |
| `agentfsCredentials` | absolute path | none | HTTP and HTTPS only: a file holding a token or `username=`/`password=` lines (see [HTTPS](#https-and-http-remotes)) |
| `agentfsSshKey` | absolute path | none | SSH only: the private key (see [SSH](#ssh-remotes)). An SSH remote needs exactly one of this and `agentfsSshAgent` |
| `agentfsSshKeyPassphrase` | absolute path | none | SSH only, with `agentfsSshKey`: a file holding the key's passphrase (one trailing newline dropped). Needed for an encrypted key; not read for an unencrypted one |
| `agentfsSshAgent` | absolute path | none | SSH only: the Unix socket of an ssh-agent whose identities are offered instead of a key file. `SSH_AUTH_SOCK` is never read |
| `agentfsKnownHosts` | absolute path | none | SSH only, and required there: the known_hosts file the server's host key is checked against |
| `lfsurl` | `http(s)://` URL, `file://` URL or path | derived from the remote's URL | The Git LFS endpoint for this remote, as in git-lfs, unless `lfs.url` is set (see [Git LFS](#git-lfs)); on an `agentfsForkRemote` section, before `lfs.url` |
| `lfspushurl` | as `lfsurl` | `lfsurl` | Where LFS uploads go, unless `lfs.pushurl` or `lfs.url` is set; on an `agentfsForkRemote` section, before them |
| `agentfsLfsCredentials` | absolute path | none | The credential file (same format as `agentfsCredentials`) for an LFS endpoint on another host or port than the push URL; never sent to any other host |
| `proxy` | as `http.proxy`, or empty | `http.proxy` | This remote's HTTP proxy, as in git; an empty value means no proxy for this remote. It carries the remote's `https` git traffic and all its LFS requests, never SSH or plain `http://` git traffic (see [Proxies](#proxies)) |
| `agentfsPush` | `branch` or `changeLine` | `branch` | What this remote's push sends to the volume's branch ref there (`refs/heads/agentfs/<volume>`, or `agentfs.branch`): `branch`, every recorded commit; `changeLine`, the change line (`refs/agentfs/<volume>/change-line`): only the checkpoints `agentfs checkpoint` cuts and the patches they merged. Claims, divergence, backlog and the LFS upload are judged against what it sends; nothing is pushed there before the first checkpoint. The patch queue's push is unchanged. Any other value misconfigures the remote |
| `agentfsForkRemote` | boolean | `false` | This section is only for forks of the volume (see [forks](forks.md)): never one of the volume's own push remotes, never its patch remote, and its limits never apply to the volume's records. With one such section, forks push there; with none, forks push to the volume's patch remote; two or more such sections are all invalid and forks are refused (`NoForkRemote`). While `lfs.url` or `lfs.pushurl` is set (the source's LFS store), such a section must set its own `lfsurl` or `lfspushurl`, which it then uses before the global keys; without one it is invalid (`RemoteMisconfigured`: a fork remote must name its own LFS endpoint), so a fork's LFS objects never reach the source's store |

The remote's name must be a valid agentfs name (as for `agentfs.volume`;
git accepts `team/backup`, agentfs does not), because it names the push
state file and appears in metrics.

**A remote is misconfigured** (left out, `RemoteMisconfigured`) when:

| Condition | Message names |
|---|---|
| the name is not a valid agentfs name | `remote.<name>` |
| `agentfsMaxBlobSize` is not a positive size | `remote.<name>.agentfsMaxBlobSize` |
| `agentfsMaxPushSize` is not a positive size | `remote.<name>.agentfsMaxPushSize` |
| `agentfsMaxLfsObjectSize` is not a positive size | `remote.<name>.agentfsMaxLfsObjectSize` |
| `agentfsPush` is not `branch` or `changeLine` | `remote.<name>.agentfsPush` |
| `proxy` is not a plain `http://` proxy without a user or password, or `http.proxy` is not | the key; a bad `http.proxy` misconfigures every remote |
| `lfs.concurrenttransfers` is not 1 to 64 | the key, for every remote |
| `agentfsCredentials`, `agentfsSshKey`, `agentfsSshKeyPassphrase`, `agentfsSshAgent`, `agentfsKnownHosts` or `agentfsLfsCredentials` is not an absolute path | the key |
| the push URL is SSH and `agentfsKnownHosts` is not set | `agentfsKnownHosts` |
| the push URL is SSH and neither or both of `agentfsSshKey` and `agentfsSshAgent` are set | both keys |
| `agentfsSshKeyPassphrase` is set without `agentfsSshKey` | `agentfsSshKeyPassphrase` |
| the push URL is SSH and `agentfsCredentials` is set | `agentfsCredentials` |
| the push URL is SSH and carries a password (`ssh://user:pw@host/…`) | `url` or `pushurl` |
| the push URL is SSH and has no host or a non-numeric port | `url` or `pushurl` |
| the push URL is not SSH and `agentfsSshKey`, `agentfsSshKeyPassphrase`, `agentfsSshAgent` or `agentfsKnownHosts` is set | the key |
| the push URL is SSH and the binary was built without the `ssh` feature | `url` or `pushurl` |
| the push URL is `https://` and the binary was built without the `https` feature | `url` or `pushurl` |
| `lfsurl`, `lfspushurl`, or the global `lfs.url` or `lfs.pushurl`, is not an `http(s)://` URL, a `file://` URL or a path (SSH and `git://` are refused) | the key; a bad global key misconfigures every remote |
| one of those is `https://` and the binary was built without the `https` feature | the key |

Problems with the files themselves (missing, unreadable, malformed) are
not misconfigurations: they fail each push attempt, with the usual alarm
and backoff, so a Secret mounted late or being rotated starts working as
soon as it is right. A missing or bad credential, key or passphrase, or an ssh-agent that cannot
be reached, fails as `auth`; a missing or unreadable known_hosts file as
`untrusted_host`.

`agentfs front` additionally refuses to start (an error, not an alarm)
when any remote section, valid or not, names a credentials, key or
known_hosts file under the backing tree or the mount point: the workload
could read the secret, or rewrite known_hosts to trust any host.

### Push size

Some hosts refuse pushes over a size (GitHub: 2 GiB per push).
`agentfsMaxPushSize` keeps every push to a remote under its limit:

```sh
git --git-dir /data/state/git config remote.origin.agentfsMaxPushSize 1g
```

Before each attempt, agentfs packs the commits the remote lacks (since
the last commit pushed) with libgit2 and counts the bytes, stopping as
soon as the limit is passed; nothing is sent until it fits.

- **Everything fits:** the push goes out as usual.
- **The backlog does not fit** (it grew during an outage): only the
  longest run of commits along the branch's first-parent chain that fits
  is pushed, with the LFS objects those commits reference. A `PushLimited`
  warning (log `agentfs.push_limited`, metric `agentfs.push.limited`) says
  how many commits are left, and the next step follows at once. Diverged
  refs and the patch queue's applied refs wait for the last step.
  `agentfs push` keeps stepping until the remote is up to date (`pushed
  <a>..<b> (push size limit: N commit(s) left, ...)` per step).
- **One commit alone does not fit:** the push fails as `too_large`
  (`PushFailed`, an error alarm, with backoff) and nothing is sent. Raise
  the limit, or move large files to LFS from now on
  ([stuck pushes](runbooks/stuck-pushes.md)).

Only the git pack counts: LFS objects go to their own server. The pack
libgit2 then sends can differ slightly from the one measured, so leave
some headroom under a hard server limit.

### Transports

The transport is chosen from the push URL, as libgit2 does:

| Push URL | Transport | Build |
|---|---|---|
| a path, `file://…` | local | default |
| `http://…` | smart HTTP | default |
| `https://…` | smart HTTP over TLS | `--features https` (OpenSSL) |
| `ssh://…`, `ssh+git://…`, `git+ssh://…` (any case), scp-like `[user@]host:path` | SSH | `--features ssh` (agentfs's SSH transport on russh; no OpenSSL) |
| `git://…`, anything else | not supported for pushing | |

scp-like syntax needs a `:` before any `/`, as in git; `[user@host:port]:path`
names a port. A local path with a `:` after a `/` (`/srv/a:b.git`) is
treated as local, but libgit2 built with `ssh` sends it to its SSH
transport, so with that feature its push fails (closed: nothing is
offered and no host is trusted). Avoid `:` in local remote paths.

### Proxies

Remotes reached through an egress proxy name it with git's keys, in the
volume's config (or an included fragment):

```ini
[http]
    proxy = http://proxy.internal:3128      # every remote
[remote "mirror"]
    url = https://git.internal/acme/r.git
    proxy = ""                              # this one connects directly
```

- `remote.<name>.proxy` wins over `http.proxy`; an empty value turns the
  proxy off for that remote (agentfs never reads `NO_PROXY`, nor any
  other proxy environment variable).
- A proxy is a plain HTTP proxy. It carries the remote's `https://` git
  traffic (libgit2) and every LFS request of the remote, wherever its
  endpoint is, with `CONNECT`, so certificates are still verified against
  the system trust store. SSH remotes' git traffic never uses it, nor
  does a plain `http://` git remote's: libgit2 connects to such a server
  directly, so only its LFS requests use the proxy (`agentfs status`
  says `LFS only`).
- Not supported, and refused as a misconfiguration: a user or password
  (proxy authentication), `https://` and SOCKS proxies.
- A proxy that is down or refuses the connection fails pushes as
  `unreachable`. `agentfs status` prints `proxy: <url> (<key>)` under each
  remote that has one, with `git and LFS` or `LFS only`.

### HTTPS and HTTP remotes

`agentfsCredentials` names a file holding either:

- git-credential lines, `username=<user>` and `password=<token>` (other
  keys are ignored), or
- a bare token (one trailing newline is dropped), used as the password
  with the URL's user, else `x-access-token`.

The file is read when a server asks for credentials and re-read whenever
its stat stamp (device, inode, size, mtime, ctime) changes; symlinks are
followed, so kubelet's Secret updates and a rename over the file are both
seen. The credential is given only to the push URL's host and port, once
per connection: a rejected one fails the push as `auth`. Without the file
a server that asks for credentials fails the push as `auth`. A TLS
certificate that libgit2's verification refuses (an unknown or
self-signed CA, a host name it does not cover) fails it as
`untrusted_host`; a TLS handshake that fails before the certificate is
checked (a server that drops it) is `unreachable`. libgit2 uses the system's CA store.

### SSH remotes

```ini
[remote "origin"]
    url = ssh://git@git.example.com/acme/agent-history.git
    agentfsSshKey = /run/secrets/agentfs/origin-ssh/ssh-privatekey
    agentfsKnownHosts = /run/secrets/agentfs/origin-ssh/known_hosts
```

- **Build:** `cargo build -p agentfs-cli --features ssh` (add `https` for both:
  `--features https,ssh`). Without it, SSH remotes are reported as
  misconfigured.
- **User:** the URL's (`git@` above), else `git`.
- **The key** is a private key in OpenSSH format
  (`BEGIN OPENSSH PRIVATE KEY`, what `ssh-keygen` writes by default) or
  PEM (`RSA`, `EC`, PKCS#8 `PRIVATE KEY`; not DSA). No `.pub` file is
  needed. Ed25519 is recommended: RSA signing uses the pure-Rust `rsa`
  crate, which has a timing side-channel advisory (RUSTSEC-2023-0071).
- **A key with a passphrase** needs `agentfsSshKeyPassphrase`, a file
  holding the passphrase (one trailing newline is dropped). OpenSSH
  format, PKCS#8 `ENCRYPTED PRIVATE KEY` (`ssh-keygen -m PKCS8`) and
  legacy RSA PEM with AES-128-CBC (`ssh-keygen -m PEM`) are decrypted;
  other legacy PEM encryption is refused with a hint to rewrite the key
  (`ssh-keygen -p -f <file>` writes OpenSSH format). The key is decrypted
  before connecting: without a passphrase file, or with a wrong
  passphrase (`cannot decrypt <key> with <file>`), the push fails as
  `auth` and nothing is offered. Both files are re-read when they change;
  after `ssh-keygen -p`, update the passphrase file too.

  ```ini
  [remote "origin"]
      url = ssh://git@git.example.com/acme/agent-history.git
      agentfsSshKey = /run/secrets/agentfs/origin-ssh/ssh-privatekey
      agentfsSshKeyPassphrase = /run/secrets/agentfs/origin-ssh/passphrase
      agentfsKnownHosts = /run/secrets/agentfs/origin-ssh/known_hosts
  ```

- **An ssh-agent** instead of a key file: `agentfsSshAgent` names its
  socket (an agent the operator runs, for example a sidecar that holds a
  hardware-backed key). It is connected after the host key check; each
  of its identities (keys and certificates) is offered once, in the
  agent's order, until the server accepts one. sshd counts each offer
  against `MaxAuthTries` (default 6), so keep a remote's agent to a few
  identities. A socket that cannot be reached, an empty agent, or an agent
  whose identities are all refused fails the push as `auth`, naming the
  socket and the fingerprints offered. The environment's `SSH_AUTH_SOCK`
  is never read: an agent is used only where it is configured.

  ```ini
  [remote "origin"]
      url = ssh://git@git.example.com/acme/agent-history.git
      agentfsSshAgent = /run/agentfs/ssh-agent.sock
      agentfsKnownHosts = /run/secrets/agentfs/origin-ssh/known_hosts
  ```

  Make one for the volume and add its public half as a deploy key with
  write access:

  ```sh
  ssh-keygen -t ed25519 -N '' -C agentfs-demo -f ./ssh-privatekey
  cat ./ssh-privatekey.pub   # add as a deploy key with write access
  ```

- **known_hosts** is an OpenSSH known_hosts file. Build it from the
  server's keys and **check the fingerprints out of band** (the hosting
  provider publishes them; `ssh-keygen -lf known_hosts` prints them):

  ```sh
  ssh-keyscan git.example.com > known_hosts              # port 22
  ssh-keyscan -p 2222 git.example.com > known_hosts      # another port: [git.example.com]:2222
  ssh-keyscan -H git.example.com > known_hosts           # hashed names work too
  ssh-keygen -lf known_hosts
  ```

  The key types the file lists for the host are asked for first, in file
  order, as OpenSSH does, so one of the server's keys is enough. A server
  that has none of the listed types is refused with "lists only ...".
- **What is checked:** before any authentication, the server's host key
  is looked up for the push URL's host (`[host]:port` on a port other
  than 22). Plain and hashed names, comma lists, `*` and `?` wildcards,
  `!` negation and `@revoked` lines are honoured. An unknown host, a changed key,
  a key type the file does not list for the host, or a revoked key fails
  the push as `untrusted_host`, and the key is never offered to that
  host. The message names the file, the host as looked up, the key type,
  its `SHA256:` fingerprint and the `ssh-keyscan` command to list the
  server's keys. Nothing is ever learned or written back; a changed key
  may be an attack, so confirm it before updating the file.
- **Host certificates:** an `@cert-authority` line trusts every host
  certificate its CA signed for the hosts it matches. When one matches
  the push URL's host, agentfs asks the server for a certificate first
  (a plain key line for the host still works with a server that has no
  certificate). A certificate is trusted only if it is a host
  certificate, its CA is on a matching `@cert-authority` line, neither the
  CA nor the certified key is `@revoked`, the CA's signature verifies, it
  is within its validity period, its principals include the URL's host
  (without the port, case-insensitively; a certificate with no principals
  is refused), and it has no critical options. Otherwise the push fails as
  `untrusted_host` before any key is offered, with the CA's fingerprint
  and a hint to inspect the certificate with `ssh-keygen -L -f`.

  ```sh
  # The CA's public key, from the server's administrator
  printf '@cert-authority *.git.example.com,[git.example.com]:2222 %s\n' \
    "$(cut -d' ' -f1,2 host_ca.pub)" > known_hosts
  ```

- **Rotation:** replace any of the files atomically (write a new file and
  rename it over the old one, or update the Secret); the next push uses
  it, without a restart. Like credentials, a key is given only to the
  push URL's host and port, once per connection; a rejected key fails
  as `auth`.

**In Kubernetes,** keep the files in a Secret mounted outside the backing
tree. The `kubernetes.io/ssh-auth` type uses the `ssh-privatekey` key; a
passphrase goes in the same Secret:

```sh
kubectl create secret generic agentfs-origin-ssh \
  --type=kubernetes.io/ssh-auth \
  --from-file=ssh-privatekey=./ssh-privatekey \
  --from-file=passphrase=./passphrase \
  --from-file=known_hosts=./known_hosts
```

```yaml
      volumeMounts:
        - { name: origin-ssh, mountPath: /run/secrets/agentfs/origin-ssh, readOnly: true }
  volumes:
    - name: origin-ssh
      secret: { secretName: agentfs-origin-ssh, defaultMode: 0400 }
```

The key file's permissions are not checked (kubelet's mode varies); what
protects it is that it is outside the mount, which `agentfs front`
enforces.

## `[agentfsPusher "<name>"]`

The pushers `agentfs serve-git` accepts on a tree volume
([patches](patches.md#serving-the-queue-over-git)), in the operator settings
file `<state>/config`: one section per pusher, read at every request, so a
change needs no restart. A request authenticates as a pusher with HTTP
Basic (user `<name>`, password its token: `http://<name>:<token>@host:port/`)
or `Authorization: Bearer <token>`; anything else is answered 401. Fetching
needs any pusher; what a push may write is the pusher's rights, judged
whole before git keeps anything. `mount` and `host` do not read these
sections, and log nothing for them:

```ini
[agentfsPusher "iac"]
	tokenFile = /run/secrets/agentfs/iac-token
	right = offer
```

| Key | Type | Default | Meaning and validation |
|---|---|---|---|
| `tokenFile` | absolute path | none: required | A file whose contents, trimmed, are the pusher's token; read at each request, compared in constant time. An unreadable or empty file authenticates no one. Keep it outside the mount |
| `right` | `offer`, `barrier`, `live`, `approve` or `integrator`; repeatable | none: fetch only | `offer`: create `refs/agentfs/<volume>/v0/inbox/<n>`, or move one whose patch has not landed, with a tip that reads as a patch (else the push is refused with the queue's reason, such as `merge_commit`). `barrier`: offer a tip carrying `Agentfs-Barrier: yes`, or replace a barrier patch with any tip (with `offer`). `live`: offer a live patch, a tip carrying `Agentfs-Land: live` whose parent is on the root's line (with `offer`; [patches](patches.md#live-patches)); the volume lands it live only when its own `agentfs.livePatches` is `true`, else holds it `not_live`. `approve` and `integrator`: accepted, and grant nothing (landing approvals are not built; the queue runs at a boot or `agentfs patch apply`). No right writes any other ref, or deletes one |

## Git LFS

Large files can be stored as Git LFS objects: history holds a small
pointer, and the content goes to an LFS server before the commits that
reference it are pushed (see [recording](recording.md)). Ordinary clones get the content with
`git lfs pull`. It is off until you choose what goes to LFS.

### What is stored as LFS

In order, for each regular file when it is recorded:

1. **Never LFS:** empty files, `.gitattributes`, `.gitmodules`,
   `.gitignore`, `.mailmap` (any spelling git treats as one), `.lfsconfig`,
   symlinks, and paths holding a tab, CR or LF or too long for a
   `.gitattributes` line.
2. **`filter=lfs`** in `<state>/git/info/attributes` (or in a tracked
   `.gitattributes` when `agentfs.respectTreeRules = true`): LFS.
   `agentfs.store=blob` does not override it.
3. **`agentfs.store=lfs` / `agentfs.store=blob`** in `info/attributes`.
4. **`agentfs.lfsThreshold`:** larger content (strictly `>`) is LFS.
5. Otherwise a git blob.

```sh
git --git-dir /data/state/git config agentfs.lfsThreshold 8m
printf '*.psd filter=lfs\n*.sqlite agentfs.store=blob\n' >> /data/state/git/info/attributes
```

`agentfsMaxBlobSize` does not apply to content stored as LFS. agentfs
keeps a block of `filter=lfs diff=lfs merge=lfs -text` lines for the LFS
paths at the end of the root `.gitattributes` **in history only**; the
backing tree's own `.gitattributes` is never changed. Settings take effect
at the next start of `serve-history` or `run`.

### Endpoints

Where each remote's objects go, in git-lfs's order (the first that is set
wins):

| Uploads (push) | Downloads (`lfs fetch`, the recording patch queue) |
|---|---|
| `lfs.pushurl` | |
| `lfs.url` | `lfs.url` |
| `remote.<name>.lfspushurl` | |
| `remote.<name>.lfsurl` | `remote.<name>.lfsurl` |
| derived from the remote's `pushurl`, else `url` | derived from the remote's `url` |

A section with `agentfsForkRemote` (see [forks](forks.md)) reads its own
`lfspushurl` and `lfsurl` before `lfs.pushurl` and `lfs.url`, and while a
global key is set it must have one, or it is invalid: the global keys name
the source's store, which a fork's objects must not reach.

| Remote URL | Derived endpoint |
|---|---|
| `https://github.com/acme/r.git` | `https://github.com/acme/r.git/info/lfs` |
| `https://git.example/acme/r` | `https://git.example/acme/r.git/info/lfs` |
| `/srv/r.git`, `file:///srv/r.git` | the files `/srv/r.git/lfs/objects/aa/bb/<oid>` (git-lfs's standalone-file layout) |
| `ssh://…`, scp-like | the endpoint `git-lfs-authenticate` names on the git server (run over agentfs's SSH transport, with the remote's key, known_hosts and user) |
| `git://…` | none: set `lfsurl` |

An explicit URL is used as written (no `/info/lfs` is added). `https`
endpoints need the `https` build feature. A tracked `.lfsconfig` is never
read; it only affects people who clone the history. `agentfs status`
shows each remote's upload endpoint and where its credentials come from,
or why it has none:

```text
remote:    origin https://github.com/acme/agent-history.git: last pushed …
           lfs: https://github.com/acme/agent-history.git/info/lfs (derived from remote.origin.url, credentials from agentfsCredentials)
```

### LFS credentials

A credential is only ever sent to its endpoint's origin (scheme, host and
port):

1. `remote.<name>.agentfsLfsCredentials`, if set (same format as
   `agentfsCredentials`: a token, or `username=`/`password=` lines);
2. else, if the endpoint has the push URL's origin, `agentfsCredentials`
   (GitHub, GitLab and Gitea derived endpoints work this way);
3. else a password in the endpoint URL;
4. else none (anonymous).

For an SSH remote's endpoint found with `git-lfs-authenticate`, the
header the command prints is the credential; `agentfsLfsCredentials` is
used only when it prints none. The answer is reused until it expires
(`expires_in`, `expires_at`), else asked for again at each push attempt.
A server without the command (GitHub, GitLab and Gitea have it; plain
`git-shell` does not) fails the push as `refused` at stage `lfs`: set
`lfsurl` for it. git-lfs's pure SSH protocol (`git-lfs-transfer`) is not
supported.

A separate LFS host never sees the git host's credentials, and an `http`
endpoint never gets those of an `https` remote. Redirects are not
followed; the remote's proxy, if set, carries LFS requests too, and
`HTTP(S)_PROXY` is ignored. The file is re-read when it
changes; `agentfs front` refuses one under the backing tree or the mount
point.

Two examples:

```ini
# GitHub: the derived endpoint, the same token.
[remote "origin"]
    url = https://github.com/acme/agent-history.git
    agentfsCredentials = /run/secrets/agentfs/origin/token

# A separate LFS server with its own Secret.
[remote "backup"]
    url = https://git.example.com/acme/agent-history.git
    agentfsCredentials = /run/secrets/agentfs/backup/token
    lfsurl = https://lfs.example.com/acme/agent-history
    agentfsLfsCredentials = /run/secrets/agentfs/backup-lfs/credentials
```

### Transfers

Objects go to and come from the batch API in batches of 100, one batch
after another; within a batch up to `lfs.concurrenttransfers` objects
(default 8) move at once, per remote. With several remotes, each pushes
on its own thread with its own transfers.

```sh
git --git-dir /data/state/git config lfs.concurrenttransfers 16
```

- **Uploads** stop starting objects at the first failure; the ones in
  flight finish. The next attempt sends only what the server still lacks,
  since the batch API skips objects it has.
- **Downloads** fetch every object they need before writing anything, all
  at once, from each remote in name order; a remote that lacks an object
  leaves it to the next one.
- **Downloads resume by byte.** An object being downloaded is written to
  `<state>/lfs/incomplete/<oid>`; when a download is interrupted (a
  timeout, a killed process, a restart) the next one asks the server for
  the rest with an HTTP `Range` request, and checks the SHA-256 of the
  whole object at the end. A server that ignores `Range` sends everything
  again. Each object is tried 3 times when the server cannot be reached.
- **Uploads resume by object**: a failed push keeps the objects it
  finished, and the next attempt sends only the rest. An object is never
  uploaded halfway and continued later (no LFS server agentfs can test
  supports git-lfs's experimental `tus` uploads).

### Size limit

LFS hosts cap the size of one object (GitHub: 2 GiB, up to 5 GiB on some
plans). `agentfsMaxLfsObjectSize` tells agentfs a remote's cap:

```sh
git --git-dir /data/state/git config remote.origin.agentfsMaxLfsObjectSize 2g
```

- **When a file is recorded**, the smallest cap across remotes applies to
  content stored as LFS (one history goes to every remote): a larger file
  is refused, with a `PathRefused` alarm (reason `lfs_object_too_large`),
  and stays in the backing tree. It is never stored as a git blob instead.
  The size on disk is checked before the file is copied, and the commit
  checks again what was recorded before the limit was lowered.
- **When a remote is pushed**, its own cap is checked on the objects it
  would upload: one over it fails the attempt as `too_large` at stage
  `lfs`, before anything is sent ([stuck pushes](runbooks/stuck-pushes.md#lfs-stage-failures)).

Unlike git pushes there is no per-push byte limit for LFS: objects go one
by one to their own server, and a failed upload resumes per object.

### The local cache

Every LFS object is kept in `<state>/lfs/objects` when it is committed,
and pushes upload from there. `agentfs lfs fetch` downloads objects into
it from the remotes, for example after the cache was lost, or before a
push to a new remote of commits whose objects are no longer cached:

```sh
agentfs lfs fetch                  # the objects the branch head references
agentfs lfs fetch agentfs/demo~5   # those of another commit's tree
agentfs lfs fetch --all            # every object of every commit on the branch
agentfs lfs fetch --all --dry-run  # what is missing, contacting no server
```

Remotes are asked in name order (or only those named with `--remote`),
each for the objects the ones before it could not provide. It takes no
state-area lock, so it runs beside a mount, and exits 1 unless every
object is cached afterwards.

`agentfs lfs prune` frees the cache. It is never run automatically, and
it deletes nothing on any server: a cached object is deleted only when
every remote's LFS endpoints (upload, and download if that is another
endpoint) confirm they hold it. A remote that is misconfigured or has no
reachable endpoint refuses the prune.

```sh
agentfs lfs prune --dry-run         # what would go, and which remote lacks what
agentfs lfs prune --older-than 24h  # keep what was cached in the last day
```

It runs beside a mount: it waits `--wait-lock` (default: not at all) for
patch applies and fetches using the cache and exits 75 while they still do.
A pruned object is downloaded again when a download needs it; a remote added
later needs `agentfs lfs fetch --all` before its first push. See
[lfs-storage.md](runbooks/lfs-storage.md).

### When uploads fail

Uploads run before every push attempt of each remote, for the objects the
commits the remote lacks reference. A failure fails that attempt with
**stage `lfs`** (`failed (auth, stage lfs)` in `agentfs push` and the
alarm, `stage="lfs"` on `agentfs.push.failures`), no ref is pushed, and
the usual backoff applies. A remote with no LFS content to push never
contacts an LFS endpoint. See
[stuck-pushes.md](runbooks/stuck-pushes.md#lfs-stage-failures).

## Commands

`agentfs` has these subcommands. Every flag of each is in the next
section. A subcommand with its own subcommands lists them after it.

- `init`: create a tree volume, or find it ([trees](trees.md#run-it)).
  Prints `<name> <id> created|found`; exit 1 for another name or another
  format (a recording state area among them: never converted), 75 while
  another process holds it. Safe to run at every start.
- `mount`: stage a tree volume and serve its root, and optionally a fork,
  as tree views; with `-- COMMAND`, run the command once every view is up
  and drain when it exits. SIGTERM or SIGINT, the command's exit, or
  unmounting every view drains it: each client is detached (its open files
  saved first), each view unmounted lazily, and the process exits once the
  volume is released, with the command's status when that is not 0 (127
  when it could not start). Exit 75 while another process holds the
  volume; exit 1 after a recording failure stopped it; exit 130 when a
  signal after the drain began ended it before the release, as a kill does
  ([lifecycle](trees.md#volume-lifecycle)). It never creates a volume.
- `host`: serve one tree volume's views on its launcher's requests, which
  it reads from its standard input: a Unix stream socket whose other end
  only the launcher holds, one JSON object per line
  (`agentfs_contracts::host`). It boots as `mount` does (the volume checked,
  the operator settings logged, the volume staged), writes its hello line,
  then answers each request in order: open a view at a directory with a pod
  context, close it, reconcile, create or end a keyed fork. A fork that
  needs a landing approval is refused (not built). The launcher closing its
  end (EOF), SIGTERM or SIGINT drains it as `mount` drains; the last view
  ending does not. When its standard input is not a Unix stream socket it
  exits 2 (`error: agentfs host is run by a launcher that controls it over
  its standard input, a Unix socket`), the state area untouched. Its exit
  statuses are in
  [library/filesystem](library/filesystem.md#the-view-host-command)
  ("Exit status"). It never creates a volume. With `--home` it hosts a
  remote-backed volume's cache: it writes its hello before anything is laid
  out, answers the launcher's `publish` and `unpublish` with the cache's
  phase, holds view requests until the cache serves, and refuses them once
  it cannot serve; a node-homed host refuses `publish` and `unpublish`.
- `front`: a front of a history service: a FUSE mount of a backing tree
  whose records go to the service. No launcher starts it: the CSI driver runs
  `agentfs host` on tree volumes ([csi](csi.md)).
- `run`: run the service in the foreground without a mount: it serves
  `push` on the control socket until a signal, makes a final commit, and
  gives each remote that lacks commits one more push.
- `serve-history`: the volume's history service, for several mounts of one
  volume ([operator guide](operator-guide.md#16-several-mounts-of-one-volume-history-service)).
- `serve-git`: serve a tree volume over smart HTTP as its patch source
  ([patches](patches.md#serving-the-queue-over-git)): fetches read its
  history, pushes go into its inbox. It takes no lock. Its `pre-receive`
  hook, `admit`, is hidden from help. A recording state area is refused
  (exit 1), naming the upgrading runbook.
- `evict`: remove a remote-backed volume's settled cache from this node
  (`caches/<id>/` under `--cache`), its phase record last. The node plugin
  runs it for each cache whose volume no PersistentVolume names any more
  ([csi](csi.md)). It takes the cache's lock: exit 75 while a host holds
  it; exit 1, the cache left as it is, when the cache is not settled (it
  may hold what its home lacks); exit 0 when it is removed (`evicted <id>`)
  or there is none (`absent <id>`).
- `server-hook`: the hooks of the CSI chart's git server (its
  `homes.gitconfig` names them), hidden from help.
- `server-hook` `pre-receive` reads the push on stdin, the pusher in
  `REMOTE_USER` and the repository in `GIT_DIR`, and judges it as the
  repository's `agentfs.role` and the login's kind say: a writer's by its
  home or plain rules, a producer's as a patch in the inbox, a live patch
  only when the repository's `agentfs.livePatches` is `true`. A refusal
  prints `agentfs: push refused: <why>`, which git relays, and exits 1.
- `server-hook` `post-receive` runs once git has moved the refs and sends
  the admin service one notice naming the repository, which answers the
  ref watches held on it ([remotes](remotes.md#ref-watch)). It always
  exits 0: a notice that fails is one line on stderr, and the push stands.
- `server-hook` `pre-auto-gc` is the clean-up after a push, which git asks
  for when one is due. It removes the unfinished packs an interrupted
  clean-up left, then packs the loose objects and merges the small packs,
  never one of 512 MiB or a million objects or more, when the disk has room
  ([runbook](runbooks/home-server.md#the-servers-disk)). It always exits 1,
  so git runs no clean-up of its own.
- `server-hook` `reference-transaction`, given the step, runs at each step of a change
  of refs. At `prepared` it syncs the repository's disk and exits 1, so no
  ref moves, when the sync fails or an earlier one did; it does nothing at
  the other steps.
- `server-hook` `receive-report` runs once a push's refs have moved. It
  syncs the disk, then prints git's report, which it reads on stdin, for the
  client; it exits 1, and git reports every ref as failed, when the sync
  fails or an earlier one did.
- `server-gate`: what stands in front of each repository of the CSI chart's
  git server ([csi](csi.md#10-security)), hidden from help.
- `server-gate` `front` is the CGI program nginx runs for a git request: it
  answers `503` for a repository not open or a closed server, holds a ref
  list until the disk is synced, and becomes `git http-backend` for the rest.
- `server-gate` `open-all` checks every repository, the smallest first, and
  opens each whole one. It ends once all are open.
- `server-gate` `check`, given `INSTALL/ID`, checks that repository after a repair and
  opens it if it is whole: exit 0 open, 1 damaged, 2 the check could not run
  ([runbook](runbooks/home-server.md#a-damaged-repository)).
- `probe`: report what is mounted at a mount point: a live agentfs mount
  (exit 0), a stale one whose daemon died (exit 1, or 0 with
  `--allow-stale`), nothing, or another filesystem (exit 1). It takes no
  lock and reads no state area, for startup and readiness probes.
- `status`: print the head, the backlog, the lock's holder and each
  remote. It is read-only.
- `flush`: commit what is journaled.
- `record`: record paths of a backing tree directly, without a mount.
- `push`: push once to every remote, or those named with `--remote`.
  With a daemon running it asks the daemon over its control socket.
- `restore` and `revert`: write content from history back into a stopped
  tree volume ([recovery runbook](runbooks/recovery-and-undo.md)): a
  restore as one commit at the root's head, a revert as a fork made at its
  commit, landed by the fork rules. Exit 0 recorded, landed or already
  done; 1 refused, failed, lost or undecided; 75 while anything holds the
  volume. `--force` is no flag of theirs (exit 2).
- `checkpoint`: cut one commit on the change line
  ([patches](patches.md#checkpoints)).
- `patch`: a tree volume's patch queue ([patches](patches.md)), with
  `submit` (in the producer's git repository: prints `queued <n>`; exit 1
  refused), `apply` (the queue run on a stopped volume: exit 0 nothing held
  and no stop, 1 a patch held or the run stopped, 75 while anything holds
  the volume) and `status` (no lock). A recording state area is refused
  (exit 1).
- `lfs`: the LFS cache, with `fetch` and `prune`
  ([operator guide](operator-guide.md#13-large-files-lfs)).
- `verify`: check every save history flagged unverified again with this
  binary ([trees](trees.md#when-history-cannot-check-a-save)): it takes the
  volume's lock, opens only its `history.git` (a release of another state
  format can run it) and prints one line per standing flag, `<step> <tree>
  <commit> verified|mismatch-confirmed|same-release|no-evidence <path as a
  JSON string>`, or `- - <commit> unreadable -` for a verdict note that
  does not parse. Exit 0 when no flag stands, 2 when one does, 1 on an
  error, 75 while another process holds the volume (the one home of this
  contract is `crates/agentfs-cli/src/launcher/verify.rs`).
- `fork`: forked volumes ([forks](forks.md)), with `create`, `finish`,
  `status`, `abandon`, `list` and `deliver`; and `end`, which ends a tree
  volume's keyed fork ([trees](trees.md#forks-keys-end-and-the-drop)): exit
  75 while a mount holds the volume, 1 for an unknown key.
- `start`: for a volume started from another worktree's branch
  ([moving](runbooks/moving.md)), with `accept`, which accepts a tip of
  the start branch and clears the start-branch alarm. It takes no lock.
`init`, `mount`, `host`, `fork end`, `verify`, `restore`, `revert`, `patch`, `evict` and `probe` are the tree engine's (`probe`
reads no state area; `evict` reads the node plugin's cache, not a state area). Every other command runs the recording engine and
refuses a tree volume before it reads or writes
anything: `` error: `agentfs push` runs on the recording engine only; <state>
is a tree volume, where it is not built yet (docs/trees.md) ``, exit 1.

Commands that write the state area take its lock and exit 75 while
another process holds it ([operator guide](operator-guide.md#9-the-state-area-lock)).

## Flags and environment

The settings above are per volume, in its config. The commands also take
flags, most with an environment equivalent (a flag wins over its
variable). `agentfs <command> --help` prints them too.

**Global flags**, accepted by every command:

| Flag | Environment | Default | Commands |
|---|---|---|---|
| `--state DIR` | `AGENTFS_STATE` | `.` | all |
| `--root DIR` | `AGENTFS_ROOT` | the current directory | all: the recording commands' only. Required by `record` and `serve-history`; used by `flush`, `checkpoint` and `run`; must match the backing tree for `front`. `init`, `mount`, `host`, `fork end`, `verify`, `restore`, `revert`, `patch` and `serve-git` refuse it (exit 1): a tree volume has no backing tree |
| `--wait-lock DURATION` | `AGENTFS_WAIT_LOCK` | `0s`: exit 75 at once | all: those that take the state-area lock wait this long for it; `lfs prune` waits this long for the LFS cache lock that fetches hold. `init`, `mount`, `host`, `fork end`, `verify`, `restore`, `revert`, `patch` and `serve-git` refuse a nonzero one (exit 1): a busy tree volume exits 75 at once |

**Pod flags**, which name where the volume is mounted (see [recording](recording.md)). They fill the identity
templates' variables, the commit trailers and the telemetry resource:

| Flag | Environment | Default | Commands |
|---|---|---|---|
| `--namespace NAME`, `--pod NAME`, `--pod-uid UID`, `--node NAME`, `--replica NAME` | `AGENTFS_NAMESPACE`, `AGENTFS_POD`, `AGENTFS_POD_UID`, `AGENTFS_NODE`, `AGENTFS_REPLICA` | empty; `--pod-uid` defaults to the replica, and `--replica` (the committer's `{replica}`) to the pod name, else the host name | `front`, `run`, `record`, `flush`, `push`, `checkpoint`, `serve-history`, `fork finish`, `status` (accepted and ignored) |
| `--namespace NAME`, `--pod NAME`, `--pod-uid UID`, `--node NAME` | `AGENTFS_NAMESPACE`, `AGENTFS_POD`, `AGENTFS_POD_UID`, `AGENTFS_NODE` | empty: absent from the commits. Each is 1 to 253 bytes of printable ASCII with no whitespace | `init`, `mount`, `host`, `fork end`, `verify`, `restore`, `revert`, `patch apply`: the pod context of a tree volume's commits, as `Agentfs-Namespace`, `Agentfs-Pod`, `Agentfs-Pod-Uid` and `Agentfs-Node` ([trees](trees.md#volume-identity-and-trailers)); `verify`'s names the committer of its verdicts' notes commits. `mount`'s are its views' writers' and its own syncs', and its telemetry resource's (the replica is the pod name, else the host name); `init`'s are the Root commit's; `host`'s are its own events' and its telemetry resource's, while each view's writer carries the pod context its open request names; `restore`'s, `revert`'s and `patch apply`'s are their integrator's client's |

**Tree volume flags** (`init`, `mount`, `host`, `fork end`, `restore`, `revert`; see [trees](trees.md)):

| Flag | Environment | Default | Commands |
|---|---|---|---|
| `--volume NAME` | `AGENTFS_VOLUME` | none: required by `init` | `init`: the volume's name, kept in its identity file. A new state area gets a new id; the same name finds it and writes nothing; another name, or another format (a recording state area, or the trial's format 3), exits 1 with nothing written. Prints `<name> <id> created\|found`, then recovers the volume. Exit 75 while another process holds it. `mount`: optional, a guard: another name exits 1 before anything is written. `host`: required, the same guard |
| `--launcher ID` | | none: required | `host`: the launcher its clients and forks are recorded under, a launcher id (a safe name); a restarted host rebinds the clients of this launcher, tree, label and access, so a fork's one writer survives a crash. The volume's own scope, as `mount`'s `cli`. `integrator` is reserved, the launcher of every restore's and revert's client: exit 2 before anything is read |
| `--include FILE` (repeatable) | | keep the existing includes | `init`: an absolute path that exists (else exit 1, nothing written); these become exactly the `include.path` lines of `<state>/config` ([operator settings](#tree-volumes-the-operator-settings-file)), written under the volume's lock. `host` with `--home`: the settings a cache laid out from its home includes, written as `init` writes them |
| `--home REMOTE` | | none: a node-homed volume | `init`: make a remote-backed volume on this remote of the included settings, its home: its Root commit, rows and first `line` pushed in one atomic push, every ref expected absent; a prefix there whose root names the created volume's id is adopted, nothing sent, and one whose root names another id exits 1. Prints `home created <id>` or `home adopted <id>`; the caller removes the state area. A home whose receive-pack does not advertise `atomic`, or an SSH home, exits 1. `host`: the volume is remote-backed, its cache under `--cache` (`--state` is not read). The host takes the cache's lock, resumes from its phase record and writes its hello before anything is laid out. The plugin's `publish` takes the home's `line` for the pod and lays the cache out from it, answering that it waits until the cache serves; `unpublish` closes the views and releases the line once the home holds every recorded change, answering `ABORTED` until then, and the host exits 0 once the cache is settled: it is kept on the node, so a later `publish` whose take follows the line it settled at serves it again as it is, and any other lays it out over its kept history, fetching only the difference; a cache settled before its lay-out finished has nothing to reopen and is removed. `evict` removes it. The end of input or a signal leaves the record and the line for the next host and exits 3 while a cache is on the node; only an `unpublish` releases the line ([remotes](remotes.md#homes)) |
| `--volume-id UUID` | | `init`: a fresh random id; `host`: none, required with `--home`; `evict`: none, required | `init`: the id a created volume is given (ignored for a found one); with `--home`, a home prefix whose root names another id is refused, so a create retried with the same id adopts what the first made. `host`: the remote-backed volume's id, as its claim carries it; a cache or a home prefix of another id is refused. `evict`: the volume whose cache is removed |
| `--open-mark FILE` | | none | `init`, `host`: the mark on a disk that says it is mounted and may be opened. Held until the process ends; where it is not there, refused with exit 75, nothing read or written; where it cannot be read, exit 1. A stop whose last writes failed exits 1 too. A `host` given it ends by itself once recording has stopped (exit 1), its views left stale, so its starter can mount the disk afresh. The CSI driver gives it for a volume on a disk of its own ([csi](csi.md#16-volumes-on-a-disk-of-their-own)); not with `--home` |
| `--cache ROOT` | | none: required with `--home`, and by `evict` | `host` with `--home`, `evict`: an absolute path, the node plugin's node state directory: `caches/<id>/` is the volume's cache (its phase record `phase.json` and its state area `state/`) and `locks/<id>` its lock; a host started while another holds the lock exits 75, and so does an `evict` |
| `--node NAME` | `AGENTFS_NODE` | empty: `unnamed-node` | `evict`: the node the cache's last phase record names |
| `--exclude FILE`, `--attributes FILE` | | none: no rules | `host` with `--home`: the operator's `info/exclude` and `info/attributes` a cache laid out from its home is written with; a cache already laid out keeps its own. `patch submit` with `--dir`: the volume's `info/exclude` and `info/attributes`, read as the volume reads them, so the paths it keeps untracked and its database groups' members are left out of the patch ([patches](patches.md#a-patch-from-a-directory)) |
| `--dropped-remote REMOTE=KIND` (repeatable) | | none | `host`: a mirror its starter (the CSI node plugin) left out of this start, its remote object refused or not read and no copy of it on the node, or not admitting the namespace of a pod the host serves, with the refusal's kind (lowercase letters and `-`, as [remote-objects.md](runbooks/remote-objects.md) names them, or `unreached`, `copy-failed`). The host records without it and exports `agentfs.remote.dropped` (1, by `remote` and `reason`) for its life ([telemetry](telemetry.md)); text of another shape exits 2 |
| `--owner UID:GID` | `AGENTFS_OWNER` | the creating process's uid and gid | `init`: the owner the new volume's root directory is recorded with. A found volume is never compared or changed: it prints `found: --owner applies only when the volume is created` |
| `--no-allow-other` | | FUSE `allow_other` on | `mount`: only the mounting user reaches the views. With `allow_other`, a mount by a user other than root needs `user_allow_other` in `/etc/fuse.conf`. `front`: only the mounting user can use the mount |
| `--fork-mount DIR` | | no fork mount | `mount`: also mount a fork of the root: a new one, ended when its last client detaches, or with `--fork-key` the open fork under that key (made the first time). Prints `fork tree: fork/N` on stderr |
| `--fork-key KEY` | | an unkeyed fork | `mount`: the fork's key, 1 to 128 bytes of printable ASCII with no whitespace; requires `--fork-mount`. A key whose fork has ended exits 1. `fork end`: required, the key whose fork ends; the fork drops once nothing holds it. Exit 75 while a mount holds the volume, 1 for an unknown key ([trees](trees.md#forks-keys-end-and-the-drop)) |
| `--writer LABEL` | | `root-client` | `mount`: the root's client label, a safe name of at most 64 bytes; with the client's number, launcher and tree (`<label>#<n>@cli/root`) it is every save's writer. After a kill, the next mount rebinds the client of this label ([trees](trees.md#clients)). `restore`, `revert`: the label of the integrator's client that writes the change (default `operator`; its writer is `<label>#<n>@integrator/<tree>`) |
| `--fork-writer LABEL` | | `fork-client` | `mount`: the fork's client label, as `--writer`; requires `--fork-mount` |
| `--read-only` | | read-write | `mount`: the root's client is read-only; its view is mounted read-only and every write answers `EROFS` |
| `--fork-read-only` | | read-write | `mount`: the fork's client is read-only, with the default label; requires `--fork-mount`, excludes `--fork-writer`. How a keyed fork whose writer has gone (a clean unmount ends it) is mounted again: a fork has one writer for life, and a second read-write mount exits 1 |
| `--metrics-output FILE` | | no metrics file | `mount`: replace a JSON snapshot of process-local save, take and wait counters, the journal's length, and runs, time and Git children by actor stage, with the objects handed to Git's store, the fsyncs of its `objects/` directory, the volume lock's holds by kind of work and the waits to take it, the lag gate's waits by cause, the tree views' FUSE requests by op and their pending saves ([telemetry](telemetry.md#pending-saves)) (`stages`, process-wide: see `tree_actor/stages.rs` and [telemetry](telemetry.md#the-volume-lock)) at each history built or failed event, at least every 100 ms, and at unmount, each file numbered by `seq` (one more each time) and renamed into place; the existing parent directory must be outside state and views; collection errors are reported after unmount |
| `--on-stale-mount refuse\|hold\|recover` | `AGENTFS_ON_STALE_MOUNT` | `refuse` | `mount`: when a view's mount point is an agentfs mount whose daemon died, `refuse` exits 1 naming the fix, `hold` mounts nothing and takes no lock, waits for SIGTERM, detaches every stale layer and exits 1, `recover` stacks each view over its stale mount of this volume (needs `CAP_SYS_ADMIN`; a stale mount of another volume exits 1) ([trees](trees.md#restarting-after-a-crash)) |
| `--seal-mountpoint` | `AGENTFS_SEAL_MOUNTPOINT` | off | `mount`: before mounting, make each bare mount point root's with mode 0000, so a non-root workload that reaches it while no view is mounted (a `subPath` bound while a sidecar restarts) gets `EACCES` instead of writing unrecorded; needs root |

`init`, `mount`, `host`, `fork end`, `verify`, `restore`, `revert`, `patch` and `serve-git` accept the global `--state` and its
environment equivalent. They refuse `--root` (and `AGENTFS_ROOT`) and a
nonzero `--wait-lock`, exit 1, so an old manifest fails loudly; a busy
volume exits 75 at once. `mount ROOT [FLAGS] -- COMMAND [ARG]...` runs
COMMAND once every view is up, with the mount's stdio, environment and
working directory, which is the caller's, not the view's
([trees](trees.md#running-a-command-in-the-mount)).

**Command flags:**

| Flag | Environment | Default | Commands |
|---|---|---|---|
| `--volume NAME` | `AGENTFS_VOLUME` | none: required | `patch submit`: the tree volume the patch is for |
| `--passthrough auto\|on\|off` | `AGENTFS_PASSTHROUGH` | `auto` | `front`: kernel passthrough for files opened read-only; files opened for writing always go through the daemon (see [library/filesystem](library/filesystem.md)) |
| `--threads N` | `AGENTFS_THREADS` | CPUs, 2 to 16 | `front` |
| `--unmount-grace DURATION` | | `10s` | `front`: how long shutdown waits for the session to end |
| `--push-grace DURATION` | | `5s` | `run`, `serve-history`, `mount`, `host`: how long shutdown may spend on a last push of the final commit (one attempt per remote that lacks commits; a tree volume's `mount` and `host`: of every record built, to each mirrored remote that does not hold it, printing `final push: <remote>: <outcome>`, [remotes](remotes.md#at-a-tree-volumes-stop)); `0s` skips it. A push to a path or `file://` remote already updating it is waited for up to 10 s more, so shutdown spends at most this + 10 s on pushes; keep this + 10 s + the final commit under the pod's `terminationGracePeriodSeconds`, or a kill can leave a ref lock in a local remote ([stuck-pushes.md](runbooks/stuck-pushes.md#at-shutdown)) |
| `--listen ADDR` | `AGENTFS_HISTORY_LISTEN` | `<state>/meta/history/history.sock` | `serve-history`: `unix:<path>` or an absolute socket path |
| `--shutdown-grace DURATION` | | `10s` | `serve-history`: how long shutdown waits for fronts' requests |
| `--workload-attached` | | off | `serve-history`: a workload may be attached, so the patch queue is judged at start and not applied (see [patches](patches.md)) |
| `--listen ADDR` | | none: required | `serve-git`: `HOST:PORT` to serve git's smart HTTP on (port `0` picks one); it prints `serve-git: listening on http://HOST:PORT/` once it listens. Plain HTTP: put TLS in front. It refuses to start (exit 1) while `agentfs.patchRemote` names a remote, the only remote by default (set it to `none`), and waits up to 10 s for requests in progress when stopped |
| `--history-service ADDR` | `AGENTFS_HISTORY_SERVICE` | none: required by `front` | `front`, `record`: run as a front of the history service at ADDR (`unix:<path>` or an absolute socket path) |
| `--history-timeout DURATION` | `AGENTFS_HISTORY_TIMEOUT` | `10s` | `front`, `record` with `--history-service`: how long a boundary waits for the service before `EIO` |
| `--history-wait DURATION` | `AGENTFS_HISTORY_WAIT` | `30s` | `front`, `record` with `--history-service`: how long to wait for the service at start |
| `--history-slot N` | `AGENTFS_HISTORY_SLOT` | the lowest free slot | `front`, `record` with `--history-service`: lease pending slot N (1 to 1023) when it is free, else the lowest free slot; a front restarted after a crash passes its predecessor's slot to drain that slot's repairs |
| `--allow-stale` | | | `probe`: exit 0 for a stale agentfs mount too |
| `--remote NAME` (repeatable) | | every remote | `push`: push only these remotes; `lfs fetch`: fetch only from these (in name order) |
| `--timeout DURATION` | | `120s` | `push` through a running daemon: how long to wait for its pushes (clamped to 1s..10m); a push still running then carries on in the background, and the command exits 1 (also when a push stepped under `agentfsMaxPushSize` still has commits left). Pushing directly ignores it and keeps stepping until up to date or a failure |
| `--force-with-lease OID` | | | `push`: replace this volume's own branch on one remote (`--remote NAME`, or the volume's only remote) with the local head, if the remote's branch is OID (a full commit id), OID shares a commit with the head, and the commits it would drop hold no history an agentfs recorder wrote that the head lacks (divergence case B is refused); nothing else is pushed. Always direct (never through a running daemon), under that remote's push lock only. Exit 0 pushed or up to date; 1 lease broken, unrelated history, recorded history or failure; 75 while another push to that remote runs. For the divergence and history-rewrite runbooks (see [operator guide](operator-guide.md#12-recovery-and-undo)) |
| `--dry-run` | | | `restore`, `revert`: open the stopped volume (exit 75 while it is held), print the plan and record nothing; a revert's cannot say whether it would land; `lfs fetch`: report the objects (and bytes) missing from the cache, contacting no server; `lfs prune`: report what would be deleted, deleting nothing |
| `--older-than DURATION` | | every object | `lfs prune`: keep objects cached less than DURATION ago |
| `--all` | | the branch head | `lfs fetch`: every object any commit on the branch references, instead of the head's (or the revisions given) |
| `--no-fetch` | | | `patch apply`: run what the inbox already holds, without contacting the patch remote |
| `--json` | | | `patch status`: the Patches row and the queue's counts (`queued`, `held`, `blocked`) as JSON |
| `--remote NAME\|URL` | | `origin` | `patch submit`: the remote that carries the volume and holds its inbox, where its published root is read and the patch is queued: the volume's patch remote, or `serve-git`'s URL when the volume serves its own queue. Its errors print each URL without its user and token |
| `--on REV` | | the root's head as the remote holds it (`refs/agentfs/<volume>/v<major>/root`) | `patch submit`: the commit the patch is built on, a commit on the root's line |
| `--repo DIR` | | `.` | `patch submit`: the producer's git repository |
| `--put PATH=FILE` (repeatable) | | | `patch submit`: write PATH with FILE's content (a link as a link, the owner's execute bit kept), in the volume's layout |
| `--delete PATH` (repeatable) | | | `patch submit`: remove the file or link PATH; refused when the base has none there |
| `--dir DIR` | | | `patch submit`: one patch that makes the tree's files match DIR by the volume's rules (`--exclude`, `--attributes`): every file and link under DIR the rules record is written, every file and link of the base DIR lacks is removed, and each path left out is named on stderr ([patches](patches.md#a-patch-from-a-directory)). Not with TIP, `--put` or `--delete` |
| `-m`, `--message TEXT` | | `patch submit`: `agentfs patch`; `checkpoint`: `checkpoint` | `patch submit`: the built patch's commit message (its author is git's user); `checkpoint`: the checkpoint's message (its author is the caller, its committer the replica) |
| `--replace N` | | | `patch submit`: replace queued patch N, leased on the tip the remote lists, or fill gap N (a number below the next that the remote does not list), leased on its absence |
| `--skip N` | | | `patch submit`: replace queued patch N, or fill gap N, with an empty patch, so the queue moves on |
| `--barrier` | | off | `patch submit`: make the patch a barrier: while it is held, every later patch of the volume waits behind it (see [patches](patches.md)); the commit gets the trailer `Agentfs-Barrier: yes` |
| `--live` | | off | `patch submit`: ask for live landing ([patches](patches.md#live-patches)): the volume lands the patch while it serves, only as a fast-forward of its parent (`--on REV`, else the root's head the remote holds), else holds it `moved`; the commit gets the trailer `Agentfs-Land: live`. The pusher needs the `live` right |
| `--socket PATH` | | `/run/git-server/admin/admin.sock` | `server-hook post-receive`: the git server's admin socket; with nothing there, no notice is sent |
| `--shared DIR` | | `/run/git-server/admin` | `server-hook reference-transaction`, `server-hook receive-report`, `server-hook pre-auto-gc`, `server-gate front`, `server-gate open-all`, `server-gate check`: the directory the git server's containers share (`agentfs-csi server-admin --shared` names the same one): the lock of the disk's syncs, and `closed`, written when one failed |
| `--repos DIR` | | `/srv/git/repos` | `server-gate front`, `server-gate open-all`, `server-gate check`: the repositories |
| `--gate DIR` | | `/run/git-server/gate` | `server-gate front`, `server-gate open-all`, `server-gate check`: which repositories are open, emptied at each start of the server's container |
| `--backend FILE` | | `/usr/lib/git-core/git-http-backend` | `server-gate front`: git's CGI program |
| `--log FILE` | | none | `server-hook pre-auto-gc`: also append what it did to this file; the image's hook names the container's log |
| `--source-state DIR` | | none: required | `fork create`: the source volume's state area, read without its lock; its settings must be in included files, which the fork includes too |
| `--name NAME` | | the source's name | `fork create`: the fork's name before its random suffix (`<name>-<8 hex digits>`) |
| `--link linked\|unlinked` | | `linked` | `fork create`: whether the fork delivers back to its source (`agentfs.fork.link`, fixed at create); `unlinked` makes an independent fork, which `fork finish` refuses and which has no `fork status` |
| `--remotes FILE` | | none: local-only | `fork create`: with `--link unlinked`, the fork's own remotes, a config file of `[remote "<name>"]` sections (`agentfs.fork.remotes`, fixed at create, the file read at every open); refused for a linked fork. Without it the fork pushes nothing, and removing its state area loses its history |
| `--timeout DURATION` | | until published | `fork finish`: stop publishing after this long and exit 1 |
| `--retry` | | | `fork finish`: clear a refused publish (the `refused` mark in `meta/fork.json`) and try again; without it a refused fork exits 1 at once, pushing nothing |
| `--json` | | | `fork status`: the status document, version 1 (`version`, `fork`, `source`, `base`, `state`, `change`, `finish`, `remote`, `published_at_ms`, `refused`, `abandoned`, and `parent_finished`, the parent fork's name, present only when the fork published as a top-level fork because its parent had finished; additive, so still version 1); `fork list`: the listing (`changes`, `skipped`) |
| `--reason TEXT` | | none: required, not empty | `fork abandon`: why the fork is discarded, kept in `meta/fork.json` with the time, the operator's uid and the state it was in |
| `--remote NAME\|URL` | | `origin` | `fork list`: the fork remote, as the receiver's repository names it |
| `--source VOLUME` | | every source | `fork list`: only the changes of forks of this source volume |
| `--repo DIR` | | `.` | `fork list`: the receiver's git repository, whose `git` and credentials are used; no state area is read |
| `--from NAME\|URL` | | `origin` | `fork deliver`: the fork remote the published change is read from (checked as `fork list` checks it), as the receiver's repository names it; the payload's `fetch.remote` carries it as given |
| `--to inbox\|branch\|command\|webhook` | | none: required | `fork deliver`: the delivery method ([forks](forks.md)); a flag of another method is refused |
| `--volume VOLUME` | | none: required by `inbox` | `fork deliver`: inbox, the volume whose inbox the change is queued in (the runner's choice, never the change's `Agentfs-Source`) |
| `--remote NAME\|URL` | | `--from` | `fork deliver`: inbox and branch, where to push (the volume's patch remote, or the repository the pull request is opened in) |
| `--prefix PREFIX` | | `agentfs-review/` | `fork deliver`: branch, the branch is `<prefix><fork>`, created only if absent |
| `--shape squash\|history` | | `squash` | `fork deliver`: branch, one commit with the change's tree on base (author and committer of the change, message `change of fork <fork>` with `Agentfs-Change`), or the fork's history up to its finish commit |
| `--onto BRANCH` | | base | `fork deliver`: branch, squash only, the squash commit sits on BRANCH's head after a three-way merge against base; a conflict is refused with its paths (git 2.40 or later) |
| `--url URL` | | none: required by `webhook` | `fork deliver`: webhook, the `http://` or `https://` URL (`https` with the `https` feature) the payload is POSTed to, with no user or password (a token goes in `--credential-file`; a URL carrying one is refused, echoed with its userinfo as `***`); redirects are never followed, and no proxy from the environment is used |
| `--credential-file FILE` | | none | `fork deliver`: webhook, an absolute path whose contents (trimmed) are sent as `Authorization: Bearer`, read at each delivery |
| `--timeout DURATION` | | `60s` | `fork deliver`: command and webhook, how long the receiver may take; a program still running is killed with its process group and counts unavailable (exit 75) |
| `--repo DIR` | | `.` | `fork deliver`: the receiver's git repository, whose `git` and credentials are used; no state area is read |
| `--tip OID` | | none: required | `start accept`: a full commit id of the branch the volume started from (the one `status` names on its `start branch moved:` line), saved as `refs/agentfs/<volume>/accepted/<OID>` after fetching it from the start remote; the next push pushes it and no longer alarms for the commits it reaches. Takes no lock; exit 0 accepted or already, 1 refused (not a full id, not on the start branch, not a started volume) |

`fork deliver ... --to command -- PROGRAM [ARGS...]` runs PROGRAM
without a shell, with the payload (see [forks](forks.md)) as JSON on
stdin and an environment of `PATH` alone; its stdout goes to `fork
deliver`'s stderr. Exit 0 accepts, 75 means try again, anything else
refuses. `fork deliver` exits 0 delivered or already delivered, 1 refused
(or not published), 75 unavailable: run it again.

The [operator guide](operator-guide.md) section 16 describes the history service and fronts; the
[patch queue runbook](runbooks/patch-queue.md) the patch commands.

### `agentfs init`

`init --volume NAME` creates a tree volume or finds it, and is safe to run
at every start, as a Kubernetes init container does
([trees](trees.md#volume-lifecycle)):

- **Nothing there** (no directory, an empty one, or a create a crash cut
  short): created with a new id, its Root commit made, printing `<name>
  <id> created`. With `--owner UID:GID` the root directory is recorded
  with that owner.
- **The same name**: printing `<name> <id> found`. The volume is recovered
  (its journal replayed), as every start does; `--owner` changes nothing.
- **Another name, or another format** (a recording state area, the trial's
  format 3): exit 1, nothing written. A recording state area is never
  converted: move it aside with the
  [upgrading runbook](runbooks/upgrading-the-sidecar.md).
- **Busy** (a mount holds it): exit 75.
- `--include FILE` (repeatable): after the recovery, under the volume's
  lock, `<state>/config` gets exactly those `include.path` lines
  ([operator settings](#tree-volumes-the-operator-settings-file)). A
  relative or missing file exits 1 before anything is written.

## Environment variables

Every variable agentfs reads. The `AGENTFS_*` variables are the flags'
equivalents above; a flag given on the command line wins.

| Variable | Flag | Read by |
|---|---|---|
| `AGENTFS_STATE` | `--state` | all commands |
| `AGENTFS_ROOT` | `--root` | the recording commands; `init`, `mount`, `host` and `fork end` refuse it |
| `AGENTFS_WAIT_LOCK` | `--wait-lock` | all commands |
| `AGENTFS_NAMESPACE`, `AGENTFS_POD`, `AGENTFS_POD_UID`, `AGENTFS_NODE`, `AGENTFS_REPLICA` | `--namespace`, `--pod`, `--pod-uid`, `--node`, `--replica` | the commands with pod flags, `init`, `mount`, `host` and `fork end` among them (not `--replica`) |
| `AGENTFS_VOLUME` | `--volume` | `init`, `mount`, `host`, `patch submit` |
| `AGENTFS_OWNER` | `--owner` | `init` |
| `AGENTFS_PASSTHROUGH` | `--passthrough` | `front` |
| `AGENTFS_THREADS` | `--threads` | `front` |
| `AGENTFS_ON_STALE_MOUNT` | `--on-stale-mount` | `mount` |
| `AGENTFS_SEAL_MOUNTPOINT` | `--seal-mountpoint` | `mount` |
| `AGENTFS_HISTORY_LISTEN` | `--listen` | `serve-history` |
| `AGENTFS_HISTORY_SERVICE`, `AGENTFS_HISTORY_TIMEOUT`, `AGENTFS_HISTORY_WAIT`, `AGENTFS_HISTORY_SLOT` | `--history-service`, `--history-timeout`, `--history-wait`, `--history-slot` | `front`, `record` |
| `CSI_ENDPOINT`, `NODE_NAME`, `AGENTFS_CSI_POD`, `AGENTFS_CSI_NAMESPACE`, `AGENTFS_CSI_DISKS_NAMESPACE` | `--endpoint`, `--node-id`, `--pod`, `--namespace`, `--disks-namespace` | `agentfs-csi` ([below](#the-csi-driver-agentfs-csi)) |

**Test builds only.** `AGENTFS_FAILPOINTS` sets failpoints on the durable
path (`name=kill|error|panic|sleep(ms)[@n]`, joined with `;`, [architecture.md](architecture.md#crash-model)). Only a binary
built with `--features agentfs-cli/failpoints` reads it (its `--version` ends
in `+failpoints`, and it warns at start when the variable is set); release
builds and the image have no failpoints and ignore it. Never set it in
production. In the same builds, `AGENTFS_TAKE_GATE=<dir>` stops a staged
volume's take worker (`agentfs-service`): it takes only when a test asks through the fifos `go` and `took`
in that directory (`agentfs_failpoints::TakeGate`). An empty line ends the
gate; so does a fifo that fails, with `tree TakeGateFailed: <error>; takes go
on without the gate` on stderr. Either way the worker then takes on its own. `AGENTFS_COMPACT_GATE`, set to a directory,
gives every tree volume the binary opens (`mount`, `host`, `init`, `fork end`) a
compaction gate on the fifos `at` and `go` in that directory: one journal frame per
segment, a compaction at every built event, and the compactor parked at each of its
five gaps until a test answers `go` or `fail`; an empty line ends the gate
(`agentfs_failpoints::FifoGate`, [trees](trees.md#recording-and-durability)).
`AGENTFS_POINT_AFTER`, a number of bytes, sets the same volumes' database
groups' byte trigger in place of 64 MiB: a point before the write that takes a group past
that many bytes written since its last point
([forms](library/forms.md)). The model's replay on mounts sets the model's
own; a value that is not a positive number aborts the binary.
`AGENTFS_REPACK_FROM`, a number of packs, sets the fewest packs a roll-up of those volumes'
history takes in place of 50, unless they are 64 MiB together ([trees](trees.md#history-trails-the-files)), so that a short test runs
the repack; a value that is not a positive number aborts the binary.

**Tests only.** `AGENTFS_TEST_VOLUMES` is read by the test programs, never
by a binary: it picks the slow tree tests' volume sizes
([development](development.md#running-tests)).

**Telemetry** (see [telemetry](telemetry.md)). Every command with pod flags but `status`, `restore` and `revert` exports OpenTelemetry metrics, traces
and logs over OTLP when an endpoint is set; with none, telemetry is off
and costs nothing. agentfs itself reads these to decide what to export:

| Variable | Meaning |
|---|---|
| `OTEL_EXPORTER_OTLP_ENDPOINT` | Enables every signal; over HTTP at `/v1/traces`, `/v1/metrics` and `/v1/logs` under it |
| `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`, `OTEL_EXPORTER_OTLP_METRICS_ENDPOINT`, `OTEL_EXPORTER_OTLP_LOGS_ENDPOINT` | A full URL: enables only that signal, and wins over the general endpoint |
| `OTEL_EXPORTER_OTLP_PROTOCOL`, `OTEL_EXPORTER_OTLP_TRACES_PROTOCOL`, `OTEL_EXPORTER_OTLP_METRICS_PROTOCOL`, `OTEL_EXPORTER_OTLP_LOGS_PROTOCOL` | `http/protobuf` (the default), `http/json` or `grpc`; the per-signal form wins. Another value turns that signal off with a `warning: telemetry:` line. With `grpc` the endpoint is the collector's gRPC address (`http://otel-collector:4317`), with no `/v1/...` path |
| `OTEL_TRACES_EXPORTER`, `OTEL_METRICS_EXPORTER`, `OTEL_LOGS_EXPORTER` | `none` turns that signal off; only `otlp` is built |
| `OTEL_SDK_DISABLED` | `true` turns everything off |
| `OTEL_EXPORTER_OTLP_CERTIFICATE`, `OTEL_EXPORTER_OTLP_TRACES_CERTIFICATE`, `OTEL_EXPORTER_OTLP_METRICS_CERTIFICATE`, `OTEL_EXPORTER_OTLP_LOGS_CERTIFICATE` | For an `https://` endpoint: a PEM file of CA certificates, the only ones trusted for the collector. Unset: the system store (`SSL_CERT_FILE`, `SSL_CERT_DIR` move it) |
| `OTEL_EXPORTER_OTLP_CLIENT_CERTIFICATE`, `OTEL_EXPORTER_OTLP_TRACES_CLIENT_CERTIFICATE`, `OTEL_EXPORTER_OTLP_METRICS_CLIENT_CERTIFICATE`, `OTEL_EXPORTER_OTLP_LOGS_CLIENT_CERTIFICATE` | For an `https://` endpoint: a PEM client certificate (chain) for mutual TLS. Needs the key; one without the other turns that signal off with a warning |
| `OTEL_EXPORTER_OTLP_CLIENT_KEY`, `OTEL_EXPORTER_OTLP_TRACES_CLIENT_KEY`, `OTEL_EXPORTER_OTLP_METRICS_CLIENT_KEY`, `OTEL_EXPORTER_OTLP_LOGS_CLIENT_KEY` | The client certificate's PEM private key (PKCS#8, PKCS#1 or SEC1) |
| `OTEL_EXPORTER_OTLP_TIMEOUT`, `OTEL_EXPORTER_OTLP_TRACES_TIMEOUT`, `OTEL_EXPORTER_OTLP_METRICS_TIMEOUT`, `OTEL_EXPORTER_OTLP_LOGS_TIMEOUT` | Milliseconds an export may take (default 10000). agentfs applies it to its own HTTPS client; the plain HTTP and gRPC exporters read it themselves. Not a number (`10s`, say): that signal is off, with a warning, whatever the endpoint |

An `https://` endpoint needs a binary built with the `otlp-tls` cargo
feature (the image is; rustls on ring, no OpenSSL); without it the
endpoint is reported the same way. Every certificate and key file is read
once, at start: a file that cannot be read or parsed turns its signal off
with a `warning: telemetry:` line naming it, and a rotated certificate
takes a restart. A collector that refuses the handshake or the token
shows as failed exports (below). For a bearer token, set
`OTEL_EXPORTER_OTLP_HEADERS=Authorization=Bearer%20<token>` (sent as a
header over HTTP and as metadata over gRPC). Telemetry problems never stop
a command.

The OpenTelemetry SDK and exporter read the rest themselves:
`OTEL_SERVICE_NAME` (default `agentfs`), `OTEL_RESOURCE_ATTRIBUTES`,
`OTEL_EXPORTER_OTLP_HEADERS` (and its per-signal forms; values are
percent-decoded), `OTEL_METRIC_EXPORT_INTERVAL` (default 60s), the
batch settings `OTEL_BSP_*` and `OTEL_BLRP_*`, and sampling:
`OTEL_TRACES_SAMPLER` and `OTEL_TRACES_SAMPLER_ARG` (every record makes an
`agentfs.record` span, so on a busy volume use
`parentbased_traceidratio` with `0.01`). [telemetry.md](telemetry.md) has
the resource attributes, the metrics and spans.

## The CSI driver (`agentfs-csi`)

On Kubernetes with the CSI driver ([csi.md](csi.md)), where a volume's
history is pushed, and with which login, is set only by its StorageClass
from the **remote objects**, never by a claim; what a volume records is set
by its claim's annotations.

**Remote objects.** Each remote is the Secret `agentfs-remote-<remote>` in
the driver's namespace ([csi](csi.md#4-install), "Remotes and
credentials"), which the node plugin reads by name, for a remote a class
names, as far as the remote's grant (a Role with `resourceNames`, bound
to `agentfs-csi-node`) lets it. Its data keys:

| Key | Required | Meaning |
|---|---|---|
| `config` | yes | the remote's own `[remote "<remote>"]` section with the keys of this page (`url`, `pushurl`, `proxy`, `agentfsPush`, ...), and no file key |
| `claimNamespaces` | yes | the namespaces whose claims may use the remote, comma-separated, or `*` for any; judged at CreateVolume against the claim's namespace from the provisioner's `--extra-create-metadata` |
| `filesBranchClaim` | with `filesBranch` | the one claim that has a files branch on the remote, `<namespace>/<claim>` ([csi](csi.md#4-install), "A claim's files branch") |
| `filesBranch` | with `filesBranchClaim` | that files branch: a `[remote "<remote>"]` section of `agentfsFilesBranch`, `agentfsFilesFolder`, `agentfsFilesCheck`, `agentfsFilesPattern` and `agentfsGithubEnvironment` alone; read at the claim's volume's next host start, and left out alone when it is wrong |
| `agentfsCredentials`, `agentfsCAInfo`, `agentfsSshKey`, `agentfsSshKeyPassphrase`, `agentfsKnownHosts`, `agentfsLfsCredentials` | no | the file's contents; the node's copy holds it as a file and its `config` names it under that key |

An object is refused at CreateVolume (`FAILED_PRECONDITION`, retried once
fixed; `PERMISSION_DENIED` for a claim namespace it leaves out) and at
each host start, naming its kind and the
[runbook](runbooks/remote-objects.md): a remote named `agentfs-server` or
that no Secret can carry, an object missing or not granted, a `config`
that is not one section of its own (an include, a key outside it, a
section that binds no remote of its name or leaves it out), sets a file key
as a path, `agentfsRootBranch` or `agentfsFilesBranch` (a remote is shared by
every volume of every class naming it), a data key not in the table (`agentfsSshAgent`
among them: no socket comes from a Secret), or no `claimNamespaces`. Before
a host starts, the node plugin writes the node's copy of each remote the
volume uses, `<nodeState>/remotes/<remote>/` (0700; `config` and each file
0600), and rewrites it while a host uses it whenever the object changes; a
deleted object removes it. A remote object on its own makes no volume
push anywhere. No `[agentfs]` key (`overlayLimit`,
`pushInterval`, `patchFetchTimeout`, `patchAccept`, `http.proxy`) can be
set on a CSI volume: their defaults apply. The plugin writes each volume's
own `volume.config` (its `agentfs.patchRemote`, always explicit,
`agentfs.livePatches = true` when its claim asks for live patches, and
`agentfs.loginDir` for a volume on a disk of its own) and includes, in order: the chart server's settings (a server home), the
home's copy, each mirror's, the claim's files branch if a remote gives it one, then `volume.config`. The chart's
git server (the `server.*` values: `enabled`, `install`, `image`,
`storage`, `tls.existingSecret`, `tls.certManager.issuerRef`,
`tls.extraNames`, `service.port`, `producerMaxBytes` (the largest push a
producer may send to a volume's inbox, 64 MiB by default; a volume's
writer has no bound), `cgiWorkers` (how many git requests the server runs
at once, of every volume together, 16 by default; the server image's
`GIT_SERVER_CGI_WORKERS`, [docker](docker.md)), `networkPolicy.enabled` (on by
default; it holds only on a CNI that enforces NetworkPolicy),
`networkPolicy.extraPeers` (another cluster's or install's nodes or
pods, which must be added there) and the pod's scheduling; and
`homeServer.url` and `homeServer.caConfigMap`, listed in the [chart's
README](../charts/agentfs-csi/README.md)) is the home of a class with
`homeRemote: agentfs-server`, a name no remote object may take
([helm.md](helm.md#the-git-server)), and of each claim's mirror on a class
with `serverMirror: "true"`. Every volume's id, its CSI handle,
is the version 5 UUID of its PV name, so a retried CreateVolume names the
same volume and a claim made again a new one. A node-homed claim's tree
volume (`<base>/<id>/state`, its history in `state/history.git`)
lives on the disk of the node that created it, for good. Each volume's
host pushes to its home and its class's mirrors ([tree volumes'
settings](#tree-volumes-the-operator-settings-file)); `pushInterval` and
the other push settings tree volumes do not build are logged as not
built.

**StorageClass parameters:**

| Parameter | Default | Meaning |
|---|---|---|
| `profile` | none | refused, deleted (`INVALID_ARGUMENT`, naming the key): named profiles are gone |
| `volumeName` | `{pvcNamespace}.{pvcName}.{pvName}`, else the PV name | the agentfs volume name; a template over `{pvcNamespace}`, `{pvcName}`, `{pvName}` that must contain `{pvName}` (`INVALID_ARGUMENT` otherwise): each claim is a volume of its own, and a claim deleted and created again is a new one. There is no `branch` parameter |
| `onDelete` | `retain` | `retain` only: DeleteVolume drains the volume and keeps its directory (`csi.json` becomes `csi.retained.json`). `delete` is refused, not built: a deleted claim's volume is kept, because no remote is sure to hold all of its history |
| `startFrom` | none | refused, not built: `startFrom is not built on tree volumes: a volume starts empty; moving a node-homed volume between nodes is not built (docs/runbooks/moving.md); a remote-backed class (homeRemote) makes volumes that move with their pod (docs/csi.md, Remote-backed volumes)` ([runbooks/moving.md](runbooks/moving.md), [csi](csi.md#15-remote-backed-volumes)) |
| `workloadMounts` | none | refused, not built: tree volumes record nested repositories as written, without the workload's mount points |
| `homeRemote` | none: a node-homed volume | `agentfs-server`: the chart's git server (`--server-url`), each volume in a repository `<install>/<id>.git` with random logins of its own (a writer, kept in the Secret `agentfs-home-<pv>`, and a producer, kept in `agentfs-producer-<pv>`, each Secret holding its login as `username` and `password`; the server holds only their hashes); the class must carry the four secret parameters of [csi](csi.md#5-parameters). DeleteVolume revokes the volume's logins and keeps its repository. Otherwise a remote (its remote object) that is the volume's home: a remote-backed volume, whose history lives on that remote and whose pods may land on any node ([csi](csi.md)). CreateVolume makes the volume there (`agentfs init --home`), answers its identity in the volume context and the plugin's topology (`topology.agentfs.mcurcio.github.io/plugin = "true"`), refuses (`FAILED_PRECONDITION`) any access mode but ReadWriteOncePod, an unreachable home, one that does not advertise `atomic`, and a refused remote object (above). A fork class takes its source's (`INVALID_ARGUMENT`). Its NodePublish starts the host with `--home` and sends it the pod's `publish`, answering `UNAVAILABLE` while the cache is laid out; its NodeUnpublish answers `ABORTED` until the home holds every recorded change, then the cache is kept on the node, settled, so a pod that comes back reopens it or fetches only the difference (a cache settled before its lay-out finished is removed). Each node plugin lists and watches this driver's PersistentVolumes and evicts (`agentfs evict`) a settled cache once no PersistentVolume names its volume |
| `baseStorageClass` | none: the volume is on its node, or on its `homeRemote` | the name of another StorageClass, whose disks can be attached to any node (iSCSI, a cloud's block storage): each volume gets a disk of its own from it, of the size its claim requests, and lives on that disk, which follows its pod between nodes ([csi](csi.md#16-volumes-on-a-disk-of-their-own)). No remote is needed; its remotes are its `mirrors`, one of which may be its `patchRemote`, and none holds a start, a stop or a move. The class must have a CSI driver that makes disks and attaches each to one node at a time (`attachRequired`), and is not agentfs's own; anything else, and a claim with no size, is `INVALID_ARGUMENT`. A disk that is no block device, or that only some nodes can use, is `FAILED_PRECONDITION`. Refused beside it: `homeRemote`, since the disk is where the volume lives, and `serverMirror`, which is not built |
| `mirrors` | none | remotes the volume also pushes to (their remote objects), comma-separated without spaces; each is checked at CreateVolume and at each host start (refused as above). An element `{pvcNamespace}` is the remote named after the claim's namespace, resolved at CreateVolume from the provisioner's `--extra-create-metadata` (without it, `INVALID_ARGUMENT`) and written by name into the volume context. A name twice, an empty element, the home and `agentfs-server` (use `serverMirror`) are `INVALID_ARGUMENT` |
| `patchRemote` | the home (`agentfs-server` included), else `none` | where the volume's patch queue reads ([patches](patches.md)): `none`, the home's remote, one of `mirrors` (`{pvcNamespace}` among them, resolved as there), or `agentfs-server` with `serverMirror: "true"`; anything else is `INVALID_ARGUMENT`. Written as `agentfs.patchRemote` into the volume's `volume.config` |
| `serverMirror` | `"false"` | `"true"`: a plain repository for each claim on the chart's git server, `<install>/<id>.git`, beside its home (a node or a remote; with `homeRemote: agentfs-server` it is `INVALID_ARGUMENT`), with the volume's own logins in the Secrets `agentfs-home-<pv>` (the writer's) and `agentfs-producer-<pv>` (the producer's); CreateVolume makes it with no volume in it, and the class must carry the four secret parameters of [csi](csi.md#5-parameters), which the chart adds. Any other value is `INVALID_ARGUMENT` |
| `fork` | `"false"` | `"true"` makes a fork class ([trees](trees.md#forks-keys-end-and-the-drop)): a claim on it with a `dataSource` claim is a keyed fork, under the claim's PV name, of that claim's tree, in the source's volume and on the source's node, made by CreateVolume on the source volume's `agentfs host` (give the fork's pod affinity to its source's pods; elsewhere CreateVolume answers `FAILED_PRECONDITION`). Without a `dataSource`, `INVALID_ARGUMENT`; a fork of a fork claim is refused (`INVALID_ARGUMENT`, forks of forks are not built). The fork claim's pod gets a view of the fork on its source's host and its saves land in the source's root; one pod serves a fork claim for life (the fork's one writer). DeleteVolume ends the fork. A fork class takes everything else from its source, its rules included: `volumeName`, `onDelete`, `startFrom`, `branch`, `workloadMounts`, `homeRemote`, `mirrors`, `patchRemote` and `serverMirror` are refused in it, and so is a fork claim with any `agentfs.mcurcio.github.io/` annotation |
| `landing` | `automatic` | a fork class only (`INVALID_ARGUMENT` in any other): `automatic` lands the fork's saves in its source as they are made. `approval` is refused, not built (`INVALID_ARGUMENT`: landing approvals are not built), and no fork is made |
| `link` | `linked` | a fork class only (`INVALID_ARGUMENT` in any other): `linked`, a fork that lands in its source. `unlinked` is refused, not built (`INVALID_ARGUMENT`: unlinked forks are not built) |
| `remotes` | none | refused, not built (`INVALID_ARGUMENT`): in a fork class, unlinked forks are not built; in any other, it is a fork class's parameter |

**Claim annotations.** A claim sets what its volume records by three
annotations, and whether it takes live patches by a fourth. CreateVolume
reads all four (the provisioner's
`--extra-create-metadata` names the claim; the plugin reads it with its
own token) and writes the three into the volume context, `live-patches`
into the volume's repositories on the chart's git server and the volume
context's optional `livePatches`. Each NodePublish reads the three again
from the claim its PV is bound to, and one the claim carries wins over the
context's: an edit takes effect at the pod's next start
([csi](csi.md#4-install), "Changing what a volume
records"). The chart's admission
policy `agentfs-claim-settings` (`claimAdmission.enabled`) lets the three be
edited and added once the claim exists, never removed, and keeps
`live-patches` as it was made; other annotations stay
free. Without `--extra-create-metadata`, CreateVolume reads no claim, logs a
line, and writes the defaults: everything recorded, SQLite files as
database groups. A
bad one is `INVALID_ARGUMENT` at either call, and the claim's
`ProvisioningFailed` or the pod's `FailedMount` event names the annotation
and the line in it. An
unknown key under the prefix is refused too.

| Annotation | Default | Meaning |
|---|---|---|
| `agentfs.mcurcio.github.io/exclude` | empty | gitignore lines: the volume's `info/exclude` |
| `agentfs.mcurcio.github.io/attributes` | empty | gitattributes lines, checked as the Rules domain checks `info/attributes` ([recording](recording.md)): the volume's `info/attributes`, after the SQLite lines |
| `agentfs.mcurcio.github.io/sqlite` | `"true"` | `"true"`: the SQLite lines (agentfs-rules `SQLITE_GROUP_ATTRIBUTES`: `*.db`, `*.sqlite`, `*.sqlite3` and their `-*` siblings as `agentfs.commit=fsync agentfs.group=sqlite`) come first, so databases are database groups; `"false"`: those names are left out (`-agentfs` lines in their place). Anything else is `INVALID_ARGUMENT` |
| `agentfs.mcurcio.github.io/live-patches` | `"false"` | `"true"`: the volume's producer logins on the chart's git server may push live patches ([patches](patches.md#live-patches)); CreateVolume writes `agentfs.livePatches = true` into each of the volume's repositories there (the server's right to admit one) and `livePatches: "true"` into the volume context, which each host start writes into the volume's `volume.config` as `agentfs.livePatches = true` (the host's right to land one). Only on a class with the chart's git server (`homeRemote: agentfs-server` or `serverMirror: "true"`), else `INVALID_ARGUMENT`; anything but `"true"` or `"false"` is `INVALID_ARGUMENT` |

**Volume context.** CreateVolume answers six keys, and a seventh,
`livePatches`, when the claim asks for live patches; every node call
and the attach step read them back; a static PV's `volumeAttributes`
carry the same six, every one even when empty (a missing one is
`INVALID_ARGUMENT`, naming it), `livePatches` optional, its `volumeHandle`
the identity's id; any other key is refused, and so is `profile`, naming it. All keys and values
together are at most 4096 bytes (the CSI spec's limit), so rule texts of
about 4 KiB at most: a larger one is `INVALID_ARGUMENT` at CreateVolume.

| Key | Meaning |
|---|---|
| `mirrors` | the class's mirrors, sorted, comma-separated; empty for none |
| `patchRemote` | `none`, or the patch remote's name |
| `exclude`, `attributes` | the claim's own rule texts, as annotated (never composed) |
| `sqlite` | `true` or `false` |
| `livePatches` | optional: `true` or `false`, absent `false`; written as `agentfs.livePatches` into the volume's `volume.config` |
| `identity` | the claim's identity, JSON in one fixed form: `{"version":1,"volume":{"name":<volume name>,"id":<id>},"home":<home>,"serverMirror":null}`, where `<home>` is `{"kind":"node"}`, `{"kind":"disk"}`, `{"kind":"remote","remote":<remote>}` or `{"kind":"server","install":<install>,"path":"<install>/<id>.git","role":"home"}`. Its id must be the PV's `volumeHandle`, and a version other than 1 is refused. The admission rules read it by this form |

Every class of the driver must have `reclaimPolicy: Delete`, so that
DeleteVolume always runs and drains the volume; the chart's
admission policy (`classAdmission.enabled`, [helm.md](helm.md)) refuses
any other.

**`agentfs-csi` flags:**

| Flag | Environment | Default | Meaning |
|---|---|---|---|
| `--endpoint ADDR` | `CSI_ENDPOINT` | `unix:///csi/csi.sock` | the CSI socket (`unix://`, `unix:` or an absolute path) |
| `--node-id NAME` | `NODE_NAME` | required, except with `--controller-only` | this node's name (`spec.nodeName`), its topology (`topology.agentfs.mcurcio.github.io/node`) |
| `--controller-only` | | off | serve only the Identity service and the attach step (ControllerPublish, ControllerUnpublish), holding no volume: the chart's controller Deployment, beside external-attacher ([csi](csi.md#7-what-each-csi-call-does)); every other flag but `--endpoint`, and `--disks-namespace` with `--pod` and `--namespace` (its own pod, whose image, pull policy and pull secrets the helpers get), is unused |
| `--base-path DIR` | | `/var/lib/agentfs-csi/volumes` | where this node's volumes live (`<base>/<id>/state`, `csi.json`; a fork claim's `<base>/<pv>`): a directory on the node's own disk, ideally a disk of its own (a full disk makes the kubelet evict every pod on the node). A network filesystem (NFS, SMB, CephFS, GlusterFS, Lustre, GPFS, AFS) is refused before anything is served, naming its type |
| `--node-state DIR` | | `/var/lib/agentfs-csi/node` | the node's published records (`published/<handle>.json`, the device each mount of a volume's own disk is on (`disks/<pod uid>.json`), the handle a volume's id or a fork claim's PV name), the remote-backed volumes' caches and their locks (`caches/<id>/`, `locks/<id>`), a server-homed or server-mirrored volume's writer login and settings (`logins/<id>`, `homes/<id>.config`), the copies of the remote objects (`remotes/<remote>/`, and scratch copies under `checking/` and `creating/`), and the node's locks and sockets (`run/`: the node lock `supervisor.lock`, the host keeper's `keeper.lock` and `keeper.sock`, each host's `hosts/<generation>.sock`); must survive the pods' restarts, and be the same directory in the node plugin and the hosts pod |
| `--agentfs-bin PATH` | | `/usr/local/bin/agentfs` | the `agentfs` binary: the node plugin runs `agentfs init` per CreateVolume, and the host keeper one `agentfs host` per volume in use on the node |
| `--backoff-max DURATION` | | `30s` | the longest delay between restarts of a crashed host, and between opens of a replayed view its host refused for a reason that can pass |
| `--pod NAME`, `--namespace NAME` | `AGENTFS_CSI_POD`, `AGENTFS_CSI_NAMESPACE` | empty | the pod's own name and namespace, passed to its children, `agentfs init` in the node plugin and `agentfs host` in the hosts pod (their own identity in telemetry); the namespace also holds the server-homed volumes' Secrets and the remote objects, and is where the node plugin's switch watches and deletes its node's two agentfs pods. Empty, or with no service account token, the node plugin reads no remote object and refuses a class naming a remote |
| `--server-url URL` | | empty: no server | the chart's git server, `https://host:port`, the home of `homeRemote: agentfs-server`; any other scheme refuses to start. Empty: such a create or publish is `FAILED_PRECONDITION` |
| `--server-ca PATH` | | `/etc/agentfs-csi/server-ca/ca.crt` | the PEM CA the server's certificate is checked against, read at each use; missing, server-homed calls are `UNAVAILABLE` naming `homeServer.caConfigMap` |
| `--disks-namespace NAME` | `AGENTFS_CSI_DISKS_NAMESPACE` | empty: no volume gets a disk of its own | the namespace of the disks of `baseStorageClass` volumes: their claims and the helper pods that keep them mounted ([csi](csi.md#16-volumes-on-a-disk-of-their-own)). Set alike in the controller, which makes and ends the helpers, and in the node plugins, which claim the disks and release them. Empty, the node reports no `topology.agentfs.mcurcio.github.io/disk`, so a pod whose class asks for that label waits, and any other claim of a class with `baseStorageClass` is `FAILED_PRECONDITION` |
| `--kubelet-dir DIR` | | `/var/lib/kubelet` | the kubelet's directory on the node, where it mounts every pod's volumes: a volume's own disk is found there |

**`agentfs-csi hosts`**, the host keeper, the one process of the hosts
DaemonSet's pod ([csi](csi.md#2-architecture)): it starts and parents every
volume's `agentfs host` on its node on the node plugin's requests, and
reports their exits. It takes no flag of its own and reads the flags above:
`--base-path`, `--node-state`, `--agentfs-bin`,
`--node-id` (`NODE_NAME`), `--pod` and `--namespace`; the others are unused.
Run it with the same values as the node plugin of its node. It passes its
`OTEL_*` variables on to every host.

**`agentfs-csi helper DISK`**, the process of a pod that keeps a volume's base
disk mounted at `DISK` on its node: it makes the file `agentfs.open` at the
disk's root, which the volume's hosts hold, and at SIGTERM ends once the last of
them has. It takes no flag and calls no API. The driver's controller makes these pods ([csi](csi.md#16-volumes-on-a-disk-of-their-own)).

**`agentfs-csi server-setup`**, the chart's git server's init container
([helm.md](helm.md#the-git-server)): makes the install's random login
once (the server keeps only its hash, and a login in the Secret that
matches it is kept) and the default certificate when the names change,
then writes the ConfigMap
`agentfs-git-server-ca` and the Secret `agentfs-git-server-install`
through the pod's token.

| Flag | Environment | Default | Meaning |
|---|---|---|---|
| `--root DIR` | | `/srv/git` | the server's claim |
| `--namespace NAME` | `AGENTFS_CSI_NAMESPACE` | required | where the ConfigMap and Secret go |
| `--install NAME` | | required | this install's name on the server, a DNS label; added and marked the setup's when missing, refused when `install add` made it |
| `--tls SOURCE` | | `generated` | `generated`: make the certificate and publish its CA; `external`: a Secret the server mounts (`server.tls`), whose CA ConfigMap is the operator's |
| `--name NAME` | | none | a DNS name of the default certificate; repeatable |
| `--git PATH` | | `git` | the `git` program |

**`agentfs-csi server-admin`** (`--root DIR`, `--git PATH`, as above; `--shared DIR`,
`/run/git-server/admin` by default, the directory it shares with the git server's container), run
in the server's `admin` container ([home-server.md](runbooks/home-server.md)):

| Subcommand | Does |
|---|---|
| `serve [--socket PATH]` | serves `/admin/v1/ensure` (make a volume's repository and add its logins' hashes beside the ones held; a login the server holds with another hash is refused, never overwritten, and none is added once the logins are committed), `/admin/v1/commit` (commit the logins a volume's Secrets name, removing every other login but those of a kind its `keep` lists (`["producer"]`, sent only by a create that found the producer Secret an earlier attempt made; a commit naming a login of a kind it keeps is refused); with none named, a seal that removes nothing) and `/admin/v1/revoke` (remove a volume's logins and uncommit them, the repository kept) on a Unix socket (default `/run/git-server/admin/admin.sock`), for nginx |
| `list <install>` | the install's repositories: each one's path, volume, role and login users |
| `install add <name>` | adds an install and prints its login; a taken name is refused |
| `install rotate <name>` | prints a new login for an install, the old one refused at once; an install never added is refused |
| `rotate begin --repository <install>/<id>.git --kind writer\|producer` | adds the next generation of the volume's login of that kind and prints it; the older ones still work |
| `rotate finish --repository <install>/<id>.git --kind writer\|producer` | removes the older generations; on a home, a writer's only once the line was last moved by the newest generation, released, or never made, and no fenced save is left, else exit 75 and nothing removed |
| `resolve --repository <install>/<id>.git --ref <ref>` | deletes one save, a `fenced/` or `diverged/` ref under the volume's prefix, recording who and when in the repository's config; any other ref is refused |

The node plugin and the host keeper pass their `OTEL_*` variables on to
their children; they remove inherited `AGENTFS_*` variables, so the
per-volume flags they set are the only ones.
