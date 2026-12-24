//! The base rule and the change a request makes (docs/library/bridge.md,
//! "The patch"). A request's base is its merge base with the files branch,
//! which must be exactly one projection; the projection's root `B` is what
//! the request was written against. Each touched name is then judged
//! against the root's head `H`: unchanged since `B`, the head's entry is
//! taken; already the head's, nothing is done; changed otherwise, the
//! request is refused. Nothing is merged.

use alloc::string::String;
use alloc::vec::Vec;

use agentfs_contracts::bridge::{Binding, Bound, Entry, Refusal};
use agentfs_contracts::patches::MAX_PATCH_PATHS;
use agentfs_contracts::paths::TreeName;
use agentfs_contracts::replication::CommitId;

/// One merge base of a request's head and the files branch's tip, as the
/// volume side read it: `root` is the `Agentfs-Root` it names when it is a
/// projection of this volume (on the files branch's first-parent chain, by
/// the bridge's identity, with this volume's id), else `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MergeBase {
    pub commit: CommitId,
    pub root: Option<CommitId>,
}

/// The base rule: the root `B` the request's one merge base projects.
///
/// # Errors
///
/// [`Refusal::NoProjection`] when the head shares no history with the files
/// branch; [`Refusal::BaseNotProjection`] when it has several merge bases, or
/// one that is no projection (such as a merged request's own commit).
pub fn base(merge_bases: &[MergeBase]) -> Result<CommitId, Refusal> {
    match merge_bases {
        [] => Err(Refusal::NoProjection),
        [one] => one.root.ok_or(Refusal::BaseNotProjection),
        _ => Err(Refusal::BaseNotProjection),
    }
}

/// One touched name's entries: in the base's root `B`, in the root's head
/// `H`, and in the request's head; `None` where a tree lacks it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Touched {
    pub name: TreeName,
    pub base: Option<Entry>,
    pub now: Option<Entry>,
    pub head: Option<Entry>,
}

/// What the tip does at one name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Take {
    /// Take the head's entry: write it, or remove the name when `None`.
    Head(Option<Entry>),
    /// `H` already holds the head's entry.
    Nothing,
}

/// The table for one name: `H` unchanged since `B` takes the head's entry,
/// `H` equal to the head's does nothing, and any other `H` is `None`: the
/// volume changed the file, and the request is refused.
pub fn take(touched: &Touched) -> Option<Take> {
    if touched.now == touched.head {
        Some(Take::Nothing)
    } else if touched.now == touched.base {
        Some(Take::Head(touched.head))
    } else {
        None
    }
}

/// The change a request makes on `H`: each touched name's entry to write or
/// remove (names `H` already agrees on left out), and the binding over every
/// touched name (`H`'s entry before, the head's after).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub writes: Vec<(TreeName, Option<Entry>)>,
    pub binding: Binding,
}

/// The change the touched names make on `H`.
///
/// # Errors
///
/// [`Refusal::VolumeChanged`], naming every touched name the volume changed
/// since `B` otherwise than the request did; [`Refusal::TooLarge`] for more
/// than `MAX_PATCH_PATHS` names.
pub fn change(touched: &[Touched]) -> Result<Change, Refusal> {
    if touched.len() > MAX_PATCH_PATHS {
        return Err(Refusal::TooLarge {
            paths: touched.len() as u64,
        });
    }
    let mut changed = Vec::new();
    let mut writes = Vec::new();
    let mut binding = Binding::default();
    for name in touched {
        match take(name) {
            None => changed.push(name.name.clone()),
            Some(Take::Head(entry)) => writes.push((name.name.clone(), entry)),
            Some(Take::Nothing) => {}
        }
        binding.names.insert(
            name.name.clone(),
            Bound {
                before: name.now,
                after: name.head,
            },
        );
    }
    if !changed.is_empty() {
        return Err(Refusal::VolumeChanged { paths: changed });
    }
    Ok(Change { writes, binding })
}

/// One commit between the base and the head, and the files branch's names
/// its diff against its first parent touches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitNames {
    pub commit: CommitId,
    pub names: Vec<String>,
}

