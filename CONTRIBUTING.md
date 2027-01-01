# Contributing to agentfs

Thanks for helping. agentfs is a FUSE filesystem that records every change
a workload makes into git history the workload cannot see; start with the
[README](README.md) for what it does and [docs/guarantees.md](docs/guarantees.md)
for what it promises.

By contributing you agree that your work is dual-licensed under the
[MIT](LICENSE-MIT) and [Apache-2.0](LICENSE-APACHE) licences, as the
project is, and you follow the [Code of Conduct](CODE_OF_CONDUCT.md).
Report security problems privately, as [SECURITY.md](SECURITY.md) says,
not in an issue.

## Before you start

- **Read the docs.** [docs/README.md](docs/README.md) indexes them: the
  guarantees, how recording and pushing work, and the library pages. A change
  that alters behaviour updates them in the same commit.
  [OWNER-GUIDANCE.md](OWNER-GUIDANCE.md) holds the owner's standing answers.
  A design page exists only until its slice is built: the commit that lands
  the slice deletes it and moves the behaviour into the library or human docs.
- **Open an issue first** for anything larger than a fix, so the approach
  can be agreed before you build it.
- **Every fact has one home.** [AGENTS.md](AGENTS.md) lists where each kind
  of fact lives (README, guarantees, configuration and architecture
  references, runbooks); link to it rather than copying it.

## Building and testing

You need stable Rust and a C compiler (libgit2 is built from source); the
`https` feature also needs OpenSSL headers (`libssl-dev` and `pkg-config`
on Debian and Ubuntu). [docs/development.md](docs/development.md) covers
the cargo features, the container image and what each CI job runs.

Every commit passes these, as CI's `lint` and `test` jobs run them:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo nextest run --workspace
cargo test --doc --workspace
```

Tests run under [cargo-nextest](https://nexte.st), which does not run
doctests; [Running tests](docs/development.md#running-tests) says why and
how.

The documentation is tested against the code:
[docs/configuration.md](docs/configuration.md) must list every key, flag
and environment variable, [docs/architecture.md](docs/architecture.md)
every module, and every relative link in the README and docs must resolve
(`cargo nextest run -p agentfs-repo`, and for the keys and attributes
`cargo nextest run -p agentfs-core --test config_reference`).

A change to the target architecture's rules (`crates/agentfs-model`,
[docs/target-architecture](docs/target-architecture/README.md)) is verified
as [crates/agentfs-model/VERIFYING.md](crates/agentfs-model/VERIFYING.md)
describes: the model first, more seeds and planted bugs locally, an
adversarial review, and the docs updated with the model.

Mounts, root, kind, Helm, sshd and the other end-to-end tests need Linux
with `/dev/fuse` and usually root, so they run as scripts under `ci/` in
GitHub Actions. Run what you can locally and let CI run the rest.

### A local Linux gate in a container

On macOS, or without the toolchain installed, run the gate in a container.
Build a development image once with Docker (Podman takes the same commands,
with `DOCKER=podman`), from the same Rust image the [Dockerfile](Dockerfile)
builds with, which is the release [rust-toolchain.toml](rust-toolchain.toml)
pins. Build it again when that pin changes:

```sh
ci/dev-image.sh            # tags agentfs-dev
```

This image has the release of `git` that CI and the agentfs image run
(`ci/git-release`; `ci/check-tree-git.sh` fails on another). Change that file
when a base image brings a new release, and say so in the commit: later saves
align repeated lines differently (MODEL.md, finding 42).

The chart's git server runs a newer release of its own
(`examples/docker/git-server/git-release`), and agentfs-csi's `server_git`
and agentfs-cli's `server_clean_up` tests run that one. Outside CI, build it once:
`ci/install-git.sh /opt/agentfs-server-git examples/docker/git-server/git-release`,
or name another copy in `AGENTFS_SERVER_GIT`. An upgrade takes the list in
`examples/docker/git-server/fsck.gitconfig` again.

Then run any cargo command against your checkout, with the build and the
registry in named volumes so they survive between runs:

```sh
docker run --rm -v "$PWD":/src -v agentfs-target:/target \
  -v agentfs-cargo:/usr/local/cargo/registry -e CARGO_TARGET_DIR=/target \
  -w /src agentfs-dev cargo nextest run --workspace
```

The build output and the registry stay in the container engine's storage, so
put that storage on a disk with room (a full Rust build is several GB).
FUSE mounts do not work in this container; CI runs them.

### The logo

The logo files in [docs/assets/](docs/assets/) are SVGs drawn on an
integer pixel grid. Each PNG beside them is rendered from its SVG: after
editing an SVG, run `ci/render-assets.sh` (it needs
[resvg](https://github.com/linebender/resvg); `ci/install-resvg.sh <dir>`
installs the pinned version) and commit both. CI fails when a PNG does
not match its SVG.

## Continuous integration

Every push and pull request runs the workflows in
[.github/workflows](.github/workflows). The table in
[AGENTS.md, "What only CI can test"](AGENTS.md#what-only-ci-can-test)
lists each workflow, when it runs, how long it takes and what it covers.
A pull request is ready to merge when its `ci`, `image`, `helm` and `docs`
runs are green.

## Commits and pull requests

- Commit messages follow [Conventional Commits](https://www.conventionalcommits.org/):
  `type(scope): subject`, for example `fix(csi): ...` or `docs(helm): ...`.
  Use an imperative subject of at most 72 characters and a short body that
  says why.
- Keep each commit to one change, with its tests and documentation in the
  same commit.
- Add or update tests that prove the behaviour through the real binary or
  mount where possible; end-to-end scripts go under `ci/` with a job in a
  workflow.
- Note user-visible changes under **Unreleased** in
  [CHANGELOG.md](CHANGELOG.md).
- Pin third-party GitHub Actions by full commit SHA and runners to
  `ubuntu-24.04`; a test checks the runners.
