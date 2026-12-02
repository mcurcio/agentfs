//! Rule 3 for one change, for names and lines alike: each changed version of the change against
//! the upstream's, and its loss so far (docs/target-architecture/git-model.md §7).

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

use super::ancestry::{self, Broken, Graph, descends};
use super::{ByLine as Snapshot, CollisionKind, PriorDecisions, Verdict, Version};
use crate::{Error, Result};
use crate::{LineVersion, MergeFileIdentity, NameHistory, Opaque, Value};
use agentfs_lines::Line;

/// A version as rule 3 reads it: which one, and whether it is live (a line's bytes, a file's
/// name) or ended.
#[derive(Clone, Copy)]
pub(super) struct Held<V> {
    pub version: V,
    pub live: bool,
}

/// Drop: the upstream holds this version or wrote over it (R3e.2). Apply: written over the
/// upstream's, or both are deletes. Else Lose to the upstream's (R3b). `upstream` None: Apply.
pub(super) fn verdict<G: Graph + ?Sized>(
    g: &G,
    upstream: Option<Held<G::Version>>,
    incoming: Held<G::Version>,
) -> core::result::Result<Verdict<G::Version>, Broken> {
    let Some(upstream) = upstream else {
        return Ok(Verdict::Apply);
    };
    if upstream.version == incoming.version {
        return Ok(Verdict::Drop);
    }
    if descends(g, incoming.version, upstream.version)? {
        return Ok(Verdict::Apply);
    }
    if descends(g, upstream.version, incoming.version)? {
        return Ok(Verdict::Drop);
    }
    if !upstream.live && !incoming.live {
        return Ok(Verdict::Apply);
    }
    Ok(Verdict::Lose {
        winner: upstream.version,
    })
}

/// What a candidate is: an entry judged by rules 13 and 14, a name or a line.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Of {
    Entry,
    Name,
    Line,
    Opaque,
}

/// A candidate's place: entries, then names, then lines; then file identity, then the line's
/// index in the incoming map (an entry's in its losses). The order of `Agentfs-Collisions`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Order {
    pub of: Of,
    pub file: MergeFileIdentity,
    pub at: usize,
}

/// A version of the change that is not dropped, with its own loss so far.
#[derive(Clone, Debug)]
pub(super) struct Candidate {
    pub order: Order,
    pub lost: Version,
    pub loss: Option<(Version, CollisionKind)>,
}

#[derive(Default)]
pub(super) struct Verdicts {
    /// Every version of the change not dropped, with its own loss so far.
    pub candidates: Vec<Candidate>,
    /// Each name that applies (no loss): both histories combined, the head the change's.
    pub applied_names: BTreeMap<MergeFileIdentity, NameHistory>,
    /// Each file whose lines are placed, with its changed lines' verdicts by line identity. A
    /// file the upstream ended (by name, or by a prior decision against its create) is not here:
    /// its versions are candidates losing by Name.
    pub files: BTreeMap<MergeFileIdentity, BTreeMap<LineVersion, Verdict<LineVersion>>>,
    /// Each member whose opaque value applies, as the change holds it (R16.2).
    pub opaque: BTreeMap<MergeFileIdentity, super::File<super::Expanded>>,
}

/// R16.2 for one member's value: it lands when the upstream's is the one it was written over (at
/// any remove), is dropped when the upstream holds it or one written over it, and else loses to
/// the upstream's, which neither saw. A point writes every member of its group, so one point's
/// members lose together, and rule 3e makes the change lose whole.
pub(super) fn opaque_verdict(upstream: &Opaque, incoming: &Opaque) -> Verdict<crate::EventNumber> {
    if upstream.version == incoming.version || upstream.descends_from(incoming.version) {
        Verdict::Drop
    } else if incoming.descends_from(upstream.version) {
        Verdict::Apply
    } else {
        Verdict::Lose {
            winner: upstream.version,
        }
    }
}

