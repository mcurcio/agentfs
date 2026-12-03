# Hermes rules for agentfs

The operator files for running Hermes on an agentfs volume of the tree
engine ([docs/trees.md](../../../docs/trees.md)):

| File | Becomes | What it does |
|---|---|---|
| [`config`](config) | the ConfigMap key `config`, included by `agentfs init --include` | the operator settings: nested repositories kept out (built), a remote the volume pushes to (its root also as `main`), its failures logged, and a patch source, logged as not built at every boot until the patch queue is built |
| [`exclude`](exclude) | `<state>/history.git/info/exclude` | an allowlist: only `skills/`, `SOUL.md`, `config.yaml`, `.env`, `auth.json`, the SQLite databases (`*.db` and their `-wal`, `-journal` and `-mj*` files) and each profile's `SOUL.md`, `config.yaml`, `profile.yaml`, `.env`, `auth.json`, `skills/` and databases are recorded when new |
| [`attributes`](attributes) | `<state>/history.git/info/attributes` | `agentfs.commit=fsync agentfs.group=sqlite` on the databases: each is a [database group](../../../docs/trees.md#members-and-points), recorded whole at its commits; `-agentfs` on a database's `-shm`, other SQLite files (`*.sqlite*`), sessions, logs and checkpoints, even if tracked |

Hermes keeps its sessions (the conversations, tool output included) in
`state.db` and its stored responses in `response_store.db`. These rules
record both databases, so the sessions are in the volume's history and are
pushed to every remote the volume pushes to.

These rules also record Hermes' `.env` and `auth.json` (at the top of its
home, in each profile and under `skills/`). They hold its API keys and
login tokens, which are pushed to every remote the volume pushes to. To
keep them out, add these lines to `attributes`:

```gitattributes
.env -agentfs
**/.env -agentfs
auth.json -agentfs
**/auth.json -agentfs
```

To use them, replace the files in [`../../sidecar/config/`](../../sidecar/config)
(or point an overlay's `configMapGenerator` at these). The pod changes for
Hermes, and the one-time migration Job that copies its existing data in
through the mount (which adopts each database whole), are in
[docs/deployment.md](../../../docs/deployment.md#10-hermes). A volume that
ran older rules, which left the databases unrecorded, records them only once
each is adopted: [adopting a database](../../../docs/runbooks/recording-failures.md#11-a-database-groups-point-or-adoption).

`crates/agentfs-cli/tests/cli/deploy_examples.rs` and
`crates/agentfs-rules/tests/hermes_example.rs` check these rules against a
representative Hermes layout. Check the profile layout against the Hermes
version you run before relying on them.