/// Every commit is checked: each name every commit in `base..head` touches
/// (a merge commit against its first parent) must be projected.
///
/// # Errors
///
/// [`Refusal::NotProjected`] for the first commit that touches a name
/// `projected` refuses, naming every such name of it.
pub fn every_commit(
    commits: &[CommitNames],
    projected: impl Fn(&str) -> bool,
) -> Result<(), Refusal> {
    for commit in commits {
        let paths: Vec<String> = commit
            .names
            .iter()
            .filter(|name| !projected(name))
            .cloned()
            .collect();
        if !paths.is_empty() {
            return Err(Refusal::NotProjected {
                commit: commit.commit,
                paths,
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentfs_contracts::apply::ObjectId;
    use agentfs_contracts::bridge::EntryKind;

    fn commit(byte: u8) -> CommitId {
        CommitId::from_bytes([byte; 20])
    }

    fn file(byte: u8) -> Option<Entry> {
        Some(Entry {
            kind: EntryKind::File,
            blob: ObjectId::from_bytes([byte; 20]),
        })
    }

    fn touched(
        name: &str,
        base: Option<Entry>,
        now: Option<Entry>,
        head: Option<Entry>,
    ) -> Touched {
        Touched {
            name: TreeName::new(name).unwrap(),
            base,
            now,
            head,
        }
    }

    #[test]
    fn the_base_is_one_projection() {
        let projection = MergeBase {
            commit: commit(1),
            root: Some(commit(9)),
        };
        let plain = MergeBase {
            commit: commit(2),
            root: None,
        };
        assert_eq!(base(&[projection]), Ok(commit(9)));
        assert_eq!(base(&[]), Err(Refusal::NoProjection));
        assert_eq!(base(&[plain]), Err(Refusal::BaseNotProjection));
        assert_eq!(
            base(&[projection, projection]),
            Err(Refusal::BaseNotProjection)
        );
    }

    #[test]
    fn each_row_of_the_table() {
        // H unchanged since B: the head's entry, or its removal.
        assert_eq!(
            take(&touched("a", file(1), file(1), file(2))),
            Some(Take::Head(file(2)))
        );
        assert_eq!(
            take(&touched("a", file(1), file(1), None)),
            Some(Take::Head(None))
        );
        assert_eq!(
            take(&touched("a", None, None, file(2))),
            Some(Take::Head(file(2)))
        );
        // H already equal to the head's entry.
        assert_eq!(
            take(&touched("a", file(1), file(2), file(2))),
            Some(Take::Nothing)
        );
        assert_eq!(
            take(&touched("a", file(1), None, None)),
            Some(Take::Nothing)
        );
        // Changed otherwise: refused.
        assert_eq!(take(&touched("a", file(1), file(3), file(2))), None);
        assert_eq!(take(&touched("a", file(1), None, file(2))), None);
        assert_eq!(take(&touched("a", None, file(3), file(2))), None);
    }

    #[test]
    fn a_change_binds_every_touched_name_and_writes_what_differs() {
        let change = change(&[
            touched("a", file(1), file(1), file(2)),
            touched("b", file(1), file(2), file(2)),
        ])
        .unwrap();
        assert_eq!(change.writes, [(TreeName::new("a").unwrap(), file(2))]);
        assert_eq!(change.binding.names.len(), 2);
        let b = &change.binding.names[&TreeName::new("b").unwrap()];
        assert_eq!((b.before, b.after), (file(2), file(2)));
        let a = &change.binding.names[&TreeName::new("a").unwrap()];
        assert_eq!((a.before, a.after), (file(1), file(2)));
    }

    #[test]
    fn a_change_the_volume_made_refuses_naming_every_file() {
        let refused = change(&[
            touched("a", file(1), file(3), file(2)),
            touched("b", file(1), file(1), file(2)),
            touched("c", None, file(3), None),
        ]);
        assert_eq!(
            refused,
            Err(Refusal::VolumeChanged {
                paths: alloc::vec![TreeName::new("a").unwrap(), TreeName::new("c").unwrap()]
            })
        );
    }

    #[test]
    fn a_change_past_the_bound_is_too_large() {
        let mut many: Vec<Touched> = (0..MAX_PATCH_PATHS)
            .map(|n| touched(&alloc::format!("f{n}"), None, None, file(1)))
            .collect();
        // Exactly at the bound it passes.
        let at_bound = change(&many).unwrap();
        assert_eq!(at_bound.writes.len(), MAX_PATCH_PATHS);
        assert_eq!(at_bound.binding.names.len(), MAX_PATCH_PATHS);
        many.push(touched("past", None, None, file(1)));
        assert_eq!(
            change(&many),
            Err(Refusal::TooLarge {
                paths: (MAX_PATCH_PATHS + 1) as u64
            })
        );
    }

    #[test]
    fn every_commit_is_checked() {
        let commits = [
            CommitNames {
                commit: commit(1),
                names: alloc::vec!["ok.yaml".into()],
            },
            CommitNames {
                commit: commit(2),
                names: alloc::vec![
                    "ok.yaml".into(),
                    ".github/workflows/x.yml".into(),
                    "db.sqlite".into()
                ],
            },
            CommitNames {
                commit: commit(3),
                names: alloc::vec!["bad".into()],
            },
        ];
        let projected = |name: &str| name.ends_with(".yaml");
        assert_eq!(
            every_commit(&commits, projected),
            Err(Refusal::NotProjected {
                commit: commit(2),
                paths: alloc::vec![".github/workflows/x.yml".into(), "db.sqlite".into()],
            })
        );
        assert_eq!(every_commit(&commits[..1], projected), Ok(()));
        assert_eq!(every_commit(&[], projected), Ok(()));
    }
}