/// The upstream's opaque value of a member its writer never saw (R3c.2 for members): the change's
/// base holds no value of it, or one the upstream's was not written over or is not.
fn unseen_upstream_opaque(
    base: Option<&super::File<super::Expanded>>,
    upstream: &Opaque,
) -> Option<crate::EventNumber> {
    let seen = base.is_some_and(|base| match &base.value {
        Value::Opaque(base) => base.descends_from(upstream.version),
        Value::Lines(_) => false,
    });
    (!seen).then_some(upstream.version)
}

fn held_name(name: &NameHistory) -> Result<Held<crate::EventNumber>> {
    Ok(Held {
        version: name.head,
        live: !name.is_ended()?,
    })
}

fn held_line(line: &Line<LineVersion>) -> Held<LineVersion> {
    Held {
        version: line.version,
        live: line.live,
    }
}

/// R3c.2: an unlink removes only versions its writer could have seen on its first parent. The
/// upstream's first live line not seen there (a line in that snapshot may itself be written over
/// the upstream's).
fn unseen_upstream_line(
    base: Option<&super::File<super::Expanded>>,
    upstream: Option<&super::File<super::Expanded>>,
) -> Result<Option<LineVersion>> {
    let Some(upstream) = upstream else {
        return Ok(None);
    };
    let Some(base) = base else {
        return Ok(upstream
            .lines()?
            .lines
            .iter()
            .find(|line| line.live)
            .map(|line| line.version));
    };
    let graph = ancestry::union(&base.lines()?.ancestors, &upstream.lines()?.ancestors)?;
    let seen: BTreeMap<_, _> = base
        .lines()?
        .lines
        .iter()
        .map(|l| (&l.identity, l))
        .collect();
    for line in upstream.lines()?.lines.iter().filter(|line| line.live) {
        match seen.get(&line.identity) {
            Some(old) if descends(&graph, old.version, line.version)? => {}
            _ => return Ok(Some(line.version)),
        }
    }
    Ok(None)
}

/// The decision that ended a file the upstream has no file for: its unlink or rename-over in
/// the upstream's names, or, for a file the upstream never named, a prior decision against a
/// version of its name (its create lost).
fn ended_by(
    upstream: &Snapshot,
    base: &Snapshot,
    id: MergeFileIdentity,
    prior: &PriorDecisions,
) -> Result<Option<Version>> {
    if let Some(name) = upstream.names.get(&id) {
        return Ok(name.is_ended()?.then_some(Version::Name {
            file: id,
            version: name.head,
        }));
    }
    let Some(name) = base.names.get(&id) else {
        return Ok(None);
    };
    let mut current = Some(name.head);
    while let Some(version) = current {
        if let Some(decider) = prior.get(&Version::Name { file: id, version }) {
            return Ok(Some(decider.clone()));
        }
        current = name.versions.get(&version).ok_or(Error::Format)?.over;
    }
    Ok(None)
}

