//! The operator files under `deploy/` and the manifests that use them.
//!
//! The sidecar and Hermes run the tree engine (docs/trees.md): their rule
//! files are built into the tree engine's rule set as the volume builds them
//! from `<state>/history.git/info/{exclude,attributes}`, and a representative
//! layout is placed through it, each directory before what it holds, so a
//! path under an untracked directory is untracked too; their settings are
//! read as the operator settings file's include, and every key tree volumes
//! do not build is classified. The CSI example's remote object and claim
//! are set up as the driver sets a volume up: the object's copy laid out,
//! `agentfs init --include`, then the
//! claim's rules installed into the state area. The sidecar's manifest and the sidecar chart are checked
//! for crash recovery, the sealed mount point and the read-only emptyDir
//! fence, and no manifest names a backing tree.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn set(paths: &[&str]) -> BTreeSet<String> {
    paths.iter().map(|p| (*p).to_owned()).collect()
}

/// The claim annotations of `deploy/csi/example/pvc.yaml`, each a block
/// literal (`key: |`) under `annotations:`, by key.
fn example_annotations() -> BTreeMap<String, String> {
    let text = std::fs::read_to_string(repo_root().join("deploy/csi/example/pvc.yaml")).unwrap();
    let mut found = BTreeMap::new();
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        let trimmed = line.trim_start();
        let Some(key) = trimmed
            .strip_suffix(": |")
            .filter(|k| k.starts_with(agentfs_csi::claim::ANNOTATION_PREFIX))
        else {
            continue;
        };
        let indent = line.len() - trimmed.len();
        let mut value = String::new();
        while let Some(next) = lines.peek() {
            let body = next.trim_start();
            if next.len() - body.len() <= indent {
                break;
            }
            value.push_str(body);
            value.push('\n');
            lines.next();
        }
        found.insert(key.to_owned(), value);
    }
    found
}

/// The `stringData` of the first object of `deploy/csi/remote-origin.yaml`
/// (its Secret), each value a block literal (`key: |`) or a plain scalar,
/// by key.
fn example_remote_object() -> agentfs_csi::remotes::ObjectData {
    let text = std::fs::read_to_string(repo_root().join("deploy/csi/remote-origin.yaml")).unwrap();
    let secret = text.split("\n---\n").next().unwrap();
    let mut found = agentfs_csi::remotes::ObjectData::new();
    let mut lines = secret
        .lines()
        .skip_while(|line| *line != "stringData:")
        .skip(1)
        .peekable();
    while let Some(line) = lines.next() {
        let Some((key, value)) = line.strip_prefix("  ").and_then(|l| l.split_once(": ")) else {
            break;
        };
        if value != "|" {
            found.insert(key.to_owned(), value.as_bytes().to_vec());
            continue;
        }
        let mut block = String::new();
        while let Some(next) = lines.next_if(|next| next.starts_with("    ")) {
            block.push_str(&next[4..]);
            block.push('\n');
        }
        found.insert(key.to_owned(), block.into_bytes());
    }
    found
}

