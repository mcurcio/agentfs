# Runbook: a remote object refused

Each remote of the CSI driver is a *remote object*: the Secret
`agentfs-remote-<remote>` in the driver's namespace, with its `config`,
its `claimNamespaces` and a key per file, and its *grant*, a Role and
RoleBinding letting the node plugin's account `agentfs-csi-node` get,
list and watch that one Secret ([csi.md](../csi.md#4-install), "Remotes
and credentials"), both made by `charts/agentfs-remote`
([helm.md](../helm.md#remotes)) or out of band. The driver reads a remote's object when a class names
the remote (`homeRemote`, `mirrors`), at CreateVolume and before each
start of a volume's host. It refuses a claim the remote cannot serve, and
a start only when the remote is the volume's home and the node holds no
copy of it. Each refusal names its kind, one section below, and says
what to change.

## How it shows

- **At CreateVolume:** the claim stays `Pending`, with a
  `ProvisioningFailed` event naming the refusal and its kind, for example
  `remote origin has no remote object: create the Secret
  agentfs-remote-origin in the driver's namespace (missing,
  docs/runbooks/remote-objects.md)`. The provisioner retries; once the
  object is fixed the claim binds with no other step.
- **At a host's start** (a pod's NodePublish, a crash restart, a
  DeleteVolume's drain), only when the remote is a remote-backed
  volume's home (`homeRemote`) and the node holds no copy of it: the pod
  stays in `ContainerCreating`, with a `FailedMount` event naming the
  refusal. The kubelet retries; once the object is fixed the pod starts.
  A home's refusal with a copy on the node starts on the copy.
- **A mirror or the patch remote at a host's start** never refuses it:
  the volume records. The host starts on the node's copy of the remote
  or, with none (a deleted object removes it), without the remote, and
  the node plugin's log names it:
  `volume <v>: remote <r> (a mirror) at this start: <refusal>; ...`.
  A host on a stale copy shows `PushFailed` lines when its credential no
  longer works ([stuck-pushes.md](stuck-pushes.md)). A host started
  without the remote raises an alarm: the gauge `agentfs.remote.dropped`
  and the alert `AgentfsRemoteDropped`
  ([below](#a-mirror-dropped-at-a-start)).
- A remote that is refused never stops a running host: it keeps the
  node's copy it started with, rewritten while the object changes, and
  its pushes fail with `PushFailed` once a deleted object removes the
  copy.

```sh
kubectl get events -A --field-selector reason=ProvisioningFailed
kubectl get events -A --field-selector reason=FailedMount
kubectl -n agentfs-csi logs -l app.kubernetes.io/name=agentfs-csi-node -c agentfs-csi | grep 'at this start'
kubectl -n agentfs-csi logs -l app.kubernetes.io/name=agentfs-csi-hosts | grep -E 'PushFailed|PatchBlocked'
kubectl -n agentfs-csi get secret agentfs-remote-<remote> -o jsonpath='{.data}' | jq 'keys'
kubectl -n agentfs-csi get role,rolebinding agentfs-remote-<remote>
kubectl auth can-i get secret/agentfs-remote-<remote> -n agentfs-csi \
  --as=system:serviceaccount:agentfs-csi:agentfs-csi-node
```

## A mirror dropped at a start

A volume's host started without a mirror, or without its patch remote:
the remote's object was refused or not read at the start, and the node
held no copy of it. The volume records; nothing is pushed to the remote,
and a patch remote's queue is not fetched (`PatchBlocked` in the host's
log). The node plugin starts the host with `--dropped-remote
<remote>=<kind>`, and the host exports `agentfs.remote.dropped` (1, by
`remote` and `reason`, the volume as `agentfs_volume`) for its life;
the example alert `AgentfsRemoteDropped` warns while it does
([telemetry](../telemetry.md)). The kind is one of the sections of this
page, or `unreached` (the Kubernetes API did not answer the read: the
plugin's log names why) or `copy-failed` (the node's copy could not be
written: a full or read-only node state directory).

Fix the remote by its kind's section. A running host picks the mirror up
only at its next start: the remote's watch writes the node's copy once
the object is back, but the host keeps the includes it started with.
The volume's next host start (its next pod, or a crash restart) includes
the mirror, pushes everything recorded meanwhile, and no longer exports
the gauge. To start it now, restart the workload's pod.

## reserved-name

The remote is named `agentfs-server`, the chart's git server's reserved
name. The server is named by `homeRemote: agentfs-server` or
`serverMirror: "true"` on a class, never by a remote object, and never as
a mirror. Rename the remote and its object.

## not-an-object-name

`agentfs-remote-<remote>` is not a Kubernetes object name: a remote name
of uppercase letters or `_`, for example, or longer than 238 characters.
Rename the remote to lowercase letters, digits, `-` and `.`, and name it
so in its class (a class's parameters are immutable: delete the class and
create it again).

## missing

No Secret `agentfs-remote-<remote>` is in the driver's namespace, and its
grant is there (without the grant, the refusal is `not-granted`). Create
the Secret: with the chart, `helm upgrade` its release with the same values
makes it again. With the chart's GitHub App token
(`githubAppToken.enabled`), the External Secrets Operator writes it: until
it has, the remote is `missing`. Read why with
`kubectl -n agentfs-csi describe externalsecret agentfs-remote-<remote>`
(its `Ready` condition and events: a wrong App or installation id, a key
Secret missing from the driver's namespace, a permission the App lacks). When a remote is removed on purpose, the classes that
name it refuse their claims until the classes are replaced. Its volumes
keep recording: a running host keeps serving, but its node's copy of the
remote is removed when the object is deleted, so its pushes there fail
(`PushFailed`), and each later start of a volume mirroring it starts
without it and raises `AgentfsRemoteDropped`
([above](#a-mirror-dropped-at-a-start)). A remote-backed volume whose home it is cannot start again
until its object is back.

## not-granted

The node plugin's account may not read the object: its grant is missing
or does not name it. With the chart, `helm upgrade` its release with the
same values makes the grant again; otherwise make a Role in the driver's namespace with
`resourceNames: [agentfs-remote-<remote>]` and the verbs `get`, `list`
and `watch` on `secrets`, and a RoleBinding of it to the ServiceAccount
`agentfs-csi-node` (as
[`deploy/csi/remote-origin.yaml`](../../deploy/csi/remote-origin.yaml)).
The `kubectl auth can-i` line above answers `yes` once it holds. A node
keeps its copy of a remote whose grant is withdrawn, and its volumes'
hosts start on it.
A remote with neither an object nor a grant shows as `not-granted`: the
node plugin may not ask about a Secret it is not granted, so it cannot
tell that one is missing. Make both.

## bad-definition

The object's data is not a remote of its name: no `config` or no
`claimNamespaces`, a `config` that is not one `[remote "<remote>"]`
section of its own (an include, a key outside it, a section the volume
leaves out, for example one without `url`), a `claimNamespaces` that is
empty or names something other than `*` or namespaces, or a `config` that
sets `agentfsRootBranch`: a published branch belongs to one volume, and a
remote is shared by every volume of every class that names it. The event
says which. Fix the Secret's data; the next CreateVolume and host start
read it afresh.

## path-in-config

The `config` sets a file key (`agentfsCredentials`, `agentfsCAInfo`,
`agentfsSshKey`, `agentfsSshKeyPassphrase`, `agentfsKnownHosts`,
`agentfsLfsCredentials`) as a path. A remote object carries the file's
contents instead: remove the key from `config` and put the contents under
a data key of the same name. The node's copy holds them as a file, 0600,
and its config names it.

## unknown-data-key

The object holds a data key that is none of `config`, `claimNamespaces`
or the six file keys. `agentfsSshAgent` is one: an SSH agent's socket
cannot come from a Secret, so give the key itself as `agentfsSshKey`.
Remove the key.

## claim-namespace

The claim's namespace is not in the remote's `claimNamespaces`
(`PERMISSION_DENIED`). Either the claim belongs elsewhere, or the remote's
owner adds the namespace to `claimNamespaces` (comma-separated; `*` admits
any, and is given alone). Only CreateVolume judges it: a volume made
before keeps its remote, and a static PV, which never goes through
CreateVolume, uses the remotes its attributes name whatever its claim's
namespace. Only who may create PersistentVolumes can make one.

During an upgrade to remote objects, a node whose plugin has not switched
yet runs the earlier release's CreateVolume, which has no namespace
check ([upgrading](upgrading-the-csi-driver.md#to-remote-objects)).

## claim-namespace-unknown

The provisioner passed no claim namespace, so `claimNamespaces` cannot be
judged: csi-provisioner runs without `--extra-create-metadata`. The
shipped manifests and chart set it; restore it.

## Related

- [csi.md](../csi.md#4-install), "Remotes and credentials": what a remote
  object holds and how the node's copy follows it.
- [upgrading-the-csi-driver.md](upgrading-the-csi-driver.md#to-remote-objects):
  moving a release's remotes to remote objects.
- [stuck-pushes.md](stuck-pushes.md): a remote that is served but whose
  pushes fail.
