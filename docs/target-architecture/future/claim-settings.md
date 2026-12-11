# Settings on the claim

**Agreed at the owner's gate (2026-12-11), not built.** This page proposes replacing the CSI driver's named profiles with settings on each claim.
Layers: system and module. The commit that lands the slice deletes this page and moves the behaviour into
[csi](../../csi.md) and [configuration](../../configuration.md).

## Today

```
 StorageClass ── profile: record-all ──► ConfigMap agentfs-csi-profiles (driver's namespace)
                                          record-all.config      remotes, credential paths, push and patch keys
                                          record-all.exclude     ─► info/exclude
                                          record-all.attributes  ─► info/attributes (6 hand-written SQLite lines)
 PVC ── names only the class
```

- There is one rule set per class, so a workload with other rules needs another profile and another class.
- SQLite files become database groups only if someone copies six `agentfs.group` lines. iac copies them from the
  Hermes example, so the same lines live in two repositories.

## What it rests on

| # | Statement | Kind and source |
|---|---|---|
| G1 | "I don't like the idea of "named profiles". Feature flags in the config would be better if we're talking about enabling classes of functionality. If it's about which files or directories to include, that should also be via config, and we discussed using a gitignore structure for that." | guidance, owner, 2026-12-11 (chat) |
| G2 | Shown settings on the class (A) or as annotations on the claim (B): "B, on the claim" | guidance (picked B, worded by the agent), 2026-12-11 |
| G3 | "since agentfs has special handling for SQLite files, we could have a flag to disable the whole feature as a more coarse filter than users having to name all of the SQLite files in gitignore" | guidance, 2026-12-11 |
| G4 | "anything that the user configures should be included. agentfs doesnt do any implicit exclusion"; "anything not captured will be thrown away when the pod moves" | guidance, 2026-12-03 ([OWNER-GUIDANCE](../../../OWNER-GUIDANCE.md)) |
| R1 | "Where a volume's history is pushed, and with which login, is set only by its StorageClass from the operator's remote definitions, never by a claim." Answer: "the class" | **requirement**, 2026-12-11 (gate Q1) |
| G5 | A claim's rules are fixed when its volume is made (picked, worded by the agent); with `sqlite: "false"` its databases are left out (picked, worded by the agent) | guidance, 2026-12-11 (gate Q2, Q3) |
| P | Principles 1, 2, 3, 6 and 10 of `AGENTS.md`; no backwards compatibility (`rules:global`) | background |

**New terms**

