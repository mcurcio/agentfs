# agentfs-bridge

The agentfs files bridge for one volume: agentfs-bridge, which turns approved requests on a forge repository's files branch into live patches of the volume and projects the volume's saves onto that branch, and the isolated namespace its checks run in.

Generated from `values.yaml` by [helm-docs](https://github.com/norwoodj/helm-docs)
(`helm-docs --chart-search-root charts`); CI fails when it is stale. What the
bridge does, its rights and its checks are in [docs/bridge.md](../../docs/bridge.md);
each alert's procedure in [the runbook](../../docs/runbooks/files-bridge.md).

Install it once per bridged volume, into a namespace of its own, beside the
CSI chart ([`agentfs-csi`](../agentfs-csi/README.md)) with its git server on.
The volume's claim must carry the live-patches annotation, and the CSI chart's
`server.networkPolicy.extraPeers` must admit this release's namespace.

```sh
helm install config-bridge oci://ghcr.io/mcurcio/charts/agentfs-bridge \
  --namespace config-bridge --create-namespace --version <version> -f bridge.yaml
```

```yaml
# bridge.yaml
volume:
  name: app
  pv: pvc-0b3d8ef6-5c1f-5c2e-9a3b-6d9f0e1a2b3c
  claim: apps/config
forge:
  repository: example/config
  branch: files
  approver: "12345"           # the one account whose approval lands
  app: example-bridge         # the GitHub App's slug
  token:
    secretName: example-bridge-token   # an installation token, kept fresh
check:
  image: registry.example.com/validator@sha256:<digest>
  tarImage: busybox@sha256:<digest>
  command: [validate]
  namespace: config-bridge-checks
```

It renders the bridge's Deployment (one replica, `Recreate`), its config file
and ServiceAccount, its rights (a Role in the driver's namespace, a Role in
the checks namespace, a ClusterRole on the one PersistentVolume), and the
checks namespace: restricted Pod Security, a deny-all NetworkPolicy, a quota,
a LimitRange, the account `agentfs-check` with no token, and two
ValidatingAdmissionPolicies.

## Requirements

Kubernetes: `>=1.30.0-0`

| Repository | Name | Version |
|------------|------|---------|
| file://../agentfs-common | agentfs-common | 0.1.0 |

## Values

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| check.command | list | `[]` | The check's command, one word per item (`check.command`); empty means the image's own. |
| check.image | string | `""` | The consumer's check image, pinned by digest (`check.image`). Required. It must run as a non-root user. |
| check.maxBytes | string | `"900k"` | The largest compressed input checked (`check.maxBytes`); a larger one fails as too large to check. A ConfigMap holds at most 1 MiB. |
| check.mountPath | string | `"/input"` | Where the check finds the files (`check.mountPath`), read-only. |
| check.namespace | string | `""` | The namespace the checks run in (`check.namespace`): the chart makes it, empty, with restricted Pod Security, a deny-all NetworkPolicy, a quota and admission policies. Required; a namespace of its own. |
| check.quota | object | `{"configmaps":"20","count/jobs.batch":"10","pods":"10"}` | The checks namespace's object counts. A finished check's Job and ConfigMap stay ten minutes; the namespace's own kube-root-ca.crt counts as a ConfigMap. |
| check.resources | object | `{"limits":{"cpu":"1","memory":"512Mi"},"requests":{"cpu":"100m","memory":"128Mi"}}` | Each check container's default requests and limits (a LimitRange): the check image's needs. |
| check.runAsUser | int | `65532` | The uid the check runs as (`check.runAsUser`); never 0. |
| check.tarImage | string | `""` | The plain tar image the init container unpacks the input with and the canary probes from, pinned by digest (`check.tarImage`): a busybox (`tar`, `nslookup`, `nc`). Required. |
| check.timeout | string | `"10m"` | How long a check may run (`check.timeout`). |
| forge.app | string | `""` | The GitHub App's slug (`forge.app`), whose installation token the bridge holds. Required. |
| forge.approver | string | `""` | The approver's numeric account id (`forge.approver`): only that account's approval lands a request. Required. |
| forge.branch | string | `""` | The files branch (`forge.branch`). Required. |
| forge.ca.configMapName | string | `""` | The ConfigMap holding the CA, in the release's namespace; empty means none. |
| forge.ca.key | string | `"ca.crt"` | Its key. |
| forge.kind | string | `"github"` | The forge (`forge.kind`); only `github` is built. |
| forge.path | string | `""` | The directory of the files branch the volume's tree is projected under (`forge.path`); empty means the branch's root. |
| forge.repository | string | `""` | The repository, `<owner>/<name>` (`forge.repository`). Required. |
| forge.token.key | string | `"token"` | Its key. |
| forge.token.secretName | string | `""` | The Secret holding the token, in the release's namespace. Required. |
| forge.url | string | `"https://github.com"` | The forge's web URL (`forge.url`): `https://github.com`, or a GitHub Enterprise Server's. |
| image.digest | string | `""` | A digest (`sha256:...`), optional; when set, it pins the image's content too, whatever its tag. |
| image.pullPolicy | string | `"IfNotPresent"` | The image's pull policy. |
| image.repository | string | `"ghcr.io/mcurcio/agentfs"` | The agentfs image, which ships `agentfs-bridge`. |
| image.tag | string | `""` | Its tag; empty means the chart's appVersion: a release's version for a released chart. |
| imagePullSecrets | list | `[]` | Pull secrets for the bridge's image, as `[{name: ...}]`. |
| nodeSelector | object | `{}` | The bridge's node selector. |
| otlpEndpoint | string | `""` | OpenTelemetry's exporter: `OTEL_EXPORTER_OTLP_ENDPOINT` (http/protobuf), empty for no export (docs/telemetry.md). |
| resources | object | `{}` | The bridge container's resources. |
| tolerations | list | `[]` | The bridge's tolerations. |
| volume.claim | string | `""` | The claim bound to it, as `<namespace>/<name>` (`bridge.claim`): the bridge refuses a PersistentVolume bound to any other. The claim must carry the live-patches annotation. Required. |
| volume.driverNamespace | string | `"agentfs-csi"` | The CSI driver's namespace (`bridge.driverNamespace`), where the volume's producer login and the git server's CA are. |
| volume.name | string | `""` | The volume's name (`bridge.volume`), as its PersistentVolume's identity names it. Required. |
| volume.pv | string | `""` | The volume's PersistentVolume (`bridge.pv`). Required. |
| volume.serverUrl | string | `""` | The git server's URL (`bridge.serverUrl`); empty means the CSI chart's server in `driverNamespace`. |
