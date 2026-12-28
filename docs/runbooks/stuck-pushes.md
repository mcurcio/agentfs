# Runbook: pushes that keep failing

A remote stopped accepting the volume's history. Recording and
committing are unaffected: commits stay safe in the state area and go out
with the next successful push. How it works: [remotes](../remotes.md), alarms and metrics:
[telemetry](../telemetry.md).

Tree volumes (the sidecar, the Docker examples, `agentfs mount` and the
CSI driver) have their own section: [A tree volume's
remotes](#a-tree-volumes-remotes), and a remote-backed volume's home has
the last one, [Homes](#homes). Every other section is for
the recording engine, on recording state areas, which no launcher runs any
more ([moving.md](moving.md) moves the CSI volumes an older driver made);
its "Under CSI" steps apply to no volume today.

## Symptoms

- `PushFailed` alarms (stderr, and log event `agentfs.push_failed`) with
  the remote, a **kind**, the head, the last pushed commit, the number of
  failures in a row and the next retry.
- `agentfs.push.oldest_unpushed_age{remote}` (seconds since the oldest
  unpushed commit) keeps growing: the main alarm to page on.
  `agentfs.push.unpushed_commits` grows with it, and
  `agentfs.push.failures{remote,reason,stage}` counts attempts (`stage` is
  `lfs` for [LFS upload failures](#lfs-stage-failures), else `git`).
- `agentfs --state "$STATE" status` (safe while mounted):

  ```
  remote:    origin https://github.com/acme/agent-history.git: last pushed 4f0c2e1..., 37 unpushed, 5 consecutive failure(s), last error (auth): ...
  ```

- `RemoteMisconfigured` (gauge `agentfs.remote.misconfigured`): that
  remote is not pushed at all (below).

## Diagnose by kind

| Kind | What it means | Check |
|---|---|---|
| `unreachable` | No answer: DNS, connection refused, a TLS handshake that fails before the certificate is checked, or no reply within the timeouts (30 s to connect, 5 min for a stalled transfer) | From the same pod or host: `git ls-remote <url>`. Proxies and network policies: agentfs uses only the proxy in `remote.<name>.proxy` or `http.proxy` (shown by `agentfs status` as `proxy:`), never `HTTP(S)_PROXY`; a proxy that is down or refuses the connection is `unreachable` too. An `https://` remote in a binary built without the `https` feature is not retried: it is left out at boot, its warning naming the missing feature |
| `untrusted_host` | The remote host is not trusted. SSH: its host key is not in the remote's `agentfsKnownHosts` for that host and port (unknown host), differs from the one listed (changed key), is of a type the file does not list, or is marked `@revoked`; or its host certificate is not trusted (no matching `@cert-authority` line lists its CA, or the CA is `@revoked`, or it is expired or not yet valid, not for the URL's host, not a host certificate, has critical options or a bad signature); or the file is missing or unreadable. HTTPS: libgit2 refused its TLS certificate (a host name it does not cover, an untrusted, self-signed or expired certificate). The key or credential was **not** sent | The message names the file, the host as looked up (`[host]:port` on a port other than 22), the key type and its `SHA256:` fingerprint. Compare with the provider's published fingerprints or `ssh-keyscan -p <port> <host> \| ssh-keygen -lf -`. **A changed key may be an attack:** confirm the new fingerprint out of band before replacing known_hosts. "Lists only ..." means known_hosts lacks the key type the server offered: add every type `ssh-keyscan` prints. A refused certificate names its CA's fingerprint: inspect the server's certificate with `ssh-keygen -L -f <cert>` (validity, principals, signing CA) and check the `@cert-authority` line's host patterns and key. For HTTPS: the system CA certificates, and that the URL's host is the certificate's |
| `auth` | The remote refused the credential or key, or none could be read | HTTP(S): the file named by `remote.<name>.agentfsCredentials`: `username=` and `password=` lines, or a bare token (used as the password, with the URL's username or `x-access-token`). Token scopes: it must be allowed to push to the repository (GitHub: contents write). SSH: the file named by `remote.<name>.agentfsSshKey` must be a private key (the message says if it is a `.pub` file or unreadable) whose public half is authorized for the URL's user (else `git`) with write access (GitHub: a deploy key with write access). An encrypted key needs `agentfsSshKeyPassphrase`; `cannot decrypt <key> with <file>` means the passphrase file does not match the key (after `ssh-keygen -p`, update both). With `agentfsSshAgent`: `ssh-agent at <socket>` means the agent could not be reached or holds no identity (is it running, is the socket path right?); "rejected every identity" lists the fingerprints offered, none of which the server authorizes (sshd also stops after `MaxAuthTries`, default 6). Either file is re-read when it changes, so a rotated Secret is picked up without a restart. A credential or key is only sent to the host (and port) of the push URL: check `pushurl` and `url` agree with where it is valid. A CSI remote with the GitHub App token of `charts/agentfs-remote` (`githubAppToken.enabled`, [helm.md](../helm.md#remotes)): the External Secrets Operator writes the credential, so check `kubectl -n agentfs-csi describe externalsecret agentfs-remote-<remote>` (its `Ready` condition, its last refresh and events) and its generator, `kubectl -n agentfs-csi describe githubaccesstoken agentfs-remote-<remote>` (the App and installation ids, the key Secret, `permissions` with contents write, `repositories` naming the URL's repository); ESO's own log names a token GitHub refused |
| `refused` | Connected and authenticated, but the push was rejected | The message says why: branch protection or rules on `agentfs/*`, a server-side hook, `receive.fsckObjects` (agentfs checks git's fsck rules before committing ([recording](../recording.md)), so this points at another policy), a file size limit lower than `remote.<name>.agentfsMaxBlobSize`, a quota |
| `non_fast_forward` | Someone else moved the branch | [divergence.md](divergence.md) |
| `local` | A problem on this side: the per-remote lock, reading the branch, or saving `meta/push/<remote>.json` | Disk space and permissions of the state area |
| `too_large` | One commit's git pack is larger than the remote's `agentfsMaxPushSize`, so it cannot be pushed even in steps (or the last pushed commit is not an ancestor of the head, so the backlog cannot be stepped). Nothing was sent | The message names the commit, the size reached and the limit. If the server takes more, raise `remote.<name>.agentfsMaxPushSize`. If it does not: route large files to LFS from now on (`agentfs.lfsThreshold`, [Git LFS](../configuration.md#git-lfs)); a commit already made can only go out by [rewriting history](history-rewrite.md) |
| `too_large`, for a tree volume | `one commit is over the remote's agentfsMaxPushSize`: every file of it that fits in a push is on the remote, and what is left cannot be cut; the message names its largest file, which `git cat-file blob <id>` in the volume's `history.git` shows ([remotes](../remotes.md#a-remotes-largest-push)). Or the remote refused a pack that no `agentfsMaxPushSize` told agentfs to cut | Raise `agentfsMaxPushSize` where the remote takes more; set it where it is unset. Where the remote takes no more, give the volume another remote |

**`RemoteMisconfigured`**: the `[remote "<name>"]` section is invalid, so
it is left out: a name that is not a valid agentfs name, a relative
`agentfsCredentials`, `agentfsSshKey`, `agentfsSshKeyPassphrase`,
`agentfsSshAgent`, `agentfsKnownHosts` or `agentfsLfsCredentials`, an LFS endpoint (`lfsurl`, `lfspushurl`,
`lfs.url`, `lfs.pushurl`) that is not `http(s)`, `file://` or a path, a bad
`lfs.concurrenttransfers`, a `proxy` or `http.proxy` that is not a plain
`http://` proxy without a password, an
`agentfsMaxBlobSize`, `agentfsMaxPushSize` or `agentfsMaxLfsObjectSize` that is not a size; for an SSH push URL, a missing
`agentfsKnownHosts`, neither or both of `agentfsSshKey` and
`agentfsSshAgent`, an `agentfsSshKeyPassphrase` without `agentfsSshKey`,
an `agentfsCredentials`, a
password in the URL, or a binary built without the `ssh` feature; for
any other push URL, any of the SSH keys. The alarm
names the key; the full list is in the
[configuration reference](../configuration.md#remote-name). Fix the
section in `<state>/git/config`; the change takes effect at the next
start of the mount (or the next `agentfs push`).

## Pushed in steps

`PushLimited` warnings (log `agentfs.push_limited`, counter
`agentfs.push.limited{remote}`) are not failures: the backlog was larger
than the remote's `agentfsMaxPushSize`, so the push sent the longest run
of first-parent commits that fits and the next step follows at once. The
warning gives the commit pushed and how many commits are left. Diverged
refs and the patch queue's `applied/<n>` refs wait for the last step.
`agentfs push` prints one `pushed <a>..<b> (push size limit: N commit(s)
left, ...)` line per step and keeps going until the remote is up to date.
Steps that keep coming mean the workload writes faster than the limit
allows per attempt: raise the limit or send large files to LFS.

## LFS stage failures

A failure with **stage `lfs`** (`failed (auth, stage lfs)` in
`agentfs push` and the alarm, `stage="lfs"` on
`agentfs.push.failures`, `agentfs.push.stage` on the log record, `last
error (…, stage lfs)` in `status`) happened while uploading the Git LFS
objects the unpushed commits reference ([remotes](../remotes.md)). **No ref was pushed**:
the git push runs only after every upload succeeded. First find the
endpoint and where its credentials come from:

```sh
agentfs --state "$STATE" status
# remote:    sep https://git.example.com/acme/r.git: …, last error (auth, stage lfs): …
#            lfs: https://lfs.example.com/acme/r (remote.sep.lfsurl, credentials from agentfsLfsCredentials)
```

| Kind | Check |
|---|---|
| `auth` | The credentials named on the `lfs:` line. `agentfsLfsCredentials` is used wherever it is set; without it, `agentfsCredentials` only for an endpoint with the push URL's scheme, host and port; else a password in the URL; else none ("no credentials are configured for it"). A separate LFS host never gets the git credentials: give it `remote.<name>.agentfsLfsCredentials` (same format). The token needs LFS write access (GitHub: contents write). The file is re-read at the next attempt |
| `local` | `lfs: none (…)` explains a missing endpoint: a `git://` remote needs `remote.<name>.lfsurl`, as does an SSH remote whose `url` is on another host than its push URL. "built without the `https` cargo feature": use an image built with `--features https`. "missing from the local cache": the remote's server lacks an object the commits reference and `<state>/lfs/objects` no longer has it (it was pruned by `agentfs lfs prune` before this remote got it, the remote is new or lagged behind, or the cache was lost): run `agentfs lfs fetch --all` to download it from the other remotes, then push ([lfs-storage.md](lfs-storage.md#4-a-new-remote-or-one-that-fell-behind-after-a-prune)) |
| `unreachable` | The LFS server: DNS, connection, a 5xx or 429, or a transfer slower than 256 KiB/s past its 5-minute base timeout. `curl -sI <endpoint>/objects/batch` from the same pod |
| `untrusted_host` | The LFS server's TLS certificate failed verification against the system trust store (recognised from OpenSSL's message; an unrecognised one shows as `unreachable`) |
| `too_large` | An object the unpushed commits reference is over this remote's `agentfsMaxLfsObjectSize`; nothing was uploaded. The message names the path and oid. If the server takes it, raise the limit; otherwise the commit can only go out by [rewriting history](history-rewrite.md). New files over the smallest limit are refused when recorded (`PathRefused`, `lfs_object_too_large`) |
| git-lfs-authenticate (SSH remotes without `lfsurl`, `lfs: git-lfs-authenticate over …`) | `untrusted_host` and `auth` mean the same as for the git push over SSH (the host key, the key or agent), checked before the command runs. `refused` with "unrecognized command" or a non-zero exit: the server has no `git-lfs-authenticate` (plain `git-shell`): set `remote.<name>.lfsurl`. `refused` "answered something that is not its JSON": a login banner or a wrapper printing to stdout. `auth` from the LFS server afterwards: the header the command printed was refused |
| `refused` | Any other answer: the message has the HTTP status or the per-object error (`422` for an object over the server's size limit, `404` for a wrong endpoint, a redirect, which agentfs never follows: use the final URL as `lfsurl`) |

Remotes whose unpushed commits reference no LFS object never contact an
LFS endpoint, so one remote's LFS problem never blocks another remote.

## Backoff

After a failure the next attempt waits `pushInterval` doubled for each
failure in a row after the first, up to `max(pushInterval, 15m)`. With
the default `pushInterval = 60s`: 1, 2, 4, 8, then 15 minutes between
attempts. A success resets it. The alarm's `next retry` says when.

## Retry now

- **No history service or `run` is running**: `agentfs --state "$STATE" push`
  pushes every remote once (or `--remote <name>`), prints the outcome and
  exits 1 unless all succeeded.
- **`run` or `serve-history` is running**: the same command asks
  it over its control socket to commit and push now, past the interval
  and any backoff. It waits up to `--timeout` (120 s) and prints
  `through the running daemon (pid N): ...` and each remote's outcome; a
  push still running then carries on in the background, and `agentfs
  status` shows how it ended. Under the CSI driver, run it in the node
  plugin pod of the volume's node ([csi.md](../csi.md#9-operations)).

After fixing a credentials, key or known_hosts file alone, nothing is
needed: they are re-read at the next attempt.

## At shutdown

Stopping never waits long for a remote: after the final commit, shutdown
gives each remote that lacks commits one more push, all within
`--push-grace` (5 s by default), and then leaves them (`final push:
origin: still running at the push grace's end; abandoned`). A failed
final push prints its reason (`final push: origin: failed (...)`), and
`--push-grace 0s` skips it (`final push: origin: skipped, ...`). A push
that had not started sending at the deadline is cancelled (`final push:
origin: cancelled at the push grace's end; nothing was sent`, for a tree
volume `no ref was moved`), which is
not a failure. Nothing is lost; the commits are pushed by the next start.

A push to a path or `file://` remote writes that remote's pack and refs
from this process, so one already doing so at the deadline is let
finish, at most 10 s more: shutdown spends at most `--push-grace` + 10 s
on pushes ([remotes](../remotes.md)). Only a stalled disk outlasts that, or a kill
that comes before it (the CSI node plugin kills the service 30 s after
NodeUnstage; a pod, after its `terminationGracePeriodSeconds`). Shutdown
then prints

```
final push: origin: still updating the local remote 10s after the push grace's end; abandoned, and a ref lock may remain in the remote ...
```

(a kill prints nothing), and the process may have exited holding one of
the remote's ref locks. Every later push of that ref then fails
`refused` with `failed to lock file '<remote>/<ref>.lock' for writing`.
The ref is the volume's branch (`refs/heads/agentfs/<volume>`), or one
the same push carries: a divergence save
(`refs/agentfs/<volume>/diverged/<timestamp>`), the patch queue's
`refs/agentfs/<volume>/status` or `applied/<n>`, or a received fork's
`refs/agentfs/<fork>/change` or `finish`; `packed-refs.lock` too. The
error names it. Make sure nothing else writes that ref (no other mount,
`run`, `serve-history` or `agentfs push` of the volume, on any node, no
patch producer, and no other writer of the remote), then remove the
locks under the volume's namespaces and push:

```sh
find <remote>/refs/heads/agentfs <remote>/refs/agentfs -name '*.lock'
rm <the lock the error names>
agentfs --state "$STATE" push
```

## A remote that hangs

A remote that accepts the connection and then never answers holds only
its own push: recording, committing and the other remotes go on (not
tested through a live mount). Its status
keeps the previous `last pushed` until libgit2 gives up (5 minutes
without progress), which counts as `unreachable`; a shutdown meanwhile
abandons it at the push grace's end, as above.

## A tree volume's remotes

A tree volume mirrors each remote its operator settings name on a thread
of its own, so a stuck remote never holds up a save or another remote
([remotes](../remotes.md#tree-volumes)). Until alarms are built for tree
volumes, the volume's stderr says what each remote does, once each time it
changes:

| Seen | What it means | Do |
|---|---|---|
| `warning: remote <name> is left out: <key> = "<value>": <why>` at boot | The section cannot be pushed to (a relative credential path, a bad `agentfsRootBranch`, `agentfsForkRemote = true`, an `agentfsPush` other than `branch`, a proxy with a user or password, an `https://` or SOCKS proxy, a password or token in the URL, a URL or key the transport refuses); its `url` is logged `not built: ... (push)` | Fix `<key>` in the operator settings; it takes effect at the next start |
| `tree PushFailed: <remote>: <label>: <message>; retry in <delay>` | No result; retried at 1, 2, 4, 8, then every 15 minutes, never sooner than the remote's interval, a success resetting it | By label, as in [Diagnose by kind](#diagnose-by-kind): `unreachable`, `auth` and `untrusted_host` read the same; `redirected` is a remote that answered with a redirect, never followed: set the URL to where it points. `local` is this side: the volume's `history.git` or the remote's kept repository unreadable. `non_fast_forward` here means another writer moved a ref between the attempt's listing and its push: it clears at the next attempt (a save that itself diverged is a `tree PushDiverged` line, left as it is). Credential and key files are re-read at the next attempt; a changed URL or key needs a restart |
| `tree PushRefused: <remote>: <ref>: <message>` | The remote refused one ref: a hook, a protected branch, a forge rule; `File exists` (`ref_locked`): a ref lock a receive-pack killed inside its update left | The message says why; a lock is handled as under **A stale ref lock** below. A host that refuses every ref outside `refs/heads/` refuses each `refs/agentfs/<volume>/v0/...` ref, so the remote is never settled while the published branch updates: allow `refs/agentfs/*` there (a rule or a hook), or use another host. No forge is tested |
| `tree PushDiverged`, `tree PushHeldBy` | Another writer, or another volume, holds one of the volume's refs | [divergence.md](divergence.md#tree-volumes) |
| `tree PushSettled: <remote>: held through <point>` | The remote holds the root again | Nothing |
| `tree KeptRepaired: <path>: ...` | At a start: a kill or a power cut had damaged a file of the small repository the volume keeps for that remote, and the start made it again; every commit is still there | Nothing |

There is no `agentfs push` or `status` for a tree volume, and no push
state to inspect: what the remote holds is the record. Compare it with the
volume's root:

```sh
git ls-remote "$URL" "refs/agentfs/$VOL/v0/*" "refs/heads/<agentfsRootBranch>"
git --git-dir "$STATE/history.git" rev-parse root
```

The root on the remote trails the volume's while saves are being built or
an attempt is due, by up to the remote's interval, a minute unless set
([remotes](../remotes.md#how-often-a-remote-is-synced)); it catches up at the
next attempt.

**At a stop**, `agentfs mount` and `agentfs host` print one `final push:
<remote>: <outcome>` line per remote ([remotes](../remotes.md#at-a-tree-volumes-stop)).
Records a failed or abandoned final push missed go out at the next start.
A push to a path or `file://` remote runs to its end even at a stop (`final
push: <remote>: still updating the local remote 10s after the push grace's
end; left to run to its end` when it outlasts the grace), so agentfs leaves
no ref lock there.

**A stale ref lock.** A receive-pack killed inside its ref update (a power
cut, `kill -9` of the whole process group, a server's crash) leaves
`<ref>.lock` in the remote's repository, and git refuses every later push
of that ref (`File exists`). On a path or `file://` remote the
receive-pack runs beside the volume's host or mount, so killing that
(`docker kill`, a node's crash) inside a push can leave one too. agentfs
removes none: only the remote's owner knows that no push runs. A refused
ref is not retried on the schedule: the next attempt comes when the root or
a collision ref moves, and is refused again while the lock stays. Make sure
nothing writes the remote at that moment (no volume's host or mount pushing
to it). Then, with `REMOTE` the remote's repository and `LOCK` the lock the
error names, relative to it (`refs/agentfs/<volume>/v0/root.lock`), list the
locks and remove that one:

<!-- ci: stale-ref-lock -->
```sh
find "$REMOTE/refs" -name '*.lock'; find "$REMOTE" -maxdepth 1 -name packed-refs.lock
rm "$REMOTE/$LOCK"
```

The next attempt goes through: when the root moves, or at the volume's
next start.

The chart's git server removes a repository's ref locks at its start,
before it serves it ([helm](../helm.md#the-git-server)): restart its pod
instead.

## Homes

A remote-backed volume ([csi](../csi.md#15-remote-backed-volumes)) keeps
its history on one remote, its **home**
([remotes](../remotes.md#homes)); the node holds only a cache of it, under
the node plugin's node state (`/var/lib/agentfs-csi/node/caches/<id>/`,
`<id>` the PV's `volumeId`). Every write to the home moves the volume's
`line`, leased. A home that does not take the writes leaves recorded
changes on that node alone, and holds every planned move of the volume: the
old pod stays `Terminating` until the home holds everything and the line is
released.

### Symptoms

- Alert `AgentfsHomeUnsettled`: `agentfs.home.unsettled_age{remote}` (the
  Prometheus series `agentfs_home_unsettled_age_seconds`) has been over 15
  minutes for 5 minutes. It counts from the first write to the home
  prepared, or failed, after the last stage or release that landed, and is
  0 once one lands ([telemetry](../telemetry.md#metrics)).
- Alert `AgentfsHomeStopRefused`: `agentfs.home.stops_refused{remote,
  reason}` (`agentfs_home_stops_refused_total`) counted a leaving cache
  that could not release its line yet, the cache kept: `reason="forks_live"`
  is a fork not dropped
  ([A fork that keeps a stop from settling](#a-fork-that-keeps-a-stop-from-settling)),
  `home_unreachable` a home that cannot be reached, `refused` a home that
  refused the write.
- Alert `AgentfsHomeRefLocked`: `agentfs.home.ref_locked{remote}` counted a
  write refused by a stale ref lock: [A stale ref lock on a
  home](#a-stale-ref-lock-on-a-home).
- Alert `AgentfsHomeLostWrites`: `agentfs.home.writes_lost{remote}` counted
  a home found at an older value of the volume's own: [A home that lost
  writes](#a-home-that-lost-writes).
- Alert `AgentfsHomeForksLeft`: `agentfs.home.forks_left{remote}` is above
  zero: the serving host's lay-out left forks' rows on the home (below).
- `agentfs.host.phase_age{phase="leaving"}` keeps growing with no alert
  above: the host does not wait for its home. `agentfs.host.step_age{step}`
  names what it waits for, `close_views` or `build_journal` for example
  ([telemetry](../telemetry.md#a-hosts-phase-and-step)).
- Alert `AgentfsHomeFencedSaves`: another pod took the line by force:
  [divergence.md](divergence.md#a-dead-nodes-tail).
- The node plugin's log (`kubectl -n agentfs-csi logs <node plugin pod> -c
  agentfs-csi`) relays the volume's host lines, `[host <handle>]`:

  | Line | Means |
  |---|---|
  | `tree HomeUnreachable: <home>: ...` | No answer from the home: by kind, as in [Diagnose by kind](#diagnose-by-kind). The host tries again (`tree HomeRetry: ... again in <delay>`): 15 s later when the home was not reached, on the schedule (1, 2, 4, 8, then every 15 minutes) when it refused |
  | `tree HomeWriteUnresolved: <home>: <label>: ...; the line is read to judge it` | A write's result is unknown or it was refused (a hook, a protected ref, a quota): the host reads `line` to judge whether it landed, then writes again |
  | `tree HomeRefLocked: <home>: a ref lock a killed push left refuses every write; ...` | [A stale ref lock on a home](#a-stale-ref-lock-on-a-home) |
  | `tree HomeRefused: <home>: the line names volume <id>, not this one` | Another volume's prefix: [divergence.md](divergence.md#tree-volumes) |
  | `tree HomeNoLine: <volume>: the home <home> holds no line of it` | The home's prefix lacks `line`: the volume was not made there, or its refs were removed. Restore the prefix ([divergence](divergence.md#tree-volumes)) |
  | `tree HomeForksLive: <volume>: <n> fork(s) not dropped; ...` | [A fork that keeps a stop from settling](#a-fork-that-keeps-a-stop-from-settling) |
  | `tree HomeBehind: <volume>: the home <home> lost writes: ...` | [A home that lost writes](#a-home-that-lost-writes) |
  | `tree HomeOvertaken: <volume>: the home <home>'s line was written by pod <uid>` | Another pod took the line: this cache is fenced, and what the line lacks is saved under `fenced/<hold>/` ([divergence](divergence.md#a-dead-nodes-tail)) |

- A pod that stays `Terminating`, its node plugin answering NodeUnpublish
  `ABORTED`: `volume <handle> does not leave this node yet: it is leaving
  this node: its host releases its line once its home holds every recorded
  change (<why>); the kubelet asks again`.

### The phase record

Each cache's phase is in its record, written only by the cache's host:

```sh
# in the node plugin pod of the pod's node
cat /var/lib/agentfs-csi/node/caches/<id>/phase.json   # "kind": "leaving"
```

`leaving` is a planned stop that has not released the line yet. While the
record says so, every NodeUnpublish answers `ABORTED`, and the volume's host
writes to the home, with no deadline, until the release lands; then the
cache settles and is kept on the node (`tree CacheKept`), the host exits 0, and the next
NodeUnpublish answers OK (`volume <handle> left this node: ...`). A host
that stops short is started again on the plugin's backoff, and a restarted
plugin starts a host for every cache whose record is not `settled`. Until
then the volume stays attached to the node (`kubectl get
volumeattachment`), and the claim's new pod waits in `ContainerCreating`
with a `FailedAttachVolume` event: Kubernetes attaches it elsewhere only
once this node has unpublished it.

While the node stays Ready, Kubernetes never detaches the volume by force,
however long the leaving takes. If the node turns unready (a reboot, a
kubelet stopped) more than six minutes after the pod left, the attach-detach
controller detaches it by force: the new pod takes the line and lays out at
what the home holds, and this node's tail lands later only as saves under
`fenced/<its pod uid>/`
([divergence](divergence.md#a-dead-nodes-tail)). So keep a node with a
leaving cache Ready until the home is fixed; a cluster that wants the
order kept whatever happens runs kube-controller-manager with
`--disable-force-detach-on-timeout` ([csi](../csi.md#15-remote-backed-volumes)).

### Fix the home

Nearly always the fix is the home's: make it reachable, give the credential
back its write access, lift the hook or rule that refuses
`refs/agentfs/<volume>/v0/*`, turn `atomic` back on. The host writes again
within 15 s of a home that was away, on its schedule after a refusal, and for
a pod that is leaving at the kubelet's next call, within about two minutes;
the drain goes on by itself once the release lands.
Compare what the home holds with the cache:

```sh
git ls-remote "$HOME_URL" "refs/agentfs/<volume>/v0/*"
# in the node plugin pod
git --git-dir /var/lib/agentfs-csi/node/caches/<id>/state/history.git log --oneline root
```

### A stale ref lock on a home

A push to a home on a path (a `file://` URL or a directory) runs to its end
even at a stop, but one killed with its node (a power cut, `kill -9` of its
host's group) can leave a ref lock, `<ref>.lock`, in the home's repository.
git then refuses every write to that ref: the host logs `tree
HomeRefLocked`, counts `agentfs.home.ref_locked`, and
`AgentfsHomeRefLocked` fires. Nothing is lost: the writes wait in the
cache.

1. Make sure no push to the home runs: no host of the volume on any node
   is mid-write (its node plugin's log shows no `tree HomeLanded` for a
   minute), and no operator push runs.
2. Remove the lock the line names, on the home's machine (on the chart's
   git server, restart its pod instead: its start's check removes every ref
   lock before it serves):

   ```sh
   ls "$HOME_REPO"/refs/agentfs/<volume>/v0/*.lock
   rm "$HOME_REPO"/refs/agentfs/<volume>/v0/line.lock
   ```

3. The host's next retry lands; `agentfs.home.ref_locked` stops rising.

### A home that lost writes

A home's disk that did not keep what it confirmed (a power cut on a server
that does not sync, a restored backup) shows its volume's `line` at an older
value. When that value is one the same pod wrote, no other host has the
volume, so the host goes on from it: it logs `tree HomeBehind`, counts
`agentfs.home.writes_lost`, and sends again everything its cache holds. The
host looks when a write does not land, at its restart, and when the home's
[ref watch](../remotes.md#ref-watch) reports a change or comes back while it
has nothing to send. Nothing is to be done for that volume once
`AgentfsHomeUnsettled` stays quiet.

Look at the rest of the home:

1. Find why it lost writes. A home of your own must sync before it answers:
   the chart's git server does ([csi](../csi.md#10-security)); a plain
   `git http-backend` does not.
2. A volume with no pod running has nobody to send its last changes again.
   Its node's kept cache may hold more than the home: compare them as in
   [Fix the home](#fix-the-home) before its next pod starts, which lays out
   at what the home holds.
3. A patch pushed to an inbox and not yet landed may be gone: its producer
   lists the inbox and submits it again.

### A fork that keeps a stop from settling

A fork does not move with its volume: its changes not yet landed in the root
live only in the cache. So a leaving cache with a fork that is not dropped
(a keyed fork never ended, or a patch's fork whose landing keeps failing)
does not release its line: its host prints `tree HomeForksLive: <volume>:
<n> fork(s) not dropped`, NodeUnpublish answers `ABORTED`, and
`AgentfsHomeStopRefused` counts `reason="forks_live"`. Nothing is lost, but
the move waits.

1. Read the fork's key and phase in the cache:
   `git --git-dir /var/lib/agentfs-csi/node/caches/<id>/state/history.git
   log -1 --format=%B refs/agentfs/trees/fork/<n>` (in the node plugin pod).
2. An `Open` keyed fork: end it, so it lands what it can and drops. Delete
   its fork claim (DeleteVolume ends the fork on the volume's host); the
   host releases the line once every fork has ended.
3. A patch's fork that cannot land: see
   [patch-queue.md](patch-queue.md); once it is held or dropped, the stop
   settles.
4. To give up the fork's changes instead, force the leaving as below: they
   stay in the cache you set aside.

A volume whose pod moved off without its stop (a dead node) may have left a
fork's row on the home that is not dropped. The next lay-out leaves that row
out (`tree CacheLaidOut: ... ` names the forks left): the volume starts, and
the fork's changes that never landed in the root are not on the home. The
row stays on the home and its number is never reused. The serving host
counts such forks on `agentfs.home.forks_left`, so `AgentfsHomeForksLeft`
fires for as long as it serves; a later host that serves its own cache
counts none.

### Force a stuck leaving to end, and accept the loss

Only when the home cannot take the release in time and the node must go.
The changes the home lacks are then not in the volume's history: the next
pod starts from what the home holds. They stay in the cache you set aside,
for reading by hand.

1. Note what will be lost: the commits of the cache's `root` and
   `refs/agentfs/*` that the home's `line` (its `Agentfs-Line-Tip`
   trailers) does not hold.
2. On the node (a node shell, for example `kubectl debug node/<node> -it
   --image=busybox` and `chroot /host`), move the cache out of the node
   state, on the same filesystem:

   ```sh
   mv /var/lib/agentfs-csi/node/caches/<id> /var/lib/agentfs-csi/abandoned-<id>
   ```

   No host or plugin ever reads it there.
3. In the node plugin pod's `agentfs-csi` container, kill the volume's host
   (its command line names `--volume-id <id>`):

   ```sh
   for p in /proc/[0-9]*; do
     tr '\0' ' ' <"$p/cmdline" 2>/dev/null |
       grep -q -- " host .*--volume-id <id> " && echo "${p#/proc/}"
   done
   kill -9 <pid>
   ```

   With no record of the cache left, the plugin does not start it again.
4. With no cache, the next NodeUnpublish answers OK and the pod ends. Its
   replacement takes the line from the killed pod (still held by it: a
   forced take, recorded as the take's `Agentfs-Line-From`) and lays a
   cache out at the home's line.
5. Read what was lost from `/var/lib/agentfs-csi/abandoned-<id>/state/history.git`
   with git ([recovery-and-undo.md](recovery-and-undo.md)), then remove the
   directory.

Deleting the PVC does not end a leaving: a claim in use is not deleted until
its pod has gone, and DeleteVolume of a remote-backed volume removes nothing,
on any node: its prefix stays on the home.
