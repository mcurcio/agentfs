# agentfs-remote

One git remote of the agentfs CSI driver: its remote object, the grant that lets the node plugin read it, optionally a StorageClass on the driver's git server mirroring it, and optionally a GitHub App token minted into it by the External Secrets Operator.

Generated from `values.yaml` by [helm-docs](https://github.com/norwoodj/helm-docs)
(`helm-docs --chart-search-root charts`); CI fails when it is stale. How to
install and run it is in [docs/helm.md](../../docs/helm.md#remotes); what a
remote object is, in [docs/csi.md](../../docs/csi.md#4-install) ("Remotes and
credentials"), and each refusal in
[the runbook](../../docs/runbooks/remote-objects.md).

Install it once per remote, into the driver's namespace (the CSI chart's,
[`agentfs-csi`](../agentfs-csi/README.md)), each release with its own values.
Whoever administers that namespace installs it, for example the cluster's
infrastructure code on a workload's behalf: installing needs rights over every
Secret there (a Secret `create` cannot be limited by name, Helm's release
records are Secrets there, ESO reads the App's key there), which read every
remote's credential. It is not a workload owner's self-service.

```sh
helm install agentfs-remote-example-remote oci://ghcr.io/mcurcio/charts/agentfs-remote \
  --namespace agentfs-csi --version <version> -f example-remote.yaml
```

```yaml
# example-remote.yaml: a remote with a login of its own
name: example-remote
config:
  url: https://git.example.com/example/agent-history.git
claimNamespaces: [team-a, team-b]
files:
  agentfsCredentials: |
    username=agentfs
    password=<token>
```

It renders the remote object, the Secret `agentfs-remote-<name>` (`config`,
`claimNamespaces` and each file's contents), and its grant, a Role and
RoleBinding letting the node plugin's account `agentfs-csi-node` get, list and
watch that one Secret. A class names the remote in `homeRemote` or `mirrors`.
`helm uninstall` keeps the grant (`helm.sh/resource-policy: keep`), so each
node reads the Secret's deletion and removes its copy; delete the grant by
hand once no volume names the remote
([runbook](../../docs/runbooks/remote-objects.md#uninstalling-a-remote)).
The names it shares with the CSI chart (the driver, the node plugin's account,
the git server's secret parameters) come from the library
[`agentfs-common`](../agentfs-common/README.md), bundled inside.

**A GitHub App's token.** With `githubAppToken.enabled`, the External Secrets
Operator (ESO 3.x) writes the remote object instead, so it has one writer:

- a [`GithubAccessToken`](https://external-secrets.io/latest/api/generator/github/)
  generator (`generators.external-secrets.io/v1alpha1`) mints an installation
  token of the App `appID`, installation `installID`, for `repositories` with
  `permissions` (empty, the default, is `contents: write`; a null is refused,
  since a token asked with none gets every permission the App has), signing
  with the App's private
  key, the key `privateKey.key` of the Secret `privateKey.secretName`. ESO
  reads that Secret from the ExternalSecret's own namespace, so make it in the
  driver's namespace.
- an [`ExternalSecret`](https://external-secrets.io/latest/api/externalsecret/)
  (`external-secrets.io/v1`) takes the token from the generator
  ([`dataFrom.sourceRef.generatorRef`](https://external-secrets.io/latest/guides/generator/))
  every `refreshInterval` (30 minutes; more than 0 and under an hour, a
  token's life) and writes the
  Secret `agentfs-remote-<name>` through its
  [`target.template`](https://external-secrets.io/latest/guides/templating/):
  `config`, `claimNamespaces` and the files as the plain Secret holds them, and
  `agentfsCredentials` as `username=x-access-token`, `password=<token>`.

```yaml
name: example-remote
config:
  url: https://github.com/example/agent-history.git
claimNamespaces: [team-a]
githubAppToken:
  enabled: true
  appID: "12345"
  installID: "67890"
  repositories: [agent-history]
  privateKey:
    secretName: example-app-key
    key: private-key.pem
```

ESO and its CRDs must be installed. Until ESO first writes the Secret, the
driver refuses the remote as `missing`. CI checks these objects against ESO's
CRDs and runs them on ESO 3.0.0 against a fake GitHub API. Switching an
installed remote to the token is one `helm upgrade`; switching back deletes
the ExternalSecret first
([runbook](../../docs/runbooks/remote-objects.md#switching-to-a-github-app-token-and-back)).

**A class on the driver's git server.** With `storageClass.enabled`, the chart
adds a StorageClass (`agentfs-<name>` unless `storageClass.name`) whose
volumes are remote-backed, homed on the CSI chart's git server
(`homeRemote: agentfs-server`, with the four secret parameters its admission
policy requires) and mirrored to this remote; their patch queue is read from
the home, this remote (`patchRemote: mirror`) or nowhere (`none`). The CSI
chart must run the server (`server.enabled`) or name one (`homeServer.url`).
A class's parameters cannot change: an upgrade that changes
`storageClass.patchRemote` or `storageClass.volumeName` fails; delete the
class first
([runbook](../../docs/runbooks/remote-objects.md#changing-a-remotes-class)).

## Requirements

Kubernetes: `>=1.30.0-0`

| Repository | Name | Version |
|------------|------|---------|
| file://../agentfs-common | agentfs-common | 0.1.0 |

## Values

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| claimNamespaces | list | `[]` | The namespaces whose claims may use the remote, required: names, or `["*"]` alone for any. |
| config | object | `{}` | The remote's `[remote "<name>"]` git-config section, required, its keys those of docs/configuration.md: `url` (required), `pushurl`, `proxy`, ... Never a file key (`agentfsCredentials`, `agentfsCAInfo`, `agentfsSshKey`, `agentfsSshKeyPassphrase`, `agentfsKnownHosts`, `agentfsLfsCredentials`: give their contents in `files`), `agentfsSshAgent` or `agentfsRootBranch`, in any letter case. |
| files | object | `{}` | Each file's contents, by its key: `agentfsCredentials`, `agentfsCAInfo`, `agentfsSshKey`, `agentfsSshKeyPassphrase`, `agentfsKnownHosts`, `agentfsLfsCredentials`. They end up in the release record. With `githubAppToken.enabled`, `agentfsCredentials` is the minted token's and may not be given. |
| githubAppToken.appID | string | `""` | The GitHub App's id, a string of digits (quote it). |
| githubAppToken.enabled | bool | `false` | Mint the remote's credential as a GitHub App installation token with the External Secrets Operator (ESO, `external-secrets.io/v1` and `generators.external-secrets.io/v1alpha1`, as in ESO 3.x): a `GithubAccessToken` generator and an `ExternalSecret` that writes the whole remote object (`config`, `claimNamespaces`, `files` and `agentfsCredentials` as `username=x-access-token`, `password=<token>`). ESO is then the object's one writer: the chart renders no Secret. |
| githubAppToken.installID | string | `""` | The App's installation id, a string of digits (quote it). |
| githubAppToken.permissions | object | `{}` | The token's permissions, by name (`contents: write`, ...); empty: `contents: write`, what a push needs. Never null: a token without permissions has every one the App has, so the schema refuses it. |
| githubAppToken.privateKey.key | string | `""` | Its key in that Secret. |
| githubAppToken.privateKey.secretName | string | `""` | The Secret holding the App's private key (PEM), in the release's namespace: ESO reads it from the ExternalSecret's own namespace. |
| githubAppToken.refreshInterval | string | `"30m"` | How often ESO mints a new token: minutes and seconds (`30m`, `90s`, `5m30s`), more than 0 and under an hour, which is how long an installation token lasts. |
| githubAppToken.repositories | list | `[]` | The repositories the token reaches, by name; empty: every repository the installation reaches. |
| githubAppToken.url | string | `""` | The GitHub API's base URL, for GitHub Enterprise Server (`https://<host>/api/v3`): ESO posts to `<url>/app/installations/<installID>/access_tokens`. Empty: ESO's default, `https://api.github.com`. |
| name | string | `""` | The remote's name, required: its remote object is the Secret `agentfs-remote-<name>` and a class names it in `homeRemote` or `mirrors`. Lowercase letters, digits, `-` and `.`, at most 238 characters; never `agentfs-server`, the driver's git server's name. |
| storageClass.annotations | object | `{}` | Annotations on the class. |
| storageClass.enabled | bool | `false` | Make a StorageClass whose volumes are remote-backed, homed on the driver's git server (`homeRemote: agentfs-server`, docs/csi.md "Remote-backed volumes"), each mirrored to this remote. The chart adds the four secret parameters the server needs; the CSI chart must run the server (`server.enabled`) or name one (`homeServer.url`). |
| storageClass.name | string | `""` | The class's name; empty: `agentfs-<name>`. |
| storageClass.patchRemote | string | `"home"` | Where the volumes' patch queue is read from: `home` (the git server), `mirror` (this remote) or `none`. |
| storageClass.volumeName | string | `""` | The agentfs volume name's template over `{pvcNamespace}`, `{pvcName}` and `{pvName}`, containing `{pvName}`; empty: the driver's default. |