/// Rule 3 for every changed name and line of `incoming` over `base`, an unlink against an
/// upstream line its writer never saw (R3c.2), and an edit of a file the upstream ended.
pub(super) fn verdicts(
    upstream: &Snapshot,
    base: &Snapshot,
    incoming: &Snapshot,
    prior: &PriorDecisions,
) -> Result<Verdicts> {
    let mut out = Verdicts::default();
    let ids: BTreeSet<MergeFileIdentity> = base
        .names
        .keys()
        .chain(incoming.names.keys())
        .chain(base.files.keys())
        .chain(incoming.files.keys())
        .copied()
        .collect();
    for id in &ids {
        let Some(name) = incoming.names.get(id) else {
            continue;
        };
        if !name.moved_since(base.names.get(id)) {
            continue;
        }
        let theirs = upstream.names.get(id);
        let mut combined = match theirs {
            Some(theirs) => theirs.combine(name)?,
            None => name.clone(),
        };
        let held = theirs.map(held_name).transpose()?;
        let mut loss = match verdict(&combined, held, held_name(name)?)? {
            Verdict::Drop => continue,
            Verdict::Apply => None,
            Verdict::Lose { winner } => Some((
                Version::Name {
                    file: *id,
                    version: winner,
                },
                CollisionKind::Name,
            )),
        };
        if name.is_ended()?
            && loss.is_none()
            && let Some(Value::Opaque(theirs)) = upstream.files.get(id).map(|f| &f.value)
            && let Some(version) = unseen_upstream_opaque(base.files.get(id), theirs)
        {
            loss = Some((
                Version::Opaque { file: *id, version },
                CollisionKind::Opaque,
            ));
        }
        if name.is_ended()?
            && loss.is_none()
            && !upstream
                .files
                .get(id)
                .is_some_and(|f| matches!(f.value, Value::Opaque(_)))
            && let Some(line) = unseen_upstream_line(base.files.get(id), upstream.files.get(id))?
        {
            loss = Some((
                Version::Line {
                    file: *id,
                    version: line,
                },
                CollisionKind::Name,
            ));
        }
        if loss.is_none() {
            combined.head = name.head;
            out.applied_names.insert(*id, combined);
        }
        out.candidates.push(Candidate {
            order: Order {
                of: Of::Name,
                file: *id,
                at: 0,
            },
            lost: Version::Name {
                file: *id,
                version: name.head,
            },
            loss,
        });
    }
    let empty = super::Expanded::default();
    for id in &ids {
        let Some(file) = incoming.files.get(id) else {
            continue;
        };
        let old = base.files.get(id);
        if old.is_some_and(|old| old.value == file.value) {
            continue;
        }
        let theirs = upstream.files.get(id);
        if let Value::Opaque(own) = &file.value {
            opaque(upstream, base, prior, (*id, file, own), &mut out)?;
            continue;
        }
        let base_lines = match old {
            Some(old) => old.lines()?,
            None => &empty,
        };
        let seen: BTreeMap<&LineVersion, &LineVersion> = base_lines
            .lines
            .iter()
            .map(|line| (&line.identity, &line.version))
            .collect();
        let changed = file
            .lines()?
            .lines
            .iter()
            .enumerate()
            .filter(|(_, line)| seen.get(&line.identity) != Some(&&line.version));
        let lost = |at: usize, line: &Line<LineVersion>| -> (Order, Version) {
            (
                Order {
                    of: Of::Line,
                    file: *id,
                    at,
                },
                Version::Line {
                    file: *id,
                    version: line.version,
                },
            )
        };
        if theirs.is_none()
            && let Some(winner) = ended_by(upstream, base, *id, prior)?
        {
            for (at, line) in changed {
                let (order, lost) = lost(at, line);
                out.candidates.push(Candidate {
                    order,
                    lost,
                    loss: Some((winner.clone(), CollisionKind::Name)),
                });
            }
            continue;
        }
        let upstream_lines = match theirs {
            Some(theirs) => theirs.lines()?,
            None => &empty,
        };
        let graph = ancestry::union(&upstream_lines.ancestors, &file.lines()?.ancestors)?;
        let current: BTreeMap<&LineVersion, &Line<LineVersion>> = upstream_lines
            .lines
            .iter()
            .map(|line| (&line.identity, line))
            .collect();
        let mut verdicts = BTreeMap::new();
        for (at, line) in changed {
            let held = current.get(&line.identity).map(|l| held_line(l));
            let verdict = verdict(&graph, held, held_line(line))?;
            let loss = match &verdict {
                Verdict::Drop => None,
                Verdict::Apply => Some(None),
                Verdict::Lose { winner } => Some(Some((
                    Version::Line {
                        file: *id,
                        version: *winner,
                    },
                    CollisionKind::Line,
                ))),
            };
            if let Some(loss) = loss {
                let (order, lost) = lost(at, line);
                out.candidates.push(Candidate { order, lost, loss });
            }
            verdicts.insert(line.identity, verdict);
        }
        out.files.insert(*id, verdicts);
    }
    Ok(out)
}