| Term | Meaning | Existing term it could be |
|---|---|---|
| claim settings | three annotations on a claim, under `agentfs.mcurcio.github.io/`: `exclude`, `attributes` and `sqlite` | replaces *profile* |
| remote definitions | the chart's `remotes`: one `[remote "<name>"]` file per name, with its logins in the credentials Secret. A definition on its own makes no volume push anywhere | *remote*, defined once per install |
| SQLite lines | the six standard `agentfs.commit=fsync agentfs.group=sqlite` lines (today's iac lines), one constant in `agentfs-rules` | *database group* ([trees](../../trees.md#members-and-points)) |

## The proposed shape

```mermaid
flowchart LR
  subgraph Op["Cluster operator"]
    RD["remote definitions + logins"]
    SC["StorageClass<br/>homeRemote · mirrors · patchRemote<br/>serverMirror · fork"]
  end
  PVC["PVC annotations (immutable)<br/>exclude · attributes · sqlite"]
  CV["CreateVolume<br/>reads claim + class once,<br/>checks with agentfs-rules"]
  CTX["PV volume context<br/>(immutable, at most 4 KiB)"]
  NP["NodePublish, crash restart, DeleteVolume<br/>compose info/attributes =<br/>SQLite lines (if on) + claim's lines"]
  PVC --> CV
  SC --> CV
  CV --> CTX --> NP
  RD --> NP
  NP --> HOST["agentfs host (Rules domain unchanged)"]
```

The class says where history goes: its home and its mirrors, named from the install's remote definitions. The claim
says what is recorded. A claim with no annotations records everything, with SQLite files as database groups (G4).
The Rules domain does not change. The switch decides only whether the driver writes the SQLite lines ahead of the
claim's own lines. git's rule that a later line wins, attribute by attribute, then applies as it does today. For
example, `x.db -agentfs` keeps a database out.

## Design rules (design choices)

1. **A claim sets what is recorded. It never sets where history goes.** Its annotations are rule texts and one
   boolean. None of them is git-config, so nothing in a claim is parsed for includes, remotes or limits.
2. **Settings are frozen when the volume is made.** CreateVolume copies them into the volume context, which the CSI
   spec says "SHALL NOT be mutable". An admission policy refuses any change to the driver's annotations from the
   moment the claim is created: an add, an edit or a removal. Annotations other than the driver's stay free.
3. **Each rule is checked once, where it enters.** A dynamic claim is checked at CreateVolume (`InvalidArgument` and a
   `ProvisioningFailed` event naming the annotation and line). A static PV is checked at NodePublish. Remote
   definitions are read at each host start, so a context naming a remote that is no longer defined fails there.

**Design-it-twice: when the driver reads the claim**

| | **B. Once, at CreateVolume (recommended)** | A. Again at every host start |
|---|---|---|
| A change | an operator procedure: the runbook's rebind of the kept volume to a PV with new keys ([moving](../../runbooks/moving.md#a-remote-backed-volume-under-a-new-claim)) | edit the claim. It takes effect only when the host next starts. A fork pod keeps the source's host running |
| Crash restart, replay, DeleteVolume, forks | install from the context, which cannot differ from what was checked. A fork claim refuses annotations and uses its source's host and rules | use the copy installed at the last start. While the claim is gone or the API is down, that copy decides |
| Who can narrow recording later | only an operator | anyone who can patch the claim |
| Size | the context map's 4 KiB (the CSI spec's "Size Limits"), so rule texts are refused over that | Kubernetes' 256 KiB for all of a claim's annotations |
| Prior art | immutable CSI create parameters. external-provisioner resolves `${pvc.annotations['…']}` once, at provisioning | none found |

**Answered (G5):** fixed at create (B). Either way, the record of the rules is lost with the PV: every class has reclaim policy `Delete`, and a remote-backed volume's history stays on its home with nothing saying what was left out. Recording the rules on the home is a separate follow-up.

