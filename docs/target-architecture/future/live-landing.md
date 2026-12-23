# Live patches: what is still to build

**Proposed, not built.** Live patches are built: a patch an integrator asks to land now lands in a served volume only
as a fast-forward of the root, woken by the ref watch, as [patches](../../patches.md#live-patches) describes. This page
holds the parts not built yet. The commit that lands the last of them deletes this page and moves the behaviour into
the library and operator docs. Their consumer on a forge is the [files bridge](files-bridge.md).

## The producer Secret

Today CreateVolume keeps a remote-backed volume's producer login beside its writer login, in `agentfs-home-<pv>` in
the driver's namespace ([csi](../../csi.md)), so whoever may read the producer login may read the writer's too.

- CreateVolume writes the producer login into its own Secret, `agentfs-producer-<pv>`, in the driver's namespace;
  `agentfs-home-<pv>` keeps the writer login alone.
- An integrator's account is given `get` on that one Secret by `resourceNames`.
- The login's rotation, and DeleteVolume's removal, cover both Secrets.

## What a directory differs in

`patch diff --dir DIR --on REV` (`agentfs-cli`): what a directory and a root commit differ in, under the volume's
rules. An integrator reads it to build a live patch from a reviewed tree and to check, after the landing, that the
root still holds the patch's bytes.

## Verification still to build

- **The home model's two cases:** a live patch landed by a serving cache, its root and row on the line in one stage;
  one pushed while the cache is leaving, which waits for the next start.
- **The Phase-1 replay of the live call** on the library and real mounts. The Phase-1 replay has no patch calls today
  ([VERIFYING.md](../../../crates/agentfs-model/VERIFYING.md)); the engine's test of a live patch whose head moves
  between its decision and its land covers the re-check meanwhile.