/// One member's changed opaque value: a candidate, and the value applied where it lands. A
/// member the upstream ended loses by name, as a line of an ended file does.
fn opaque(
    upstream: &Snapshot,
    base: &Snapshot,
    prior: &PriorDecisions,
    (id, file, own): (MergeFileIdentity, &super::File<super::Expanded>, &Opaque),
    out: &mut Verdicts,
) -> Result<()> {
    let theirs = upstream.files.get(&id);
    let order = Order {
        of: Of::Opaque,
        file: id,
        at: 0,
    };
    let lost = Version::Opaque {
        file: id,
        version: own.version,
    };
    let verdict = match theirs.map(|f| &f.value) {
        Some(Value::Opaque(theirs)) => opaque_verdict(theirs, own),
        Some(Value::Lines(_)) => return Err(Error::Format),
        None => match ended_by(upstream, base, id, prior)? {
            Some(winner) => {
                out.candidates.push(Candidate {
                    order,
                    lost,
                    loss: Some((winner, CollisionKind::Name)),
                });
                return Ok(());
            }
            None => Verdict::Apply,
        },
    };
    let loss = match verdict {
        Verdict::Drop => return Ok(()),
        Verdict::Apply => None,
        Verdict::Lose { winner } => Some((
            Version::Opaque {
                file: id,
                version: winner,
            },
            CollisionKind::Opaque,
        )),
    };
    if loss.is_none() {
        out.opaque.insert(
            id,
            super::File {
                object: theirs.map_or(file.object, |f| f.object),
                value: file.value.clone(),
                meta: theirs.map_or(file.meta, |f| f.meta),
            },
        );
    }
    out.candidates.push(Candidate { order, lost, loss });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::{Expanded as Lines, test_bytes};
    use super::*;
    use crate::EventNumber;

    fn save(base: &Lines, bytes: &[u8], event: u64) -> Lines {
        test_bytes::save_lines(base, bytes, event)
    }

    fn judge(
        upstream: &Line<LineVersion>,
        incoming: &Line<LineVersion>,
        graph: &ancestry::Ancestors,
    ) -> Verdict<LineVersion> {
        verdict(graph, Some(held_line(upstream)), held_line(incoming)).unwrap()
    }

    #[test]
    fn concurrent_edits_lose_and_deletes_agree() {
        let root = save(&Lines::default(), b"one\ntwo\n", 1);
        let parent = save(&root, b"parent\ntwo\n", 2);
        let child = save(&root, b"child\ntwo\n", 3);
        let mut graph = parent.ancestors.clone();
        graph.extend(child.ancestors.clone());
        assert_eq!(
            judge(&parent.lines[0], &child.lines[0], &graph),
            Verdict::Lose {
                winner: parent.lines[0].version
            }
        );
        let deleted_p = save(&root, b"two\n", 4);
        let deleted_c = save(&root, b"two\n", 5);
        graph = deleted_p.ancestors.clone();
        graph.extend(deleted_c.ancestors.clone());
        assert_eq!(
            judge(&deleted_p.lines[0], &deleted_c.lines[0], &graph),
            Verdict::Apply
        );
    }

    // R3e.2: the upstream already holds this very version (a line, a name).
    #[test]
    fn the_upstream_holding_the_same_version_drops_it() {
        let root = save(&Lines::default(), b"one\n", 1);
        let line = &root.lines[0];
        assert_eq!(judge(line, line, &root.ancestors), Verdict::Drop);
        let deleted = save(&root, b"", 2);
        let line = deleted.lines.iter().find(|l| !l.live).unwrap();
        assert_eq!(judge(line, line, &deleted.ancestors), Verdict::Drop);

        let mut name = NameHistory::created(EventNumber::new(1), "a".into());
        name.advance(EventNumber::new(2), None, None);
        let held = held_name(&name).unwrap();
        assert!(!held.live);
        assert_eq!(verdict(&name, Some(held), held).unwrap(), Verdict::Drop);
    }

    #[test]
    fn later_write_over_parent_wins_and_old_version_drops() {
        let root = save(&Lines::default(), b"one\n", 1);
        let parent = save(&root, b"parent\n", 2);
        let later = save(&parent, b"later\n", 6);
        assert_eq!(
            judge(&parent.lines[0], &later.lines[0], &later.ancestors),
            Verdict::Apply
        );
        assert_eq!(
            judge(&later.lines[0], &parent.lines[0], &later.ancestors),
            Verdict::Drop
        );
    }
}
