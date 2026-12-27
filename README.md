<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/logo-dark.svg">
    <img src="docs/assets/logo.svg" alt="agentfs" width="160">
  </picture>
</p>

<h1 align="center">agentfs</h1>

<p align="center">
  <strong>A filesystem that records every change to a directory in git history its users cannot see.</strong>
</p>

<p align="center">
  <a href="https://github.com/mcurcio/agentfs/actions/workflows/ci.yml"><img alt="ci" src="https://github.com/mcurcio/agentfs/actions/workflows/ci.yml/badge.svg?branch=main"></a>
  <a href="https://github.com/mcurcio/agentfs/actions/workflows/image.yml"><img alt="image" src="https://github.com/mcurcio/agentfs/actions/workflows/image.yml/badge.svg?branch=main"></a>
  <a href="https://github.com/mcurcio/agentfs/actions/workflows/helm.yml"><img alt="helm" src="https://github.com/mcurcio/agentfs/actions/workflows/helm.yml/badge.svg?branch=main"></a>
  <a href="https://github.com/mcurcio/agentfs/actions/workflows/docs.yml"><img alt="docs" src="https://github.com/mcurcio/agentfs/actions/workflows/docs.yml/badge.svg?branch=main"></a>
  <a href="#license"><img alt="license: MIT OR Apache-2.0" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue"></a>
</p>

<p align="center">
  <a href="#quick-start">Quick start</a> ·
  <a href="https://mcurcio.github.io/agentfs/">Documentation</a> ·
  <a href="docs/guarantees.md">Guarantees</a> ·
  <a href="#status-and-roadmap">Status</a>
</p>

agentfs sits in front of an ordinary directory as a FUSE filesystem. Any
process, root or not, uses the directory with normal file calls and never
sees git. Every change is journaled before the call returns and becomes
a commit on a git branch. The history lives outside the mount, where the
workload cannot see or change it. The sidecar, the Docker examples, the
CLI and the CSI driver run agentfs's tree views, which also push the
history to git remotes, and give a workload forks whose changes land back
in the root.

## Why

Some programs change their own files at runtime: an AI agent editing its
prompts, skills and configuration is one example, a service that rewrites
its own settings is another. You want two things from such a directory:

- **A complete record.** Every change, from any process, on record, so a
  mistake can be found and undone.
- **Out of the workload's reach.** The record must not be visible through
  the directory, and nothing written there can turn recording off.

Snapshots miss what happens between them, and a git repository in the
directory is visible to (and can be broken by) the workload. agentfs
records at the filesystem boundary instead, into history kept beside the
directory. Its first consumer is an
AI agent's configuration on Kubernetes
([`deploy/examples/hermes`](deploy/examples/hermes)), but nothing in it
is specific to agents: any workload whose directory should carry an
audit trail can use it.

## Features

agentfs has two engines. The **tree views** are what every launcher
runs: the sidecar, the Docker examples, the CLI's `agentfs init` and
`agentfs mount`, and the CSI driver ([tree views](docs/trees.md),
[CSI driver](docs/csi.md)). The **recording engine** serves recording
state areas, and no launcher runs it any more.

On every launcher:

