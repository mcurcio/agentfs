//! A volume's rule set: where each new name of a tree lives, recorded or in
//! the tree's untracked area (docs/trees.md, "Rules and the untracked
//! area"). Rules decide only for new names, as git's do for untracked
//! paths: a tracked path stays recorded whatever they say, so the caller
//! asks only when it makes a name.

use alloc::borrow::ToOwned;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use agentfs_contracts::forms::{Form, Group, GroupKind, Keep, When};
use agentfs_contracts::paths::within_git_dir;

use crate::operator::{AttrState, OperatorRules};

/// The operator's rule files as read: `info/exclude` and `info/attributes`.
/// A missing file is empty.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuleTexts {
    pub exclude: Vec<u8>,
    pub attributes: Vec<u8>,
}

/// The kind of entry a call makes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewKind {
    File,
    Dir,
    Symlink,
    Fifo,
    Socket,
}

/// What the caller observed around the new name.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PathFacts {
    /// The directory the name is made in is itself untracked.
    pub parent_untracked: bool,
}

/// Where a new name lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Placement {
    /// In the tree: recorded, with this form. Directories and links are
    /// always [`Form::LINES`].
    Tracked(Form),
    /// In the tree's untracked area, for this reason.
    Untracked(Untracked),
}

/// Why a new name is not recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Untracked {
    /// Its directory is untracked.
    UnderUntrackedDir,
    /// A FIFO or a socket.
    Special,
    /// `-agentfs` in `info/attributes`.
    NeverRecord,
    /// Excluded by `info/exclude`, by this pattern as written.
    Ignored { pattern: String },
    /// A group's `-shm`: SQLite rebuilds it, so it is never a member.
    Rebuilt,
}

impl fmt::Display for Untracked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnderUntrackedDir => f.write_str("its directory is not recorded"),
            Self::Special => f.write_str("FIFOs and sockets are never recorded"),
            Self::NeverRecord => f.write_str("marked -agentfs in info/attributes"),
            Self::Ignored { pattern } => write!(f, "ignored by info/exclude ({pattern})"),
            Self::Rebuilt => f.write_str("a database's -shm is rebuilt, never recorded"),
        }
    }
}

/// A rule the tree views do not build, refused when the volume opens: a
/// rule silently ignored would record what the operator meant to keep out.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RulesError {
    #[error("info/attributes line {line}: {attribute} is not built for tree volumes")]
    NotBuilt { line: u32, attribute: String },
    #[error("info/attributes line {line}: {attribute}: {reason}")]
    BadValue {
        line: u32,
        attribute: String,
        reason: String,
    },
    /// A line that would record part of a group: `agentfs.group` without
    /// `agentfs.commit=fsync`, or a kind no group has.
    #[error("info/attributes line {line}: {reason}")]
    Group { line: u32, reason: String },
}

/// `*.db`, `*.sqlite`, `*.sqlite3` and each one's `-*` siblings as
/// database groups: each database with its `-wal`, `-journal` and `-mj*`
/// files, recorded at its commits, whole (docs/trees.md, "Members and
/// points"); a `-shm` is in its group, so the group's own rule keeps it
/// out. Composers put it ahead of the operator's own attributes, so a later
/// line wins attribute by attribute (`x.db -agentfs` keeps a database out).
/// The CSI driver writes it for every claim whose `sqlite` switch is on.
pub const SQLITE_GROUP_ATTRIBUTES: &str = "\
*.db agentfs.commit=fsync agentfs.group=sqlite
*.db-* agentfs.commit=fsync agentfs.group=sqlite
*.sqlite agentfs.commit=fsync agentfs.group=sqlite
*.sqlite-* agentfs.commit=fsync agentfs.group=sqlite
*.sqlite3 agentfs.commit=fsync agentfs.group=sqlite
*.sqlite3-* agentfs.commit=fsync agentfs.group=sqlite
";

