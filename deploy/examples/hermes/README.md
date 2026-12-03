# Hermes rules for agentfs

The operator files for running Hermes on an agentfs volume of the tree
engine ([docs/trees.md](../../../docs/trees.md)):

| File | Becomes | What it does |
|---|---|---|
| [`config`](config) | the ConfigMap key `config`, included by `agentfs init --include` | the operator settings: a remote the volume pushes to (its root also as `main`), its failures logged, and a patch source, logged as not built at every boot until the patch queue is built |
| [`exclude`](exclude) | `<state>/history.git/info/exclude` | nothing: comments only, so that it replaces the sidecar's default `exclude`, whose `*.log` and `tmp/` would leave Hermes' logs out |
| [`attributes`](attributes) | `<state>/history.git/info/attributes` | `agentfs.commit=fsync agentfs.group=sqlite` on the SQLite databases (`*.db`, `*.sqlite`, `*.sqlite3` and their `-wal`, `-journal`, `-mj*` and `-shm` files): each is a [database group](../../../docs/trees.md#members-and-points), recorded whole at its commits, and its `-shm`, which SQLite rebuilds, never; `binary` on `checkpoints/**`, Hermes' checkpoints (bare git repositories), so each of their files is kept whole, never merged by lines |

These rules record every file in Hermes' home and push it to every remote
the volume pushes to: its skills, persona, profiles and settings, its
`.env` and `auth.json` (its API keys and login tokens), its sessions (the
conversations, tool output included, in `state.db`, and any session files),
its stored responses (`response_store.db`), its logs, memories, cron jobs
and checkpoints, the tool containers' homes under `sandboxes/`, and a nested
repository (a skill cloned with git), its `.git` included and kept whole
([rules](../../../docs/trees.md#rules-and-the-untracked-area)). One thing
stays in the volume's untracked area, never in history: a database's
`-shm`.

To keep something out, mark it `-agentfs` in `attributes`; a path already
in history leaves it when the volume next opens. For example:

```gitattributes
.env -agentfs
**/.env -agentfs
auth.json -agentfs
**/auth.json -agentfs
logs/** -agentfs
**/logs/** -agentfs
```

To use them, replace the files in [`../../sidecar/config/`](../../sidecar/config)
(or point an overlay's `configMapGenerator` at these). The pod changes for
Hermes, and the one-time migration Job that copies its existing data in
through the mount (which adopts each database whole), are in
[docs/deployment.md](../../../docs/deployment.md#10-hermes). A volume that
ran older rules keeps what they left out in its untracked area until each
such file is moved out of the mount and back in: the same section says how.

`crates/agentfs-cli/tests/cli/deploy_examples.rs` and
`crates/agentfs-rules/tests/hermes_example.rs` check these rules against a
representative Hermes layout. Check the profile layout against the Hermes
version you run before relying on them.
