//! A tracked file's form, Rules' answer for its name: when it is recorded
//! (the trigger half) and how history keeps it (the store half); and where a
//! name's bytes are served between steps, the views' only answer
//! (docs/target-architecture/future/storage-forms.md).
//!
//! A database group's members are [`When::Points`] and [`Keep::Pieces`],
//! served as [`Serving::Reported`]: ordinary files of the tree's untracked
//! area whose calls the views report (docs/target-architecture/future/database-groups.md).

use serde::{Deserialize, Serialize};

/// A tracked file's form: Rules' answer for its name, asked whenever a name
/// is placed and kept in the object's state. Directories and links are
/// always [`Form::LINES`]. Stored as
/// `{"when":"close","keep":"lines"}`, and skipped where it is
/// [`Form::LINES`], so today's records keep their bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Form {
    /// The trigger half: when a step records the file.
    pub when: When,
    /// The store half: how history keeps the file.
    pub keep: Keep,
}

impl Form {
    /// Every tracked file's form before database groups: recorded at its last
    /// close, kept as lines.
    pub const LINES: Self = Self {
        when: When::Close,
        keep: Keep::Lines,
    };

    /// [`Form::LINES`], for serde's `default`.
    pub fn lines() -> Self {
        Self::LINES
    }

    /// Whether this is [`Form::LINES`], for serde's `skip_serializing_if`.
    pub fn is_lines(&self) -> bool {
        *self == Self::LINES
    }
}

/// When a tracked file is recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum When {
    /// At the last close of a write-open: every tracked file but a member.
    Close,
    /// At its group's points: `agentfs.commit=fsync`, with `agentfs.group`
    /// naming the group's kind (a group of one without it).
    Points(Group),
}

/// How history keeps a tracked file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Keep {
    /// A blob and a line map: merged line by line.
    Lines,
    /// Pieces of a fixed size, each a blob, won or lost whole: a member.
    Pieces,
}

/// A group of files recorded at one instant, its points: a database and its
/// journal files, or one file (`agentfs.commit=fsync` alone).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Group {
    /// Which names besides its main file are its members.
    pub kind: GroupKind,
}

/// A group's kind: the member names of its main file, known from the names
/// alone, never from a file's bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GroupKind {
    /// SQLite's: the database, `-wal`, `-journal` and `-mj*`; `-shm` is
    /// rebuilt by SQLite and never a member.
    Sqlite,
    /// `agentfs.commit=fsync` without `agentfs.group`: the file alone.
    One,
}

/// A member's part in its group.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Role {
    /// The main file: the database.
    Main,
    /// SQLite's write-ahead log, `<main>-wal`.
    Wal,
    /// SQLite's rollback journal, `<main>-journal`: while it is there and
    /// not empty it is hot, and its unlink or cut to zero is a commit.
    Journal,
    /// SQLite's super-journal of a transaction across attached databases,
    /// `<main>-mj<suffix>`.
    SuperJournal,
}

impl GroupKind {
    /// The part `path` plays in the group whose main file is `main`, or
    /// `None` for a name that is not one of its members (`-shm` among them).
    pub fn role(self, main: &str, path: &str) -> Option<Role> {
        if path == main {
            return Some(Role::Main);
        }
        match self {
            Self::One => None,
            Self::Sqlite => match path.strip_prefix(main)? {
                "-wal" => Some(Role::Wal),
                "-journal" => Some(Role::Journal),
                rest if rest.starts_with("-mj") => Some(Role::SuperJournal),
                _ => None,
            },
        }
    }
}

/// Where a name's bytes live between steps: the views route a call by it and
/// never ask Rules or see a form.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Serving {
    /// Close-to-open through the journal ([`When::Close`]).
    Journal,
    /// An ordinary file of the tree's untracked area whose every call the
    /// view reports to the engine before and after it ([`When::Points`]).
    Reported,
    /// The tree's untracked area.
    Untracked,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sqlite_group_knows_its_members_by_name_and_never_its_shm() {
        let role = |path| GroupKind::Sqlite.role("d/state.db", path);
        assert_eq!(role("d/state.db"), Some(Role::Main));
        assert_eq!(role("d/state.db-wal"), Some(Role::Wal));
        assert_eq!(role("d/state.db-journal"), Some(Role::Journal));
        assert_eq!(role("d/state.db-mj01AB23CD"), Some(Role::SuperJournal));
        for other in [
            "d/state.db-shm",
            "d/state.dbx",
            "d/state.db-walx",
            "state.db",
            "d/other.db",
        ] {
            assert_eq!(role(other), None, "{other}");
        }
    }

    #[test]
    fn a_group_of_one_has_its_main_file_only() {
        assert_eq!(GroupKind::One.role("app.log", "app.log"), Some(Role::Main));
        assert_eq!(GroupKind::One.role("app.log", "app.log-wal"), None);
    }

    /// A member's form is stored by its kind's name; a lines form keeps
    /// today's text.
    #[test]
    fn forms_are_stored_by_name() {
        let member = Form {
            when: When::Points(Group {
                kind: GroupKind::Sqlite,
            }),
            keep: Keep::Pieces,
        };
        let text = serde_json::to_string(&member).unwrap();
        assert_eq!(
            text,
            r#"{"when":{"points":{"kind":"sqlite"}},"keep":"pieces"}"#
        );
        assert_eq!(serde_json::from_str::<Form>(&text).unwrap(), member);
        assert_eq!(
            serde_json::to_string(&Form::LINES).unwrap(),
            r#"{"when":"close","keep":"lines"}"#
        );
    }
}
