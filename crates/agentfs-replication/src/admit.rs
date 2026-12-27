//! What a writer's push may change on the chart's git server
//! (docs/csi.md): the judge `agentfs server-hook pre-receive`
//! runs over a whole push, before git keeps anything, by the repository's
//! role. A home ([`home`]) takes Rule L: every changed tip is the new line's
//! and a fast-forward, `line` moves only to a commit whose `previous` is its old value, and
//! `fenced/<hold>/*` and `diverged/*` are created or moved forward. A plain
//! repository ([`plain`]) takes the volume's refs and its published branch,
//! created or moved forward. Either takes `steps/<writer>/*` anywhere: parts
//! of a push sent ahead of it, no history. Nothing is ever deleted, and nothing outside the
//! volume's prefix and `refs/heads/` is written. Producer logins are judged
//! by the inbox's one judge, `agentfs_patches::admit::inbox`, never here.
//!
//! The server's compare-and-swap is the lock (Rule L); this judge is defence
//! in depth where hooks run, so it refuses only what agentfs never writes.

use alloc::string::{String, ToString as _};
use alloc::vec::Vec;

use agentfs_contracts::remote::{LineReadError, LocalFailure, ProposedUpdate};
use agentfs_contracts::replication::line::{LineCommit, LineValue};
use agentfs_contracts::replication::{CommitId, HomeName, Prefix};
use agentfs_contracts::volume::{VolumeId, VolumeIdentity};

use crate::mirror::carried_refs;

/// The pushed objects, read where git holds them in quarantine (fact E1).
pub trait PushedObjects {
    /// The line commit `at`.
    ///
    /// # Errors
    ///
    /// [`LineReadError`]: no such commit, or not a line commit.
    fn read_line(&mut self, at: CommitId) -> Result<(LineValue, LineCommit), LineReadError>;

    /// Whether `of` is `tip` or one of its ancestors.
    ///
    /// # Errors
    ///
    /// [`LocalFailure`]: the objects could not be read.
    fn reaches(&mut self, tip: CommitId, of: CommitId) -> Result<bool, LocalFailure>;
}

/// Why a writer's push is refused whole. Each names the ref it is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// `{name}: a ref is never deleted over the network`
    Deletion { name: String },
    /// `{name}: outside this volume's prefix and its published branch`
    Outside { name: String },
    /// `{name}: not a fast-forward`
    NotForward { name: String },
    /// `{name}: a collision is created once and never moved`
    CollisionMoved { name: String },
    /// `{name}: a tip of the line moved in a push that does not move the line`
    TipWithoutLine { name: String },
    /// `{name}: the new line names another value for this tip`
    TipOffLine { name: String },
    /// `{name}: the new line's previous value is not the value it replaces`
    LineNotNext { name: String },
    /// `{name}: the new line names volume {found}, not this repository's`
    OtherVolume { name: String, found: VolumeId },
    /// `{name}: {message}`
    NotALine { name: String, message: String },
    /// `reading the pushed objects: {0}`
    Local(LocalFailure),
}

/// The refusal's line, which git relays to the pusher: each variant's text
/// above.
impl core::fmt::Display for Refusal {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Deletion { name } => write!(f, "{name}: a ref is never deleted over the network"),
            Self::Outside { name } => {
                write!(
                    f,
                    "{name}: outside this volume's prefix and its published branch"
                )
            }
            Self::NotForward { name } => write!(f, "{name}: not a fast-forward"),
            Self::CollisionMoved { name } => {
                write!(f, "{name}: a collision is created once and never moved")
            }
            Self::TipWithoutLine { name } => write!(
                f,
                "{name}: a tip of the line moved in a push that does not move the line"
            ),
            Self::TipOffLine { name } => {
                write!(f, "{name}: the new line names another value for this tip")
            }
            Self::LineNotNext { name } => write!(
                f,
                "{name}: the new line's previous value is not the value it replaces"
            ),
            Self::OtherVolume { name, found } => write!(
                f,
                "{name}: the new line names volume {}, not this repository's",
                found.0.hyphenated()
            ),
            Self::NotALine { name, message } => write!(f, "{name}: {message}"),
            Self::Local(failure) => write!(f, "reading the pushed objects: {failure}"),
        }
    }
}

/// What one pushed name is to its judge.
enum Named {
    /// The prefix's `line`.
    Line,
    /// A fast-forward ref the line carries (root, a row, a notes ref).
    Tip,
    /// A collision ref the line carries.
    Collision,
    /// A save (`fenced/*`, `diverged/*`) or the published branch: created
    /// or moved forward.
    Forward,
    /// A part of a push sent ahead of it: created or moved anywhere.
    Step,
    /// Anything else.
    Outside,
}