/// A volume's `info/attributes` as a claim's settings compose it: the
/// SQLite lines ([`SQLITE_GROUP_ATTRIBUTES`]) when `sqlite` is on, else a
/// `-agentfs` line for each of their patterns, then the claim's own
/// `attributes`, so a claim's line wins attribute by attribute. The CSI
/// driver writes it into each volume; the files bridge judges names by it.
pub fn claim_attributes(sqlite: bool, attributes: &str) -> String {
    let mut text = if sqlite {
        SQLITE_GROUP_ATTRIBUTES.to_owned()
    } else {
        SQLITE_GROUP_ATTRIBUTES
            .lines()
            .filter_map(|line| line.split_whitespace().next())
            .map(|pattern| format!("{pattern} -agentfs\n"))
            .collect()
    };
    if !attributes.is_empty() {
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(attributes);
        if !text.ends_with('\n') {
            text.push('\n');
        }
    }
    text
}

/// The record attribute: `-agentfs` keeps a path out of history.
const RECORD: &str = "agentfs";
/// Git's merge attribute: `-merge` (or `binary`, git's macro for
/// `-diff -merge -text`) keeps a new file whole.
const MERGE: &str = "merge";
/// When a file is recorded: `agentfs.commit=fsync` makes it a group's
/// member, recorded at its group's points.
const COMMIT: &str = "agentfs.commit";
/// The one value [`COMMIT`] takes.
const AT_FSYNC: &str = "fsync";
/// A group's kind: `agentfs.group=sqlite` (with [`COMMIT`]).
const GROUP: &str = "agentfs.group";

/// One volume's rules, built once when it opens. `Send + Sync`.
#[derive(Debug)]
pub struct RuleSet {
    operator: OperatorRules,
}

impl RuleSet {
    /// Builds the rule set from the operator's files.
    ///
    /// # Errors
    ///
    /// [`RulesError::NotBuilt`] for any `agentfs.<name>` attribute but
    /// `agentfs.commit` and `agentfs.group`, for either in a macro, and for
    /// `filter=lfs`; [`RulesError::BadValue`] for `agentfs=<value>` and an
    /// `agentfs.commit` that is not `fsync`; [`RulesError::Group`] for
    /// `agentfs.group` without `agentfs.commit=fsync` on its line, or a kind
    /// no group has. Other git attributes are accepted and unused.
    pub fn build(texts: &RuleTexts) -> Result<Self, RulesError> {
        check_attributes(&texts.attributes)?;
        Ok(Self {
            operator: OperatorRules::parse(&texts.exclude, &texts.attributes),
        })
    }

    /// No operator rule: only the built-ins place a name untracked.
    pub fn empty() -> Self {
        Self {
            operator: OperatorRules::parse(b"", b""),
        }
    }

    /// Where a new name lives. Judged in this order, first match wins: an
    /// untracked parent; a FIFO or socket (git's fsmonitor socket among
    /// them); `-agentfs`; `info/exclude`; else tracked: a file within a
    /// git directory ([`within_git_dir`]: a nested repository's `.git`, or a
    /// gitfile) as [`Form::WHOLE`], never a group's member, since the
    /// crossing rules judge its files one at a time; a group's `-shm`
    /// untracked ([`Untracked::Rebuilt`]); a file `agentfs.commit=fsync`
    /// marks as a member of its group ([`When::Points`], [`Keep::Pieces`]);
    /// one `info/attributes` unsets `merge` for (`-merge`, `binary`) as
    /// [`Form::WHOLE`]; any other name as [`Form::LINES`]. A nested
    /// repository is recorded as written (docs/trees.md, "Nested
    /// repositories"). Pure and total.
    pub fn place(&self, path: &str, kind: NewKind, facts: PathFacts) -> Placement {
        let untracked = if facts.parent_untracked {
            Untracked::UnderUntrackedDir
        } else if matches!(kind, NewKind::Fifo | NewKind::Socket) {
            Untracked::Special
        } else if self.never_records(path) {
            Untracked::NeverRecord
        } else if let Some(pattern) = self.operator.ignored(path, kind == NewKind::Dir) {
            Untracked::Ignored { pattern }
        } else if kind == NewKind::File && within_git_dir(path).is_some() {
            // Before groups: the crossing rules judge a git directory's files
            // one at a time, so a group there would not land whole (R16.2).
            return Placement::Tracked(Form::WHOLE);
        } else {
            return match self.group_of(path, kind) {
                Some(None) => Placement::Untracked(Untracked::Rebuilt),
                Some(Some(group)) => Placement::Tracked(Form {
                    when: When::Points(group),
                    keep: Keep::Pieces,
                }),
                None if kind == NewKind::File && self.kept_whole(path) => {
                    Placement::Tracked(Form::WHOLE)
                }
                None => Placement::Tracked(Form::LINES),
            };
        };
        Placement::Untracked(untracked)
    }