/// The CSI example as the driver sets a volume of the example class up:
/// the remote object `deploy/csi/remote-origin.yaml` passes the driver's
/// checks and admits the example's namespace, its copy is laid out,
/// `agentfs init --include` takes it and the volume's own settings, and the
/// claim's annotations (deploy/csi/example/pvc.yaml) pass the driver's
/// checks and are installed as the volume's rules. Its remote is mirrored,
/// with its url logged as not built (`alarms`) and its credentials built,
/// and its rules place paths, its SQLite files as database groups.
#[test]
fn the_csi_example_remote_and_claim_load() {
    let origin = agentfs_contracts::name::RemoteName::parse("origin").unwrap();
    let object =
        agentfs_csi::remotes::RemoteObject::parse(&origin, &example_remote_object()).unwrap();
    let example = agentfs_contracts::name::Label::parse("agentfs-example").unwrap();
    object.admits(Some(&example)).unwrap();
    let annotations = example_annotations();
    assert_eq!(annotations.len(), 2, "{annotations:?}");
    let claim = agentfs_csi::claim::ClaimSettings::from_annotations(&annotations).unwrap();
    claim
        .check(agentfs_csi::claim::Source::Annotations)
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let definition = agentfs_csi::remotes::lay_out(&object, &dir.path().join("origin")).unwrap();
    let state = dir.path().join("state");
    let volume_config = dir.path().join("volume.config");
    std::fs::write(
        &volume_config,
        agentfs_csi::supervisor::volume_config(None, false, None),
    )
    .unwrap();
    let (exclude, attributes) = (dir.path().join("exclude"), dir.path().join("attributes"));
    std::fs::write(&exclude, claim.exclude_file()).unwrap();
    std::fs::write(&attributes, claim.attributes_file()).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentfs"));
    for (name, _) in std::env::vars_os() {
        let n = name.to_string_lossy();
        if n.starts_with("OTEL_") || n.starts_with("AGENTFS_") {
            cmd.env_remove(name);
        }
    }
    let out: Output = cmd
        .arg("--state")
        .arg(&state)
        .args(["init", "--volume", "example", "--include"])
        .arg(&definition)
        .arg("--include")
        .arg(&volume_config)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    agentfs_engine::operator_settings::install_rules(
        &state,
        agentfs_engine::operator_settings::RuleFiles {
            exclude: Some(&exclude),
            attributes: Some(&attributes),
        },
    )
    .unwrap();

    let settings = agentfs_engine::operator_settings::OperatorSettings::read(&state).unwrap();
    assert!(settings.missing_includes().is_empty());
    let gaps: BTreeSet<(String, String)> = settings
        .not_built()
        .into_iter()
        .map(|gap| (gap.key, gap.capability.as_str().to_owned()))
        .collect();
    assert!(
        gaps.contains(&("remote.origin.url".to_owned(), "alarms".to_owned())),
        "{gaps:?}"
    );
    assert!(
        !gaps
            .iter()
            .any(|(key, _)| key == "remote.origin.agentfscredentials"),
        "{gaps:?}"
    );

    let rules = rule_set(&agentfs_engine::tree_actor::rules_dir(&state));
    let kept = ["notes.md", "src/main.rs", "state.db"];
    let dropped = ["app.log", "tmp/scratch", "secrets/token"];
    let placed = placed(&rules, &[&kept[..], &dropped[..]].concat());
    assert_eq!(recorded(&placed, true), set(&kept));
    assert_eq!(recorded(&placed, false), set(&dropped));
}

/// The lines of a file under the repository without comments.
fn uncommented(path: &str) -> Vec<String> {
    std::fs::read_to_string(repo_root().join(path))
        .unwrap()
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .map(str::to_owned)
        .collect()
}

/// The lines of `deploy/sidecar/deployment.yaml` without comments.
fn sidecar_manifest() -> Vec<String> {
    uncommented("deploy/sidecar/deployment.yaml")
}

/// The shipped sidecar recovers in place after a crash.
#[test]
fn the_sidecar_recovers_stale_mounts() {
    let lines = sidecar_manifest();
    assert!(
        lines
            .iter()
            .any(|l| l.contains("name: AGENTFS_ON_STALE_MOUNT") && l.contains("value: recover")),
        "deploy/sidecar/deployment.yaml must set AGENTFS_ON_STALE_MOUNT to recover"
    );
}

/// The shipped sidecar seals the bare mount point, the fence for subPath
/// consumers while no daemon is mounted.
#[test]
fn the_sidecar_seals_the_mount_point() {
    let lines = sidecar_manifest();
    assert!(
        lines
            .iter()
            .any(|l| l.contains("name: AGENTFS_SEAL_MOUNTPOINT") && l.contains("value: \"true\"")),
        "deploy/sidecar/deployment.yaml must set AGENTFS_SEAL_MOUNTPOINT to \"true\""
    );
}

/// The workload mounts the shared emptyDir read-only: the fence while no
/// daemon is mounted.
#[test]
fn the_workload_mounts_the_emptydir_read_only() {
    let lines = sidecar_manifest();
    let start = lines
        .iter()
        .position(|l| l.trim() == "containers:")
        .expect("a containers: section");
    let workload = &lines[start..];
    let mount = workload
        .iter()
        .position(|l| l.contains("name: agentfs-mount"))
        .expect("the workload mounts agentfs-mount");
    let block: Vec<&String> = workload[mount..]
        .iter()
        .take_while(|l| !l.contains("volumes:"))
        .take(6)
        .collect();
    assert!(
        block.iter().any(|l| l.trim() == "readOnly: true"),
        "the workload's agentfs-mount must be readOnly: true: {block:?}"
    );
    assert!(
        block
            .iter()
            .any(|l| l.trim() == "recursiveReadOnly: Disabled"),
        "{block:?}"
    );
}