/// `name` as a home names it under `prefix`.
fn named(prefix: &Prefix, name: &str) -> Named {
    if name.starts_with("refs/heads/") {
        return Named::Forward;
    }
    let rest = name
        .strip_prefix(prefix.refs().as_str())
        .or_else(|| name.strip_prefix(prefix.notes().as_str()))
        .unwrap_or_default();
    match prefix.classify(name) {
        Some(HomeName::Line) => Named::Line,
        Some(HomeName::Carried) if rest.starts_with("collisions/") => Named::Collision,
        Some(HomeName::Carried) => Named::Tip,
        Some(HomeName::Fenced) => Named::Forward,
        Some(HomeName::Step) => Named::Step,
        Some(HomeName::Other) if rest.starts_with("diverged/") => Named::Forward,
        Some(HomeName::Other) | None => Named::Outside,
    }
}

/// Refused unless `update` creates its ref or moves it forward.
fn forward(
    update: &ProposedUpdate,
    new: CommitId,
    objects: &mut dyn PushedObjects,
) -> Result<(), Refusal> {
    match update.old {
        Some(old) if !objects.reaches(new, old).map_err(Refusal::Local)? => {
            Err(Refusal::NotForward {
                name: update.name.clone(),
            })
        }
        _ => Ok(()),
    }
}

/// The new line `update` moves to, judged: a line commit of `volume`
/// whose previous value is the one it replaces.
fn new_line(
    volume: &VolumeIdentity,
    update: &ProposedUpdate,
    new: CommitId,
    objects: &mut dyn PushedObjects,
) -> Result<LineCommit, Refusal> {
    let name = || update.name.clone();
    let (_, line) = objects.read_line(new).map_err(|e| match e {
        LineReadError::NotALine(e) => Refusal::NotALine {
            name: name(),
            message: e.to_string(),
        },
        LineReadError::Local(e) => Refusal::Local(e),
    })?;
    if line.volume() != volume.id {
        return Err(Refusal::OtherVolume {
            name: name(),
            found: line.volume(),
        });
    }
    if line.previous().map(LineValue::commit) != update.old {
        return Err(Refusal::LineNotNext { name: name() });
    }
    Ok(line)
}

/// Every tip `line` names, as its ref under `prefix`.
fn line_tips(prefix: &Prefix, line: &LineCommit) -> Vec<(String, CommitId)> {
    let tips = line.tips();
    let mut out: Vec<(String, CommitId)> = carried_refs(tips)
        .into_iter()
        .map(|(of, tip)| (prefix.carried(of).as_str().into(), tip))
        .collect();
    out.extend(
        tips.collisions
            .iter()
            .map(|(tree, loser)| (prefix.collision(*tree, *loser).as_str().into(), *loser)),
    );
    out
}

/// A writer's push to `volume`'s home, judged whole by Rule L.
///
/// # Errors
///
/// The first [`Refusal`] in the push's order.
pub fn home(
    volume: &VolumeIdentity,
    updates: &[ProposedUpdate],
    objects: &mut dyn PushedObjects,
) -> Result<(), Refusal> {
    let prefix = Prefix::of(&volume.name);
    let line_name = prefix.line();
    // The line first, so a tip before it in the push is judged by it.
    let line = updates
        .iter()
        .find(|u| u.name == line_name.as_str())
        .map(|update| match update.new {
            Some(new) => {
                new_line(volume, update, new, objects).map(|line| line_tips(&prefix, &line))
            }
            None => Err(Refusal::Deletion {
                name: update.name.clone(),
            }),
        });
    for update in updates {
        let name = || update.name.clone();
        let Some(new) = update.new else {
            return Err(Refusal::Deletion { name: name() });
        };
        match named(&prefix, &update.name) {
            Named::Line => {
                if let Some(Err(refusal)) = &line {
                    return Err(refusal.clone());
                }
            }
            kind @ (Named::Tip | Named::Collision) => {
                if matches!(kind, Named::Collision) && update.old.is_some() {
                    return Err(Refusal::CollisionMoved { name: name() });
                }
                let tips = match &line {
                    None => return Err(Refusal::TipWithoutLine { name: name() }),
                    Some(Err(refusal)) => return Err(refusal.clone()),
                    Some(Ok(tips)) => tips,
                };
                if !tips
                    .iter()
                    .any(|(at, tip)| *at == update.name && *tip == new)
                {
                    return Err(Refusal::TipOffLine { name: name() });
                }
                // The line's tips are fast-forwards (docs/remotes.md): a
                // rewound tip loses the history it reached.
                forward(update, new, objects)?;
            }
            Named::Forward => forward(update, new, objects)?,
            Named::Step => {}
            Named::Outside => return Err(Refusal::Outside { name: name() }),
        }
    }
    Ok(())
}

