# The library: `agentfs-transport`

`agentfs-transport` reaches git remotes. Every remote of a tree volume (a
remote-backed volume's home, each mirror, the patch remote) goes through one
transport, the `git` program (`program::GitProgram`), which implements the
contracts' network port `Remote` and the kept repository's `LineObjects`
(`agentfs_contracts::remote`); Replication's mirrors and home lease drive it
([remotes](../remotes.md#tree-volumes)). The recording engine
([`agentfs-core`](core.md)) keeps its own libgit2 transports here: smart
HTTP(S) and local, agentfs's SSH transport, the credentials and host keys
bound to each remote, and the fast-forward claim judged in each push's
connection. It is the transport rank, between the shared kernel and the
service ([ranks](../architecture.md#ranks)). The crate `agentfs` does not
re-export it: a consumer reaches its remotes through
[`agentfs-service`](service.md#mirrors), which binds one `GitProgram` per
remote. [Architecture](../architecture.md#agentfs-transport) maps every
module.

## Features

The features are the recording engine's. Tree remotes need none: the `git`
program serves paths, `file://`, `http://`, `https://` and SSH in every build.

| Feature | Adds |
|---|---|
| `https` | The recording engine's `https://` remotes: libgit2 with TLS (OpenSSL and the system trust store). Without it, `connection::check` refuses an `https://` remote (`ConnectionError::HttpsUnsupported`); `connection::HTTPS` says whether the build has it |
| `ssh` | The recording engine's `ssh://` and scp-like remotes, through agentfs's libgit2 subtransport over `russh` (ring; no OpenSSL or libssh2). Without it, `connection::check` refuses an SSH remote |
| `test-util` | Test builds only: `ssh_transport::test_server`, an in-process SSH server that runs the real `git`, with `ssh`. It never turns `ssh` on |

## Setting up

`agentfs_transport::init()` runs once before the recording engine opens a
remote: `agentfs_git::init` (the process's one libgit2 setup: no config
outside the repository, no home directory, the remote timeouts), then, with
`ssh`, the SSH transport's registration, inside one `Once`. It is idempotent.
The recording engine's `init_git` calls it. `GitProgram` needs no setup: it
finds `git` (and `ssh` for an SSH remote) on the `PATH` at bind.

## Binding a remote

A remote is a `RemoteSpec` (shared kernel): its name, the push URL (`pushurl`,
else `url`), the published name (`agentfsRootBranch`), the paths of its
credential files (`CredentialFiles`) and its proxy. It holds paths, never a
secret's bytes.

| Call | What it does |
|---|---|
| `program::check(&spec)` | Whether `spec` can be bound: `BindError::Userinfo` for a password in any URL or a user in an `http(s)` URL (a token belongs in `agentfsCredentials`), then `connection::check_rules` as `BindError::Connection`, then the URL as the `git` program serves it: a path or `file://`, `https`, `ssh`, and `http` only without a login (`BindError::LoginOverHttp`); any other protocol is `BindError::Protocol`. The tree engine's `OperatorSettings::remotes` calls it on every remote, so every spec a mirror is given binds |
| `program::check_keyed(&spec, url_key)` | The same, naming `url_key` (`remote.<name>.pushurl` or `.url`) in its messages; `BindError::key` and `reason` split it as `ConnectionError`'s do |
| `connection::check_rules(&spec, url_key)` | The transport's rules for one remote, their one home, for both engines: an SSH remote needs `agentfsKnownHosts` and exactly one of `agentfsSshKey` and `agentfsSshAgent`, a passphrase only with a key, and no `agentfsCredentials`; any other remote takes no SSH key. `ConnectionError` names the key to change (`key()`) and why (`reason()`), and displays as `<key>: <reason>`. `connection::check` adds the recording engine's build features |
| `GitProgram::bind(&spec, kept, state, stop)` | `check`, then the kept repository at `kept` made if absent (bare, its objects borrowing `state`'s), the login, CA and SSH files read, `git` (and for SSH `ssh`) found. `stop` is the `PushStop` a shutdown cancels its calls through. A file that cannot be read is `BindError::Credentials` or `SshFiles`; the service retries a failed bind on the mirror's schedule |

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
only identity (`IdentitiesOnly`, a 0600 copy beside the kept repository, as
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

## What a push does

`Remote::push(&updates, atomic)` is one `git push --porcelain --no-verify`
of explicit `<commit>:<ref>` refspecs, each leased
(`--force-with-lease=<ref>:<value>`) at the value listed in the same
attempt, or at none for a create, so a ref another writer moved, created or
deleted lands nothing. A home's write is `--atomic`; a mirror's is not.
There is no force and no deletion: `RefUpdate` has only `create`, `forward`
and `line`. Whether a ref landed is never read from git's text: the caller
lists the remote again (`Remote::list`) and judges by what it holds. git's
text sets only the `AlarmLabel` of a failure (`label_of`).

`LineObjects::owner(commit)` answers whose commit it is, from its last
`Agentfs-Volume-Id` trailer (`TipOwner::Volume(id)`, or
`TipOwner::Unmarked`), from the kept repository or the state area; a
mirror fetches a stray ref's commit at depth 1 first when neither holds it.
`LineObjects::reaches(tip, of)` reads ancestry in the state area with the
kept repository's objects lent to it.

## The inbox fetch

`GitProgram::fetch_inbox(inbox, &prefix, timeout)` fetches a tree volume's
patch queue from its patch remote into the volume's inbox repository
(`agentfs_engine::inbox::InboxRepo`), with the remote's login, CA, proxy and
SSH files as a push has them. It lists the remote's refs first and fetches
only those under the prefix's `inbox/` named by a patch number, every ref
set to the remote's value in one atomic fetch (a producer's `--replace`
moves one). It never writes the volume's `history.git` and deletes no ref.
Past `timeout` the fetch is killed with its group and the call fails
(`unreachable`), so a failed fetch leaves every local ref as it was. The
remote's stop cancels it (`RemoteFailure::Cancelled`). The answer,
`FetchedInbox`, names each patch whose ref was created or moved, with its new
tip, in number order.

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
with `begin_attempt`, `enter`, `leave` and `end_attempt` on the same type.
The recording engine's `Service::shutdown` and the service's
`Domains::stop_mirrors` both stop this way.

## Homes

A remote-backed volume's home ([remotes](../remotes.md#homes)) is a
`GitProgram` that Replication's `HomeLease` drives. Each write is one
`git push --atomic` with every ref leased, and the lease judges it by
reading `line` back. A home's receive-pack must advertise `atomic`
(`no_atomic` otherwise), and a stale ref lock refusing its writes is
`ref_locked`. A fetch of `line` at depth 1 lands in the kept repository; a
fetch of its full history in the cache's state area.

## The recording engine's transports

`remote_auth::RemoteAuth::new(&spec)` holds a recording-engine remote's
credentials, bound to its push URL's host and port, and gives each libgit2
connection its callbacks: `agentfsCredentials` (a token or
`username=`/`password=` lines) for that host only, one attempt per
connection; for SSH, the host key or certificate checked against
`agentfsKnownHosts` before any key is offered, then the key (decrypted with
`agentfsSshKeyPassphrase`) or the ssh-agent's identities. `credentials` and
`known_hosts` read the files, and each is re-read when its stat stamp
changes, so a rotated Secret works without a restart. `proxy` parses
`http.proxy` and `remote.<name>.proxy` (a plain `http://` proxy with no
password) and sets libgit2's proxy options. `claim::claim` is that engine's
branch rule, judged in libgit2's push negotiation, and `failure::classify`
picks its `PushFailureKind`. [Remotes](../remotes.md#credentials-and-transports)
gives every rule.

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