/// The tree engine's rule set from `deploy/<dir>`'s `exclude` and
/// `attributes`, as a volume builds it when it opens.
fn tree_rules(dir: &str) -> agentfs_rules::RuleSet {
    rule_set(&repo_root().join(dir))
}

/// The tree engine's rule set from the `exclude` and `attributes` files in
/// `dir`.
fn rule_set(dir: &Path) -> agentfs_rules::RuleSet {
    let texts = agentfs_rules::RuleTexts {
        exclude: std::fs::read(dir.join("exclude")).unwrap(),
        attributes: std::fs::read(dir.join("attributes")).unwrap(),
    };
    agentfs_rules::RuleSet::build(&texts)
        .unwrap_or_else(|e| panic!("{}: the tree engine refuses the rules: {e}", dir.display()))
}

/// Places every file of `layout` through `rules` as a workload makes it,
/// each directory first, and answers whether each file is recorded.
fn placed(rules: &agentfs_rules::RuleSet, layout: &[&str]) -> BTreeMap<String, bool> {
    use agentfs_rules::{NewKind, PathFacts, Placement};
    let mut dirs: BTreeMap<String, bool> = BTreeMap::new();
    let mut out = BTreeMap::new();
    for path in layout {
        let parts: Vec<&str> = path.split('/').collect();
        let mut untracked = false;
        for depth in 1..=parts.len() {
            let name = parts[..depth].join("/");
            let is_file = depth == parts.len();
            let facts = PathFacts {
                parent_untracked: untracked,
            };
            let tracked = if is_file {
                matches!(
                    rules.place(&name, NewKind::File, facts),
                    Placement::Tracked(_)
                )
            } else {
                *dirs.entry(name.clone()).or_insert_with(|| {
                    matches!(
                        rules.place(&name, NewKind::Dir, facts),
                        Placement::Tracked(_)
                    )
                })
            };
            if is_file {
                out.insert((*path).to_owned(), tracked);
            } else {
                untracked = !tracked;
            }
        }
    }
    out
}

/// The keys of `deploy/<dir>/config`, read as the operator settings file's
/// include, that tree volumes log as not built: key and capability.
fn not_built(config: &str) -> BTreeSet<(String, String)> {
    let state = tempfile::tempdir().unwrap();
    agentfs_engine::operator_settings::write_includes(state.path(), &[repo_root().join(config)])
        .unwrap();
    let settings = agentfs_engine::operator_settings::OperatorSettings::read(state.path()).unwrap();
    assert!(settings.missing_includes().is_empty(), "{config}");
    settings
        .not_built()
        .into_iter()
        .map(|gap| (gap.key, gap.capability.as_str().to_owned()))
        .collect()
}

fn recorded(placed: &BTreeMap<String, bool>, want: bool) -> BTreeSet<String> {
    placed
        .iter()
        .filter(|(_, tracked)| **tracked == want)
        .map(|(path, _)| path.clone())
        .collect()
}

#[test]
fn the_sidecar_rules_place_paths_on_the_tree_engine() {
    let rules = tree_rules("deploy/sidecar/config");
    // *.log and tmp/ are not recorded when new, secrets/** never.
    let kept = ["notes.md", "src/main.rs"];
    let dropped = ["app.log", "tmp/scratch", "secrets/token"];
    let placed = placed(&rules, &[&kept[..], &dropped[..]].concat());
    assert_eq!(recorded(&placed, true), set(&kept));
    assert_eq!(recorded(&placed, false), set(&dropped));
}

/// A config whose remote `origin` is mirrored: its url logged
/// `alarms` (pushes run, failures only logged), its credentials built and
/// not listed, and `agentfs.pushInterval` not built (`push`). The examples'
/// remotes are `https://`, which tree volumes reach through the `git`
/// program in every build: the `https` feature is the recording engine's.
fn assert_mirrored(gaps: &BTreeSet<(String, String)>) {
    assert!(
        gaps.contains(&("remote.origin.url".to_owned(), "alarms".to_owned())),
        "{gaps:?}"
    );
    assert!(
        gaps.contains(&("agentfs.pushinterval".to_owned(), "push".to_owned())),
        "{gaps:?}"
    );
    assert!(
        !gaps
            .iter()
            .any(|(key, _)| key == "remote.origin.agentfscredentials"),
        "{gaps:?}"
    );
}

