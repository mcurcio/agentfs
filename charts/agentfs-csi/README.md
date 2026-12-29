# agentfs-csi

The agentfs CSI driver: volumes whose every change is recorded in git history the workload cannot see.

Generated from `values.yaml` by [helm-docs](https://github.com/norwoodj/helm-docs)
(`helm-docs --chart-search-root charts`); CI fails when it is stale. How to
install and run it is in [docs/helm.md](../../docs/helm.md); the driver
itself in [docs/csi.md](../../docs/csi.md).

```sh
kubectl create namespace agentfs-csi
kubectl label namespace agentfs-csi pod-security.kubernetes.io/enforce=privileged
helm install agentfs-csi oci://ghcr.io/mcurcio/charts/agentfs-csi \
  --namespace agentfs-csi --version <version>
# Each remote, once: its remote object and grant (charts/agentfs-remote).
helm install agentfs-remote-origin oci://ghcr.io/mcurcio/charts/agentfs-remote \
  --namespace agentfs-csi --version <version> \
  --set name=origin \
  --set config.url=https://git.example.com/example/agent-history.git \
  --set 'claimNamespaces={agents}' \
  --set-file files.agentfsCredentials=origin-credentials
```

**Breaking in this release:** a remote is its own Secret,
`agentfs-remote-<name>`, with a grant for the node plugin, installed by
[`agentfs-remote`](../agentfs-remote/README.md) once per remote or made out of
band; the values `credentials.*` and `remotes` are gone, and so are the
ConfigMap `agentfs-csi-remotes`, the Secret `agentfs-csi-credentials` and the
flag `--remotes-dir` ([upgrading](../../docs/runbooks/upgrading-the-csi-driver.md#to-remote-objects)).

## Requirements

Kubernetes: `>=1.30.0-0`

| Repository | Name | Version |
|------------|------|---------|
| file://../agentfs-common | agentfs-common | 0.1.0 |

## Values

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| alerts.enabled | bool | `false` | Install the example alert rules of deploy/alerts as a Prometheus Operator PrometheusRule (docs/deployment.md "Alerts"). Needs its CRD. |
| alerts.labels | object | `{}` | More labels on the PrometheusRule, for your Prometheus's ruleSelector (kube-prometheus-stack selects `release: <its release>`). |
| basePath.path | string | `"/var/lib/agentfs-csi/volumes"` | Where each node keeps its volumes (`--base-path`): a hostPath directory on the node's own disk, ideally a disk of its own, since a full disk makes the kubelet evict every pod on the node. A network filesystem is refused (docs/csi.md). |
| claimAdmission.enabled | bool | `true` | Install the ValidatingAdmissionPolicy `agentfs-claim-settings`. A claim's `agentfs.mcurcio.github.io/` annotations `exclude`, `attributes` and `sqlite` may be edited and added after it is made, for its pod's next start, never removed; any other, `live-patches` among them, stays as it was made (docs/csi.md "Claim settings"). Off: a removed annotation leaves what the claim said at its creation in force, and a changed `live-patches` changes nothing. |
| classAdmission.enabled | bool | `true` | Install the ValidatingAdmissionPolicy `agentfs-class`, which refuses any StorageClass of the driver whose reclaim policy is not Delete, so DeleteVolume always runs: it keeps a claim's volume on its node and ends a fork claim's fork (docs/csi.md). Off: a class with Retain loses nothing, but its PVs stay Released for ever. |
| controller.affinity | object | `{"podAntiAffinity":{"preferredDuringSchedulingIgnoredDuringExecution":[{"podAffinityTerm":{"labelSelector":{"matchLabels":{"app.kubernetes.io/name":"agentfs-csi-controller"}},"topologyKey":"kubernetes.io/hostname"},"weight":100}]}}` | The controller's affinity: by default its replicas prefer different nodes, so a drain of one node leaves an attacher running. |
| controller.nodeSelector | object | `{}` | The controller's node selector. |
| controller.podAnnotations | object | `{}` | Annotations on the controller's pods. |
| controller.priorityClassName | string | `"system-cluster-critical"` | Its priority class; while no controller runs, no new pod of the driver's volumes starts. |
| controller.replicas | int | `2` | Its replicas; one attacher acts at a time (leader election), and a disruption budget lets a drain evict one at a time, so a drain of the leader's node hands the lease to another replica. |
| controller.resources | object | `{}` | The agentfs-csi container's resources. |
| controller.tolerations | list | `[]` | The controller's tolerations. |
| disks.enabled | bool | `false` | Give the driver what such volumes need: the namespace of the disks' claims and of the pods that keep them mounted, and its rights there. Off, the chart refuses such a class. Never turn it off while a pod uses such a volume: its helper, in that namespace, could then not be ended. |
| disks.namespace | string | `"agentfs-disks"` | That namespace, made by the chart and kept when it is uninstalled. The disks are found by it: never change it once there are any. It holds nothing else, and only cluster administrators use it: whoever may make pods there can use every disk. |
| homeServer.caConfigMap | string | `"agentfs-git-server-ca"` | The ConfigMap (key `ca.crt`) in this namespace the nodes check the server's certificate against. With the default certificate the server's setup publishes `agentfs-git-server-ca`; with `server.tls.existingSecret` or cert-manager, the operator keeps it (or trust-manager's Bundle does). |
| homeServer.url | string | `""` | The server's URL, `https://host:port`. Empty: the chart's own server (`https://agentfs-git-server.<namespace>.svc:<server.service.port>`) when server.enabled, else none. Another install's server is named here, with its install login in the Secret `agentfs-git-server-install` and its CA in the ConfigMap `homeServer.caConfigMap` (docs/runbooks/home-server.md). |
| hosts.env | list | `[{"name":"OTEL_SDK_DISABLED","value":"true"}]` | Environment of the host keeper, inherited by every volume's `agentfs host`: the `OTEL_*` variables (docs/telemetry.md), which export the `agentfs.not_built` gauge. Point `OTEL_EXPORTER_OTLP_ENDPOINT` at your collector to turn telemetry on. |
| hosts.podAnnotations | object | `{}` | Annotations on the hosts pods. |
| hosts.priorityClassName | string | `"system-node-critical"` | The hosts pod's priority class. |
| hosts.resources | object | `{}` | The host keeper's container resources, one bound for every volume's `agentfs host` on the node together. Empty: no limit. A memory limit keeps a runaway host from starving its node, but its out-of-memory kill stops every host of the node at once; set it well above the node's hosts together. |
| hosts.terminationGracePeriodSeconds | int | `60` | A stopping keeper sends SIGTERM to each host: the hosts drain, making their last commits, and exit within this grace. |
| image.digest | string | `""` | A digest (`sha256:...`), optional; when set, it pins the image's content too, whatever its tag. |
| image.pullPolicy | string | `""` | The pull policy; empty leaves the Kubernetes default. |
| image.repository | string | `"ghcr.io/mcurcio/agentfs"` | The agentfs image: `agentfs-csi` and the `agentfs` it starts. |
| image.tag | string | `""` | Its tag; empty means the chart's appVersion: a release's version (`X.Y.Z`), or a main preview's commit id. |
| imagePullSecrets | list | `[]` | Pull secrets for every image, as `[{name: ...}]`. |
| kubeletDir | string | `"/var/lib/kubelet"` | The kubelet's directory on the nodes. Some distributions move it (k0s: `/var/lib/k0s/kubelet`). |
| node.affinity | object | `{}` | The affinity of the node plugin and the hosts pod. |
| node.env | list | `[{"name":"OTEL_SDK_DISABLED","value":"true"}]` | Environment of the node plugin and its `agentfs init` children; the hosts take theirs from `hosts.env`. |
| node.extraArgs | list | `[]` | More `agentfs-csi` flags (docs/configuration.md), e.g. `--backoff-max=30s`. |
| node.nodeSelector | object | `{}` | The node selector of the node plugin and the hosts pod: the two run on the same nodes. |
| node.podAnnotations | object | `{}` | Annotations on the node plugin's pods. |
| node.priorityClassName | string | `"system-node-critical"` | The node plugin's priority class. |
| node.resources | object | `{}` | The agentfs-csi container's resources. The hosts run in the hosts pod, outside these limits. |
| node.stateDir | string | `"/var/lib/agentfs-csi/node"` | Where the node keeps its published records (`--node-state`); must survive plugin restarts. |
| node.terminationGracePeriodSeconds | int | `30` | A stopping plugin stops no host: it ends its connections to them. |
| node.tolerations | list | `[{"operator":"Exists"}]` | The node plugin and the hosts pod run on every node by default. |
| remoteClass.annotations | object | `{}` | Annotations on the class. |
| remoteClass.enabled | bool | `false` | Make the shared class. It needs the chart's git server (`server.enabled`) or another one (`homeServer.url`); the chart adds the four secret parameters the server needs. |
| remoteClass.name | string | `"agentfs-remote"` | The class's name. |
| remoteClass.patchRemote | string | `"home"` | Where each volume's patch queue is read from: `home` (the git server), `mirror` (the namespace's remote) or `none`. |
| remoteClass.volumeName | string | `""` | The agentfs volume name's template over `{pvcNamespace}`, `{pvcName}` and `{pvName}`, containing `{pvName}`; empty: the driver's default. |
| server.affinity | object | `{}` | The server's affinity. |
| server.agentfsImage.digest | string | `""` | That tag's digest (`sha256:...`), optional. |
| server.agentfsImage.tag | string | `""` | Empty: the driver's image. Else a release, the same as `server.image.tag`. |
| server.cgiWorkers | int | `16` | How many git requests the server runs at once, of every volume together (fcgiwrap's processes); more wait for a free one. Each running request is one git process: its memory counts against `server.resources`. |
| server.enabled | bool | `false` | Run the chart's git server. Off by default. |
| server.image.digest | string | `""` | A digest (`sha256:...`), optional; when set, it pins the image's content too. |
| server.image.pullPolicy | string | `""` | The pull policy; empty leaves the Kubernetes default. |
| server.image.repository | string | `"ghcr.io/mcurcio/agentfs-git-server"` | The server's image (examples/docker/git-server). |
| server.image.tag | string | `""` | Empty: the chart's appVersion, as `image.tag`. |
| server.install | string | `"local"` | This install's name on the server: its install login's username, a DNS label unique on the server. Every repository of this install is `<install>/<id>.git`. |
| server.networkPolicy.enabled | bool | `true` | A NetworkPolicy admitting traffic to the server's pod only from this chart's node plugin and hosts pods (the only ones that reach it), on its HTTPS port. It holds only on a CNI that enforces NetworkPolicy. |
| server.networkPolicy.extraPeers | list | `[]` | More peers admitted to the server's HTTPS port, each a NetworkPolicyPeer (`ipBlock`, `namespaceSelector`, `podSelector`): the nodes or pods of another cluster or install that reach this server. |
| server.nodeSelector | object | `{}` | The server's node selector. |
| server.podAnnotations | object | `{}` | Annotations on the server's pod. |
| server.producerMaxBytes | int | `67108864` | The largest push a producer may send to a volume's inbox (`/inbox/<install>/<id>.git`), in bytes: nginx's `client_max_body_size` and git's `receive.maxInputSize` there. A volume's own writer has no bound. |
| server.resources | object | `{}` | The server container's resources. |
| server.service.port | int | `8443` | The Service's port (HTTPS). |
| server.storage.accessModes | list | `["ReadWriteOnce"]` | The claim's access modes; one pod uses it. |
| server.storage.size | string | `"10Gi"` | The claim's size. Fixed at install: a StatefulSet's claim template cannot change. |
| server.storage.storageClassName | string | `""` | StorageClass of the server's claim. Empty: the cluster default. As the home of remote-backed volumes it needs network storage (NFS 4.0, iSCSI), never node-local and never an agentfs class, so that a drain of its node reschedules it. |
| server.tls.certManager.issuerRef | object | `{}` | A cert-manager issuer (`name`, `kind`, `group`) that signs the server's certificate (a `Certificate` into the Secret `agentfs-git-server-tls`). Optional: the chart never needs cert-manager. A namespaced CA Issuer is recommended; a SelfSigned one changes the trust anchor at every renewal. |
| server.tls.existingSecret | string | `""` | An existing Secret (`tls.crt`, `tls.key`) the server serves, reloaded when it changes. Empty: the default certificate, made by the server's setup and signed by a CA whose key is not kept. |
| server.tls.extraNames | list | `[]` | More DNS names for the server's certificate, beside the Service's: the names another cluster reaches it by. |
| server.tolerations | list | `[]` | The server's tolerations. |
| sidecars.attacher.extraArgs | list | `[]` | More csi-attacher flags, e.g. `--timeout=30s`. |
| sidecars.attacher.image.digest | string | `"sha256:b398d0f5a30202b5261412023b24057bc5a493d8b2b5dad25ebf5c89966e1559"` | csi-attacher's digest. |
| sidecars.attacher.image.repository | string | `"registry.k8s.io/sig-storage/csi-attacher"` | csi-attacher's image: in the controller Deployment, the attach step that orders a volume's nodes (docs/csi.md). |
| sidecars.attacher.image.tag | string | `"v4.13.1"` | csi-attacher's tag. |
| sidecars.attacher.resources | object | `{}` | csi-attacher's resources. |
| sidecars.livenessProbe.image.digest | string | `"sha256:19f2cf2f40e1987c7943945deca5f65cd4e4bf5cc0657fc78a5df131861578e8"` | livenessprobe's digest. |
| sidecars.livenessProbe.image.repository | string | `"registry.k8s.io/sig-storage/livenessprobe"` | livenessprobe's image, in the node plugin and the controller. |
| sidecars.livenessProbe.image.tag | string | `"v2.20.0"` | livenessprobe's tag. |
| sidecars.livenessProbe.resources | object | `{}` | livenessprobe's resources. |
| sidecars.nodeDriverRegistrar.image.digest | string | `"sha256:b7fefd08651f00ac4df1a196ed4c621c2451fbb899297fe9fad9e36c667af0c0"` | node-driver-registrar's digest. |
| sidecars.nodeDriverRegistrar.image.repository | string | `"registry.k8s.io/sig-storage/csi-node-driver-registrar"` | node-driver-registrar's image. |
| sidecars.nodeDriverRegistrar.image.tag | string | `"v2.18.0"` | node-driver-registrar's tag. |
| sidecars.nodeDriverRegistrar.resources | object | `{}` | node-driver-registrar's resources. |
| sidecars.provisioner.extraArgs | list | `[]` | More csi-provisioner flags, e.g. `--retry-interval-max=20s`. |
| sidecars.provisioner.image.digest | string | `"sha256:6ebe60fd8ed67a7f8a90d34402e9e706b274e53612d6fa5fbb8285728db622e2"` | csi-provisioner's digest. |
| sidecars.provisioner.image.repository | string | `"registry.k8s.io/sig-storage/csi-provisioner"` | csi-provisioner's image: in the node plugin pod of every node (`--node-deployment`), provisioning that node's volumes. |
| sidecars.provisioner.image.tag | string | `"v6.4.0"` | csi-provisioner's tag. |
| sidecars.provisioner.resources | object | `{}` | csi-provisioner's resources. |
| storageClasses | list | `[]` | StorageClasses of the driver: `[{name, parameters, reclaimPolicy, volumeBindingMode, annotations}]`. `parameters` go to the driver as written (docs/configuration.md "The CSI driver"). `reclaimPolicy` defaults to Delete (the class admission policy refuses any other; a claim's volume is kept on its node by `onDelete: retain`, the default and the only choice built); `volumeBindingMode` to WaitForFirstConsumer, which picks the node first. A fork class (`fork: "true"`) takes only `landing: automatic` (the default): its fork claims are forks of their source's volume whose changes land in it. `link: unlinked`, `landing: approval` and `startFrom` are refused as not built (docs/csi.md). A remote-backed class (`homeRemote: <a remote>`, its remote object made by charts/agentfs-remote or out of band) keeps each volume on that remote, its home, and its claims (ReadWriteOncePod) on any node; `homeRemote: agentfs-server` keeps it on the chart's git server (homeServer), and the chart adds the class's four secret parameters. `serverMirror: "true"` on a class with any other home adds a plain repository for each claim on the chart's git server, with its own logins, and the same four secret parameters. |