**Answered (R1):** where history goes is the class's alone. Any namespace can still use any class, and so push into the repositories that class mirrors under its own volume's prefix; limiting which namespaces use a class is a ResourceQuota per class ([csi](../../csi.md#10-security)).

## Surfaces

```rust
// agentfs-rules: unchanged behaviour; one new constant, the one home of the lines.
/// `*.db`, `*.sqlite`, `*.sqlite3` and each one's `-*` siblings as database
/// groups. Composers put it ahead of the operator's own attributes.
pub const SQLITE_GROUP_ATTRIBUTES: &str = /* the six lines */;

// agentfs-csi: what CreateVolume freezes into the volume context.
pub struct ClaimSettings {
    pub exclude: String,     // gitignore syntax, checked by RuleSet::build
    pub attributes: String,  // the claim's own lines, checked the same way
    pub sqlite: bool,        // "true" (default) or "false"
}

pub enum ClaimError {
    Rules { annotation: &'static str, error: RulesError },  // InvalidArgument
    BadSwitch { value: String },                            // sqlite not "true"/"false"
    TooLarge { bytes: usize },       // the context over the CSI spec's 4 KiB
    OnForkClaim { source: String },  // a fork records with its source's rules
    MissingKey { key: &'static str },        // a static PV: every key explicit
    UndefinedRemote { remote: RemoteName },  // FailedPrecondition at NodePublish
    PublishedBranch { remote: RemoteName },  // a definition with agentfsRootBranch
}
```

**The volume context** holds `identity` (with the home), `mirrors`, `patchRemote`, `exclude`, `attributes` and
`sqlite`. CreateVolume always writes every key. A static PV must write every key, even an empty one, and a missing
key is `MissingKey`, so a forgotten `attributes` never starts recording an `.env`. A context with `profile` is
refused, naming the key.

**Each layer's part (principle 10).** `agentfs-rules` holds the lines, its one new item. `agentfs-cli` needs nothing
new: `init --include` and `host --exclude/--attributes` as today. `agentfs-csi` holds the claim read, the context,
the composition, the admission policy and the includes of each class's remotes.

## The SQLite switch

**Answered (G5):** left out. With `sqlite: "false"` the driver writes `-agentfs` lines for the SQLite names, so a remote-backed volume's databases are lost when its pod moves (G4, [csi](../../csi.md#15-remote-backed-volumes)).

## Costs and deferrals

- Rule texts fit in about 4 KiB, and changing them is the rebind runbook (B). The record of the rules goes with the
  PV.
- `agentfsRootBranch` is refused in every remote definition, because a definition is shared by every volume of every
  class that names it. CSI volumes publish no plain branch.
- **Upgrading from main breaks by design.** A PV whose context carries `profile` is refused. The upgrade runbook
  gains a rebind step, and `ci/e2e-csi-upgrade-from-main.sh` checks that rebind. The only live consumer is iac's smoke
  Job, which is made again.
- No database can be un-grouped while the switch is on, short of `-agentfs`. This is today's behaviour with the
  hand-written lines (`!agentfs.group` is refused by the Rules domain).
- Read strictly, the spec's 128-byte limit on strings is already exceeded by today's `identity` value. This page
  takes the map's 4 KiB as the limit that governs.

## Reconcile with existing code

| Today | Becomes | Cost |
|---|---|---|
| `params.rs` `profile`; `layout.rs` `profile_file`; `volume.rs` `profile_config`; `records.rs` `profile` in `ClaimKind` | deleted; context keys and the claim read added | medium: controller, node, supervisor, launcher and keeper all thread `params.profile` |
| `supervisor.rs` `install_rules`, `host_spec_of`; `launcher.rs` `HomeHost`; `PUBLISHED_ON_HOME` | the same steps, fed from the context and the class's remote files; the published-branch refusal widened to every definition | small |
| chart `profiles`, `templates/profiles.yaml`, `--profiles-dir`; `deploy/csi/profiles/` | chart `remotes`; class `mirrors` and `patchRemote`; a PVC-annotation admission policy; an annotated example claim | medium, plus `ci/helm-equivalence.sh` and helm-docs |
| `ci/csi-sanity/`, the 12 `ci/e2e-csi*.sh` scripts, `ci/k8s-csi/**`, `ci/hermes/k8s/csi-*`; `docs/csi.md` "Who can change what"; `docs/runbooks/moving.md` and the upgrade runbook | remote definitions, class parameters and claim annotations | large but mechanical, in the same commit as the code |
| iac `agentfs_csi.py` (`AGENTFS_PROFILE`, `agentfs_profile()`, `_DATABASE_GROUP_*`) and `.claude/skills/agentfs/SKILL.md` | deleted or rewritten; the smoke claim made again | small, one iac PR |

## What happens next

- **Tracer bullet:** a remote-backed class with a mirror, and one claim annotated `exclude: "*.log"`. The `*.log`
  stays untracked. `state.db` lands as a group point on the home and the mirror. Editing the claim's annotation is
  refused.
- **Beads:** (1) the constant, claim settings, remote definitions, class parameters, profiles deleted, chart,
  `deploy/`, runbooks and CI, in one commit; (2) iac.

## For the code architects

The context key names; the policy's CEL comparison of the old and new maps over the prefix; syncing installed files
before a host starts; checking that each remote definition file holds only its own section; the default patch source
once `patchRemote` is a class parameter.