#[test]
fn the_sidecar_settings_mirror_origin() {
    assert_mirrored(&not_built("deploy/sidecar/config/config"));
}

/// Hermes' rules record every file in its home: its definitions, its
/// settings (its `.env` and `auth.json` among them), sessions, logs,
/// checkpoints (bare git stores, kept whole) and the tool containers' homes,
/// and its SQLite databases, each database a group with its journals
/// (docs/trees.md, "Members and points"), and a nested repository, such as a
/// skill cloned with git, its `.git` kept whole. Only a database's `-shm`,
/// which SQLite rebuilds, is not recorded.
#[test]
fn the_hermes_rules_record_everything_in_hermes_home() {
    let rules = tree_rules("deploy/examples/hermes");
    let definitions = [
        "SOUL.md",
        "config.yaml",
        ".env",
        "auth.json",
        "skills/a/SKILL.md",
        "skills/a/scripts/run.sh",
        "skills/a/.env",
        "skills/a/auth.json",
        "skills/a/logs/run.log",
        "profiles/p/SOUL.md",
        "profiles/p/config.yaml",
        "profiles/p/profile.yaml",
        "profiles/p/.env",
        "profiles/p/auth.json",
        "profiles/p/skills/x.md",
        "profiles/p/sessions/s.json",
        "profiles/p/logs/x.log",
        "sessions/s.json",
        "logs/agent.log",
        "logs/errors.log",
        "checkpoints/store/HEAD",
        "checkpoints/store/objects/ab/cdef0123",
        "checkpoints/store/refs/hermes/0123456789abcdef",
        "memories/MEMORY.md",
        "cron/jobs.json",
        "sandboxes/docker/home/agentfs-home.txt",
        // A nested repository: a skill cloned with git.
        "skills/cloned/.git/HEAD",
        "skills/cloned/SKILL.md",
    ];
    let databases = [
        "state.db",
        "state.db-wal",
        "state.db-journal",
        "response_store.db",
        "profiles/p/memory.db",
        "profiles/p/memory.db-journal",
        "sessions/s.db",
        "skills/a/cache.sqlite3",
        "skills/a/cache.sqlite3-wal",
        "kanban.sqlite",
    ];
    let dropped = ["state.db-shm", "skills/a/cache.sqlite3-shm"];
    let placed = placed(
        &rules,
        &[&definitions[..], &databases[..], &dropped[..]].concat(),
    );
    assert_eq!(
        recorded(&placed, true),
        set(&[&definitions[..], &databases[..]].concat())
    );
    assert_eq!(recorded(&placed, false), set(&dropped));
    let facts = agentfs_rules::PathFacts::default();
    for path in databases {
        let agentfs_rules::Placement::Tracked(form) =
            rules.place(path, agentfs_rules::NewKind::File, facts)
        else {
            panic!("{path} is not recorded");
        };
        assert_eq!(
            form.group().map(|group| group.kind),
            Some(agentfs_contracts::forms::GroupKind::Sqlite),
            "{path} must be a member of its database's group"
        );
        assert_eq!(form.keep, agentfs_contracts::forms::Keep::Pieces, "{path}");
    }
    // Hermes' checkpoints are bare repositories (`checkpoints/** binary`)
    // and a nested repository's `.git` is a git directory: each file kept
    // whole, never merged by lines. Its definitions are lines.
    let whole = [
        "checkpoints/c1/HEAD",
        "checkpoints/c1/objects/ab/cd",
        "checkpoints/store/refs/hermes/0123456789abcdef",
        "skills/cloned/.git/HEAD",
    ];
    let lines = ["config.yaml", "SOUL.md", "skills/cloned/SKILL.md"];
    for (paths, keep) in [
        (&whole[..], agentfs_contracts::forms::Keep::Whole),
        (&lines[..], agentfs_contracts::forms::Keep::Lines),
    ] {
        for path in paths {
            let agentfs_rules::Placement::Tracked(form) =
                rules.place(path, agentfs_rules::NewKind::File, facts)
            else {
                panic!("{path} is not recorded");
            };
            assert_eq!(form.keep, keep, "{path}");
        }
    }
}

