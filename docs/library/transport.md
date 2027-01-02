# The library: `agentfs-transport`

`agentfs-transport` reaches git remotes. Every remote of a tree volume (a
remote-backed volume's home, each mirror, the patch remote) goes through one
transport, the `git` program (`program::GitProgram`), which implements the
contracts' network port `Remote` and the kept repository's `LineObjects`
(`agentfs_contracts::remote`); Replication's mirrors and home lease drive it
([remotes](../remotes.md#tree-volumes)). Beside it are what both engines'
remotes share: each remote's rules (`connection`), the credential and
known_hosts files, proxies, URL redaction and the push stop. The recording
engine ([`agentfs-core`](core.md#remotes)) keeps its libgit2 transports,
its SSH transport and the fast-forward claim in its own `remote` module, so
this crate links no libgit2, russh or tokio. It is the transport rank, between the shared kernel and the
service ([ranks](../architecture.md#ranks)). The crate `agentfs` does not
re-export it: a consumer reaches its remotes through
[`agentfs-service`](service.md#mirrors), which binds one `GitProgram` per
remote. [Architecture](../architecture.md#agentfs-transport) maps every
module.

## Features

`https`: TLS for the ref watch, through native-tls (OpenSSL); without it a
watch of an `https://` remote answers `NoTls`. Pushes and fetches need no
feature: the `git` program serves paths, `file://`, `http://`, `https://` and
SSH in every build. The crate takes `agentfs-git` without its `libgit2`
feature, and `ci/check-deps.sh` builds it alone so it stays that way.

## Setting up

`GitProgram` needs no setup: it finds `git` (and `ssh` for an SSH remote) on
the `PATH` at bind.

## Binding a remote

A remote is a `RemoteSpec` (shared kernel): its name, the push URL (`pushurl`,
else `url`), the published name (`agentfsRootBranch`), the files branch
(`agentfsFilesBranch` and its folder, check, patterns and GitHub environment), the paths of its
credential files (`CredentialFiles`) and its proxy. It holds paths, never a
secret's bytes.

| Call | What it does |
|---|---|
| `program::check(&spec)` | Whether `spec` can be bound: `BindError::Userinfo` for a password in any URL or a user in an `http(s)` URL (a token belongs in `agentfsCredentials`), then `connection::check_rules` as `BindError::Connection`, then the URL as the `git` program serves it: a path or `file://`, `https`, `ssh`, and `http` only without a login (`BindError::LoginOverHttp`); any other protocol is `BindError::Protocol`. The tree engine's `OperatorSettings::remotes` calls it on every remote, so every spec a mirror is given binds |
| `program::check_keyed(&spec, url_key)` | The same, naming `url_key` (`remote.<name>.pushurl` or `.url`) in its messages; `BindError::key` and `reason` split it as `ConnectionError`'s do |
| `connection::check_rules(&spec, url_key)` | The transport's rules for one remote, their one home, for both engines: an SSH remote needs `agentfsKnownHosts` and exactly one of `agentfsSshKey` and `agentfsSshAgent`, a passphrase only with a key, and no `agentfsCredentials`; any other remote takes no SSH key. `ConnectionError` names the key to change (`key()`) and why (`reason()`), and displays as `<key>: <reason>`. The recording engine's `config` adds its build's features |
| `GitProgram::bind(&spec, kept, state, stop)` | `check`, then the kept repository at `kept` made if absent (bare, its objects borrowing `state`'s), the login, CA and SSH files read, `git` (and for SSH `ssh`) found. The copies `git` and `ssh` read of the login and the key are written in `kept`, or under `CredentialFiles::copies` when it is set. `stop` is the `PushStop` a shutdown cancels its calls through. A file that cannot be read is `BindError::Credentials` or `SshFiles`; the service retries a failed bind on the mirror's schedule |
| `GitProgram::with_steps(refs)` | Where the spec has a `max_push` (`agentfsMaxPushSize`), each push is measured first, and one over it sends its parts ahead through `refs` (`Prefix::steps(StepWriter)`) in pushes within it ([remotes](../remotes.md#a-remotes-largest-push)). A commit over it with all that could go ahead sent is `RemoteFailure::NotSent` with `AlarmLabel::TooLarge`. Without this call, or without a `max_push`, nothing is measured |

## How git runs

Every call is the `git` program in an environment of its own
(`agentfs_git::git_cli::command`: no system or global configuration), with
its settings in `GIT_CONFIG_*`: `protocol.allow` for `file`, `http`,
`https` and `ssh` only, `http.followRedirects=false`, stall limits
(`http.lowSpeedTime`, `http.connectTimeout`), the remote's
`agentfsCAInfo` as `http.<url>.sslCAInfo` and its proxy as
`http.<url>.proxy`, and its login only through a credential helper scoped
to its URL (`credential.<url>.helper`, answering `get` from a 0400 copy in
git's `credential-store` format, so a `reject` never erases it).

SSH is OpenSSH through `GIT_SSH_COMMAND`: `-F /dev/null` (no user or system
configuration), `agentfsKnownHosts` as the only known hosts with
`StrictHostKeyChecking=yes` (the host is checked before any key is offered;
host certificates by the file's own `@cert-authority` lines), the key as the
only identity (`IdentitiesOnly`, a 0600 copy beside the kept repository, or
under `agentfs.loginDir` where that is set, as
OpenSSH refuses a key others can read) or `agentfsSshAgent` as the only
agent, no password or keyboard prompt, `ConnectTimeout` and
`ServerAliveInterval`, and `User=git` when the URL names no user. A key's
passphrase reaches `ssh` only through `SSH_ASKPASS` with
`SSH_ASKPASS_REQUIRE=force`, a wrapper that prints a 0400 copy of
`agentfsSshKeyPassphrase`.

Every child runs through the remote's stop (`PushStop::run`): in its own
process group, refused once the stop is cancelled; a network call is killed
with its group (git's `remote-https` or `ssh` with it) by the cancel, and a
path remote's push runs to its end.

Two repositories serve one remote. The kept repository (a home's
`remotes/<name>.git` beside the cache, a mirror's
`replication/<remote>.git` and the patch fetch's
`replication/patches/<remote>.git` in the state area) holds line commits
and what a depth-1 fetch brings: each line value is written there before it
is sent, a read of `line` or of a stray ref's commit at depth 1 lands there,
and every push runs there. Its objects borrow the state area's. A fetch of
full history lands in the state area, so a later fetch sends only the
difference.

git checks each pushed ref's new value against its old one, by walking
history. A line commit names every tip as a parent, so with one tip that has
not moved for long that walk visits every commit made since. The state
area's commit-graph, which the tree engine's repack keeps
([trees](../trees.md)), cuts it to the commits no graph layer holds yet. git
reads no commit-graph from a shallow repository, and a depth-1 read makes the
kept repository shallow. That matters for more than speed: a home that lost
its newest line refuses that line from a repository still shallow at it
(`shallow update not allowed`), however often it is sent. So git runs without
the shallow marks (`GIT_SHALLOW_FILE` empty) for a push whose whole history
this side holds: that of every commit it sends and of every value it
replaces. One walk decides it, to what the state area's refs reach (`git
rev-list <commits> --not --all`, over the state area's objects and the kept
repository's). Any other push reads the marks and walks the history: a take,
for example, is pushed before the history it takes is fetched. Such a push
reads only the marks it needs (`agentfs-marks` in the kept repository),
leaving out each one whose commit can be walked under the others: a take or a
release that was read back, lost by its home and sent again is itself marked,
and the home would refuse it. The marks
stay, since a later push may need one this push does not.

A kill or a power cut can leave the kept repository with a lock no git
removes, or with a file git renames in unsynced left empty or full of zeros,
and either fails later commands there. So a bind, before anything else runs in
a kept repository, removes the locks, makes a damaged `HEAD` or `config` anew,
and makes damaged shallow marks again: a mark for each commit the kept
repository itself holds with a parent that neither it nor the state area
holds with its whole history. The marks can't just be dropped, since the walk of a push or a fetch
then stops at the missing parent, every time. Every object and ref stays: a
line commit recorded and not yet sent is only there. A repair is logged as
`tree KeptRepaired: <path>: ...`, and an operator has nothing to do. One
program is bound to a kept repository at a time.

## What a push does

`Remote::push(&updates, atomic)` moves the volume's refs in one
`git push --porcelain --no-verify` of explicit `<commit>:<ref>` refspecs, one per `RefUpdate`: `create` is
leased at none (`--force-with-lease=<ref>:`), so it lands only where the ref
is absent; `forward` is a plain refspec, which git refuses on the client
when it is not a fast-forward of the advertised value and the server
compares and swaps from that value; `line` is leased at the value its writer
last landed (`--force-with-lease=<ref>:<value>`), the one ref a lease moves
that may not be a fast-forward. A home's write is `--atomic`; a mirror's is not.
There is no force and no deletion: `RefUpdate` has only `create`, `forward`
and `line`. `with_steps` may send parts of a large push ahead of it, each by a
`git push` of its own that moves one of the writer's step refs, leased.
Whether a ref landed is never read from git's text: the caller
lists the remote again (`Remote::list`) and judges by what it holds. git's
text sets only the `AlarmLabel` of a failure (`label_of`).

`LineObjects::owner(commit)` answers whose commit it is, from its last
`Agentfs-Volume-Id` trailer (`TipOwner::Volume(id)`, or
`TipOwner::Unmarked`), from the kept repository or the state area; a
mirror fetches a stray ref's commit at depth 1 first when neither holds it.
`LineObjects::reaches(tip, of)` reads ancestry in the state area with the
kept repository's objects lent to it.

## The inbox fetch

`GitProgram::fetch_inbox(inbox, &prefix, timeout, within)` fetches a tree volume's
patch queue from its patch remote into the volume's inbox repository
(`agentfs_engine::inbox::InboxRepo`), with the remote's login, CA, proxy and
SSH files as a push has them. It lists the remote's refs first and fetches
only those under the prefix's `inbox/` named by a patch number, every ref
set to the remote's value in one atomic fetch (a producer's `--replace`
moves one). It never writes the volume's `history.git` and deletes no ref.
The listing must answer within `timeout`. A listing that has not
answered by a third of it is asked again beside it, each a `git` process
with a connection of its own, at most three at once, so one lost
connection (a dropped handshake, a lookup or a proxy that never answers)
does not spend the whole timeout. The first answer wins; a remote's
refusal is the failure at once, as asking again would get the same.
Past `timeout` each listing still running is killed with its group and
the call fails (`unreachable`); a listing still running when another
answered runs on, unread, until it ends or `timeout` kills it. The
patches listed are then fetched with no time limit but the stall limits, or,
with `within`, killed the same way once the whole call has taken that long.
A killed fetch may leave ref locks and partial packs in the inbox: its owner
removes them before the next (`InboxRepo::clear_cut_fetch`).
A failed fetch leaves every local ref as it was. The
remote's stop cancels it (`RemoteFailure::Cancelled`). The answer,
`FetchedInbox`, names each patch whose ref was created or moved, with its new
tip, in number order.

## The ref watch

`RefWatch::bind(&spec)` binds a remote's ref watch
([remotes](../remotes.md#ref-watch)): its URL is `/watch` before the
remote's path (`watch_url`), with the remote's login, CA and proxy.
`wait(etag, wait)` sends one conditional GET (`If-None-Match: <etag>`,
`Prefer: wait=<s>`, at most `MAX_WAIT`, 240 s) and answers `Changed` with the
ref list and its new tag, or `Unchanged`. `WatchError::Unsupported` is a
remote with no watch (not `http(s)://`, or `405`, `501`), `Absent` a `404`
(no repository there yet, or a forge with no watch), `Busy` a `503` or
`429` with its `Retry-After` in seconds (at most `MAX_RETRY_AFTER`, 60 s;
none for an HTTP date or no header), `NoTls` an `https://` remote in a
build without the `https` feature, `Failed` anything else; the caller
retries `Busy` after its `Retry-After`, and `Absent`, `Failed` and a `Busy`
with none after a backoff. A login is never sent
over `http://`, a redirect is never followed, and an `https://` watch never
leaves `https`.
The watch is `ureq`, blocking, one request at a time.

## A change's status on GitHub

`github::GitHub::bind(&spec)` is the one caller of GitHub's API: none where
the remote's files branch names no `agentfsGithubEnvironment`, and `NoGitHub`
for a remote that is no `https://<host>/<owner>/<repository>`, has no
`agentfsCredentials`, or is asked for in a build without the `https` feature.
It implements `HostStatus` (`agentfs_contracts::branch`): `show(changes,
stopped)` takes every recent change and its status (`Waiting`, `Live`,
`Refused`) and sets a Deployment's status for each that GitHub shows otherwise
([on GitHub](../branches.md#on-github)). Its answer is the wait before it is to
be called with the same changes again: 5 to 20 seconds where GitHub names no
pull request for one yet, else none. `HostUntold` says why it did not show one,
with the wait GitHub asked for, at most an hour. It keeps what it asked and
told in memory, and asks GitHub again after a start.

The API of `github.com` is at `api.github.com`, that of `<name>.ghe.com` at
`api.<name>.ghe.com`, that of an Enterprise Server at `/api/v3` on its own
host. It is the one host the remote's login goes to
beside the remote's own. Each request ends in 15 seconds, by the remote's CA
and proxy, and a redirect is never followed.

## Failures and the stop

A tree remote's call that reaches no result is a `RemoteFailure`: `Failed {
label, message }`, or `Cancelled` by the stop, which is not a failure. The
`AlarmLabel` (`agentfs_contracts::remote`; `as_str` is the log label:
`unreachable`, `auth`, `untrusted_host`, `redirected`, `no_atomic`,
`swap_lost`, `non_fast_forward`, `atomic_failed`, `hook_refused`,
`ref_locked`, `too_large`, `local`) is read from git's text by `label_of`,
and every message is scrubbed of the URL's userinfo
(`failure::scrub_userinfo`). A problem on this side, in the kept repository
or the state area, is a `LocalFailure`, labelled `local`.

`stop::PushStop` is one remote's push phase under one lock, shared by the
threads that call the remote and the shutdown that may cancel them.
`run(command, local)` and `run_within(command, local, limit)` start each
`git` child of a `GitProgram` under that lock, in its own process group,
and refuse one once the stop is cancelled (`ChildError::Cancelled`).
`cancel()` kills every network child's group and answers the `PushPhase`;
a path remote's child (`local`) is never killed: while the phase
`must_wait` (its update of the remote's pack and refs in progress), the
process must not exit, for at most `LOCAL_UPDATE_CAP` (10 s), because
exiting inside it leaves a ref lock in the remote. `run_within` kills a
child past its limit as the cancel would (the inbox fetch's timeout).
`stopped_an_attempt`, `cancelled` and `cancels` let a caller and its tests
tell a cancel from a failure. The recording engine marks its libgit2 pushes
with `begin_attempt`, `enter`, `leave` and `end_attempt` on the same type;
`enter(local)` refuses a cancelled push with `stop::Cancelled`, before
anything is sent.
The recording engine's `Service::shutdown` and the service's
`Domains::stop_mirrors` both stop this way.

## Homes

A remote-backed volume's home ([remotes](../remotes.md#homes)) is a
`GitProgram` that Replication's `HomeLease` drives. Each write is one
`git push --atomic` that leases `line` and sends each tip as a plain
fast-forward, and the lease judges it by reading `line` back. A home's receive-pack must advertise `atomic`
(`no_atomic` otherwise), and a stale ref lock refusing its writes is
`ref_locked`. A fetch of `line` at depth 1 lands in the kept repository; a
fetch of its full history in the cache's state area.

## Files and proxies both engines read

`credentials` and `known_hosts` read a remote's credential, key, passphrase
and known_hosts files, and each is re-read when its stat stamp changes, so a
rotated Secret works without a restart. `proxy` parses `http.proxy` and
`remote.<name>.proxy` (a plain `http://` proxy with no password):
`for_remote` is the one rule for a remote's proxy, and `git_uses_proxy` says
which URLs libgit2 sends through it. `failure::redact_url` and
`scrub_userinfo` take a URL's userinfo out of what is shown. The recording
engine's libgit2 callbacks over these are `agentfs_core::remote`
([core](core.md#remotes)). [Remotes](../remotes.md#credentials-and-transports)
gives every rule.

## Facts of git it rests on

A home's lease and the mirrors rest on what the `git` program does, each a
test on the real `git` (`tests/home/facts.rs`; F8 and D7 in `program`'s own
tests), whose mutation is its own negation. The chart's git server rests on
F6, F7, F13 and D5, and the kept repository on D6:

| | What git does |
|---|---|
| F1 | receive-pack checks each command's old value inside its ref transaction (`cannot lock ref ... expected`), even for a push held in `pre-receive` while the ref moves |
| F2 | With `--atomic`, one failed command fails them all |
| F3 | A ref pushed at the value the server holds sends no command: no hook and no lock sees it. So every home write moves `line`: an unchanged ref proves nothing |
| F4 | A lease (`--force-with-lease`) is a force: a leased non-fast-forward lands |
| F5 | A plain refspec in an `--atomic` push: the client refuses a non-fast-forward and sends nothing; the server compares and swaps from the advertised value |
| F6 | `receive.denyDeletes` and `receive.denyNonFastForwards` guard only `refs/heads/`: a volume's refs are rewound and deleted all the same, so the chart's git server's `pre-receive` refuses deletions |
| F7 | Only `pre-receive` sees every command of a push, in one run; `update` runs once a ref |
| F8 | `http.followRedirects=false` stops a redirect before a request reaches the target; a credential helper scoped to a URL is never asked for another |
| F10 | A push whose reply the client lost can land later; the same commit sent again at the same lease lands exactly once, in either order |
| F11 | A commit whose one parent is a `line` value fetched at depth 1 can be pushed, leased, from the shallow repository |
| F12 | A save sent create-or-forward is forwarded by each later write; sent create-only, it refuses the next write whole |
| F13 | `receive.maxInputSize` bounds a whole push, not each object; a repository without it takes the same push |
| F15 | A ref lock a killed receive-pack left refuses every later write (`File exists`), unlike a lost swap (`but expected`); once removed, the same push lands |
| D1 | A push held in `pre-receive` loses to one that lands meanwhile |
| D3 | A repository that fetched a ref fetches only the difference next |
| D5 | The login an HTTP front passes to `git http-backend` as `REMOTE_USER` reaches `pre-receive` |
| D6 | receive-pack's automatic maintenance may prune an old `line` commit once nothing names it; `git gc` in a repository with alternates packs only its own objects, so the kept repository runs no automatic maintenance |
| D7 | A get-only `credential-store` helper answers its URL, refuses another, and survives a `reject` |
| E1 | A `pre-receive` hook reads the pushed objects with `git cat-file` while they are in quarantine |
| E2 | git accepts `core.fsync=objects,reference` |
| E3 | git's text marks each refusal (`(stale info)`, `(non-fast-forward)`, `(atomic push failed)`, a hook's message, `File exists`, `but expected`); `label_of` names an alarm from it, never a verdict |

The facts outside `git` alone are tested where they run. F9 is
Kubernetes': it keys attachments by `driver^volumeHandle`, and
force-detaches only a node unhealthy at that instant or tainted out of
service. `ci/e2e-csi-home.sh` step b sees a drained pod's replacement
wait on the attach step while the volume is attached to the old node, and
`ci/e2e-csi-node-death.sh` step b sees the pod start on another node once
its dead node is tainted `node.kubernetes.io/out-of-service`. F13's other
half, a bound set on one nginx location only, is `ci/e2e-chart-server.sh`
step l: the writers' location takes a push larger than the inbox's bound.
The chart's git server's own facts are `agentfs-csi`'s tests. F14: its
fsck list lands a tree history's names and refuses `.git`
(`tests/server_git.rs`, `tree_history_names_land`). F16: `git
http-backend` names `REMOTE_USER` as the committer of each ref update, so
with `core.logAllRefUpdates=always` the reflog says which login moved
`line`; a rotation's finish reads it (`server_admin`'s
`rotation_finishes_only_on_the_new_generation`, which writes the reflog
with each login as committer, and `ci/e2e-chart-server.sh` step l, through
the chart's nginx). Not checked: GitHub's and GitLab's `atomic`.

## What this layer does not do

- It decides nothing about when to push or what a stopped ref means: the
  Replication domain (`agentfs-replication`) does, over the ports
  ([domains](domains.md#replication)).
- It holds no push state, and writes in a volume's state area only the
  objects a full fetch brings and the kept repositories under it.
- It has no LFS client (the recording engine's `lfs` has one) and no push
  size limit.
- Its public types may change between versions; the Rust API is not
  versioned.