- **Recorded before return.** Every change is journaled before the call
  returns; a recording failure fails the call loudly
  ([guarantees](docs/guarantees.md#recording-comes-first)).
- **Invisible and untouchable.** History, journal, state and credentials
  live in a state area outside the mount ([guarantees](docs/guarantees.md#threat-model)).
- **Any user.** Root and non-root processes share one volume, each entry
  with its recorded owner and mode, checked by the kernel.
- **Git idioms for rules.** The operator's `$GIT_DIR/info/exclude` and
  `info/attributes` decide what is recorded; nested repositories are
  recorded as written, their `.git` included
  ([tree views](docs/trees.md#rules-and-the-untracked-area),
  [nested repositories](docs/trees.md#nested-repositories)).
- **Kubernetes and Docker.** A privileged native sidecar, Docker and
  Compose examples, and a CSI driver that gives unprivileged pods agentfs
  volumes as claims; kustomize bases and Helm charts.
- **Observable.** OpenTelemetry, with example Prometheus alert rules
  that link their runbooks ([telemetry](docs/telemetry.md)).

On tree volumes (every launcher):

- **Untracked files that work.** Anything the operator's rules leave
  out is an ordinary Linux file in the tree's untracked area, never in
  history.
- **Databases recorded whole.** A SQLite database the rules make a
  database group is recorded at its commits, the database with its
  journals, and lands whole from a fork
  ([members and points](docs/trees.md#members-and-points)).
- **Forks.** A fork mount whose saves land in the root as they save,
  with every collision decided by written rules
  ([tree views](docs/trees.md#forks-keys-end-and-the-drop)).
- **Restart in place.** A mount restarted after a crash stacks over the
  stale mount its predecessor left
  ([tree views](docs/trees.md#restarting-after-a-crash)).
- **Any remote, several, or none.** Each remote in the operator settings
  gets the volume's history under its own prefix, and optionally the root's
  history on an ordinary branch such as `main`: created or fast-forwarded,
  never forced, a divergence reported and kept. Its commits hold agentfs's
  own layout (each file under `files/`), not a checkout of the files. A failed push is a stderr line, not yet an alarm
  ([remotes](docs/remotes.md#tree-volumes)).
- **A patch queue** landed in order at each start, before any view serves
  the tree: each patch is landed like a fork's change, so infrastructure as
  code changes a few files without overwriting what the workload changed,
  and one that cannot land whole is held while the rest go on
  ([patches](docs/patches.md)).
- **Said, never silent.** A patch setting or other setting tree volumes
  do not build yet, and each remote's URL while its push alarms are not
  built, is logged at every boot and counted by the `agentfs.not_built` gauge
  ([operator settings](docs/trees.md#operator-settings)).

On the recording engine (recording state areas, run by hand):

- **Any remote, several, or none.** Local paths, `file://`, `http(s)://`
  with a token file, and SSH with verified host keys; fast-forward only,
  never forced, a divergence saved and alarmed ([remotes](docs/remotes.md)).
- **A patch queue** of its own, served over git by `serve-git`
  ([patches](docs/patches.md#recording-state-areas)).
- **Recovery.** `agentfs restore` and `agentfs revert` on a stopped volume:
  a restore is one new commit, a revert a fork made at the commit it undoes,
  landed by the fork rules ([recovery](docs/runbooks/recovery-and-undo.md)).
- **Git LFS, databases recorded whole, forked volumes, and several pods
  on one volume** ([operator guide](docs/operator-guide.md),
  [forks](docs/forks.md)).

## Quick start

### From source

On Linux 5.6+ with `/dev/fuse`, as root, in a clone of this repository
([building](docs/development.md#building) lists what the build needs):

```sh
cargo build --release -p agentfs-cli
export PATH=$PWD/target/release:$PATH
agentfs --state /data/state init --volume demo
# Serve /workspace, run one command in it, then stop.
agentfs --state /data/state mount /workspace -- \
  sh -c 'echo hello > /workspace/notes.txt'     # recorded before close returns
git --git-dir /data/state/history.git log --stat root
```

`init` creates the volume (and prints `demo <id> created`); `mount` serves
it at `/workspace` until its command exits, SIGINT or SIGTERM, then drains
and exits. History is in the state area's `history.git`, on the `root`
branch. Leave out `-- COMMAND` to keep the mount up until a signal. A
`[remote "<name>"]` in an `--include` file is pushed to, under the
volume's own prefix and, with `agentfsRootBranch`, on a branch whose
commits hold agentfs's layout, not a checkout of the files
([remotes](docs/remotes.md#tree-volumes)). Next: the
[tree views](docs/trees.md).

### Docker

On a Linux host with Docker Engine 25+ and the fuse module, from a clone
of this repository. The volume appears on the host in
`examples/docker/mnt-run/workspace`, and its history stays in a Docker
volume only the agentfs container mounts:

```sh
examples/docker/docker-run.sh up
examples/docker/docker-run.sh workload --name app --user 10000:10000 --cap-drop ALL \
  debian:trixie-slim sleep infinity
docker exec app sh -c 'echo hello > hello.txt'   # recorded before close returns
examples/docker/docker-run.sh down               # stops app, then drains the volume
examples/docker/docker-run.sh history log --stat root
```

Docker Compose, remotes and why the containers are wired as they are:
[docs/docker.md](docs/docker.md). Docker Desktop cannot propagate the
mount to the host, so it is not supported.

### Kubernetes: the CSI driver with Helm

The driver gives pods agentfs volumes as ordinary claims, with no
privilege in the workload. Each claim is a tree volume served to one pod
by one `agentfs host` per volume. On an ordinary class the volume lives on
the disk of the node its first pod runs on, and a deleted claim's volume is
kept there; a fork claim gives a second pod a fork whose saves land in the
volume. On a **remote-backed** class (`homeRemote: <remote>`) the volume
lives on a git remote, its home, and a node holds only a cache laid out
from it: the pod may run on any node, and a drain moves it once the home
holds every recorded change ([remote-backed volumes](docs/csi.md#15-remote-backed-volumes)).
Each remote is a Secret of its own in the driver's namespace, with a grant
letting the driver read it and the namespaces whose claims may use it; a
class names its volumes' home and mirrors, and each volume's host pushes
there. A claim's annotations say what its volume records, once, when it is
made. Create the namespace, then install the driver's chart, and the
remote chart once per remote (the full steps and the values:
[docs/helm.md](docs/helm.md)):

```sh
kubectl apply -f deploy/csi/namespace.yaml
helm install agentfs-csi oci://ghcr.io/mcurcio/charts/agentfs-csi \
  --namespace agentfs-csi --version <version> \
  -f values.yaml
helm install agentfs-remote-origin oci://ghcr.io/mcurcio/charts/agentfs-remote \
  --namespace agentfs-csi --version <version> \
  -f origin.yaml \
  --set-file files.agentfsCredentials=origin-credentials
```

where `values.yaml` names the StorageClasses and their parameters and
`origin.yaml` the remote `origin` ([docs/helm.md](docs/helm.md#2-install-the-csi-driver)
has both). Workloads then mount a claim of such a class. Without Helm,
`kubectl apply -k deploy/csi` installs the same driver once its image is
pinned to one that exists ([docs/csi.md](docs/csi.md#4-install)). How it works,
parameters, recovery and security: [docs/csi.md](docs/csi.md).

### Kubernetes: the sidecar

agentfs runs as a privileged native sidecar in the workload's own pod and
mounts the volume into an `emptyDir` the workload's containers share; the
history stays in the volume's claim, at `/data/state/history.git`. Edit
the rules in `deploy/sidecar/config/`, put your container in place of
the example workload, then:

```sh
kubectl -n agents apply -k deploy/sidecar
kubectl -n agents logs deploy/agentfs-example -c agentfs | grep -E '^(mounted|not built) '
```

The example's settings name a remote: the sidecar pushes the volume's
history there, and logs its `url` as `not built: ... (alarms)` at every
boot, because push failures are stderr lines, not alarms yet.

The steps, the pod piece by piece and the security trade-offs:
[docs/deployment.md](docs/deployment.md). With Helm, the
`agentfs-sidecar` library chart adds the same pieces to your own chart
([docs/helm.md](docs/helm.md#4-the-sidecar-helpers)).

## How it works

```mermaid
flowchart LR
  W["workload processes<br/>(any user)"] -- "open, write, close,<br/>rename, unlink" --> M["mount point<br/>(FUSE)"]
  M --> A["agentfs mount<br/>(tree views)"]
  A -- "journal before<br/>the call returns" --> J[("state area:<br/>journal")]
  J -- "build behind<br/>the calls" --> H[("history.git<br/>branch root")]
  A -- "untracked names" --> U[("untracked area")]
```

1. `agentfs init` creates the volume in its state area; `agentfs mount`
   serves its root, and optionally a fork, on empty directories.
2. Every call that changes a recorded file is journaled before it
   returns; a close, `fsync` or directory `fsync` makes it power-cut
   safe ([tree views](docs/trees.md#recording-and-durability)).
3. A builder turns journaled saves into commits on the tree's branch in
   `history.git` (`root`, or `fork/<n>`), with trailers that name the
   writer, the tree, the volume and the pod.
4. Names the operator's rules leave out live in the tree's untracked
   area, merged into the view and never in history.
5. A fork's saves land in its upstream, and the upstream's flow back.
6. A mirror per remote pushes what is built, in the background, under the
   volume's own prefix: created or fast-forwarded, never forced, never
   deleted ([remotes](docs/remotes.md#tree-volumes)).
7. Queued patches land at each start, before any view is bound
   ([patches](docs/patches.md)).

Under the CSI
driver each volume in use on a node has one `agentfs host`, and each pod's
mount is a view it serves ([csi.md](docs/csi.md)). The full model:
[docs/architecture.md](docs/architecture.md) and
[docs/guarantees.md](docs/guarantees.md).

## Documentation

The documentation is published at <https://mcurcio.github.io/agentfs/>;
[docs/README.md](docs/README.md) is its index.

| Document | For |
|---|---|
| [User guide](docs/user-guide.md) | Start here: the terms (volume, view, fork, collision, pending save, patch) and who does what, each marked built or not |
| [Tree views](docs/trees.md) | What the sidecar, Docker, the CLI and the CSI driver run: `init`, `mount`, `host`, operator settings, restarts, forks |
| [Operator guide](docs/operator-guide.md) | Running the recording engine on a recording state area: requirements, layout, flags, lifecycle, recovery, troubleshooting |
| [Docker](docs/docker.md), [Kubernetes sidecar](docs/deployment.md), [CSI driver](docs/csi.md), [Helm](docs/helm.md) | Deploying it |
| [Configuration](docs/configuration.md) | Every setting, attribute, flag and environment variable |
| [Runbooks](docs/README.md#runbooks) | One procedure per failure mode |
| [Guarantees](docs/guarantees.md), [Recording](docs/recording.md), [Remotes](docs/remotes.md) | What agentfs promises, what the recording engine records and when, and how it pushes |
| [Library](docs/library/agentfs.md), [recording engine](docs/library/core.md) | Building on the library crate `agentfs` (the tree engine, the shared kernel and the domains), `agentfs-core`, `agentfs-fuse` and `agentfs-csi` |
| [Architecture](docs/architecture.md) | The crates and modules, and how a change flows through them |

## Status and roadmap

agentfs is young: version 0.1.0, with no tagged release yet. The image
`ghcr.io/mcurcio/agentfs` is published from every commit of `main` that
passes its tests, and the Helm charts as `<version>-main.<run>`; a tag
`vX.Y.Z` publishes both as `X.Y.Z` ([Helm](docs/helm.md#7-publishing)).

| Area | State |
|---|---|
| Tree views behind the sidecar, the Docker examples, the CLI and the CSI driver (`init`, `mount`, `host`, `fork end`): recording, directories, links, owners and modes, operator rules and the untracked area, forks, restart after a crash, the not-built alarm | Built, tested end to end in CI including a kind cluster and upstream Hermes |
| On tree volumes: database groups (`agentfs.commit=fsync`, `agentfs.group=sqlite`): a SQLite database recorded whole at its commits, its forks landing it whole ([members and points](docs/trees.md#members-and-points)) | Built, tested in CI including a fork claim landing a database in its source on kind |
| On tree volumes: a mirror per remote, pushing the volume's prefix and optionally the root's history on a branch ([remotes](docs/remotes.md#tree-volumes)) | Built, tested in CI (the Docker, kind and chart git server examples); a failed push is a stderr line, not yet an alarm |
| On tree volumes: a files branch, an ordinary branch showing the live files as plain files, whose commits by anyone else land in them while the workload runs ([files branches](docs/branches.md)) | Built, tested in CI against a plain git server, and on Kubernetes for one named claim; not on remote-backed volumes yet |
| On tree volumes: the patch queue at each start, `patch submit`, `patch apply` and `patch status` ([patches](docs/patches.md)) | Built, tested in CI; landing approvals and serving the queue over git are not built |
| On tree volumes: alarms for pushes, LFS, forked volumes and the sandbox overlay | Not built: each configured setting is logged at every boot and alarmed ([supported configurations](docs/supported-configurations.md#15-tree-volumes-the-sidecar-docker-the-cli-and-the-csi-driver)) |
| The CSI driver on tree views: one `agentfs host` per volume, one pod per claim, fork claims landing in their source, kept volumes; open files kept through a node plugin restart (the hosts live in a hosts pod per node), and a node switched to a new release once none of its volumes is in use | Built, tested in CI on kind (with upstream Hermes) and csi-sanity; an upgrade from a release before the hosts pod is not tested |
| Remote-backed CSI volumes (`homeRemote`): the volume on a git remote, a cache on whichever node its pod lands and kept there for its return, a drain that waits until the home holds everything and a new pod that starts only after it, a dead node's late pushes kept only as saves; the chart's git server as a full remote (a home or a mirror per claim, random logins per volume, patches through its inbox, logins rotated by generation) ([CSI driver](docs/csi.md#15-remote-backed-volumes)) | Built, tested in CI on kind (a move by a plain drain, the new pod held at the attach step until the old one's leaving settled, a node's death with its kubelet stopped, a git server on the runner as the home, the chart's git server as the home, upstream Hermes on a claim homed there through a drain, a plugin restart and a forced detach); homes on GitHub, GitLab or Gitea are not tested |
| Under the CSI driver: deleting a volume, several pods on one claim, moving a node-homed volume, forks of remote-backed volumes, unlinked forks, landing approvals, forks of forks | Not built: refused with an error that says so ([CSI driver](docs/csi.md#12-limitations)) |
| The recording engine (`serve-history`, `front`, `run` and the one-shot commands): push to any remote, the patch queue, recovery, Git LFS, databases, forked volumes | Built, on recording state areas; no launcher runs it. A recording-format CSI volume is never served ([moving](docs/runbooks/moving.md)) |
| Docker examples, Helm charts, example alert rules | Built and tested in CI |
| Several nodes writing one volume | Not supported: a volume has one node at a time ([CSI driver](docs/csi.md)) |

The measured costs and performance budget are in [docs/performance.md](docs/performance.md).
Designs for work that is not built are in
[docs/target-architecture](docs/target-architecture/README.md).
Known limits of the recording engine: LFS over SSH needs a server with
`git-lfs-authenticate`; proxies are plain `http://` proxies without
authentication; restoring a database needs its workload stopped. The
tree views' limits are in [docs/trees.md](docs/trees.md#limits).

## Contributing

Contributions are welcome: see [CONTRIBUTING.md](CONTRIBUTING.md) for how
to build, test and propose a change, and
[docs/development.md](docs/development.md) for what CI runs. Everyone
taking part follows the [Code of Conduct](CODE_OF_CONDUCT.md).

## Security

Report a vulnerability privately, as [SECURITY.md](SECURITY.md)
describes, never in a public issue.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT), at your option. Unless you explicitly state
otherwise, any contribution intentionally submitted for inclusion in
agentfs by you, as defined in the Apache-2.0 license, shall be dual
licensed as above, without any additional terms or conditions.
