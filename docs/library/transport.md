# The library: `agentfs-transport`

`agentfs-transport` reaches git remotes. It holds libgit2's smart HTTP(S)
and local transports, agentfs's own SSH transport, the credentials and host
keys bound to each remote, and the fast-forward claim judged in each push's
own connection. Its `GitRemote` implements Replication's `Remote` port
(`agentfs_contracts::replication::Remote`), which a tree volume's mirrors
push through ([remotes](../remotes.md#tree-volumes)); the recording engine
([`agentfs-core`](core.md)) pushes, fetches and authenticates through the
same code. It is the transport rank, between the shared kernel and the
service ([ranks](../architecture.md#ranks)). The crate `agentfs` does not
re-export it: a consumer reaches its remotes through
[`agentfs-service`](service.md#mirrors), which binds one `GitRemote` per
mirrored remote. [Architecture](../architecture.md#agentfs-transport) maps
every module.

## Features

| Feature | Adds |
|---|---|
| `https` | `https://` remotes: libgit2 with TLS (OpenSSL and the system trust store). Without it, `check` refuses an `https://` remote (`ConnectionError::HttpsUnsupported`), so it is left out at boot rather than retried as unreachable; `connection::HTTPS` says whether the build has it |
| `ssh` | `ssh://` and scp-like remotes, through agentfs's libgit2 subtransport over `russh` (ring; no OpenSSL or libssh2). Without it, `check` refuses an SSH remote |
| `test-util` | Test builds only: `ssh_transport::test_server`, an in-process SSH server that runs the real `git`, with `ssh`. It never turns `ssh` on |

Paths, `file://` and plain `http://` remotes need no feature.

## Setting up

`agentfs_transport::init()` runs once before any remote is opened:
`agentfs_git::init` (the process's one libgit2 setup: no config outside the
repository, no home directory, the remote timeouts), then, with `ssh`, the
SSH transport's registration, inside one `Once`. It is idempotent. The
recording engine's `init_git` calls it.

## Binding a remote

A remote is a `RemoteSpec` (shared kernel): its name, the push URL (`pushurl`,
else `url`), the published name (`agentfsRootBranch`), the paths of its
credential files (`CredentialFiles`) and its proxy. It holds paths, never a
secret's bytes.

| Call | What it does |
|---|---|
| `git_remote::check(&spec)` | Whether `spec` can be bound: `BindError::Userinfo` for a password in any URL or a user in an `http(s)` URL (a token belongs in `agentfsCredentials`), then `connection::check`'s rules as `BindError::Connection`. The tree engine's `OperatorSettings::remotes` calls it on every remote, so every spec a mirror is given binds |
| `git_remote::check_keyed(&spec, url_key)` | The same, naming `url_key` (`remote.<name>.pushurl` or `.url`) in its messages |
| `connection::check(&spec)` | The transport's rules for one remote, their one home, for both engines: an SSH remote needs `agentfsKnownHosts` and exactly one of `agentfsSshKey` and `agentfsSshAgent`, a passphrase only with a key, and no `agentfsCredentials`; any other remote takes no SSH key; an `https://` or SSH remote needs its feature. `ConnectionError` names the key to change (`key()`) and why (`reason()`, without the key), and displays as `<key>: <reason>` |
| `GitRemote::bind(store, scratch, &spec)` | One remote pushing from the bare repository `store`: `check`, then nothing else refuses. `scratch` is where an owner read fetches a foreign commit (`<scratch>/<remote>.git`, made and removed by each call) |
| `GitRemote::stop_handle()` | The `PushStop` a shutdown cancels this remote's calls through |
| `GitRemote::clear_stale_locks(&prefix)` | On a path or `file://` remote, removes every `*.lock` under the prefix's `refs/agentfs/<volume>/v0/` and `refs/notes/agentfs/<volume>/v0/`: the ref locks a push killed inside libgit2's local ref update leaves. Answers `StaleLocks`, each lock removed (named under the remote's git directory) and each `LockNotRemoved`. Never touches another prefix, a branch or `packed-refs.lock`; a network remote, or a local one that does not open, has none. Safe only before the volume's first push in its process, as a mirror calls it ([remotes](../remotes.md#when-a-tree-volume-pushes)) |

## What a push does

`GitRemote`'s `Remote::push(&[RefPush])` connects, reads what the remote
holds of each ref in that connection, judges each by its `Rule` and sends
only if every claim holds:

- **Refspecs** are built in one private function, `"<commit>:<ref>"` only,
  on an anonymous remote: never `+` (force), never an empty source (delete),
  and no configured refspec applies. `RefPush.new` is a `CommitId`, never
  optional, and `Rule` has two arms, `CreateOnly` and `FastForward`, so no
  value can ask for a deletion or a force.
- **The claim**, `claim::claim(advertised, head, on_history)`, is the
  recording engine's branch rule, shared: no ref is a create; the head is up
  to date; a commit on the volume's history below the head is a
  fast-forward, leased on that value; anything else is someone else's
  (`Claim::Diverged`). It runs in libgit2's push negotiation, so a failed
  claim stops the push before any object or ref is sent.
- **The store** is opened read-only with a fresh handle at every call, so a
  push holds no lock of the volume.
- **The answer** is `PushReport::Sent` (each ref with what the remote did:
  created, moved, held already, or refused with its message) or
  `PushReport::Stopped` (each failed claim with the commit the remote holds;
  nothing sent). Smart HTTP and SSH servers compare and swap. libgit2's local
  and `file://` transports judge in the negotiation but update without
  comparing, so a writer racing between the two is overwritten there.

`Remote::owner_of(at, tip)` answers whose commit `tip` is, from its last
`Agentfs-Volume-Id` trailer (`TipOwner::Volume(id)`, or `TipOwner::Unmarked`):
from the volume's store when it holds the commit, in place from a local or
`file://` remote opened read-only, else fetched alone, at depth 1, into the
scratch repository, never into the volume's store. (A home's line is never
fetched this way: [Homes](#homes).)

## The inbox fetch

`GitRemote::fetch_inbox(inbox, &prefix, timeout)` fetches a tree volume's
patch queue from its patch remote into the volume's inbox repository
(`agentfs_engine::inbox::InboxRepo`), authenticated as a push is. It lists the
remote's refs first and fetches only those under the prefix's `inbox/` named
by a patch number; it downloads their objects with no ref written, then sets
each local ref to the remote's value in one transaction (a producer's
`--replace` moves one). It never writes the volume's `history.git` and
deletes no ref. It runs on its own thread: past `timeout` the transfer is told
to stop at its next progress callback and the call answers
`RemoteError::Failed` (`Unreachable`); a fetch that has not begun setting refs
by then never does, so a failed fetch leaves every local ref as it was. The
remote's stop cancels it (`RemoteError::Cancelled`). The answer,
`FetchedInbox`, names each patch whose ref was created or moved, with its new
tip, in number order.

## Credentials and connections

`remote_auth::RemoteAuth::new(&spec)` holds a remote's credentials, bound to
its push URL's host and port, and gives each connection its callbacks:
`agentfsCredentials` (a token or `username=`/`password=` lines) for that
host only, one attempt per connection; for SSH, the host key or certificate
checked against `agentfsKnownHosts` before any key is offered, then the key
(decrypted with `agentfsSshKeyPassphrase`) or the ssh-agent's identities.
`credentials` and `known_hosts` read the files, and each is re-read when its
stat stamp changes, so a rotated Secret works without a restart. `proxy`
parses `http.proxy` and `remote.<name>.proxy` (a plain `http://` proxy with
no password) and sets libgit2's proxy options. [Remotes](../remotes.md#credentials-and-transports)
gives every rule.

## Failures and the stop

A call that reaches no result is `RemoteError::Failed { kind, message }`;
`failure::classify(&err, negotiated)` picks the kind
(`PushFailureKind`: `unreachable`, `auth`, `untrusted_host`, `refused`,
`local`, `non_fast_forward`, `too_large`, whose `as_str` is the log and
telemetry label): before the negotiation a failure is `unreachable`, but a
certificate or host-key refusal is `untrusted_host` and a refused or
unreadable credential `auth`. Every message is scrubbed of the URL's
userinfo (`failure::scrub_userinfo`, `failure::redact_url`).

`stop::PushStop` is one remote's push phase under one lock, shared by the
thread that pushes and the shutdown that may cancel it. The pushing thread
marks `begin_attempt` and `end_attempt`; at the end of each negotiation
`enter(local)` refuses a cancelled push before anything is sent, and marks a
local push's update begun, which `leave` ends. `cancel()` stops every
attempt from sending from then on and answers the `PushPhase`: while it
`must_wait` (a local update in progress), the process must not exit, for at
most `LOCAL_UPDATE_CAP` (10 s), because exiting inside it leaves a ref lock
in the remote. A cancelled call is `RemoteError::Cancelled`, not a failure.
`stopped_an_attempt`, `cancelled` and `cancels` let a caller and its tests
tell a cancel from a failure. The recording engine's `Service::shutdown` and
the service's `Domains::stop_mirrors` both stop this way.

## Homes

`home::HomeRemote::bind(store, scratch, &spec, prefix)` binds a
remote-backed volume's home ([remotes](../remotes.md#homes)): checked as
any remote, then refused over SSH (`HomeBindError::SshNotBuilt`) or with no
`git` program (`NoGit`). `store` is the volume's `history.git`, none for a
start's home that takes and fetches only; `scratch` holds the home's own
bare repository (`work()`), which borrows the store's objects through
`objects/info/alternates`, and into which `fetch_line` fetches `line` by
name (`+<line>:<local>`, full history, forced). It implements `Remote` and
Replication's `Home` through the `git` program: each push is one `git push
--atomic --porcelain`. `take` writes a `holder` commit leased at the value
read; `push_line` writes a `line` commit (empty tree, every carried tip a
parent, each ref an `Agentfs-Line-Ref` trailer) and sends it with the
changed refs, each leased at the snapshot's value, and the `holder` leased
at the value read on every push (written only on a release); `Remote::push`, which a fenced writer's saves use, leases each ref
at the value `git ls-remote` listed in the same attempt (the prefix's refs
and the published branch). So a ref another writer moved, created or
deleted lands nothing. `read` lists the prefix and reads `holder`'s record,
fetched by name once per value. A home that redirects fails as
`PushFailureKind::Redirected`. A push the home refuses
(`[remote rejected]`) is listed again: a lease that no longer holds (a ref
another push moved between this push's listing and its update) stops it
as one judged before the push would, else every ref is refused. `list()` answers the refs
under the prefix. A create that finds the prefix made adopts it with nothing
sent, once a dry run of an atomic push (`git push --atomic --dry-run`, which
writes nothing) shows the home still advertises `atomic`: one that stopped
is `CreateError::NoAtomic`, as on a first create.

## What this layer does not do

- It decides nothing about when to push or what a stopped ref means: the
  Replication domain (`agentfs-replication`) does, over the port
  ([domains](domains.md#replication)).
- It holds no push state and writes nothing in the volume's state area but
  the owner read's scratch repository.
- It has no LFS client (the recording engine's `lfs` has one), no push size
  limit and no lease push for tree volumes.
- Its public types may change between versions; the Rust API is not
  versioned.
