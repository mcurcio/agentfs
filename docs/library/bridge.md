# The library: the files bridge

The files bridge turns a reviewed pull request on a forge into a [live
patch](../patches.md#live-patches) of one volume, and shows the volume's files
on the forge as a branch, the **files branch**. Its library pieces are built, each in
the lowest layer that can own it:

| Piece | Crate, module | What it holds |
|---|---|---|
| Values and ports | `agentfs_contracts::bridge` | A request's values (`RequestId`, `ReviewerId`, `Review`, `Request`, `Entry`, `Binding`, `PreviewKey`, `Preview`, `CheckVerdict`, `Runs`), its `State`, the refusals (`Refusal`, `RuleRefusal`), and the three ports: `Forge`, `VolumeSide` and `Validator` |
| The request's machine | `agentfs-bridge` (`agentfs::bridge`) | Pure and `no_std` outside its tests: the base rule, the table, the binding, the approval rule, the withdrawal triggers, the `moved` count, the order and the dedup by tip |
| The volume side | `agentfs_service::bridge` | `VolumeBridge`, the producer-side client of a volume's history, which implements `VolumeSide` ([service](service.md#the-files-bridge)) |
| The inbox push | `agentfs_transport::inbox` | The layout-free push of a tip to a volume's inbox, which `patch submit` uses too ([transport](transport.md#the-inbox-push)) |
| The loop | `agentfs_service::bridge::driver` | `Driver`, which steps each request's machine and carries out its actions through the three ports ([service](service.md#the-files-bridges-loop)) |

The forge's adapter (GitHub), the validator's (a Kubernetes Job) and the
`agentfs-bridge` binary are `agentfs-bridge-kube`
([kubernetes](kubernetes.md#the-files-bridge-agentfs-bridge-kube)); running it
in a cluster is [the files bridge](../bridge.md).

## Terms

| Term | Meaning |
|---|---|
| files branch | The forge branch that holds only the volume's projected files: the volume's directory `path` at its root |
| projected name | A name under `path` that the volume's rules record as a file or a link kept by lines or whole: not keyed, not a database group's member, nothing above it untracked, and not under `.github/workflows/` on the files branch |
| projection | A commit on the files branch's first-parent chain by the bridge's identity, with the trailers `Agentfs-Root` (the root commit it projects) and `Agentfs-Volume-Id` |
| `H` | The root's head now |
| touched set T | The projected names a request's net change (head against base) names |
| bound tree R | The patch tip's `files/` subtree |
| check input P | The tree of R's projected names, laid out as the files branch holds them |
| binding | T, each name with its entry (type, mode, blob id) in `H` before and in R after |

## The patch

`agentfs_bridge::base` decides what a request's tip writes; the volume side
reads the trees and writes the tip.

1. **Base.** The request's merge base with the files branch's tip must be
   exactly one projection (`base::base`). None is `NoProjection`; several, or
   one that is no projection (a merged request's own commit, when a head
   continues its branch), is `BaseNotProjection`: "rebase onto the files
   branch". The projection's `Agentfs-Root` names the root `B` the request was
   written against.
2. **Every commit.** Each commit in `base..head`, oldest first, is checked
   against its first parent: every name it touches must project
   (`base::every_commit`), or the request is refused `NotProjected`, naming
   the commit and its names. A merge commit's diff against its first parent
   holds what its other parents bring, whose own commits are checked too.
3. **The table**, for each touched name (`base::take`):

   | `H` against `B` at the name | Result |
   |---|---|
   | unchanged | take the head's entry, or remove the name |
   | equal to the head's entry | nothing to do |
   | changed otherwise | refused `VolumeChanged`: "the volume changed this file; rebase onto the files branch". No merge |

   More than `MAX_PATCH_PATHS` names is `TooLarge`.
4. **The tip** is `H`'s tree with only those `files/` entries written or
   removed, parent `H`, no `dirs/` record: the inbox makes each directory a
   file needs. It is deterministic: the bridge's identity, `H`'s committer
   date, and the trailers `Agentfs-Bridge-Request`, `Agentfs-Bridge-Commit`
   (the head), `Agentfs-Bridge-Bound` (R) and `Agentfs-Land: live`.

Because every touched name equals its base version in `H` (or already the
head's), the preview's diff is the request's own diff.

## Approval

`agentfs_bridge::rule::approve` judges the current preview `C` of head `h`.
Before anything else, neither the previews nor the checks listed on `h` may
be at `MAX_RUNS` (1000, the forge's bound per check suite) or partial, and
when the bridge sets a run's time from its own clock (`Clock::Bridge`) the
skew may not exceed `MAX_SKEW_SECONDS` (10 s). Then:

1. The approver is neither the author (`ByAuthor`) nor the bridge's bot
   (`ByBridge`). The approver's latest review that is not a comment or
   pending, by numeric id, is made by no App (`ByApp`), is `APPROVED`, not
   dismissed (`NotApproved`), and has `commit_id = h` (`NotAtHead`).
2. S, every preview on `h` started at or before the review (60 s later under
   `Clock::Bridge`), is not empty (`NoPreviewSeen`), and every member binds
   `C`'s binding (`PreviewsDiffer`). A preview the approver might have seen
   can only make the rule stricter.
3. A check of `C`'s check input passed (`CheckNotPassed`).

A new preview is due only when the binding or the check input changes. A save
of another projected file changes P and not the binding, so a request held
`moved` is re-queued with no new review once its new input's check passes.

## One request's states

`agentfs_bridge::machine::step(state, observation)` gives a request's next
`State` and the `Action`s its driver carries out, in order. An observation a
state does not expect changes nothing.

| State | Entered when | Leaves to |
|---|---|---|
| `Published` | a request appears, or its head, base, binding or input changed | `Previewed`; `Refused` |
| `Refused` | the preview refused it (above) | `Published` once its head or base moves |
| `Previewed` | a preview is posted for its key | `Validated`; `CheckFailed` |
| `Validated` | the check of its input passed | `Approved` |
| `Approved` | the rule holds | `Queued`, after the rule holds again on the head, the reviews and `H` read fresh |
| `Queued` | `inbox/<n>` holds its tip | `Landed`; `Held`; `Published` (held `moved`, keeping `n` for `--replace n`); `Withdrawing` |
| `Landed`, `Held` | the row's verdict for its tip | `Reported` |
| `Withdrawing` | the rule failed after the submit: `--skip n --live`, leased on the tip | `Reported` (landed before withdrawal), `Published` or `Closed`, after the row is read |
| `Reported`, `Closed` | its outcome reported; the request closed | |

- **Withdrawal** (`withdraw::withdrawal`): the request closed or retargeted,
  its head moved, or the approver's latest review a change request or no
  longer an approval. The skip carries the live trailer because a live run
  stops at the first patch that is not live. After every withdrawal, refused
  or accepted, the row is read: a number already landed keeps its landing
  ([replaced in flight](../patches.md#live-patches)), reported "landed before
  withdrawal".
- **Dedup** (`machine::already_queued`): a tip an inbox patch or a row record
  already holds is never submitted again.
- **The `moved` count** (`moved::moved_in_a_row`) walks the row's chain back
  to the first verdict of a bridge tip that is not `moved`; other producers'
  patches neither count nor reset it. At `MOVED_ALERT` (3) the machine asks
  for an alert.
- **Order** (`machine::next_to_submit`): one request at a time, in the order
  of approval.

## Testing

The machine, the rule, the base rule, the withdrawal triggers and the count
are pure: their unit tests cover every transition and every refusal. The
volume side's tests run against a real volume, a local home and a bare forge
(`crates/agentfs-service/tests/bridge.rs`).
