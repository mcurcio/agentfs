//! The Hermes example's rules (deploy/examples/hermes) on a tree volume:
//! every file in Hermes' home is recorded, sessions, logs, checkpoints,
//! `.env` and `auth.json` among them; its SQLite databases, under each name
//! Hermes gives them, are recorded as database groups, each database with
//! its journals, and a `-shm` never.

use agentfs_contracts::forms::{Form, Group, GroupKind, Keep, When};
use agentfs_rules::{Nested, NewKind, PathFacts, Placement, RuleSet, RuleTexts, Untracked};

fn hermes() -> RuleSet {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/examples/hermes");
    let texts = RuleTexts {
        exclude: std::fs::read(dir.join("exclude")).unwrap(),
        attributes: std::fs::read(dir.join("attributes")).unwrap(),
    };
    RuleSet::build(&texts, Nested::Exclude).unwrap()
}

/// Where `path` lands when each directory above it is made first, as a
/// workload makes them: a directory the rules leave out takes its children
/// with it.
fn place_new(rules: &RuleSet, path: &str) -> Placement {
    let mut parent_untracked = false;
    let parts: Vec<&str> = path.split('/').collect();
    for i in 1..parts.len() {
        let dir = parts[..i].join("/");
        let facts = PathFacts {
            parent_untracked,
            inside_repository: false,
        };
        parent_untracked = !matches!(
            rules.place(&dir, NewKind::Dir, facts),
            Placement::Tracked(_)
        );
    }
    let facts = PathFacts {
        parent_untracked,
        inside_repository: false,
    };
    rules.place(path, NewKind::File, facts)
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
fn only_a_databases_shm_and_nested_repositories_stay_out() {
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
    // A nested repository's files: tree volumes build only
    // `agentfs.nested = exclude` (docs/trees.md, "Limits").
    let facts = PathFacts {
        parent_untracked: false,
        inside_repository: false,
    };
    assert_eq!(
        rules.place("skills/cloned/.git", NewKind::Dir, facts),
        Placement::Untracked(Untracked::GitDir)
    );
    let inside = PathFacts {
        parent_untracked: false,
        inside_repository: true,
    };
    assert_eq!(
        rules.place("skills/cloned/SKILL.md", NewKind::File, inside),
        Placement::Untracked(Untracked::InsideRepository)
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
/// and settings, sessions, logs, memories, cron jobs, the tool containers'
/// homes, and its checkpoints, a bare git store (`GIT_DIR` at
/// `checkpoints/store`, upstream `agent/checkpoints/manager.py`) with no
/// `.git` component.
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
            Placement::Tracked(Form::LINES),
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