    /// The group a new file at `path` is a member of: `None` for no group
    /// (not `agentfs.commit=fsync`, or not a file), `Some(None)` for a
    /// group's `-shm`, which is never a member.
    fn group_of(&self, path: &str, kind: NewKind) -> Option<Option<Group>> {
        if kind != NewKind::File {
            return None;
        }
        let attributes = self.operator.attributes(path);
        let value = |name: &str| match attributes.get(name) {
            Some(Some(AttrState::Value(value))) => Some(value.as_str()),
            _ => None,
        };
        if value(COMMIT) != Some(AT_FSYNC) {
            return None;
        }
        let kind = match value(GROUP) {
            Some(group) => group_kind(group)?,
            None => GroupKind::One,
        };
        Some(kind.member(path).map(|_| Group { kind }))
    }

    /// Whether `info/attributes` unsets `merge` for `path`: `-merge`, or
    /// `binary`.
    fn kept_whole(&self, path: &str) -> bool {
        self.operator.attributes(path).get(MERGE) == Some(&Some(AttrState::Unset))
    }

    /// Whether `-agentfs` marks `path`.
    pub fn never_records(&self, path: &str) -> bool {
        self.operator.attributes(path).get(RECORD) == Some(&Some(AttrState::Unset))
    }
}

/// The files bridge asks a volume's rules through this port: a name it
/// projects is one these rules place in the tree with a form kept by lines
/// or whole, never a database group's member.
impl agentfs_contracts::bridge::Recorded for RuleSet {
    fn records(&self, name: &str, kind: agentfs_contracts::bridge::NameKind) -> bool {
        use agentfs_contracts::bridge::NameKind;
        let kind = match kind {
            NameKind::File => NewKind::File,
            NameKind::Link => NewKind::Symlink,
            NameKind::Dir => NewKind::Dir,
        };
        matches!(
            self.place(name, kind, PathFacts::default()),
            Placement::Tracked(Form {
                when: When::Close,
                ..
            })
        )
    }
}

/// The group kind `agentfs.group=<value>` names.
fn group_kind(value: &str) -> Option<GroupKind> {
    match value {
        "sqlite" => Some(GroupKind::Sqlite),
        _ => None,
    }
}

/// Refuses every attribute assignment the tree views do not build, line by
/// line, macro definitions included.
fn check_attributes(text: &[u8]) -> Result<(), RulesError> {
    for (i, line) in text.split(|b| *b == b'\n').enumerate() {
        let line_no = u32::try_from(i + 1).unwrap_or(u32::MAX);
        let line = String::from_utf8_lossy(line);
        let line = line.trim_start();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(rest) = after_pattern(line) else {
            continue;
        };
        let macro_line = line.starts_with("[attr]");
        let mut commit = false;
        let mut group = None;
        for token in rest.split_whitespace() {
            let bare = token.trim_start_matches(['-', '!']);
            let (name, value) = match bare.split_once('=') {
                Some((name, value)) => (name, Some(value)),
                None => (bare, None),
            };
            let assigned = bare.len() == token.len();
            match (name, value) {
                (COMMIT, Some(AT_FSYNC)) if assigned && !macro_line => {
                    commit = true;
                    continue;
                }
                (COMMIT, Some(_)) if assigned && !macro_line => {
                    return Err(RulesError::BadValue {
                        line: line_no,
                        attribute: token.to_owned(),
                        reason: "agentfs.commit takes fsync only".to_owned(),
                    });
                }
                (GROUP, Some(kind)) if assigned && !macro_line => {
                    if group_kind(kind).is_none() {
                        return Err(RulesError::Group {
                            line: line_no,
                            reason: format!("{token}: no group has the kind {kind}"),
                        });
                    }
                    group = Some(token);
                    continue;
                }
                _ => {}
            }
            if name.starts_with("agentfs.") {
                return Err(RulesError::NotBuilt {
                    line: line_no,
                    attribute: token.to_owned(),
                });
            }
            if name == "filter" && value == Some("lfs") {
                return Err(RulesError::NotBuilt {
                    line: line_no,
                    attribute: token.to_owned(),
                });
            }
            if name == RECORD && value.is_some() {
                return Err(RulesError::BadValue {
                    line: line_no,
                    attribute: token.to_owned(),
                    reason: "agentfs takes no value: use -agentfs".to_owned(),
                });
            }
        }
        if let (Some(group), false) = (group, commit) {
            return Err(RulesError::Group {
                line: line_no,
                reason: format!(
                    "{group} without agentfs.commit=fsync would record part of a group"
                ),
            });
        }
    }
    Ok(())
}

