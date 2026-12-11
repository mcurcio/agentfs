//! The Hermes example's rules (deploy/examples/hermes) on a tree volume:
//! every file in Hermes' home is recorded, sessions, logs, checkpoints,
//! `.env` and `auth.json` among them; its SQLite databases, under each name
//! Hermes gives them, are recorded as database groups, each database with
//! its journals, and a `-shm` never.

use agentfs_contracts::forms::{Form, Group, GroupKind, Keep, When};
use agentfs_rules::{NewKind, PathFacts, Placement, RuleSet, RuleTexts, Untracked};

fn hermes() -> RuleSet {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/examples/hermes");
    let texts = RuleTexts {
        exclude: std::fs::read(dir.join("exclude")).unwrap(),
        attributes: std::fs::read(dir.join("attributes")).unwrap(),
    };
    RuleSet::build(&texts).unwrap()
}

/// Where `path` lands when each directory above it is made first, as a
/// workload makes them: a directory the rules leave out takes its children
/// with it.
fn place_new(rules: &RuleSet, path: &str) -> Placement {
    let mut parent_untracked = false;
    let parts: Vec<&str> = path.split('/').collect();
    for i in 1..parts.len() {
        let dir = parts[..i].join("/");
        let facts = PathFacts { parent_untracked };
        parent_untracked = !matches!(
            rules.place(&dir, NewKind::Dir, facts),
            Placement::Tracked(_)
        );
    }
    rules.place(path, NewKind::File, PathFacts { parent_untracked })
}

/// A SQLite database group's member: recorded at its group's points, kept
/// as pieces.
const MEMBER: Form = Form {
    when: When::Points(Group {
        kind: GroupKind::Sqlite,
    }),
    keep: Keep::Pieces,
};

#[test]
fn only_a_databases_shm_stays_out() {
    let rules = hermes();
    for path in [
        "state.db-shm",
        "profiles/p/state.db-shm",
        "cache.sqlite-shm",
        "cache.sqlite3-shm",
    ] {
        assert_eq!(
            place_new(&rules, path),
            Placement::Untracked(Untracked::Rebuilt),
            "{path}: a database's -shm is rebuilt, never recorded"
        );
    }
}

/// A nested repository, such as a skill cloned with git, is recorded: its
/// `.git` and the files in it whole, its working tree as lines
/// (docs/trees.md, "Nested repositories").
#[test]
fn nested_repositories_are_recorded() {
    let rules = hermes();
    assert_eq!(
        rules.place("skills/cloned/.git", NewKind::Dir, PathFacts::default()),
        Placement::Tracked(Form::LINES)
    );
    for path in [
        "skills/cloned/.git/HEAD",
        "skills/cloned/.git/index",
        "skills/cloned/.git/objects/ab/cdef0123",
    ] {
        assert_eq!(
            place_new(&rules, path),
            Placement::Tracked(Form::WHOLE),
            "{path}"
        );
    }
    assert_eq!(
        place_new(&rules, "skills/cloned/SKILL.md"),
        Placement::Tracked(Form::LINES)
    );
}

#[test]
fn the_databases_and_their_journals_are_members_of_their_groups() {
    let rules = hermes();
    for path in [
        "state.db",
        "state.db-wal",
        "state.db-journal",
        "state.db-mj0A1B2C3D",
        "response_store.db",
        "profiles/p/state.db",
        "profiles/p/state.db-journal",
        "sessions/x.db",
        "cache.sqlite",
        "cache.sqlite-wal",
        "cache.sqlite3",
        "cache.sqlite3-journal",
        "skills/s/data.sqlite3-mj01",
    ] {
        assert_eq!(
            place_new(&rules, path),
            Placement::Tracked(MEMBER),
            "{path} must be recorded as a member of its database's group"
        );
    }
}

/// Everything else in Hermes' home is recorded as lines: its definitions
/// and settings, sessions, logs, memories, cron jobs and the tool
/// containers' homes. Its checkpoints are recorded whole
/// ([`checkpoints_are_recorded_whole`]).
#[test]
fn everything_else_is_recorded() {
    let rules = hermes();
    for path in [
        "SOUL.md",
        "config.yaml",
        ".env",
        "auth.json",
        "skills/s/SKILL.md",
        "skills/s/.env",
        "skills/s/auth.json",
        "profiles/p/SOUL.md",
        "profiles/p/config.yaml",
        "profiles/p/.env",
        "profiles/p/auth.json",
        "profiles/p/skills/s/x",
        "profiles/p/profile.yaml",
        "sessions/sessions.json",
        "sessions/x.jsonl",
        "logs/agent.log",
        "logs/errors.log",
        "profiles/p/sessions/x",
        "profiles/p/logs/agent.log",
        "skills/s/logs/run.log",
        "memories/MEMORY.md",
        "cron/jobs.json",
        "sandboxes/docker/home/agentfs-home.txt",
    ] {
        assert_eq!(
            place_new(&rules, path),
            Placement::Tracked(Form::LINES),
            "{path}"
        );
    }
}

/// Hermes' checkpoints, a bare git store (`GIT_DIR` at `checkpoints/store`,
/// upstream `agent/checkpoints/manager.py`) with no `.git` component, are
/// recorded whole by the example's `checkpoints/** binary`, as a nested
/// repository's `.git` is.
#[test]
fn checkpoints_are_recorded_whole() {
    let rules = hermes();
    for path in [
        "checkpoints/store/HEAD",
        "checkpoints/store/config",
        "checkpoints/store/info/exclude",
        "checkpoints/store/objects/ab/cdef0123",
        "checkpoints/store/objects/pack/pack-1.pack",
        "checkpoints/store/refs/hermes/0123456789abcdef",
        "checkpoints/0123456789abcdef/HERMES_WORKDIR",
    ] {
        assert_eq!(
            place_new(&rules, path),
            Placement::Tracked(Form::WHOLE),
            "{path}"
        );
    }
}

#[test]
fn nothing_is_marked_never_record() {
    let rules = hermes();
    for path in [
        "state.db",
        "state.db-shm",
        "sessions/x.json",
        "logs/agent.log",
        "checkpoints/store/HEAD",
        "profiles/p/x.db",
        ".env",
        "skills/s/.env",
        "skills/auth.json",
        "profiles/p/auth.json",
    ] {
        assert!(!rules.never_records(path), "{path}");
    }
}

/// The example's SQLite lines are the CSI driver's, verbatim and in order:
/// [`agentfs_rules::SQLITE_GROUP_ATTRIBUTES`] is their one home.
#[test]
fn the_sqlite_lines_are_the_constant() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/examples/hermes");
    let text = std::fs::read_to_string(dir.join("attributes")).unwrap();
    assert!(
        text.contains(agentfs_rules::SQLITE_GROUP_ATTRIBUTES),
        "deploy/examples/hermes/attributes must hold SQLITE_GROUP_ATTRIBUTES verbatim"
    );
}
