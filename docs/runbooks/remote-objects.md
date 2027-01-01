# Runbook: a remote object refused

Each remote of the CSI driver is a *remote object*: the Secret
`agentfs-remote-<remote>` in the driver's namespace, with its `config`,
its `claimNamespaces` and a key per file, and its *grant*, a Role and
RoleBinding letting the node plugin's account `agentfs-csi-node` get,
list and watch that one Secret ([csi.md](../csi.md#4-install), "Remotes
and credentials"), both made by `charts/agentfs-remote`
([helm.md](../helm.md#remotes)) or out of band. The driver reads a remote's object when a class names
the remote (`homeRemote`, `mirrors`), or names `{pvcNamespace}`, the
remote named after the claim's namespace, as the CSI chart's shared class
does, at CreateVolume and before each start of a volume's host. It refuses a claim the remote cannot serve, and
a start only when the remote is the volume's home and the node holds no
copy of it or it does not admit the pod's namespace. Each refusal names its kind, one section below, and says
what to change.

## How it shows

A claim on the shared class (`{pvcNamespace}`) whose namespace has no
remote shows as `no-namespace-remote`
([no-namespace-remote](#no-namespace-remote)): install the namespace's
remote ([helm.md](../helm.md#remotes), "A workload's remote"), and the
claim binds.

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
  A home's refusal with a copy on the node starts on the copy, except
  [claim-namespace](#claim-namespace): a home that does not admit the
  pod's namespace refuses the start whatever the node holds.
- **A mirror or the patch remote at a host's start** never refuses it:
  the volume records. The host starts on the node's copy of the remote
  or, with none (a deleted object removes it) or when the remote does not
  admit the pod's namespace, without the remote, and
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
page (`claim-namespace` when the remote does not admit the pod's
namespace, whatever copy the node holds), or `unreached` (the Kubernetes API did not answer the read: the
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
name, or `none`, `patchRemote`'s value for no patch remote. The server is
named by `homeRemote: agentfs-server` or `serverMirror: "true"` on a
class, never by a remote object, and never as a mirror. Rename the remote
and its object.

On a class naming `{pvcNamespace}`, such as the shared class, a claim in
a namespace named `none` or `agentfs-server` is refused the same way
(`INVALID_ARGUMENT`): no remote can be named after that namespace. Make
the claim in another namespace, or on a class that names its remotes.

## not-an-object-name

`agentfs-remote-<remote>` is not a Kubernetes object name: a remote name
of uppercase letters or `_`, for example, or longer than 238 characters.
Rename the remote to lowercase letters, digits, `-` and `.`, and name it
so in a class of a new name, since a class's parameters cannot change
([below](#changing-the-shared-class)).

## missing

No Secret `agentfs-remote-<remote>` is in the driver's namespace, and its
grant is there (without the grant, the refusal is `not-granted`). Create
the Secret: with the chart, `helm upgrade` its release with the same values
makes it again. With the chart's GitHub App token
(`githubAppToken.enabled`), the External Secrets Operator writes it: until
it has, the remote is `missing`. Read why with
`kubectl -n agentfs-csi describe externalsecret agentfs-remote-<remote>`
(its `Ready` condition and events: a wrong App or installation id, a key
Secret missing from the driver's namespace, a permission the App lacks). When a remote is removed on purpose
([uninstalling](#uninstalling-a-remote)), the classes that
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
sets `agentfsRootBranch` or `agentfsFilesBranch`: a branch belongs to one volume, and a
remote is shared by every volume of every class that names it. A files
branch goes under `filesBranch`, with its claim under `filesBranchClaim`
([csi](../csi.md#4-install), "A claim's files branch"). The event
says which. Fix the Secret's data; the next CreateVolume and host start
read it afresh.

## A files branch that does not start

A remote's object gives one claim a files branch, and that costs nothing else
when it is wrong: the volume records and mirrors. The node plugin's log says
why at each start, `volume <v>: the files branch on remote <remote>: ...`:

| It says | What to do |
|---|---|
| `no claim is given it: <why>` | Fix `filesBranch` or `filesBranchClaim`: both keys or neither, a claim written `<namespace>/<claim>`, a section with a branch and a folder, patterns that choose a file, and no key that is not a files branch's. A driver older than `agentfsFilesPattern` or `agentfsGithubEnvironment` refuses that key: upgrade the driver first |
| `it is claim <c>'s, and this volume's is <d>` | Nothing, where `<d>` is another volume on the remote. Otherwise name the claim right |
| `this volume's claim was not read, so it goes without` | The API was not reached and the claim did not have the branch at this node's last start: restart the workload's pod once the API answers |

Then restart the workload's pod. No such line, and still no branch: the remote
is neither the home nor a mirror of the claim's class, or its volume's host said why it stopped
([when it stops](../branches.md#when-it-stops)).

**Moving it to another claim:** stop the first claim's pod, change
`filesBranchClaim`, empty the folder on the branch, then start the second's
pod. While the first still follows the branch, emptying the folder deletes its
live files.

## path-in-config

The `config` sets a file key (`agentfsCredentials`, `agentfsCAInfo`,
`agentfsSshKey`, `agentfsSshKeyPassphrase`, `agentfsKnownHosts`,
`agentfsLfsCredentials`) as a path. A remote object carries the file's
contents instead: remove the key from `config` and put the contents under
a data key of the same name. The node's copy holds them as a file, 0600,
and its config names it.

## unknown-data-key

The object holds a data key that is none of `config`, `claimNamespaces`,
`filesBranch`, `filesBranchClaim`
or the six file keys. A driver older than the files branch keys refuses them
this way: upgrade the driver first, then give the remote its `filesBranch`. `agentfsSshAgent` is one: an SSH agent's socket
cannot come from a Secret, so give the key itself as `agentfsSshKey`.
Remove the key.

## no-namespace-remote

A class naming `{pvcNamespace}` (the shared class) mirrors each claim to
the remote named after the claim's namespace, and that namespace has
none: the node plugin found no Secret `agentfs-remote-<namespace>`, or no
grant lets it read one (a remote never installed has neither, and the
API answers 403 for a Secret no grant names). The claim stays `Pending`.
Install the namespace's remote, named after the namespace, in the
driver's namespace ([helm.md](../helm.md#remotes), "A workload's
remote"):

```sh
helm install agentfs-remote-<namespace> oci://ghcr.io/mcurcio/charts/agentfs-remote \
  --namespace agentfs-csi --set name=<namespace> --set config.url=<url> ...
```

The provisioner retries, and the claim binds once the object and its
grant are there. If the claim should not be mirrored per namespace, put
it on a class that names its remotes instead.

## claim-namespace

The claim's namespace is not in the remote's `claimNamespaces`
(`PERMISSION_DENIED`). Either the claim belongs elsewhere, or the remote's
owner adds the namespace to `claimNamespaces` (comma-separated; `*` admits
any, and is given alone). On the shared class, the remote named after the
claim's namespace admits it only if its `claimNamespaces` names it: the
chart's default, with no `claimNamespaces`, does.

It is judged at CreateVolume, by the claim's namespace, and at each start
of a volume's host, by the namespace of each pod it serves, so a static PV,
or a PV rebound to a claim of another namespace, reaches a remote only
from a namespace it admits. A home that does not admit the pod's
namespace refuses the start (`PERMISSION_DENIED` at NodePublish, the pod
in `ContainerCreating`); a mirror or the patch remote is left out of the
start, the volume recording without it ([above](#a-mirror-dropped-at-a-start),
kind `claim-namespace`). Narrowing `claimNamespaces` takes effect at each
volume's next host start: a running host keeps the remotes it started
with, so restart the workload's pod to apply it now.

Never give `*` to a remote whose name is, or could become, a namespace's
name: that namespace's claims on the shared class would reach it. A remote
installed with the chart's default admits the namespace of its name, so a
namespace of that name created later is mirrored there: name the
admitted namespaces when the remote is not that namespace's.

During an upgrade to remote objects, a node whose plugin has not switched
yet runs the earlier release's CreateVolume, which has no namespace
check ([upgrading](upgrading-the-csi-driver.md#to-remote-objects)).

## claim-namespace-unknown

The provisioner passed no claim namespace, so `claimNamespaces` cannot be
judged: csi-provisioner runs without `--extra-create-metadata`. The
shipped manifests and chart set it; restore it.

## Switching to a GitHub App token, and back

A remote installed by `charts/agentfs-remote` ([helm.md](../helm.md#remotes))
takes its credential either from the release's values (a plain Secret) or
from the External Secrets Operator (`githubAppToken.enabled`). Each switch
leaves the remote `missing` for a moment: from the deletion of the Secret's
old writer until its new writer writes it. During that window each node's
copy is removed ([missing](#missing)): a running host's pushes to the
remote fail (`PushFailed`) and land once the copy is back; a host started
inside it leaves a mirror out ([below](#a-mirror-dropped-at-a-start)) and
refuses to start a remote-backed volume whose home it is (the kubelet
retries). Prepare the values first, so the window is one command long.

**Plain Secret to GitHub App token** (tested in CI, `ci/e2e-csi-remotes.sh`):

1. ESO and its CRDs are installed, and the App's private key is a Secret in
   the driver's namespace.
2. Upgrade the release with the same values plus `githubAppToken`
   (`enabled: true`, `appID`, `installID`, `privateKey`, ...) and without
   `files.agentfsCredentials` (the chart refuses both together):

   ```sh
   helm upgrade agentfs-remote-<remote> oci://ghcr.io/mcurcio/charts/agentfs-remote \
     --namespace agentfs-csi --version <version> -f <remote>.yaml
   ```

   Helm makes the generator and the ExternalSecret, then deletes its own
   Secret. ESO writes the Secret: if it took the old one over first, it
   writes it again after Helm's delete. The window is one token request
   to GitHub long.
3. Check that ESO is the writer:

   ```sh
   kubectl -n agentfs-csi get externalsecret agentfs-remote-<remote>   # READY True
   kubectl -n agentfs-csi get secret agentfs-remote-<remote> \
     -o jsonpath='{.metadata.ownerReferences[0].kind}'                 # ExternalSecret
   ```

**GitHub App token to plain Secret** (not tested in CI). Never upgrade
straight back: the Secret is ESO's, owned by the ExternalSecret. Helm
refuses to take over a Secret ESO made, and one ESO took over from Helm
would be collected with the ExternalSecret Helm deletes, leaving the
remote `missing` while Helm believes the Secret is there.

1. Delete the ExternalSecret. Kubernetes collects its Secret: the window
   starts.

   ```sh
   kubectl -n agentfs-csi delete externalsecret agentfs-remote-<remote>
   kubectl -n agentfs-csi wait --for=delete secret/agentfs-remote-<remote> --timeout=2m
   ```

2. Upgrade the release with `githubAppToken.enabled: false` and the
   credential in `files.agentfsCredentials`. Helm writes the Secret, which
   ends the window, and deletes the generator.

## Uninstalling a remote

`helm uninstall agentfs-remote-<remote> --namespace agentfs-csi` deletes
the remote object: the Secret, or with the GitHub App token the
ExternalSecret and the generator, whose Secret Kubernetes then collects.
It keeps the grant (`helm.sh/resource-policy: keep`), so the grant
outlives the Secret and each node plugin reads the deletion:

- a node where a host uses the remote removes its copy when the remote's
  watch sees the delete; that host's pushes to the remote fail from then on;
- any other node holding a copy removes it at the next start of a host that
  uses the remote, which reads the object gone (a 404). That start leaves a
  mirror out as `missing` ([above](#a-mirror-dropped-at-a-start)) and is
  refused for a volume whose home the remote is;
- a node where no host uses the remote again keeps its copy, a 0600 file
  under the node state that no host reads.

Had the grant gone first, a node would read a 403, which it takes for a
passing refusal ([not-granted](#not-granted)): it would keep its copy, and
each later host start would start on it and push with the uninstalled
remote's credential.

Replace or delete the classes that name the remote first; a namespace's
remote on the shared class is named by no class, and that namespace's
new claims are refused once it is gone. Once no volume names the remote,
delete the grant:

```sh
kubectl -n agentfs-csi delete role,rolebinding agentfs-remote-<remote>
```

A release installed again under the same name takes the kept grant back;
under another release name, delete the grant first, since Helm refuses an
object another release made.

## Changing the shared class

A StorageClass's parameters cannot change, so a `helm upgrade` of the CSI
chart that changes `remoteClass.patchRemote` or `remoteClass.volumeName`
fails, naming the class and its `parameters`. Give the class a new name in
the same upgrade, and keep the old class as an entry of `storageClasses`,
its parameters as they were. Here the shared class changes to
`patchRemote: mirror`:

<!-- ci: change-shared-class -->
```yaml
remoteClass:
  enabled: true
  name: agentfs-remote-mirror
  patchRemote: mirror
storageClasses:
  # The class as it was. Add it to the list you have: Helm takes the last
  # list it is given whole.
  - name: agentfs-remote
    parameters:
      homeRemote: agentfs-server
      mirrors: "{pvcNamespace}"
```

New claims name `agentfs-remote-mirror`. An existing claim keeps
`agentfs-remote`: a claim's class cannot change, and a tool that makes the
claim again under the new name makes a new, empty volume. Its volume keeps
the settings it was made with, its remote's name among them. Remove the old
entry once no claim, and nothing that makes claims, names it: a claim made
of a class that is gone stays `Pending`.

A remote is renamed by installing it as a release of its own under the new
name and uninstalling the old one ([above](#uninstalling-a-remote)).

## Related

- [csi.md](../csi.md#4-install), "Remotes and credentials": what a remote
  object holds and how the node's copy follows it.
- [upgrading-the-csi-driver.md](upgrading-the-csi-driver.md#to-remote-objects):
  moving a release's remotes to remote objects.
- [stuck-pushes.md](stuck-pushes.md): a remote that is served but whose
  pushes fail.
