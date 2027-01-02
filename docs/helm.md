# Helm charts

Three charts install what [`deploy/`](../deploy) holds, for clusters run
with Helm. They render the same objects as the kustomize bases, and CI
checks that they do (§5).

- [1. What is here](#1-what-is-here)
- [2. Install the CSI driver](#2-install-the-csi-driver)
- [3. Values](#3-values)
- [4. The sidecar helpers](#4-the-sidecar-helpers)
- [5. deploy/ and the charts](#5-deploy-and-the-charts)
- [6. How it is tested](#6-how-it-is-tested)
- [7. Publishing](#7-publishing)
- [8. Limitations](#8-limitations)

## 1. What is here

| Chart | Type | What |
|---|---|---|
| [`charts/agentfs-csi`](../charts/agentfs-csi) | application | The CSI driver ([csi.md](csi.md)): CSIDriver, RBAC with the provisioner and node switch admission policies that narrow it, the node plugin DaemonSet with its per-node csi-provisioner, the hosts DaemonSet, the claim and class admission policies and StorageClasses; optionally a minimal git server (§2) |
| [`charts/agentfs-remote`](../charts/agentfs-remote) | application | One remote of the driver, installed once per remote: its remote object and grant; optionally a StorageClass on the git server mirroring it, and a GitHub App token minted into it by the External Secrets Operator ([Remotes](#remotes)) |
| [`charts/agentfs-sidecar`](../charts/agentfs-sidecar) | library | Helpers that add the sidecar ([deployment.md](deployment.md)) to a workload's own chart |
| [`charts/agentfs-common`](../charts/agentfs-common) | library, not published | The one home of what the CSI and remote charts share: the driver's name, the node plugin's account, the git server's remote name and secret parameters, the labels. Each of the two links it at `charts/agentfs-common` (a symbolic link, so every render from the tree has it without `helm dependency build`) and `helm package` bundles it |
| [`deploy/examples/helm-sidecar`](../deploy/examples/helm-sidecar) | application, not published | A workload using the helpers: `deploy/sidecar` as Helm renders it |

The three published charts are at `oci://ghcr.io/mcurcio/charts` (§7).

## 2. Install the CSI driver

The driver is one per cluster: its name, `agentfs.mcurcio.github.io`, and
its cluster-wide objects (CSIDriver, ClusterRoles, the admission policies)
have fixed names, and object names do not carry the release name.

The node plugin is privileged (csi.md §10). Helm installs into a
namespace that already exists, so create it with the Pod Security labels
first (the same as [`deploy/csi/namespace.yaml`](../deploy/csi/namespace.yaml)):

```sh
kubectl apply -f deploy/csi/namespace.yaml        # or create and label agentfs-csi
helm install agentfs-csi oci://ghcr.io/mcurcio/charts/agentfs-csi \
  --namespace agentfs-csi --version <version> \
  -f values.yaml
helm install agentfs-remote-origin oci://ghcr.io/mcurcio/charts/agentfs-remote \
  --namespace agentfs-csi --version <version> \
  -f origin.yaml \
  --set-file files.agentfsCredentials=origin-credentials
```

where `origin.yaml` is the remote `origin` ([Remotes](#remotes)):

```yaml
name: origin
config:
  url: https://git.example.com/example/agent-history.git
claimNamespaces: [team-a, team-b]   # or ["*"] alone for any
```

and `values.yaml` names the classes and their parameters:

```yaml
storageClasses:
  - name: agentfs
    parameters:
      volumeName: "{pvcNamespace}.{pvcName}.{pvName}"
      onDelete: retain
      mirrors: origin
  # A fork class (csi.md §14): a claim cloning an `agentfs` claim is a
  # fork claim, a fork in its source's volume whose saves land in the
  # source automatically. `landing: approval` and `link: unlinked` are
  # refused as not built.
  - name: agentfs-fork
    parameters:
      fork: "true"
```

What a volume records is its claim's, from the
claim's `agentfs.mcurcio.github.io/` annotations (csi.md §4, "Claim
settings"). Each volume's host pushes to its class's home and mirrors,
with the credentials their objects hold ([remotes](remotes.md#tree-volumes)), and logs each mirrored
remote's `url` as not built `(alarms)` at every start, because push
failures are stderr lines, not alarms yet (csi.md §1).

The release notes (`helm status`) warn when the namespace enforces a Pod
Security level other than `privileged`, and when no remote or
StorageClass is set.

Two DaemonSets run on every node: the node plugin (`agentfs-csi-node`) and
the hosts pod (`agentfs-csi-hosts`), whose host keeper parents every
volume's `agentfs host`, so the plugin restarts without cutting a pod's open
files (csi.md §2). The hosts pod takes the plugin's paths, image and
`OTEL_*` settings and mounts no API token. It sets no resources unless
`hosts.resources` does: one bound for every host of the node together, so
a memory limit keeps a runaway host from starving its node, and its
out-of-memory kill stops every host of the node at once. Each node's csi-provisioner
(`--node-deployment`) provisions the claims whose pods are scheduled there,
on that node's disk under `basePath.path` (csi.md §2, §11). The controller
Deployment (`controller.*`, unprivileged) runs csi-attacher and livenessprobe beside
`agentfs-csi --controller-only`: the attach step, which attaches a volume to
one node at a time (csi.md §2, §7). By default it runs two replicas
(`controller.replicas`) that prefer different nodes (`controller.affinity`),
at priority `system-cluster-critical` (`controller.priorityClassName`), with
one attacher acting at a time and a PodDisruptionBudget of
`maxUnavailable: 1`, so a drain of the leader's node leaves the other
replica to take the lease. Give that path a disk of its own on
each node: sizes are not enforced, and a full disk makes the kubelet
evict every pod on the node.

**Upgrades.** From any release with the attach step, `helm upgrade` needs no
object deleted by hand first: CI upgrades each commit's charts from the
commit before on a real cluster
([`ci/e2e-helm-upgrade.sh`](../ci/e2e-helm-upgrade.sh)). Kubernetes locks a
StorageClass's parameters, and with your own classes three rules keep it so:

- A class whose parameters change gets a new name, in the chart as in your
  values.
- The old class stays while a claim, or anything that makes claims, names it.
- An existing claim is never moved to the new class. A claim's class cannot
  change, so a tool told to change it makes the claim again, with a new,
  empty volume.

Two older releases need more. A release before the attach step had
`attachRequired: false` on its CSIDriver, which is immutable: run
`kubectl delete csidriver agentfs.mcurcio.github.io` before `helm upgrade`
to such a release's successor. Deleting the CSIDriver unmounts nothing. A
release with named profiles (`profiles` in its values) made PVs that this
release refuses, naming `profile`: make each profile's remotes remote
objects ([Remotes](#remotes)), then rebind each volume to a static PV as the
[runbook](runbooks/upgrading-the-csi-driver.md#from-a-release-with-named-profiles)
says (CI runs it from that release, `ci/e2e-csi-upgrade-from-main.sh`).
The node plugin and the hosts pod must
run one build: name the image by version (the chart's default, its
appVersion) or digest, never a moving tag, which a container restart pulls
again (csi.md §8, "different builds"). Both
DaemonSets' update strategy is `OnDelete`, as in `deploy/csi`: `helm upgrade`
changes them, and each node switches to the new release by itself once none
of its volumes is in use; a change to the plugin's pod alone rolls it at
once, cutting nothing (csi.md §9). Never delete a node's plugin pod by hand
during an upgrade
([runbooks/upgrading-the-csi-driver.md](runbooks/upgrading-the-csi-driver.md)).
Remote objects reach the running pods without a restart: CreateVolume and each host start read them again, and a running host's copy follows its object (csi.md §4).

**Breaking change from earlier releases.** The ConfigMap
`agentfs-csi-remotes`, the Secret `agentfs-csi-credentials`, the
`credentials` and `remotes` values and the driver's `--remotes-dir` flag
are gone: each remote is a remote object, installed by
`charts/agentfs-remote` ([Remotes](#remotes)) or made out of band. Move
each remote before upgrading
([upgrading](runbooks/upgrading-the-csi-driver.md#to-remote-objects)).

### Remotes

Each remote of the driver is a remote object, the Secret
`agentfs-remote-<name>` in the driver's namespace, and its grant, a Role
and RoleBinding letting the node plugin's account read that one Secret
([csi.md](csi.md#4-install), "Remotes and credentials").
[`charts/agentfs-remote`](../charts/agentfs-remote/README.md) renders both
for one remote: install it once per remote, into the driver's namespace,
each release with its own values. The CSI chart renders no remote. A remote
serves new claims as soon as its release is installed, with no upgrade of
the CSI chart, and its release can be upgraded (a rotated credential reaches
the next push) or uninstalled on its own.

- `name` is the remote's name, which a class names in `homeRemote` or
  `mirrors`; `config` its `[remote "<name>"]` section, its keys as
  `values.schema.json`, so an unknown key or a wrong type fails the install;
  `claimNamespaces` the namespaces whose claims may use it (empty, the
  default: the namespace named `name` alone, which the chart refuses when
  `name` is no namespace's name); `files` each
  file's contents (the credentials, CA, SSH key and passphrase, known hosts,
  LFS credentials), which end up in the release record; `filesBranch` the
  branch, folder, check, patterns and GitHub environment of one claim's [files branch](branches.md)
  (`claim`: `<namespace>/<claim>`), started with the claim's next pod. The chart refuses
  what the driver refuses ([runbook](runbooks/remote-objects.md)): a file
  key, `agentfsSshAgent`, `agentfsRootBranch` or a files branch's key in `config` in any letter
  case, `*` beside other namespaces, the name `agentfs-server`, a name no
  Secret can carry, each naming why.
- `githubAppToken.enabled` makes the External Secrets Operator (ESO 3.x)
  the remote object's one writer: a `GithubAccessToken` generator mints an
  installation token of a GitHub App (`appID`, `installID`, `repositories`,
  `permissions`; empty, the default, is `contents: write`, and a null is
  refused, since a token asked with no permissions gets every one the App
  has) with the App's private key, a Secret in the driver's namespace (ESO
  reads it from the ExternalSecret's own), and an `ExternalSecret` writes
  the whole Secret from its template, `config`, `claimNamespaces` and
  `files` as the plain Secret holds them and `agentfsCredentials` as
  `username=x-access-token`, `password=<token>`, every `refreshInterval`
  (30 minutes by default; more than 0 and under an hour, a token's life,
  or the chart refuses it). `url` is the API's base, for GitHub Enterprise
  Server `https://<host>/api/v3`. The chart then renders no Secret, and
  refuses a `files.agentfsCredentials`. ESO and its CRDs must be installed;
  until ESO first writes the Secret, the driver refuses the remote as
  `missing`. Only GitHub Apps: the chart has no other ESO source.

**A workload's remote.** The CSI chart's shared class (`remoteClass`,
below) mirrors each claim to the remote named after the claim's namespace.
A workload's remote is then one release named after its namespace, with no
`claimNamespaces`, so that namespace's claims alone may use it:

```sh
helm install agentfs-remote-team-a oci://ghcr.io/mcurcio/charts/agentfs-remote \
  --namespace agentfs-csi --set name=team-a \
  --set config.url=https://git.example.com/team-a/history.git \
  --set-file files.agentfsCredentials=team-a.credentials
```

The workload adds no class and nothing else cluster-wide. A class that
names a remote (`homeRemote` or `mirrors` in the CSI chart's
`storageClasses`) serves remotes shared by several namespaces, each
admitted by `claimNamespaces`.

A remote whose owner keeps its login out of any release record is made out
of band instead, the Secret and the grant as
[`deploy/csi/remote-origin.yaml`](../deploy/csi/remote-origin.yaml) shows.

**Who installs it.** Whoever administers the driver's namespace, for
example the cluster's infrastructure code on a workload's behalf. Installing
a release needs rights over every Secret in that namespace: Kubernetes cannot
limit a Secret `create` to one name, Helm keeps each release's record as a
Secret there, and ESO reads the App's key from there. So whoever installs a
remote can read every remote's credential and the git server's logins
([csi.md](csi.md#10-security)); the chart is not a workload owner's
self-service. With the shared class, the same rights decide every
namespace's remote: whoever can write Secrets, Roles and RoleBindings in
the driver's namespace chooses where each namespace's history goes, by
installing a remote under that namespace's name. Keep that namespace with
the operator. An admission policy limiting who may create
`agentfs-remote-*` Secrets there is an option; the charts ship none.

Never give `claimNamespaces: ["*"]` to a remote whose name is, or could
become, a namespace's name: that namespace's claims on the shared class
would reach it. With `claimNamespaces` left empty, a remote admits the
namespace of its `name`, so a namespace of that name created later has
its claims mirrored there. `none` and `agentfs-server` are refused as
names: `none` is `patchRemote`'s value for no patch remote, and
`agentfs-server` the git server's name.

**Switching and uninstalling.** A remote moves from a plain Secret to a
GitHub App token with one `helm upgrade`; the way back deletes the
ExternalSecret first, since Helm cannot take over a Secret ESO owns. Each
switch leaves the remote `missing` for a moment, from the Secret's deletion
until its new writer's. `helm uninstall` deletes the remote object (in ESO
mode, Kubernetes collects it with its ExternalSecret) and keeps the grant
(`helm.sh/resource-policy: keep`): a node plugin removes its copy of a remote
only when it reads the object gone (a 404), and with the grant deleted first
it would read a 403, which it takes for a passing refusal and keeps the copy,
so a host would go on starting on the uninstalled remote's credential. The
grant is deleted by hand once no volume names the remote. The steps and what
each window does to the volumes are the runbook's
([switching](runbooks/remote-objects.md#switching-to-a-github-app-token-and-back),
[uninstalling](runbooks/remote-objects.md#uninstalling-a-remote)).

**Why a chart of its own.** A remote belongs to its workload, not to the
driver: one release per remote lets the namespace's administrator install,
rotate and remove each with its own values, without an upgrade of the
driver's release, and the one shared class serves it with no class of its
own. The remote object and grant templates have one home, this chart:
the CSI chart's `remotes` value, which rendered the same objects, is gone,
not kept beside it. A subchart of the CSI chart could not do this: a Helm
dependency is rendered once per alias, so a list of remotes would need a
template of its own again. What this costs: an install with several remotes
runs several `helm install`s, and a remote and the driver are upgraded
apart.

### Disks of their own

`disks.enabled: true` lets a class give each volume a disk of its own that
moves with its pod, and needs no remote
([csi.md](csi.md#16-volumes-on-a-disk-of-their-own)):

```yaml
disks:
  enabled: true
storageClasses:
  - name: agentfs-disk
    parameters:
      baseStorageClass: iscsi   # your storage's class
```

The chart lets such a class's claims start only on nodes whose plugin can keep
the volume on a disk, by the label `topology.agentfs.mcurcio.github.io/disk`
(the class's `allowedTopologies`). So a workload may be given such a claim
while a node is still on an older release: its pod starts on another node, or
waits until one has switched.

The chart makes the namespace `agentfs-disks` for the disks' claims and the
pods that keep them mounted, and gives the driver its rights there. `helm
uninstall` keeps that namespace, and every disk is kept even without it. With
`imagePullSecrets`, put the same Secrets in `agentfs-disks`: those pods run
the driver's image.

### The git server

`server.enabled=true` runs the chart's minimal git server, a full remote:
the home of the remote-backed volumes whose class says `homeRemote:
agentfs-server`, a mirror of each claim of a class with `serverMirror:
"true"`, and the patch inbox of the volumes it homes
([csi](csi.md#15-remote-backed-volumes)). It is an optional part of the one
chart, and off by default.

- **What runs.** One pod of the StatefulSet `agentfs-git-server` with three
  containers, all with a read-only root filesystem:
  - `setup`, an init container of the agentfs image (`agentfs-csi
    server-setup`), the only one holding the pod's Kubernetes token. It makes
    the install's random login once (the server keeps only its hash), the
    default certificate when no other is given, and publishes the server's CA in the ConfigMap `agentfs-git-server-ca` and the install
    login in the Secret `agentfs-git-server-install`.
  - `git-server`, the image `ghcr.io/mcurcio/agentfs-git-server`
    ([`examples/docker/git-server`](../examples/docker/git-server), mode
    `serve-homes`): nginx on HTTPS port 8443, agentfs's gate (`agentfs
    server-gate`) and `git http-backend`, as uid 33. The gate checks every
    repository at each start, the smallest first, removes the ref locks a
    stop left, and answers `503` for one until it is found whole: every object its
    refs reach is looked up, and each pack is read whole once. A check of 3 million objects takes about half a minute and
    0.8 GB of memory, and a clean-up that merges packs of 1.4 million
    objects together 0.7 GB: `server.resources` must hold either beside the pushes.
    Each repository has two locations: `/git/<install>/<id>.git` takes only
    the volume's writer logins, with no bound on a push, and
    `/inbox/<install>/<id>.git` only its producer logins, each push bounded
    by `server.producerMaxBytes` (64 MiB by default). It runs
    `server.cgiWorkers` git requests at once (16 by default, fcgiwrap's
    processes), of every volume together; more wait for a free one. Each
    running request is one git process, whose memory counts against
    `server.resources`. nginx waits up to an hour for a git process to
    answer (a pre-receive judges a whole push; a fetch of a long history
    packs for minutes), and passes on at once what git says while it packs,
    so a client that hangs up after minutes of silence keeps waiting. A
    fetch whose client is gone ends once git next writes to it, and a push
    whose client is gone runs to its end. nginx answers
    `/healthz` itself, the readiness and liveness probes' path, so a busy
    pool does not unready the one replica; when fcgiwrap or nginx exits, the
    container exits with it (`git-server: fcgiwrap exited (<code>); stopping
    nginx so the container restarts`) and the kubelet restarts it. Its system git config
    sets `core.fsync committed`, `core.sharedRepository group` and
    `core.logAllRefUpdates always` (the reflog names the login of each
    update), checks every pushed object with fsck (every message id ignored
    but `hasDotgit`), checks that a push is complete by comparing its trees
    with their parents' trees rather than by walking every file
    (`transfer.connectivityCheck auto`), so a push costs what it changes,
    asks for a clean-up after pushes that leave many loose objects or small
    packs, and runs five
    hooks: `pre-receive` (`agentfs server-hook pre-receive`), which judges each push whole by its login and
    the repository's role and refuses every deletion
    ([csi](csi.md#10-security)), `post-receive` (`agentfs server-hook
    post-receive`), which wakes the repository's held ref watches once git
    has moved its refs, `pre-auto-gc` (`agentfs server-hook
    pre-auto-gc`), which is that clean-up
    ([runbook](runbooks/home-server.md#the-servers-disk)), and
    `reference-transaction` and `receive-report` (`agentfs server-hook`),
    which sync the disk before a push's refs move and before the client hears
    that they did ([csi](csi.md#10-security)). A sync flushes the whole
    claim's disk, every volume's writes together, so a push waits longer on a
    slow one.
    The image takes the `agentfs` binary from the agentfs image named by
    its build argument `AGENTFS_IMAGE`, and builds its own `git` from source,
    the release in `examples/docker/git-server/git-release`, because Debian's
    has neither that check nor the one that asks for a clean-up.
  - `admin`, of the agentfs image (`agentfs-csi server-admin serve`), as uid
    65532: it creates repositories and holds their logins' hashes, on a unix
    socket that nginx serves at `/admin/v1/ensure`, `/admin/v1/commit` and
    `/admin/v1/revoke` to the install login. It also serves each
    repository's [ref watch](remotes.md#ref-watch), which nginx proxies at
    `/watch/git/<install>/<id>.git` to the volume's writers and
    `/watch/inbox/<install>/<id>.git` to its producers, checked against the
    same login files as `/git/` and `/inbox/`: a request is held there, up
    to 240 s, until the `post-receive` hook's notice says the refs moved, so
    a held watch takes no git process. At most 1,024 are held at once, 4 per
    login and 16 per repository (nginx's `limit_conn`); one more is answered
    `503`. A repository whose claim carries
    `agentfs.mcurcio.github.io/live-patches: "true"` holds
    `agentfs.livePatches = true` in its config, written at CreateVolume's
    ensure, and its `pre-receive` admits a live patch from its producers
    ([patches](patches.md#live-patches)); every other refuses one.
  The Service serves it at
  `https://agentfs-git-server.<namespace>.svc:<server.service.port>` (port
  8443 by default). It does not answer plain HTTP.
- **Keeping the git server on its release.** A change of either image
  restarts the pod, and it opens no repository until it has read it whole:
  minutes for a large one, while saves wait on their nodes. To upgrade the
  driver alone, name the release the server runs now, in both places:

  ```yaml
  server:
    image: { tag: <release>, digest: <its digest, if you pin one> }
    agentfsImage: { tag: <release>, digest: <its digest, if you pin one> }
  ```

  The upgrade then leaves the pod running, unless `image.repository`,
  `image.pullPolicy`, a setting of `server` or the chart's template of the pod
  changes. The chart refuses the server's two images on different releases.
  The cost: a kept server gets none of its fixes either. CI does not run a
  driver against an older server, so keep it only over releases that change
  nothing the two say to each other, and move it at a time of your choosing.
- **Where the history lives.** On the claim `repos-agentfs-git-server-0`,
  of `server.storage.storageClassName` (empty: the cluster default) with
  `server.storage.size` and `server.storage.accessModes`. It needs network
  storage (NFS 4.0, iSCSI), never node-local and never an agentfs class: a
  drain of its node must reschedule it, and every volume's drain waits until
  it serves again ([csi](csi.md#15-remote-backed-volumes)). The claim template
  is fixed at install, since a StatefulSet's cannot change, and `helm
  uninstall` keeps the claim, its repositories and logins.
  `AgentfsGitServerDiskLow` warns when its free space stays under a tenth
  ([runbook](runbooks/home-server.md#the-servers-disk)).
- **TLS**, from one of three sources:
  - the default: `setup` makes a CA, signs the server's certificate for the
    Service's names and `server.tls.extraNames`, and drops the CA's key. It
    makes a new one only when the names change.
  - `server.tls.existingSecret`: a Secret with `tls.crt` and `tls.key`,
    reloaded by nginx when it changes. The nodes then trust the ConfigMap
    `homeServer.caConfigMap`, which you create with the issuing CA as `ca.crt`.
  - `server.tls.certManager.issuerRef`: the chart adds a cert-manager
    `Certificate` into the Secret `agentfs-git-server-tls`. cert-manager is
    never required. Use a CA `Issuer`: a self-signed one changes the trust
    anchor at every renewal. As with `existingSecret`, the CA ConfigMap is
    yours.
- **Logins, made at run time.** Nothing is made by Helm's `lookup`, so `helm
  template` and GitOps render the same objects every time. The install's
  name, `server.install` (default `local`), is in every name on the server.
  The install login may only ensure repositories of its install with the
  hashes of new logins, and revoke their logins; it never reads a login.
  Each volume's logins, a writer and a producer, random, reach its one
  repository and live in two Secrets written by the node plugin at
  CreateVolume ([csi](csi.md#15-remote-backed-volumes)): the writer's in
  `agentfs-home-<pv>`, the producer's in `agentfs-producer-<pv>`, so a
  producer's account can be granted `get` on its one Secret by
  `resourceNames` without the writer login. The server holds only their
  hashes. Logins are rotated by generation
  ([runbook](runbooks/home-server.md#rotating-a-volumes-login)). An
  admission policy lets the node plugin create only Secrets of those names,
  and the server only its two objects.
- **Network.** `server.networkPolicy.enabled` (on by default) adds a
  NetworkPolicy that admits connections to the server's pod only from the
  chart's node plugin and hosts pods, on its HTTPS port. It holds only on a CNI that
  enforces NetworkPolicy ([csi](csi.md#10-security)).
- **Another cluster** names this server with `homeServer.url` (its
  `extraNames` must cover the name) and copies the CA ConfigMap. Its install
  login comes from `agentfs-csi server-admin install add <name>` on this
  server ([runbook](runbooks/home-server.md#adding-an-install)), stored as the
  Secret `agentfs-git-server-install` in its namespace. Its nodes reach the
  server only once they are in `server.networkPolicy.extraPeers` here, as an
  `ipBlock` of the addresses they arrive from or a `namespaceSelector` and
  `podSelector`.

Nodes already running when `homeServer` is first set reach the server once
they switch to the changed DaemonSets (`OnDelete`, above).

What it does not do: there is one replica. If its node is lost and its claim
is on that node's disk, every volume homed on it stops until the node
returns. It bounds no writer's push, so a workload can fill its disk. Pull
requests and the like come from adding another remote, such as GitHub, to
the class's `mirrors`.

## 3. Values

Every value is in the charts' READMEs, generated from `values.yaml` by
helm-docs: [agentfs-csi](../charts/agentfs-csi/README.md),
[agentfs-remote](../charts/agentfs-remote/README.md) and
[agentfs-sidecar](../charts/agentfs-sidecar/README.md). Each chart has a
`values.schema.json`, so an unknown key or a wrong type fails the install.

The defaults are those of `deploy/`, with these differences:

| Value | Default | Why |
|---|---|---|
| `image.tag` (CSI) | the chart's appVersion | a release's chart pins the images of its own version, a main preview's those of its commit (§7); in the repository it is the version, `0.1.0`, never a moving tag (a repository test checks it) |
| `image.tag` (sidecar) | none, required | the library cannot know its consumer's release, so it refuses to render without a tag or digest |
| `storageClasses` | none | they belong to the workloads' operator; `deploy/csi/example` has two |

StorageClass `parameters` are passed to the driver as written
([configuration.md](configuration.md#the-csi-driver-agentfs-csi)): new
driver parameters need no chart change, and a parameter the driver
refuses (`startFrom`, `onDelete: delete`) fails at CreateVolume, not at
install. `reclaimPolicy` is always `Delete` (the schema allows nothing
else, and the class admission policy refuses any other class of the
driver): DeleteVolume must run, to drain and keep a volume and to end a
fork claim's fork. `classAdmission.enabled` (on by default) installs that
policy, `agentfs-class`; with it off a class with `Retain` loses nothing,
but its PVs stay `Released` for ever and fork claims never end.

`remoteClass.enabled=true` adds the shared class, `remoteClass.name`
(`agentfs-remote` by default): every namespace's claims are remote-backed
on the git server (`homeRemote: agentfs-server`, with its four secret
parameters, so the `agentfs-home-class` policy admits it), and each is
mirrored to the remote named after its claim's namespace
(`mirrors: "{pvcNamespace}"`, csi.md §5), the remote object
`agentfs-remote-<namespace>` ([Remotes](#remotes)). `remoteClass.patchRemote`
reads the patch queue from the home (the default), from that remote
(`mirror`) or nowhere (`none`); `remoteClass.volumeName` is the class's
`volumeName`. The chart refuses the class without a git server
(`server.enabled` or `homeServer.url`) and under the name of a class of
`storageClasses`. A claim from a namespace with no remote of its own is
refused at CreateVolume, and nothing is made. A class's parameters cannot
change: an upgrade that changes `remoteClass.patchRemote` or
`remoteClass.volumeName` fails, naming the class and its `parameters`.
Give the class a new name in the same upgrade and keep the old one, as the
runbook's
[Changing the shared class](runbooks/remote-objects.md#changing-the-shared-class)
says.

`alerts.enabled=true` installs the example alert rules of
[`deploy/alerts`](../deploy/alerts) as a Prometheus Operator
`PrometheusRule` in the release namespace, with `alerts.labels` for your
Prometheus's `ruleSelector` (deployment.md "Alerts"). It is off by
default and needs the PrometheusRule CRD. The chart reads
`deploy/alerts/agentfs.rules.yml` through a symlink
(`charts/agentfs-csi/files/`), so the rules have one home. Promote the
`agentfs.volume` resource attribute in Prometheus: under the CSI driver
the volumes on a node share one `instance` (deployment.md "Names and
labels").

`sidecars.provisioner.extraArgs` passes flags to each node's
csi-provisioner (`--retry-interval-max=20s` retries a refused
DeleteVolume sooner), and `node.extraArgs` to `agentfs-csi`
(`--backoff-max`).

## 4. The sidecar helpers

`agentfs-sidecar` is a library chart: it renders nothing by itself. A
workload's chart depends on it under an alias and includes its helpers
where the pod needs them:

```yaml
# Chart.yaml
dependencies:
  - name: agentfs-sidecar
    version: <version>
    repository: oci://ghcr.io/mcurcio/charts
    alias: agentfs
```

```yaml
# values.yaml
agentfs:
  image: { tag: <40-char commit> }
  volume: my-workload
  config:
    settings: |
      [remote "origin"]
      	url = https://git.example.com/acme/agent-history.git
      	agentfsCredentials = /run/secrets/agentfs/origin
```

```yaml
# templates/deployment.yaml (the pod spec)
    metadata:
      annotations:
        {{- include "agentfs-sidecar.podAnnotations" .Values.agentfs | nindent 8 }}
    spec:
      terminationGracePeriodSeconds: 60
      initContainers:
        {{- include "agentfs-sidecar.initContainers" .Values.agentfs | nindent 8 }}
      containers:
        - name: workload
          volumeMounts:
            {{- include "agentfs-sidecar.workspaceMount" .Values.agentfs | nindent 12 }}
      volumes:
        {{- include "agentfs-sidecar.volumes" .Values.agentfs | nindent 8 }}
```

plus `agentfs-sidecar.configMap`, `.secret` and `.claim` for the objects
they mount. The workload uses `/agentfs/workspace`. The sidecar runs the
tree engine ([trees](trees.md)): `config.settings` is the operator
settings include: its remotes are pushed to, and its keys not built yet
(push alarms, LFS) are logged and alarmed, and `config.exclude` and `config.attributes` are
mounted as `history.git/info/exclude` and `info/attributes`. `owner`
(`UID:GID`) records a new volume's root as a non-root workload's. What the
pod itself must do (one pod at a time on the claim, a grace period long
enough for the drain) is in deployment.md §3;
[`deploy/examples/helm-sidecar`](../deploy/examples/helm-sidecar) is a
complete chart, with the settings and rules kept as files of the chart.

Helm checks the library's values against its `values.schema.json` under
the alias's key.

## 5. deploy/ and the charts

`deploy/` stays the kustomize source, and
[`ci/helm-equivalence.sh`](../ci/helm-equivalence.sh) checks that the
charts render the same objects:

- `charts/agentfs-csi` with [`ci/helm/deploy-csi-values.yaml`](../ci/helm/deploy-csi-values.yaml),
  beside `charts/agentfs-remote` with
  [`ci/helm/remote-origin-values.yaml`](../ci/helm/remote-origin-values.yaml)
  (the remote `origin` of `deploy/csi/remote-origin.yaml`),
  equals `kubectl kustomize deploy/csi`
  plus the StorageClasses of `deploy/csi/example`;
- `deploy/examples/helm-sidecar` equals `kubectl kustomize deploy/sidecar`;
- `charts/agentfs-csi` with `alerts.enabled=true` renders
  `deploy/alerts/prometheusrule.yaml` (in the release namespace).

The git server (`server.enabled`, §2) is the chart's alone: `deploy/csi`
has no kustomize equivalent, and the comparison renders it off. Its
admission policies (`home-admission.yaml`) are always on, in both. A
kustomize user runs the image from
[`examples/docker/git-server`](../examples/docker/git-server) with
their own manifests: the published `ghcr.io/mcurcio/agentfs-git-server`
of the release their agentfs image is, or one built with
`--build-arg AGENTFS_IMAGE=` naming that agentfs image
([docker.md](docker.md#4-docker-compose)).

The comparison ([`ci/helm-equivalence.py`](../ci/helm-equivalence.py))
is object by object and field by field. It ignores only what Helm adds on its own: the release's Namespace object, Helm's standard labels, `checksum/`
annotations, Helm's own `helm.sh/resource-policy` (the remote chart keeps its grant on uninstall; kubectl ignores the annotation), and kustomize's hash suffix on the sidecar's ConfigMap. A
change to either side without the other fails the lint job with a diff.

Run it locally with helm, kubectl and python3 with PyYAML:

```sh
ci/helm-equivalence.sh
helm-docs --chart-search-root charts   # after changing values.yaml
```

## 6. How it is tested

The `helm` workflow ([`.github/workflows/helm.yml`](../.github/workflows/helm.yml)),
on every push and pull request:

- **lint:** `helm lint --strict` of the charts and the example (the
  remote chart with each of its `ci/*-values.yaml`), `ct lint`
  (chart-testing, [`ci/ct.yaml`](../ci/ct.yaml): Chart.yaml schema,
  yamllint, the values in each chart's `ci/`), the READMEs current
  with helm-docs ([`ci/install-helm-docs.sh`](../ci/install-helm-docs.sh)),
  §5's equivalence, and:
  - [`ci/helm-refusals.sh`](../ci/helm-refusals.sh): the remote chart
    refuses to render a remote the driver refuses (a `claimNamespaces`
    with `*` beside other names, or empty beside a `name` that is no
    namespace's, no `url`, a file key,
    `agentfsSshAgent`, `agentfsRootBranch` or an `agentfsFiles...` key in `config` in any letter
    case, a files branch without its claim, branch or folder, the name `agentfs-server`, a name no Secret can carry), a
    credential file beside the GitHub App token, an App without its ids
    or key, null `permissions`, a `refreshInterval` of 0 or of an hour or
    more, naming why, and admits the namespace named `name` alone when
    `claimNamespaces` is empty; the CSI chart refuses its shared class
    without a git server, under a name of `storageClasses`, or with a
    `volumeName` lacking `{pvName}` or an unknown `patchRemote`;
  - [`ci/helm-remote-chart.sh`](../ci/helm-remote-chart.sh): every mode of
    the remote chart rendered and checked object by object
    ([`ci/helm-remote-chart.py`](../ci/helm-remote-chart.py)): the plain
    Secret's data and its grant alone, kept on uninstall; a namespace's
    remote admitting that namespace alone; the CSI chart's shared class
    with each patch remote and the server's four secret parameters; with the
    App token, no Secret of the chart's, the generator's fields (empty
    `permissions` giving contents write, the user's own alone), the
    ExternalSecret's target the remote object, its template's data the
    plain Secret's plus the token's line, a `{{` of the remote's own text
    escaped. Then kubeconform validates every render strictly against the
    Kubernetes API's schemas (yannh/kubernetes-json-schema at a fixed
    commit, for ci/install-kind.sh's Kubernetes) and ESO's CRDs, each
    pinned with its SHA-256 in
    [`ci/install-kubeconform.sh`](../ci/install-kubeconform.sh); a kind
    with no pinned schema fails.
- **e2e (CSI chart on kind):** the image built as image.yml builds it,
  a kind cluster, then `ct install` of `charts/agentfs-csi`
  ([`ci/helm-csi-install.sh`](../ci/helm-csi-install.sh)) with the image
  and the remote `origin` e2e-csi's class mirrors to, and the release kept; then
  [`ci/e2e-csi.sh`](../ci/e2e-csi.sh) with `CSI_INSTALL=chart` runs every
  e2e-csi check against the chart-installed driver (csi.md §13: RBAC,
  a restricted writer on a view of its volume's host, a second pod
  refused, crashes and recovery, refusals, teardown keeping the
  volume). The sidecar example then passes
  server-side validation (`kubectl apply --dry-run=server`).
- **e2e (chart upgrade):**
  [`ci/e2e-helm-upgrade.sh`](../ci/e2e-helm-upgrade.sh) installs the CSI and
  remote charts of the commit before on a kind cluster, with a class of each
  kind and the shared class as it is by default ([`ci/helm/upgrade-csi-values.yaml`](../ci/helm/upgrade-csi-values.yaml)),
  and upgrades them to this one's: nothing is refused, and every
  StorageClass, CSIDriver, StatefulSet and claim is still the same object. A
  changed class parameter is refused, and the runbook's way to change one
  works. A git server kept on its release keeps its pod while the
  driver's image changes. On main the commit before is the last one this workflow passed at.
  No agentfs pod runs in it.
- **e2e (the remote chart)**, in the f8 workflow:
  [`ci/e2e-csi-remotes.sh`](../ci/e2e-csi-remotes.sh) installs each remote
  it adds as a release of `charts/agentfs-remote` and proves a volume
  through it: a claim's writes reach the remote's repository, a
  credential rotated by `helm upgrade` reaches the next push, and an
  object or grant deleted out of band is made again by the next upgrade
  ([csi.md](csi.md#13-how-it-is-tested)). Then the GitHub App token on a
  running ESO 3.0.0 (its chart by SHA-256, its image by digest, both in
  `ci/lib.sh`), trusting the runner's CA, its generator's `url` a fake
  GitHub API on the runner's git server that answers
  `POST /app/installations/<id>/access_tokens` with the git login's
  password: a plain release upgraded to the App token serves the next
  write, the Secret's owner the ExternalSecret; a token rotated at the API
  (and the login with it) reaches the next push through ESO's refresh,
  with no restart; and `helm uninstall` keeps the grant, so a new host
  start reads the Secret gone, removes the node's copy and leaves the
  mirror out as `missing`. The remote chart also installs
  the remotes of `ci/e2e-csi-move.sh`, `ci/e2e-csi-home.sh`,
  `ci/e2e-csi-node-death.sh` and `ci/e2e-chart-server.sh`.
- **e2e (CSI move between nodes)**, in the f8 workflow: `helm install` of
  `charts/agentfs-csi` from this tree on a two-worker kind cluster, with
  values the script writes, and
  [`ci/e2e-csi-move.sh`](../ci/e2e-csi-move.sh): a volume recorded on its
  node only, `startFrom` refused, the deleted claim's directory kept
  (csi.md §13).
- **e2e (CSI volume on a disk of its own)**, in the f8 workflow: `helm
  install` with `disks.enabled` on a two-worker kind cluster, and
  [`ci/e2e-csi-disk.sh`](../ci/e2e-csi-disk.sh) (csi.md §13), once with no
  remote and once with two that never answer.
- **e2e (the chart's git server)**, in the f8 workflow: `helm lint
  --strict` and rendering checks with
  [`charts/agentfs-csi/ci/server.yaml`](../charts/agentfs-csi/ci/server.yaml)
  (not named `*-values.yaml`, so `ct install` above does not take it),
  then `helm install` on one kind node and
  [`ci/e2e-chart-server.sh`](../ci/e2e-chart-server.sh): no node plugin
  container mounts a login and the server's token reaches its setup alone;
  plain HTTP and the system's CAs are refused and the published CA works;
  each claim gets a repository and a Secret whose login reaches only its
  repository; the install login reads no repository, gets no login of a
  born one and creates under no other install; the hook refuses a
  non-fast-forward root, a deletion, an inbox ref and other prefixes; a pod
  moves; a deleted claim's volume is attached again by
  [home-server.md](runbooks/home-server.md)'s blocks as written; a rotated
  login and a new certificate are taken; the shared class (`remoteClass`)
  mirrors a claim to its namespace's remote, a release of the remote chart
  on the runner's git server, refuses a claim of a namespace with no remote
  until one is installed, and keeps each namespace's volume out of the
  other's repository; admission refuses a class without its secret
  parameters, admits the shared class, and refuses any other Secret from
  the node plugin; a
  second install (`install add`) reaches nothing of the first's; and, under
  the NetworkPolicy kindnet enforces, a pod outside the chart cannot
  connect to the server until its namespace is in
  `server.networkPolicy.extraPeers`.
- **git server image**, in the image workflow: the image is built, then
  takes a push and refuses a wrong password in its `serve` mode, run as
  uid 33 with a read-only root filesystem. Then `serve-homes` runs on ext4
  and on XFS and its disk is copied at the moment a push, a ref list or the
  ref watch has named a save ([`ci/e2e-server-power-cut.sh`](../ci/e2e-server-power-cut.sh)):
  the copy holds the save whole, 12 times of 12 each, and without the syncs
  it does not.

Not tested: the forks e2e (`ci/e2e-csi-forks.sh`) against the chart,
volumes in use across a `helm upgrade` between chart versions (the chart
upgrade's objects are, and `ci/e2e-csi-upgrade.sh` switches a node with
`deploy/csi`), an upgrade that skips releases, one with `remoteClass.patchRemote` or
`remoteClass.volumeName` set, the `PrometheusRule` against a
cluster with its CRD (kind has none; only its equivalence and the alerts
workflow's checks of the rules), the sidecar chart on a cluster
(only its equivalence with `deploy/sidecar`, which image.yml's e2e-kind
runs), installing from the published OCI artifacts, the git server's
cert-manager and `existingSecret` certificates on a cluster (rendered only),
an install in another cluster reaching the server, the remote chart's
GitHub App token against GitHub itself (a fake API mints it in CI; ESO's
signature of its JWT is not checked), switching a remote from the App
token back to a plain Secret (the runbook's steps), and a claim of the
remote chart's StorageClass (the class is admitted on a cluster, but no
volume is made on it).

## 7. Publishing

The `charts-publish` workflow
([`.github/workflows/charts-publish.yml`](../.github/workflows/charts-publish.yml))
packages the three charts and pushes them (`agentfs-csi` and
`agentfs-remote` each with `charts/agentfs-common` bundled inside) with the workflow's `GITHUB_TOKEN`
(`packages: write`) to `oci://ghcr.io/mcurcio/charts`, for a push to `main`
or a `v*` tag:

| Push | Chart version | `agentfs-csi` appVersion | Images image.yml publishes |
|---|---|---|---|
| `main` | `<Chart.yaml version>-main.<image.yml's run number>` | the commit | `:<commit>` and `:latest` |
| tag `vX.Y.Z` | `X.Y.Z` | `X.Y.Z` | `:<commit>` and `:X.Y.Z` |

The appVersion is the default tag of both images the CSI chart runs,
`ghcr.io/mcurcio/agentfs` and `ghcr.io/mcurcio/agentfs-git-server`, which
image.yml publishes from the same push once its own tests pass. A release
chart pins its images by its version. A main preview keeps the commit,
which both workflows know; its run number is image.yml's run for that
commit.

GitHub starts `charts-publish` when the helm or the image workflow of a
push completes (its `workflow_run` event). The run started by the first to
end finds the other still running and publishes nothing. The run started
by the second publishes if the helm workflow (lint and e2e, §6) passed and
both images exist under the appVersion; otherwise it publishes nothing. It
does not wait on image.yml's conclusion, which can be a failure of a job
the images do not depend on; a cancelled run, superseded by a newer push,
publishes nothing.

A version is released only when its run's summary says
`<version> published`, listing the three charts with their digests.
Until then a version may be partly in the registry; nothing announces it.
The run packages each chart once and `helm push`es it to a registry it
starts on the runner (`crane registry serve`), then copies each chart from
there to GHCR with `crane copy`, in the order `agentfs-sidecar`,
`agentfs-remote`, `agentfs-csi`. `agentfs-csi` and `agentfs-remote` are
installed at one version (§2), so for a version this workflow publishes,
once `agentfs-csi` is there, the other two are already there. That holds
only for versions published in this order: `0.1.0-main.1958`, published by
an earlier copy of the workflow, stays partial. Before each copy the chart
is looked up: a chart already at the version is kept, with its digest, and
not copied again, so re-running a run that failed part way finishes it. A
re-run uses the workflow file of the original run, not main's current one,
which is why a re-run cannot heal `0.1.0-main.1958`. The lookup
counts a chart as missing only when GHCR says the tag is unknown
(`MANIFEST_UNKNOWN`, or a 404 without a code), or that the repository is
new (`NAME_UNKNOWN` for the tag and for the repository's tag list alike).
Any other answer, a timeout among them, is asked again after 2, 4 and 8
seconds, and if it persists the run fails without copying, since a copy on
an unknown answer could move a published version to a new digest. A copy
that fails with a 5xx (with or without a registry error body, which names
`UNKNOWN` or `UNAVAILABLE`), `BLOB_UNKNOWN`, `BLOB_UPLOAD_INVALID`, a rate
limit or a timeout is tried again, four attempts in all, 4, 8 and 16
seconds apart (crane also retries a 5xx or a 429 itself); copying the same
bytes again cannot move the tag. Any other failure, such as `DENIED`,
fails the run at once with crane's error in its log, and the charts after
it are not copied. Each crane call is cut off after 60 seconds, and the
step stops retrying at a 20-minute deadline, so a slow GHCR fails the run
with an error inside the job's 25 minutes rather than having it cancelled. Each copy must then resolve, by its tag,
to the digest copied within 60 seconds before the next chart starts; once
all three are in place, each is looked up again at the digest the run
copied or kept, and only then is the summary written.

Why the charts are staged and copied: helm 3.22.1's `helm push` (oras-go
2.6.2) puts the manifest by digest and then reads it back by digest to
tag it. GHCR can answer "not found" for a manifest it has just accepted,
so the read fails (`failed to perform "Tag" on destination`), the tag is
never written and the manifest stays untagged. The fix,
[oras-go#1946](https://github.com/oras-project/oras-go/pull/1946), is in
no helm release yet. A runner-local registry has no such lag, and
`crane copy` writes the manifest to GHCR with one put by tag and never
reads it back. crane is go-containerregistry's registry client, installed
from its release archive pinned by version and SHA-256 in the workflow;
it is used here, in CI, only. Retrying `helm push` would still depend on
the race; `oras cp` is the same oras-go code. Once a helm release vendors
the fix, the staging registry and crane can be dropped and `helm push`
can push to GHCR again.

A tag push is told from a branch named like a tag by the tag existing at
the commit. GitHub runs a `workflow_run` workflow from the default
branch's copy of its file, so a change to it takes effect once it is on
`main`, and no pull request runs it. A digest (`image.digest`,
`server.image.digest`) stays optional: it pins an image's content as well
as its tag. Nothing here creates tags.

```sh
helm show values oci://ghcr.io/mcurcio/charts/agentfs-csi --version <version>
```

## 8. Limitations

- One driver per cluster (§2); a second release fails on the cluster-wide
  objects.
- The chart does not create its namespace (§2).
- A new GHCR package can start private: check its visibility in the
  package settings after the first publish.
