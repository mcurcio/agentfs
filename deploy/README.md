# Deploying agentfs

| Path | What |
|---|---|
| [`sidecar/`](sidecar) | A kustomize base: a Deployment with agentfs as a privileged native sidecar on the tree engine, a `ReadWriteOncePod` PVC for its state area, the operator ConfigMap (the settings include, and the rule files mounted as `history.git/info/exclude` and `info/attributes`) and the credentials Secret |
| [`csi/`](csi) | The CSI driver: its namespace, CSIDriver, RBAC, controller Deployment, node and hosts DaemonSets, the remote object `origin` with its grant (`remote-origin.yaml`), the claim and class admission policies; sidecars pinned by digest. Installs only the driver |
| [`csi/example/`](csi/example) | A workload on the driver: a restricted namespace, a StorageClass mirroring to `origin`, a remote-backed class, a fork class, a `ReadWriteOncePod` claim whose annotations set what it records and a one-replica Deployment |
| [`alerts/`](alerts) | Example alert rules for agentfs's metrics: a Prometheus rules file, the same as a `PrometheusRule`, and their promtool tests ([docs/deployment.md](../docs/deployment.md#alerts)) |
| [`examples/hermes/`](examples/hermes) | Operator settings and rules for Hermes, the first consumer |
| [`examples/helm-sidecar/`](examples/helm-sidecar) | A workload chart using the `agentfs-sidecar` Helm library: `sidecar/` as Helm renders it, its settings and rules linked from `sidecar/config` |

The Helm charts in [`../charts`](../charts) render the same objects as
`sidecar/` and `csi/`; CI checks they do ([docs/helm.md](../docs/helm.md)).

The sidecar is explained in [docs/deployment.md](../docs/deployment.md):
the image, the pod layout and why, configuration, users and permissions,
operations, a crashed daemon, the security trade-offs of the privileged
sidecar, and the Hermes example. Moving a sidecar volume of the recording
engine to the tree engine is
[docs/runbooks/upgrading-the-sidecar.md](../docs/runbooks/upgrading-the-sidecar.md).

The CSI driver is explained in [docs/csi.md](../docs/csi.md). In order:

1. make each remote's object, the Secret `agentfs-remote-<name>`, and its
   grant, as `csi/remote-origin.yaml` shows (create the Secret out of band
   rather than committing its login), or install
   [`charts/agentfs-remote`](../charts/agentfs-remote) once per remote;
2. `kubectl apply -k deploy/csi`, and wait for the `agentfs-csi-node`
   pods and the controller;
3. create StorageClasses naming your remotes (`homeRemote`, `mirrors`,
   `patchRemote`), then claims, with the `agentfs.mcurcio.github.io/`
   annotations saying what each records; or
   `kubectl apply -k deploy/csi/example`.

`ci/k8s/` is the CI overlay of `sidecar/` that the `e2e-kind` job deploys
to a kind cluster ([`ci/e2e-kind.sh`](../ci/e2e-kind.sh)); `ci/k8s-csi/`
the overlay of `csi/` and the workloads the `e2e-csi` job deploys
([`ci/e2e-csi.sh`](../ci/e2e-csi.sh)).
