# Domain: Replication, what is not built

**Proposed, not built.** This page proposes the parts of the Replication domain (remotes, credentials, pushes and
divergence) that are not built yet, one part of the system around the git model ([the system](../system.md)). The
git model ([git-model.md](../git-model.md)) wins wherever the two disagree. Rust sketches show surfaces only. The
commit that lands the last of these parts deletes this page and moves the behaviour into the library or operator
docs.

**What is built** (milestone M4 of [one engine](../future/one-engine.md)): each tree volume mirrors every remote its
operator settings name, its carried refs under `refs/agentfs/<volume>/v<major>/` and its notes under
`refs/notes/agentfs/<volume>/v<major>/`, the root also as a published branch; attempts due on the root's moves and
recorded collisions, retried on a schedule; another volume's prefix left alone; a moved ref saved under
`diverged/`; settlement on the prefix's root; a last push within `--push-grace` at the stop. It is described in
[remotes](../../remotes.md#tree-volumes), the [domain's library page](../../library/domains.md#replication), the
[service](../../library/service.md#mirrors) and the [transport](../../library/transport.md). The model's mirror is
`crates/agentfs-model/src/mirror.rs` (git-model §4).

## 1. What remains

| Part | Proposal | Today |
|---|---|---|
| An operator's replace of a diverged ref | `replace_diverged(remote, at, lease, by)`: the one replace, with an Operator `ActorCap` and a `Lease` (replace only while the remote holds exactly the commit inspected), audited | a diverged ref is saved and reported; an operator repairs it with plain git under the runbooks' push rule ([divergence](../../runbooks/divergence.md#tree-volumes)) |
| A volume started from a remote's line | `fetch_start(at, by)` for Volume's create, and `line_tip(remote, line)` | `startFrom` is refused; a tree volume starts empty |
| Fork lines on remotes | `Carries::RootAndForks`: each fork's line too, kept on the remote after the fork drops | only the root; a fork's losing commits go as collision refs |
| Spacing | the operator's minimum time between two attempts on one remote (`agentfs.pushInterval`) | none: one connection at a time, back to back on a busy volume |
| Limits | blob, LFS object and push size per remote; a backlog over the push size pushed in steps (`Stepped`) | none: one pack per push; the keys are logged as not built |
| LFS | uploads before the refs, as the recording engine's | not built for tree volumes |
| Credentials changing | `CredentialChanged` from `SecretSource`, which wakes a remote in backoff | a changed file is read at the next attempt, which waits out the backoff |
| Push now and status | `push(remote, by)` skipping spacing and backoff; `status()` with no secret and no credential path | `agentfs push` and `agentfs status` refuse a tree volume; the stderr lines say what each remote does |
| Release waits for remotes | Volume asks `settlement` before `VolumeReleased`, so the last records reach every remote carrying the root | the release does not wait; the stop gives each remote one last push within `--push-grace` (a question for the owner) |
| Push state | `PushStateRepository`, audited: the last claim, and a pending divergence name persisted before its push (RP7) | none: every attempt judges from the remote's answer, and a save's name comes from the ref and the commit found, so a retry finds it again |
| The remote set | the deployment config, watched: a remote added or removed takes effect at once (`RemoteRedefined`) | read at boot from the operator settings |
| Another major's refs | a fetch that meets `OtherMajor` | another major's refs are never read |

## 2. Public contract (the unbuilt calls)

```rust
pub trait Replication {
    fn push(&mut self, r: &RemoteName, by: &ActorCap) -> Result<PushOutcome, PushError>; // "push now": skips spacing
    fn replace_diverged(&mut self, r: &RemoteName, at: TreeRef, lease: Lease, by: &ActorCap)
        -> Result<PushOutcome, PushError>;                                   // Operator role, audited
    fn fetch_start(&mut self, at: &StartPoint, by: &StartCap) -> Result<CommitId, FetchError>; // Volume's create
    fn settlement(&self, through: CommitId) -> Settlement;                  // the root's branch through this commit
    fn line_tip(&self, r: &RemoteName, line: &LineName) -> Result<Option<CommitId>, PushError>; // Volume's start line
    fn status(&self) -> Vec<RemoteStatus>;                                  // no secret, no credential path
}
pub enum PushOutcome {
    UpToDate { holds: Vec<(RefName, CommitId)> },
    Stepped { holds: Vec<(RefName, CommitId)>, left: u32 }, // the size limit cut it; the next attempt follows at once
    Removed,                                                // the remote left the configuration
}
pub enum FetchError { Unreachable(IoKind), CredentialRefused, UntrustedHost, UnknownRemote, NoSuchRef, OtherMajor(Version) }
pub enum Settlement {
    NoRemotes,                                  // nothing will be pushed (a volume with no remote is the user's choice)
    Held,                                       // every remote carrying the root holds `through`
    Pending { remotes: Vec<RemoteName> },
    Failing { remotes: Vec<(RemoteName, PushError)> },
}
pub struct Lease { expected: CommitId }         // replace only if the remote still holds exactly this
pub enum Carries {
    Root,                // the root's branch, collision refs (git-model §4): built
    RootAndForks,        // also each fork's branch, kept on the remote after the fork drops
}
```

Published: `PushSettled{remote, outcome}` (built: the stderr lines read it until alarms are built). Consumed:
`TreeMoved`, `VolumeDraining`, `VolumeStaged`, `ForkDropped`, `CredentialChanged`. Called by operators (`push`,
`replace_diverged`, `status`) and Volume (`settlement`, `line_tip`, `fetch_start`).

## 3. Invariants these parts must keep

| # | Invariant | Enforced by | Strength |
|---|---|---|---|
| RP4 | A remote ref is only created or fast-forwarded; the one replace is `replace_diverged`, with an Operator `ActorCap` and a `Lease` | the built push has no type that can delete or force; the replace takes the capability | compile + test |
| RP7 | What a remote holds is the remote's fact: push state records the last claim, never the truth | the claim reads only the attempt's listing | construction + crash test |
| RP1 | Zero remotes is normal: no alarm, nothing waits, `settlement` says `NoRemotes` | `Settlement::NoRemotes` is a value, not an error | compile time |

## 4. Tests

| Test | Rules out |
|---|---|
| `replace_diverged` with a stale lease; without the Operator role | an unaudited or racing replace |
| A start from a remote's line at another major | another major's history read as this one's |
| One remote blackholed, one live, with `RootAndForks` and 1,000 forks: save and take rates unchanged | fork lines stalling the volume |
| A backlog over the push size: stepped, every step a fast-forward | a push a host refuses forever |
| A release that waits: one remote down, the release held until it settles or the limit passes | a release that loses the last records |

## 5. Costs

1. **Retry is a schedule:** a remote's recovery has no event agentfs can receive.
2. **Divergence needs a person:** agentfs saves and reports; only an operator replaces.
3. **Losing commits and their refs grow every remote forever:** no trim rule unless it keeps who changed what when
   (git-model §16).
4. **A local or `file://` remote updates refs without compare-and-swap.**
5. **Fork lines on a remote** cost one ref set per live fork on every attempt.
