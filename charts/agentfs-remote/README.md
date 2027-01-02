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
With no `claimNamespaces`, the remote admits the claims of the namespace named
`name` alone.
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

**A workload's remote.** The CSI chart's shared class (its `remoteClass`)
mirrors each claim to the remote named after the claim's namespace. Name the
release's remote after the workload's namespace and give no
`claimNamespaces`: that namespace's claims alone use it, and the workload adds
no class.

```yaml
# team-a.yaml: the remote of the namespace team-a
name: team-a
config:
  url: https://git.example.com/team-a/agent-history.git
files:
  agentfsCredentials: |
    username=agentfs
    password=<token>
```

## Requirements

Kubernetes: `>=1.30.0-0`

| Repository | Name | Version |
|------------|------|---------|
| file://../agentfs-common | agentfs-common | 0.1.0 |

## Values

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| claimNamespaces | list | `[]` | The namespaces whose claims may use the remote: names, or `["*"]` alone for any; empty: the namespace named `name` alone, as the shared class's remote of that namespace wants, a namespace of that name created later included. Never `["*"]` when `name` is, or could become, a namespace's name: that namespace's claims on the shared class would reach it. |
| config | object | `{}` | The remote's `[remote "<name>"]` git-config section, required, its keys those of docs/configuration.md: `url` (required), `pushurl`, `proxy`, ... Never a file key (`agentfsCredentials`, `agentfsCAInfo`, `agentfsSshKey`, `agentfsSshKeyPassphrase`, `agentfsKnownHosts`, `agentfsLfsCredentials`: give their contents in `files`), `agentfsSshAgent`, `agentfsRootBranch` or an `agentfsFiles...` key (`filesBranch` below), in any letter case. A remote pushed to on github.com adds `agentfsMaxBlobSize = 100000000` unless given, since GitHub refuses files over 100 MiB: a volume whose home it is records no larger file (docs/remotes.md, "A remote's largest file"); and `agentfsMaxPushSize = 1500000000` unless given, since GitHub refuses a push over 2 GB: a larger one goes in steps ("A remote's largest push"). |
| files | object | `{}` | Each file's contents, by its key: `agentfsCredentials`, `agentfsCAInfo`, `agentfsSshKey`, `agentfsSshKeyPassphrase`, `agentfsKnownHosts`, `agentfsLfsCredentials`. They end up in the release record. With `githubAppToken.enabled`, `agentfsCredentials` is the minted token's and may not be given. |
| filesBranch.branch | string | `""` | The branch, which must exist. The remote's login pushes to it directly. |
| filesBranch.check | string | `""` | How often the branch is read (`30s`, `5m`); empty: the driver's default, 30 seconds. |
| filesBranch.claim | string | `""` | The one claim it is for, `<namespace>/<claim>`; empty: no files branch. Its volume must use this remote, as its home or as a mirror. |
| filesBranch.folder | string | `""` | The folder of the branch that shows the volume's files; nothing else may be in it. |
| filesBranch.githubEnvironment | string | `""` | The GitHub environment that shows, as a Deployment on each merged pull request, whether its change is live; empty: GitHub is told nothing. The remote's credential then also needs GitHub's permissions "Deployments: write" and "Pull requests: read". |
| filesBranch.patterns | list | `[]` | Which of the volume's files it shows, each a pattern in `.gitignore`'s syntax: one that matches a folder matches all it holds, the last match decides, and `!` leaves out (`["*", "!logs/"]`); empty: every file. A commit that touches another path is refused. |
| githubAppToken.appID | string | `""` | The GitHub App's id, a string of digits (quote it). |
| githubAppToken.enabled | bool | `false` | Mint the remote's credential as a GitHub App installation token with the External Secrets Operator (ESO, `external-secrets.io/v1` and `generators.external-secrets.io/v1alpha1`, as in ESO 3.x): a `GithubAccessToken` generator and an `ExternalSecret` that writes the whole remote object (`config`, `claimNamespaces`, `files` and `agentfsCredentials` as `username=x-access-token`, `password=<token>`). ESO is then the object's one writer: the chart renders no Secret. |
| githubAppToken.installID | string | `""` | The App's installation id, a string of digits (quote it). |
| githubAppToken.permissions | object | `{}` | The token's permissions, by name (`contents: write`, ...); empty: `contents: write`, what a push needs. Never null: a token without permissions has every one the App has, so the schema refuses it. |
| githubAppToken.privateKey.key | string | `""` | Its key in that Secret. |
| githubAppToken.privateKey.secretName | string | `""` | The Secret holding the App's private key (PEM), in the release's namespace: ESO reads it from the ExternalSecret's own namespace. |
| githubAppToken.refreshInterval | string | `"30m"` | How often ESO mints a new token: minutes and seconds (`30m`, `90s`, `5m30s`), more than 0 and under an hour, which is how long an installation token lasts. |
| githubAppToken.repositories | list | `[]` | The repositories the token reaches, by name; empty: every repository the installation reaches. |
| githubAppToken.url | string | `""` | The GitHub API's base URL, for GitHub Enterprise Server (`https://<host>/api/v3`): ESO posts to `<url>/app/installations/<installID>/access_tokens`. Empty: ESO's default, `https://api.github.com`. |
| name | string | `""` | The remote's name, required: its remote object is the Secret `agentfs-remote-<name>` and a class names it in `homeRemote` or `mirrors`; named after a namespace, it is the remote the CSI chart's shared class (`remoteClass`) mirrors that namespace's claims to. Lowercase letters, digits, `-` and `.`, at most 238 characters; never `agentfs-server`, the driver's git server's name, or `none`, `patchRemote`'s value for no patch remote. |
