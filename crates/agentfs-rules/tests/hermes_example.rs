//! The Hermes example's rules (deploy/examples/hermes) on a tree volume:
//! sessions, logs and checkpoints stay out; the agent's definitions and
//! settings, its `.env` and `auth.json` among them, are recorded; its
//! SQLite databases are recorded as database groups, each database with
//! its journals, and a `-shm` never.

use agentfs_contracts::forms::{Form, Group, GroupKind, Keep, When};
use agentfs_rules::{Nested, NewKind, PathFacts, Placement, RuleSet, RuleTexts};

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
fn sessions_logs_and_a_databases_shm_stay_out() {
    let rules = hermes();
    for path in [
        "state.db-shm",
        "sessions/x.json",
        "sessions/x.db",
        "logs/a.log",
        "checkpoints/x",
        "memories/MEMORY.md",
        "cache.sqlite3",
        "profiles/p/sessions/x",
    ] {
        assert!(
            matches!(place_new(&rules, path), Placement::Untracked(_)),
            "{path} must not be recorded"
        );
    }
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
    ] {
        assert_eq!(
            place_new(&rules, path),
            Placement::Tracked(MEMBER),
            "{path} must be recorded as a member of its database's group"
        );
    }
}

#[test]
fn the_agents_definitions_and_settings_are_recorded() {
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
    ] {
        assert_eq!(
            place_new(&rules, path),
            Placement::Tracked(Form::LINES),
            "{path}"
        );
    }
}

#[test]
fn a_shm_and_sessions_are_marked_never_record_even_where_the_allowlist_would_take_them() {
    let rules = hermes();
    for path in ["profiles/p/x.db-shm", "sessions/x.db"] {
        assert!(rules.never_records(path), "{path}");
    }
    for path in [
        "state.db",
        "state.db-journal",
        "profiles/p/x.db",
        ".env",
        "skills/s/.env",
        "skills/auth.json",
        "profiles/p/auth.json",
    ] {
        assert!(!rules.never_records(path), "{path}");
    }
}