#[test]
fn the_hermes_settings_mirror_the_remote_and_build_the_patch_source() {
    let gaps = not_built("deploy/examples/hermes/config");
    assert_mirrored(&gaps);
    // The patch source is built: no patch key is a gap.
    assert!(
        !gaps.iter().any(|(_, capability)| capability == "patches"),
        "{gaps:?}"
    );
    // `agentfs.nested` is deleted: a config that sets it does not read,
    // and none is listed.
    assert!(
        !gaps.iter().any(|(key, _)| key == "agentfs.nested"),
        "{gaps:?}"
    );
}

/// The sidecar chart sets what the manifest does: `recover`, the sealed
/// mount point and the workload's read-only emptyDir.
#[test]
fn the_sidecar_chart_recovers_seals_and_fences() {
    let values = uncommented("charts/agentfs-sidecar/values.yaml");
    assert!(
        values.iter().any(|l| l.trim() == "onStaleMount: recover"),
        "{values:?}"
    );
    assert!(
        values.iter().any(|l| l.trim() == "sealMountpoint: true"),
        "{values:?}"
    );
    let template =
        std::fs::read_to_string(repo_root().join("charts/agentfs-sidecar/templates/_sidecar.tpl"))
            .unwrap();
    for wanted in [
        "{ name: AGENTFS_ON_STALE_MOUNT, value: {{ .onStaleMount }} }",
        "{ name: AGENTFS_SEAL_MOUNTPOINT, value: {{ .sealMountpoint | toString | quote }} }",
        "args: [mount, /agentfs/workspace]",
        "mountPath: /data/state/history.git/info/exclude",
        "mountPath: /data/state/history.git/info/attributes",
    ] {
        assert!(template.contains(wanted), "the chart lacks {wanted}");
    }
    let mount = template
        .split("define \"agentfs-sidecar.workspaceMount\"")
        .nth(1)
        .and_then(|rest| rest.split("{{- end }}").next())
        .expect("the workspaceMount helper");
    assert!(mount.contains("readOnly: true"), "{mount}");
    assert!(mount.contains("recursiveReadOnly: Disabled"), "{mount}");
}

/// The sidecar's rule files sit where the tree engine reads them.
#[test]
fn the_sidecar_mounts_the_rules_under_history_git() {
    let lines = sidecar_manifest();
    for name in ["exclude", "attributes"] {
        assert!(
            lines.iter().any(|l| l.contains(&format!(
                "mountPath: /data/state/history.git/info/{name}, subPath: {name}"
            ))),
            "deploy/sidecar/deployment.yaml must mount {name} at history.git/info"
        );
    }
}

/// No manifest of the tree engine names `AGENTFS_ROOT` or a backing tree:
/// `init` and `mount` exit 1 on `--root`, and a tree volume has none.
#[test]
fn no_tree_manifest_names_a_backing_tree() {
    let mut files = Vec::new();
    for dir in [
        "deploy/sidecar",
        "deploy/examples/helm-sidecar",
        "deploy/examples/hermes",
        "charts/agentfs-sidecar",
        "examples/docker",
        "ci/k8s",
        "ci/hermes/compose.yaml",
        "ci/hermes/k8s/before",
        "ci/hermes/k8s/common",
        "ci/hermes/k8s/sidecar",
        "ci/hermes/k8s/fence",
    ] {
        collect(&repo_root().join(dir), &mut files);
    }
    assert!(files.len() > 10, "{files:?}");
    for file in files {
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        for line in text.lines().filter(|l| !l.trim_start().starts_with('#')) {
            assert!(
                !line.contains("AGENTFS_ROOT")
                    && !line.contains("/data/backing")
                    && !line.contains("/data/state/git/"),
                "{}: {line}",
                file.display()
            );
        }
    }
}

fn collect(path: &Path, out: &mut Vec<PathBuf>) {
    if path.is_dir() {
        for entry in std::fs::read_dir(path).unwrap() {
            collect(&entry.unwrap().path(), out);
        }
    } else {
        out.push(path.to_owned());
    }
}