/// A writer's push to a plain repository of `volume` (a follower), judged
/// whole: the volume's refs and one `refs/heads/` branch, each created or
/// moved forward.
///
/// # Errors
///
/// The first [`Refusal`] in the push's order.
pub fn plain(
    volume: &VolumeIdentity,
    updates: &[ProposedUpdate],
    objects: &mut dyn PushedObjects,
) -> Result<(), Refusal> {
    let prefix = Prefix::of(&volume.name);
    for update in updates {
        let Some(new) = update.new else {
            return Err(Refusal::Deletion {
                name: update.name.clone(),
            });
        };
        let ours = update.name.starts_with("refs/heads/") || prefix.under(&update.name).is_some();
        if !ours {
            return Err(Refusal::Outside {
                name: update.name.clone(),
            });
        }
        if !matches!(named(&prefix, &update.name), Named::Step) {
            forward(update, new, objects)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use agentfs_contracts::name::{Label, VolumeName};
    use agentfs_contracts::replication::line::{NotALine, encode};
    use agentfs_contracts::replication::{BuiltPoint, Carried, CarriedRef, RowRef};
    use agentfs_contracts::tree::TreeId;

    use super::*;

    /// The pushed objects: line commits by id, and which commit reaches
    /// which.
    #[derive(Default)]
    struct Pushed {
        lines: BTreeMap<CommitId, LineCommit>,
        reaches: BTreeSet<(CommitId, CommitId)>,
    }

    impl PushedObjects for Pushed {
        fn read_line(&mut self, at: CommitId) -> Result<(LineValue, LineCommit), LineReadError> {
            let line = self
                .lines
                .get(&at)
                .ok_or_else(|| NotALine("not a line commit".into()))?;
            Ok(LineValue::decoded(at, &encode(line))?)
        }

        fn reaches(&mut self, tip: CommitId, of: CommitId) -> Result<bool, LocalFailure> {
            Ok(tip == of || self.reaches.contains(&(tip, of)))
        }
    }

    fn id(n: u8) -> CommitId {
        CommitId::from_bytes([n; 20])
    }

    fn volume() -> VolumeIdentity {
        VolumeIdentity {
            name: VolumeName::parse("vol-a").unwrap(),
            id: VolumeId(uuid::Uuid::from_bytes([1; 16])),
        }
    }

    fn prefix() -> Prefix {
        Prefix::of(&volume().name)
    }

    fn tips(root: u8, collision: Option<u8>) -> Carried {
        Carried {
            at: BuiltPoint(1),
            root: id(root),
            collisions: collision
                .map(|c| (TreeId::Root, id(c)))
                .into_iter()
                .collect(),
            rows: Vec::from([(RowRef::Volume, id(50))]),
            verify: None,
            evidence: None,
        }
    }

    fn value(at: CommitId, line: &LineCommit) -> LineValue {
        LineValue::decoded(at, &encode(line)).unwrap().0
    }

    fn update(name: &str, old: Option<u8>, new: Option<u8>) -> ProposedUpdate {
        ProposedUpdate {
            name: name.to_owned(),
            old: old.map(id),
            new: new.map(id),
        }
    }

    fn root() -> String {
        prefix().carried(CarriedRef::Root).as_str().to_owned()
    }

    fn line() -> String {
        prefix().line().as_str().to_owned()
    }

    /// The home's line at 10 (a create naming root 1), and a stage at 11
    /// after it naming root 2 and the collision 3; 2 reaches 1.
    fn home() -> Pushed {
        let mut objects = Pushed::default();
        let create = LineCommit::create(volume().id, tips(1, None));
        let previous = value(id(10), &create);
        objects.lines.insert(id(10), create);
        let hold = Label::parse("pod-b").unwrap();
        objects.lines.insert(
            id(11),
            LineCommit::stage(volume().id, hold.clone(), previous, tips(2, Some(3))),
        );
        // A stage whose previous is not 10.
        let stray = value(id(99), &LineCommit::create(volume().id, tips(1, None)));
        objects.lines.insert(
            id(12),
            LineCommit::stage(volume().id, hold, stray, tips(2, None)),
        );
        objects.lines.insert(
            id(13),
            LineCommit::create(VolumeId(uuid::Uuid::nil()), tips(2, None)),
        );
        objects.reaches.insert((id(2), id(1)));
        objects
    }

    fn judge(updates: &[ProposedUpdate]) -> Result<(), Refusal> {
        home_judged(updates, &mut home())
    }

    fn home_judged(updates: &[ProposedUpdate], objects: &mut Pushed) -> Result<(), Refusal> {
        super::home(&volume(), updates, objects)
    }

    /// A tip moves only with the line, to the value the new line names.
    /// Mutation: admit a tip in a push that does not move `line` → red.
    #[test]
    fn a_tip_without_line_is_refused() {
        assert_eq!(
            judge(&[update(&root(), Some(1), Some(2))]),
            Err(Refusal::TipWithoutLine { name: root() })
        );
        // With the line, before or after it in the push.
        assert_eq!(
            judge(&[
                update(&root(), Some(1), Some(2)),
                update(&line(), Some(10), Some(11)),
            ]),
            Ok(())
        );
        // A value the new line does not name.
        assert_eq!(
            judge(&[
                update(&line(), Some(10), Some(11)),
                update(&root(), Some(1), Some(1 + 3)),
            ]),
            Err(Refusal::TipOffLine { name: root() })
        );
    }

    /// A tip the line carries moves only forward, even to the value a new
    /// line names: a writer never rewinds the history it recorded.
    /// Mutation: drop the tip's fast-forward check → red.
    #[test]
    fn a_tip_is_never_rewound() {
        let mut objects = home();
        let create = objects.lines[&id(10)].clone();
        let hold = Label::parse("pod-b").unwrap();
        // A stage after the create naming root 4, which does not reach 1.
        objects.lines.insert(
            id(14),
            LineCommit::stage(volume().id, hold, value(id(10), &create), tips(4, None)),
        );
        assert_eq!(
            home_judged(
                &[
                    update(&line(), Some(10), Some(14)),
                    update(&root(), Some(1), Some(4)),
                ],
                &mut objects
            ),
            Err(Refusal::NotForward { name: root() })
        );
        // Created by the line, a tip has nothing to rewind.
        assert_eq!(
            home_judged(
                &[
                    update(&line(), Some(10), Some(14)),
                    update(&root(), None, Some(4)),
                ],
                &mut objects
            ),
            Ok(())
        );
    }

    /// `line` moves only to a line commit of this volume whose previous
    /// value is the one it replaces.
    /// Mutation: skip the `previous` check → red.
    #[test]
    fn line_moves_only_to_its_next() {
        assert_eq!(judge(&[update(&line(), Some(10), Some(11))]), Ok(()));
        assert_eq!(
            judge(&[update(&line(), None, Some(10))]),
            Ok(()),
            "a create"
        );
        assert_eq!(
            judge(&[update(&line(), Some(10), Some(12))]),
            Err(Refusal::LineNotNext { name: line() })
        );
        assert_eq!(
            judge(&[update(&line(), Some(11), Some(11))]),
            Err(Refusal::LineNotNext { name: line() }),
            "an old value the new line does not name"
        );
        assert_eq!(
            judge(&[update(&line(), None, Some(13))]),
            Err(Refusal::OtherVolume {
                name: line(),
                found: VolumeId(uuid::Uuid::nil()),
            })
        );
        assert!(matches!(
            judge(&[update(&line(), Some(10), Some(2))]),
            Err(Refusal::NotALine { .. })
        ));
        // A tip in a push whose line is refused carries the line's refusal.
        assert_eq!(
            judge(&[
                update(&root(), Some(1), Some(2)),
                update(&line(), Some(10), Some(12)),
            ]),
            Err(Refusal::LineNotNext { name: line() })
        );
    }

    /// No role deletes any ref.
    /// Mutation: allow a deletion under `fenced/` → red.
    #[test]
    fn nothing_is_deleted() {
        let hold = Label::parse("pod-a").unwrap();
        let names = [
            line(),
            root(),
            prefix().fenced(&hold, CarriedRef::Root).as_str().to_owned(),
            prefix()
                .diverged(CarriedRef::Root, id(7))
                .as_str()
                .to_owned(),
            "refs/heads/main".to_owned(),
        ];
        for name in names {
            let deletion = [update(&name, Some(1), None)];
            let refused = Err(Refusal::Deletion { name: name.clone() });
            assert_eq!(judge(&deletion), refused, "home {name}");
            assert_eq!(
                plain(&volume(), &deletion, &mut home()),
                refused,
                "plain {name}"
            );
        }
    }

    /// A collision is created with the line that names it, and never moved.
    /// Mutation: admit a collision moved forward → red.
    #[test]
    fn a_collision_is_created_once() {
        let collision = prefix().collision(TreeId::Root, id(3)).as_str().to_owned();
        assert_eq!(
            judge(&[
                update(&line(), Some(10), Some(11)),
                update(&collision, None, Some(3)),
            ]),
            Ok(())
        );
        let mut objects = home();
        objects.reaches.insert((id(3), id(1)));
        assert_eq!(
            home_judged(
                &[
                    update(&line(), Some(10), Some(11)),
                    update(&collision, Some(1), Some(3)),
                ],
                &mut objects
            ),
            Err(Refusal::CollisionMoved { name: collision })
        );
    }

    /// Saves and the published branch are created or moved forward on a
    /// home; nothing outside the prefix and `refs/heads/` is taken.
    #[test]
    fn a_home_takes_saves_forward() {
        let hold = Label::parse("pod-a").unwrap();
        let fenced = prefix().fenced(&hold, CarriedRef::Root).as_str().to_owned();
        let diverged = prefix()
            .diverged(CarriedRef::Verify, id(7))
            .as_str()
            .to_owned();
        for name in [&fenced, &diverged, &"refs/heads/main".to_owned()] {
            assert_eq!(judge(&[update(name, None, Some(1))]), Ok(()), "{name}");
            assert_eq!(judge(&[update(name, Some(1), Some(2))]), Ok(()), "{name}");
            assert_eq!(
                judge(&[update(name, Some(2), Some(1))]),
                Err(Refusal::NotForward { name: name.clone() })
            );
        }
        let inbox = prefix().inbox_refs() + "0000000001";
        let other = Prefix::of(&VolumeName::parse("vol-b").unwrap())
            .carried(CarriedRef::Root)
            .as_str()
            .to_owned();
        for name in [inbox, other, "refs/tags/v1".to_owned()] {
            assert_eq!(
                judge(&[update(&name, None, Some(1))]),
                Err(Refusal::Outside { name: name.clone() })
            );
        }
    }

    /// A part of a push sent ahead of it moves anywhere, on a home and on a
    /// plain repository, and is never deleted: it is no history, and may be a
    /// tree, which reaches no commit. Mutation: ask for a fast-forward → red.
    #[test]
    fn a_step_moves_anywhere() {
        let steps = prefix().steps(agentfs_contracts::replication::StepWriter::Mirror);
        for name in [steps.history.as_str(), steps.files.as_str()] {
            for judged in [
                judge(&[update(name, Some(2), Some(1))]),
                plain(&volume(), &[update(name, Some(2), Some(1))], &mut home()),
            ] {
                assert_eq!(judged, Ok(()), "{name}");
            }
            let deleted = judge(&[update(name, Some(2), None)]);
            assert_eq!(deleted, Err(Refusal::Deletion { name: name.into() }));
        }
    }

    /// A plain repository takes the prefix's refs and the published branch,
    /// each created or moved forward, and nothing else.
    /// Mutation: admit a non-fast-forward of the root → red.
    #[test]
    fn plain_takes_only_forward() {
        let mut objects = home();
        let judge =
            |updates: &[ProposedUpdate], objects: &mut Pushed| plain(&volume(), updates, objects);
        assert_eq!(
            judge(&[update(&root(), None, Some(1))], &mut objects),
            Ok(())
        );
        assert_eq!(
            judge(&[update(&root(), Some(1), Some(2))], &mut objects),
            Ok(())
        );
        assert_eq!(
            judge(&[update(&root(), Some(2), Some(1))], &mut objects),
            Err(Refusal::NotForward { name: root() })
        );
        assert_eq!(
            judge(&[update("refs/heads/main", Some(2), Some(1))], &mut objects),
            Err(Refusal::NotForward {
                name: "refs/heads/main".into()
            })
        );
        assert_eq!(
            judge(&[update("refs/tags/v1", None, Some(1))], &mut objects),
            Err(Refusal::Outside {
                name: "refs/tags/v1".into()
            })
        );
        // The refusal's line names its ref.
        assert_eq!(
            Refusal::NotForward { name: root() }.to_string(),
            alloc::format!("{}: not a fast-forward", root())
        );
    }
}
