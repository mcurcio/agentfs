# The library: the files bridge

The files bridge turns a reviewed pull request on a forge into a [live
patch](../patches.md#live-patches) of one volume, and shows the volume's files
on the forge as a branch, the **files branch**. Three pieces are built, each in
the lowest layer that can own it:

| Piece | Crate, module | What it holds |
|---|---|---|
| Values and ports | `agentfs_contracts::bridge` | A request's values (`RequestId`, `ReviewerId`, `Review`, `Request`, `Entry`, `Binding`, `PreviewKey`, `Preview`, `CheckVerdict`, `Runs`), its `State`, the refusals (`Refusal`, `RuleRefusal`), and the four ports: `Forge`, `VolumeSide`, `Validator` and `Recorded` |
| The request's machine | `agentfs-bridge` (`agentfs::bridge`) | Pure and `no_std` outside its tests: the base rule, the table, the binding, the approval rule, the withdrawal triggers, the `moved` count, the order and the dedup by tip |
| The volume side | `agentfs_service::bridge` | `VolumeBridge`, the producer-side client of a volume's history, which implements `VolumeSide` ([service](service.md#the-files-bridge)) |
| The inbox push | `agentfs_transport::inbox` | The layout-free push of a tip to a volume's inbox, which `patch submit` uses too ([transport](transport.md#the-inbox-push)) |

The forge's adapter (GitHub), the validator's (a Kubernetes Job), the bridge
binary and its chart are not built
([design](../target-architecture/future/files-bridge.md)). Nothing on a forge
reaches a volume yet.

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

## The four ports

| Port | What it is | Implemented by |
|---|---|---|
| `Forge` | The forge as the bridge reads and writes it: requests, reviews, previews and checks, comments, the files branch | the bridge binary (not built) |
| `VolumeSide` | The volume as the bridge reads it and submits to it with its producer login | `agentfs_service::bridge::VolumeBridge` |
| `Validator` | The consumer's own check of a check input, isolated from the bridge and the volume | the bridge binary (not built) |
| `Recorded` | The volume's rules as the bridge asks them: whether a new name of a kind is recorded with a form kept by lines or whole | `agentfs_rules::RuleSet`, over the volume's `info/exclude` and `info/attributes` |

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
   A touched name whose entry, in any of these commits or in the head, is
   no file (`100644`), executable (`100755`) or link (`120000`), such as a
   submodule's gitlink, refuses the request `UnsupportedEntry`; a name that
   became a directory is gone as a file. More than `MAX_REQUEST_COMMITS`
   (250, GitHub's own bound on a pull request's commits) is
   `TooManyCommits`: "squash the request", counted before any commit is
   read.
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

The binding's digest is the git blob id of its canonical text
(`Binding::canonical`): one record per name in name order,
`<name>\0<before>\0<after>\0`, each entry `<mode> <blob>` or `-`. No name
holds a NUL, so two bindings with one text are one binding.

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

**Every projected save re-runs the check.** P is the whole projected set,
not the touched names, because the consumer's check validates the whole
configuration: a save to any projected file changes P, and a request not yet
submitted is previewed again and its check runs again on the new P. On a
volume whose projected files are saved more often than a check takes, a
request's check can keep being superseded, and it never reaches `Approved`.
That costs one check run per projected save per open request; nothing is
lost, and the request lands once the saves pause. Such a request sits in
`Previewed` (its `State::as_str`, `previewed`) through each new key, which the
bridge binary is to export per request as its state and the count of checks
superseded, so an operator sees it; that binary is not built.

## One request's states

`agentfs_bridge::machine::step(state, observation)` gives a request's next
`State` and the `Action`s its driver carries out, in order. An observation a
state does not expect changes nothing; nor does the rule's or a fresh
read's judgement of another preview than the state's (`Rule` and `Fresh`
carry the key they judged). `Submit` carries the fresh preview's tip and
key, and `Submitted` the key it pushed: a push that answers once the
request has moved on (any state but `Approved` of that key) is taken back at
once with a skip (`Superseded`, or `Closed` for a closed request); the same
push seen again changes nothing.

| State | Entered when | Leaves to |
|---|---|---|
| `Published` | a request appears, or its head, base, binding or input changed | `Previewed`; `Refused` |
| `Refused` | the preview refused it (above) | `Published` once its head or base moves, or the root's head moves |
| `Previewed` | a preview is posted for its key | `Validated`; `CheckFailed` |
| `Validated` | the check of its input passed | `Approved` |
| `Approved` | the rule holds | `Queued`, after the rule holds again on the head, the reviews and `H` read fresh |
| `Queued` | `inbox/<n>` holds its tip | `Landed`; `Held`; `Reported` (`skipped`: projected as merged); `Published` (held `moved`, keeping `n` for `--replace n`); `Withdrawing`. A verdict judged again at every run (`waiting`, `not_judged`) keeps it here, so it can still be withdrawn; a `duplicate` of `of` is read as the verdict of `of` (`machine::verdict_of`) |
| `Landed` | the row records its tip landed | `Reported`, once reported |
| `Held` | the row records its tip held for a final reason other than `moved` | `Published` once its head moves; `Closed` |
| `Withdrawing` | the rule failed after the submit, or a submit answered late: `--skip n --live`, leased on the tip, on the root's head fetched fresh | `Reported` (landed before withdrawal), `Published` or `Closed`, once the row records a final verdict at `n` for the tip or for the skip; a close meanwhile closes it then |
| `Reported`, `Closed` | its outcome reported; the request closed | |

- **Withdrawal** (`withdraw::withdrawal`): the request closed or retargeted,
  its head moved, or the approver's latest review that is not a comment
  anything but an approval made by no App with `commit_id` the approved head
  (a change request reads `ChangesRequested`, anything else `Dismissed`): the
  rule's own first clause. The skip carries the live trailer because a live
  run stops at the first patch that is not live. After every withdrawal,
  refused or accepted, the row is read each time it moves until it records a
  final verdict at `n`: the tip landed keeps its landing ([replaced in
  flight](../patches.md#live-patches)), reported "landed before withdrawal";
  the skip judged, or the tip judged otherwise, is withdrawn. `skip` is what
  the remote holds at `n` after the skip: the empty patch pushed, or what
  replaced the tip when the lease was refused.
- **Nothing to land**: a tip judged `skipped` changes nothing on `H`, so its
  change is already the volume's. The root is projected with the request's
  head as its second parent, as for a landing, and the request leaves the
  forge's open set.
- **Dedup** (`machine::already_queued`): a tip an inbox patch or a row record
  already holds is never submitted again.
- **The `moved` count** (`moved::moved_in_a_row`) walks the row's chain back
  to the first verdict of a bridge tip that is not `moved`, and reads no older
  step; other producers' patches neither count nor reset it. At `MOVED_ALERT` (3) the machine asks
  for an alert.
- **Order** (`machine::next_to_submit`): one request at a time, in the order
  of approval.

## Testing

The machine, the rule, the base rule, the withdrawal triggers and the count
are pure: their unit tests cover every transition and every refusal. The
volume side's tests run against a real volume, a local home and a bare forge
(`crates/agentfs-service/tests/bridge.rs`).