/// What follows a line's pattern: a quoted pattern (C-style escapes), or one
/// up to whitespace. `None` for a line with no attribute.
fn after_pattern(line: &str) -> Option<&str> {
    if let Some(quoted) = line.strip_prefix('"') {
        let mut escaped = false;
        let end = quoted.char_indices().find_map(|(j, c)| {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                return Some(j + 1);
            }
            None
        })?;
        Some(&quoted[end..])
    } else {
        line.find(char::is_whitespace).map(|end| &line[end..])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(exclude: &str, attributes: &str) -> RuleSet {
        RuleSet::build(&RuleTexts {
            exclude: exclude.as_bytes().to_vec(),
            attributes: attributes.as_bytes().to_vec(),
        })
        .unwrap()
    }

    fn untracked(why: Untracked) -> Placement {
        Placement::Untracked(why)
    }

    /// The files bridge's question: recorded and kept by lines or whole,
    /// never untracked and never a database group's member.
    #[test]
    fn the_bridge_asks_whether_a_name_is_recorded() {
        use agentfs_contracts::bridge::{NameKind, Recorded};
        let rules = set("secret.env\nbuild/\n", SQLITE_GROUP_ATTRIBUTES);
        assert!(rules.records("a.yaml", NameKind::File));
        assert!(rules.records("l", NameKind::Link));
        assert!(rules.records("d", NameKind::Dir));
        assert!(!rules.records("secret.env", NameKind::File));
        assert!(!rules.records("build", NameKind::Dir));
        assert!(!rules.records("db.sqlite", NameKind::File), "a member");
        let whole = set("", "*.bin -merge\n");
        assert!(whole.records("x.bin", NameKind::File), "kept whole");
    }

    #[test]
    fn the_sqlite_lines_make_database_groups() {
        use agentfs_contracts::forms::{Form, Group, GroupKind, Keep, When};
        assert_eq!(SQLITE_GROUP_ATTRIBUTES.lines().count(), 6);
        let rules = set("", SQLITE_GROUP_ATTRIBUTES);
        let member = Placement::Tracked(Form {
            when: When::Points(Group {
                kind: GroupKind::Sqlite,
            }),
            keep: Keep::Pieces,
        });
        for path in [
            "x.db",
            "x.db-wal",
            "x.db-journal",
            "x.db-mj7",
            "x.sqlite",
            "x.sqlite-wal",
            "x.sqlite3",
            "x.sqlite3-journal",
        ] {
            assert_eq!(
                rules.place(path, NewKind::File, PathFacts::default()),
                member,
                "{path}"
            );
        }
        for path in ["x.db-shm", "x.sqlite3-shm"] {
            assert_eq!(
                rules.place(path, NewKind::File, PathFacts::default()),
                untracked(Untracked::Rebuilt),
                "{path}"
            );
        }
        assert!(matches!(
            rules.place("notes.txt", NewKind::File, PathFacts::default()),
            Placement::Tracked(Form {
                when: When::Close,
                ..
            })
        ));
    }

    const NONE: PathFacts = PathFacts {
        parent_untracked: false,
    };

    #[test]
    fn placement_is_judged_in_order() {
        let rules = set("*.db\nlogs/\n", "*.db -agentfs\n");
        let under = PathFacts {
            parent_untracked: true,
        };
        assert_eq!(
            rules.place("a/.git", NewKind::Fifo, under),
            untracked(Untracked::UnderUntrackedDir)
        );
        assert_eq!(
            rules.place("a/.git", NewKind::Fifo, NONE),
            untracked(Untracked::Special)
        );
        assert_eq!(
            rules.place("s.db", NewKind::Socket, NONE),
            untracked(Untracked::Special)
        );
        assert_eq!(
            rules.place("r/.git/s.db", NewKind::File, NONE),
            untracked(Untracked::NeverRecord)
        );
        assert_eq!(
            rules.place("r/logs", NewKind::Dir, NONE),
            untracked(Untracked::Ignored {
                pattern: "logs/".into()
            })
        );
        assert_eq!(
            rules.place("logs", NewKind::Dir, NONE),
            untracked(Untracked::Ignored {
                pattern: "logs/".into()
            })
        );
        assert_eq!(
            rules.place("logs", NewKind::File, NONE),
            Placement::Tracked(Form::LINES)
        );
        assert_eq!(
            rules.place("notes.md", NewKind::File, NONE),
            Placement::Tracked(Form::LINES)
        );
    }

    /// A new file `info/attributes` unsets `merge` for, by `-merge` or git's
    /// `binary`, is kept whole; a directory or link never is; a member
    /// stays its group's; any other file stays lines.
    #[test]
    fn a_file_marked_minus_merge_or_binary_is_kept_whole() {
        let rules = set(
            "",
            "*.bin binary\nx.dat -merge\nm.db -merge agentfs.commit=fsync\nk.bin merge\n",
        );
        for path in ["a.bin", "d/b.bin", "x.dat", "r/.GIT/x.bin"] {
            assert_eq!(
                rules.place(path, NewKind::File, NONE),
                Placement::Tracked(Form::WHOLE),
                "{path}"
            );
        }
        for (path, kind) in [
            ("a.txt", NewKind::File),
            ("k.bin", NewKind::File),
            ("d.bin", NewKind::Dir),
            ("l.bin", NewKind::Symlink),
        ] {
            assert_eq!(
                rules.place(path, kind, NONE),
                Placement::Tracked(Form::LINES),
                "{path}"
            );
        }
        assert_eq!(
            rules.place("m.db", NewKind::File, NONE),
            Placement::Tracked(Form {
                when: When::Points(Group {
                    kind: GroupKind::One
                }),
                keep: Keep::Pieces,
            })
        );
    }

    /// A nested repository is recorded as written: its `.git` directory
    /// and every file in it are tracked, files whole; its working tree's
    /// files are lines; git's fsmonitor socket stays out as any socket.
    #[test]
    fn a_nested_repository_is_recorded_its_git_directory_whole() {
        let rules = RuleSet::empty();
        for path in ["r/.git", ".git", "a/b/.git"] {
            assert_eq!(
                rules.place(path, NewKind::Dir, NONE),
                Placement::Tracked(Form::LINES),
                "{path}"
            );
        }
        for path in [
            "r/.git/HEAD",
            "r/.git/objects/ab/cdef",
            "r/.git/index",
            ".git/config",
            "a/.git/m/.git/x",
        ] {
            assert_eq!(
                rules.place(path, NewKind::File, NONE),
                Placement::Tracked(Form::WHOLE),
                "{path}"
            );
        }
        // A link in a git directory is a link: lines.
        assert_eq!(
            rules.place("r/.git/l", NewKind::Symlink, NONE),
            Placement::Tracked(Form::LINES)
        );
        // The clone's working tree, and names that are not `.git`.
        for path in [
            "r/src/main.rs",
            ".gitignore",
            "a/.github/x",
            "x.git",
            "r/.GIT/x",
        ] {
            assert_eq!(
                rules.place(path, NewKind::File, NONE),
                Placement::Tracked(Form::LINES),
                "{path}"
            );
        }
        for kind in [NewKind::Fifo, NewKind::Socket] {
            assert_eq!(
                rules.place("r/.git/fsmonitor--daemon.ipc", kind, NONE),
                untracked(Untracked::Special)
            );
        }
    }

    /// A file within a git directory is kept whole even where
    /// `info/attributes` marks it a group's member (R17.1): a group there
    /// would cross a file at a time (R17.3, R17.4), not whole (R16.2).
    #[test]
    fn a_file_within_a_git_directory_is_never_a_groups_member() {
        let rules = set("", "*.db agentfs.commit=fsync agentfs.group=sqlite\n");
        for path in ["r/.git/x.db", "r/.git/x.db-wal", "r/.git/objects/x.db-shm"] {
            assert_eq!(
                rules.place(path, NewKind::File, NONE),
                Placement::Tracked(Form::WHOLE),
                "{path}"
            );
        }
        assert!(matches!(
            rules.place("r/x.db", NewKind::File, NONE),
            Placement::Tracked(Form {
                when: When::Points(_),
                ..
            })
        ));
    }

    /// A gitfile (`.git` as a file, as `git worktree` and submodules write
    /// it) is tracked, whole.
    #[test]
    fn a_gitfile_is_tracked_whole() {
        assert_eq!(
            RuleSet::empty().place("r/.git", NewKind::File, NONE),
            Placement::Tracked(Form::WHOLE)
        );
    }

    /// `.git/` in `info/exclude` keeps every `.git` out, as git's own
    /// ignore rules would, and the working tree in.
    #[test]
    fn info_exclude_keeps_git_directories_out() {
        let rules = set(".git/\n", "");
        for path in [".git", "r/.git", "a/b/.git"] {
            assert_eq!(
                rules.place(path, NewKind::Dir, NONE),
                untracked(Untracked::Ignored {
                    pattern: ".git/".into()
                }),
                "{path}"
            );
        }
        assert_eq!(
            rules.place("r/src/main.rs", NewKind::File, NONE),
            Placement::Tracked(Form::LINES)
        );
    }

    #[test]
    fn a_reinclude_under_an_excluded_directory_stays_excluded() {
        let rules = set("build/\n!build/keep\n", "");
        assert_eq!(
            rules.place("build/keep", NewKind::File, NONE),
            untracked(Untracked::Ignored {
                pattern: "build/".into()
            })
        );
    }

    #[test]
    fn matching_is_case_sensitive() {
        let rules = set("*.LOG\n", ".ENV -agentfs\n");
        assert_eq!(
            rules.place("a.log", NewKind::File, NONE),
            Placement::Tracked(Form::LINES)
        );
        assert_eq!(
            rules.place(".env", NewKind::File, NONE),
            Placement::Tracked(Form::LINES)
        );
        assert_eq!(
            rules.place(".ENV", NewKind::File, NONE),
            untracked(Untracked::NeverRecord)
        );
    }

    #[test]
    fn rules_not_built_are_refused_with_their_line() {
        let refuse = |attributes: &str| {
            RuleSet::build(&RuleTexts {
                exclude: Vec::new(),
                attributes: attributes.as_bytes().to_vec(),
            })
            .unwrap_err()
        };
        assert_eq!(
            refuse("*.db agentfs.size=x\n"),
            RulesError::NotBuilt {
                line: 1,
                attribute: "agentfs.size=x".into()
            }
        );
        assert_eq!(
            refuse("# c\n\n*.bin -diff filter=lfs\n"),
            RulesError::NotBuilt {
                line: 3,
                attribute: "filter=lfs".into()
            }
        );
        assert_eq!(
            refuse("*.x -agentfs\n\"a b\" -agentfs.maxSize\n"),
            RulesError::NotBuilt {
                line: 2,
                attribute: "-agentfs.maxSize".into()
            }
        );
        assert!(matches!(
            refuse("[attr]db agentfs.commit=fsync\n"),
            RulesError::NotBuilt { line: 1, .. }
        ));
        assert!(matches!(
            refuse("x\n*.db agentfs=no\n"),
            RulesError::BadValue { line: 2, .. }
        ));
        assert_eq!(
            refuse("*.db agentfs.size=x\n").to_string(),
            "info/attributes line 1: agentfs.size=x is not built for tree volumes"
        );
        // Accepted: -agentfs, !agentfs, agentfs, other attributes.
        set(
            "",
            "*.db -agentfs\n*.md agentfs\n*.x !agentfs text diff=y filter=other\n",
        );
    }

    /// `agentfs.commit=fsync` makes a file a member of its group, the
    /// group's kind from `agentfs.group`; a `-shm` is never a member;
    /// directories and links stay lines.
    #[test]
    fn groups_are_placed_by_their_names() {
        let rules = set(
            "",
            "*.db* agentfs.commit=fsync agentfs.group=sqlite\n*.log agentfs.commit=fsync\n",
        );
        let sqlite = Form {
            when: When::Points(Group {
                kind: GroupKind::Sqlite,
            }),
            keep: Keep::Pieces,
        };
        for path in [
            "d/state.db",
            "d/state.db-wal",
            "d/state.db-journal",
            "state.db-mj1",
        ] {
            assert_eq!(
                rules.place(path, NewKind::File, NONE),
                Placement::Tracked(sqlite),
                "{path}"
            );
        }
        assert_eq!(
            rules.place("d/state.db-shm", NewKind::File, NONE),
            untracked(Untracked::Rebuilt)
        );
        assert_eq!(
            rules.place("app.log", NewKind::File, NONE),
            Placement::Tracked(Form {
                when: When::Points(Group {
                    kind: GroupKind::One
                }),
                keep: Keep::Pieces,
            })
        );
        assert_eq!(
            rules.place("d.db", NewKind::Dir, NONE),
            Placement::Tracked(Form::LINES)
        );
        assert_eq!(
            rules.place("l.db", NewKind::Symlink, NONE),
            Placement::Tracked(Form::LINES)
        );
        assert_eq!(
            rules.place("a.txt", NewKind::File, NONE),
            Placement::Tracked(Form::LINES)
        );
    }

    #[test]
    fn a_line_that_would_record_part_of_a_group_is_refused() {
        let refuse = |attributes: &str| {
            RuleSet::build(&RuleTexts {
                exclude: Vec::new(),
                attributes: attributes.as_bytes().to_vec(),
            })
            .unwrap_err()
        };
        assert!(matches!(
            refuse("*.db agentfs.group=sqlite\n"),
            RulesError::Group { line: 1, .. }
        ));
        assert!(matches!(
            refuse("x\n*.db agentfs.commit=fsync agentfs.group=x\n"),
            RulesError::Group { line: 2, .. }
        ));
        assert!(matches!(
            refuse("*.db agentfs.commit=close\n"),
            RulesError::BadValue { line: 1, .. }
        ));
        assert!(matches!(
            refuse("*.db -agentfs.commit\n"),
            RulesError::NotBuilt { line: 1, .. }
        ));
        assert_eq!(
            refuse("*.db agentfs.group=sqlite\n").to_string(),
            "info/attributes line 1: agentfs.group=sqlite without agentfs.commit=fsync \
             would record part of a group"
        );
    }

    #[test]
    fn empty_rules_place_only_the_built_ins() {
        let rules = set("", "");
        assert_eq!(
            rules.place("a/b.log", NewKind::File, NONE),
            Placement::Tracked(Form::LINES)
        );
        assert!(!rules.never_records("a"));
    }

    #[test]
    fn untracked_reasons_read_plainly() {
        assert_eq!(
            Untracked::NeverRecord.to_string(),
            "marked -agentfs in info/attributes"
        );
        assert_eq!(
            Untracked::Ignored {
                pattern: "*.log".into()
            }
            .to_string(),
            "ignored by info/exclude (*.log)"
        );
    }

    #[test]
    fn a_rule_set_is_shared_across_threads() {
        fn shared<T: Send + Sync>() {}
        shared::<RuleSet>();
    }
}
