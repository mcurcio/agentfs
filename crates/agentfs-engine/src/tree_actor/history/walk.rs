//! Two commits' trees read side by side, as git's `traverse_trees` reads
//! them for a merge (merge-ort): a folder whose id agrees on both sides is
//! never listed, so a walk costs the folders the change rewrote, never the
//! tree. A landing on the tree's head decides from it alone
//! ([`super::fast_forward`]; docs/trees.md, "Takes"). The layout it walks is
//! [`super::format`]'s.

use std::collections::BTreeMap;

use git2::Oid;

use super::format::{self, FOLDER, ROOT_DIR, Top};
use crate::tree_actor::{Error, Result};
use crate::tree_git::TreeGit;

/// One leaf the two sides hold differently: its top folder, its name under
/// the two fan-out levels (a file's path, an identity, a key, or `root`
/// beside the fan-out folders of `dirs/`), and each side's blob and git
/// mode, `None` where that side has none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::tree_actor) struct Differs {
    pub top: Top,
    pub name: String,
    pub base: Option<(Oid, u32)>,
    pub tip: Option<(Oid, u32)>,
}

#[cfg(test)]
thread_local! {
    /// The listings this thread's walks read: the unit tests' check that a
    /// folder equal on both sides is never listed.
    pub(in crate::tree_actor) static LISTINGS: std::cell::Cell<u64> =
        const { std::cell::Cell::new(0) };
}

/// One folder's entries by name: none where the side has no folder.
type Listing = BTreeMap<Vec<u8>, (Oid, u32)>;

/// One side's entry at a place: its id and git mode, `None` where it has none.
type Entry = Option<(Oid, u32)>;

fn listing(repo: &TreeGit, folder: Entry) -> Result<Listing> {
    let Some((oid, FOLDER)) = folder else {
        return Ok(Listing::new());
    };
    #[cfg(test)]
    LISTINGS.with(|n| n.set(n.get() + 1));
    Ok(repo
        .list_tree(oid)?
        .into_iter()
        .map(|e| (e.name, (e.oid, e.mode)))
        .collect())
}

/// Each leaf of `tops` that commits `base` and `tip` hold differently,
/// given to `visit` in each top's order, folder by folder: one listing a
/// side a level is held at a time (3 + a path's depth levels). A leaf in a
/// fan-out folder its name does not hash to, or one above the fan-out
/// folders (but `dirs/root`), cannot come from the builder:
/// [`Error::Format`].
///
/// # Errors
///
/// A failed read of either commit or a listing; [`Error::Format`]; `visit`'s.
pub(in crate::tree_actor) fn walk(
    repo: &TreeGit,
    base: Oid,
    tip: Oid,
    tops: &[Top],
    visit: &mut dyn FnMut(Differs) -> Result<()>,
) -> Result<()> {
    walk_from(repo, Some(base), tip, tops, visit)
}

/// [`walk`], `base` none for a commit that holds nothing: each leaf of
/// `tip`.
///
/// # Errors
///
/// [`walk`]'s.
pub(in crate::tree_actor) fn walk_from(
    repo: &TreeGit,
    base: Option<Oid>,
    tip: Oid,
    tops: &[Top],
    visit: &mut dyn FnMut(Differs) -> Result<()>,
) -> Result<()> {
    let tree = |commit: Oid| Ok::<_, Error>(Some((repo.read_commit(commit)?.tree, FOLDER)));
    let (base, tip) = (base.map_or(Ok(None), tree)?, tree(tip)?);
    if base == tip {
        return Ok(());
    }
    let (b, t) = (listing(repo, base)?, listing(repo, tip)?);
    for top in tops {
        let name = top.name().as_bytes();
        pair(
            repo,
            *top,
            &mut Vec::new(),
            (b.get(name).copied(), t.get(name).copied()),
            visit,
        )?;
    }
    Ok(())
}

/// The entries `sides` at `at` (the components below the top folder):
/// nothing when they agree; a leaf given to `visit`; a folder's entries,
/// each pair in turn.
fn pair(
    repo: &TreeGit,
    top: Top,
    at: &mut Vec<String>,
    (base, tip): (Entry, Entry),
    visit: &mut dyn FnMut(Differs) -> Result<()>,
) -> Result<()> {
    if base == tip {
        return Ok(());
    }
    let leaf = |side: Entry| side.filter(|(_, mode)| *mode != FOLDER);
    let (base_leaf, tip_leaf) = (leaf(base), leaf(tip));
    if base_leaf.is_some() || tip_leaf.is_some() {
        visit(Differs {
            top,
            name: leaf_name(top, at)?,
            base: base_leaf,
            tip: tip_leaf,
        })?;
    }
    let (b, t) = (listing(repo, base)?, listing(repo, tip)?);
    if b.is_empty() && t.is_empty() {
        return Ok(());
    }
    let mut names: Vec<&Vec<u8>> = b.keys().chain(t.keys()).collect();
    names.sort();
    names.dedup();
    for name in names {
        at.push(String::from_utf8(name.clone()).map_err(|_| Error::Format)?);
        let sides = (b.get(name).copied(), t.get(name).copied());
        let walked = pair(repo, top, at, sides, visit);
        at.pop();
        walked?;
    }
    Ok(())
}

/// A leaf's name at `at`: what nests under its two fan-out folders, which it
/// must hash to (a key's first four digits), or `root` beside the fan-out
/// folders of `dirs/`.
fn leaf_name(top: Top, at: &[String]) -> Result<String> {
    match at {
        [root] if top == Top::Dirs && root == ROOT_DIR => Ok(ROOT_DIR.to_owned()),
        [aa, bb, rest @ ..] if !rest.is_empty() => {
            let name = rest.join("/");
            let placed = if top.is_keyed() {
                rest.len() == 1
                    && name.len() > 4
                    && name.get(..2) == Some(aa.as_str())
                    && name.get(2..4) == Some(bb.as_str())
            } else {
                format::fanout(&name) == (aa.clone(), bb.clone())
            };
            if placed { Ok(name) } else { Err(Error::Format) }
        }
        _ => Err(Error::Format),
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, reason = "a test makes a store of its own")]
mod tests {
    use super::*;
    use crate::tree_git::TreeEntry;

    /// A tree of `files`, each a slash-separated path and its blob's bytes.
    fn tree_of(repo: &TreeGit, files: &[(String, Vec<u8>)]) -> Oid {
        let mut here = Vec::new();
        let mut below: BTreeMap<String, Vec<(String, Vec<u8>)>> = BTreeMap::new();
        for (path, bytes) in files {
            match path.split_once('/') {
                Some((top, rest)) => below
                    .entry(top.to_owned())
                    .or_default()
                    .push((rest.to_owned(), bytes.clone())),
                None => here.push(TreeEntry {
                    name: path.as_bytes().to_vec(),
                    mode: 0o100644,
                    oid: repo.write_blob(bytes).unwrap(),
                }),
            }
        }
        for (top, files) in below {
            here.push(TreeEntry {
                name: top.into_bytes(),
                mode: FOLDER,
                oid: tree_of(repo, &files),
            });
        }
        repo.write_tree(&here).unwrap()
    }

    fn commit(repo: &TreeGit, files: &[(String, Vec<u8>)]) -> Oid {
        repo.write_commit(tree_of(repo, files), &[], "test")
            .unwrap()
    }

    fn walked(repo: &TreeGit, base: Oid, tip: Oid) -> Vec<Differs> {
        let mut out = Vec::new();
        walk(
            repo,
            base,
            tip,
            &[
                Top::Files,
                Top::Lines,
                Top::KeyedLines,
                Top::Names,
                Top::Dirs,
            ],
            &mut |d| {
                out.push(d);
                Ok(())
            },
        )
        .unwrap();
        out
    }

    fn many(n: usize) -> Vec<(String, Vec<u8>)> {
        (0..n)
            .flat_map(|i| {
                let path = format!("d{}/f{i}", i % 7);
                [
                    (
                        format::entry_path("files", &path),
                        format!("{i}\n").into_bytes(),
                    ),
                    (format::lines_path(&path), format!("leaf {i}").into_bytes()),
                ]
            })
            .collect()
    }

    /// Only the folders on a changed path are listed: a tree of 200 files
    /// with one edited reads a few listings, not the tree.
    #[test]
    fn a_folder_equal_on_both_sides_is_never_listed() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = TreeGit::init(tmp.path().join("r.git")).unwrap();
        let mut files = many(200);
        let base = commit(&repo, &files);
        files[10].1 = b"edited\n".to_vec();
        let tip = commit(&repo, &files);
        LISTINGS.with(|n| n.set(0));
        let found = walked(&repo, base, tip);
        let listings = LISTINGS.with(std::cell::Cell::get);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].top, Top::Files);
        assert_eq!(found[0].name, "d5/f5");
        assert!(found[0].base.is_some() && found[0].tip.is_some());
        // Root, `files/`, its two fan-out folders and `d5/`, on each side.
        assert_eq!(listings, 10, "{listings} listings");
        LISTINGS.with(|n| n.set(0));
        assert!(walked(&repo, base, base).is_empty());
        assert_eq!(LISTINGS.with(std::cell::Cell::get), 0);
    }

    /// Deep and keyed paths, an added and a removed leaf, a mode change,
    /// and `dirs/root`.
    #[test]
    fn deep_keyed_and_root_leaves_are_named_and_modes_seen() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = TreeGit::init(tmp.path().join("r.git")).unwrap();
        let deep = (0..40)
            .map(|i| format!("p{i}"))
            .collect::<Vec<_>>()
            .join("/");
        let key = format::key_of("k/.git/HEAD");
        let keyed = format!("keyed-lines/{}/{}/{key}", &key[..2], &key[2..4]);
        let base = commit(
            &repo,
            &[
                (format::entry_path("files", "a"), b"a".to_vec()),
                (format::entry_path("files", "gone"), b"g".to_vec()),
                ("dirs/root".to_owned(), b"r1".to_vec()),
            ],
        );
        let tip = commit(
            &repo,
            &[
                (format::entry_path("files", "a"), b"a2".to_vec()),
                (format::lines_path(&deep), b"deep".to_vec()),
                (keyed, b"keyed".to_vec()),
                ("dirs/root".to_owned(), b"r2".to_vec()),
            ],
        );
        let found = walked(&repo, base, tip);
        let names: Vec<(Top, &str, bool, bool)> = found
            .iter()
            .map(|d| (d.top, d.name.as_str(), d.base.is_some(), d.tip.is_some()))
            .collect();
        assert!(names.contains(&(Top::Files, "a", true, true)), "{names:?}");
        assert!(
            names.contains(&(Top::Files, "gone", true, false)),
            "{names:?}"
        );
        assert!(
            names.contains(&(Top::Lines, deep.as_str(), false, true)),
            "{names:?}"
        );
        assert!(
            names.contains(&(Top::KeyedLines, key.as_str(), false, true)),
            "{names:?}"
        );
        assert!(
            names.contains(&(Top::Dirs, "root", true, true)),
            "{names:?}"
        );
    }

    /// A mode alone differs: the leaf is seen with each side's mode.
    #[test]
    fn a_mode_change_is_a_difference() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = TreeGit::init(tmp.path().join("r.git")).unwrap();
        let path = format::entry_path("files", "run");
        let blob = repo.write_blob(b"#!/bin/sh\n").unwrap();
        let leaf_in = |mode| {
            let (folder, name) = path.rsplit_once('/').unwrap();
            let inner = repo
                .write_tree(&[TreeEntry {
                    name: name.as_bytes().to_vec(),
                    mode,
                    oid: blob,
                }])
                .unwrap();
            let mut oid = inner;
            for part in folder.rsplit('/') {
                oid = repo
                    .write_tree(&[TreeEntry {
                        name: part.as_bytes().to_vec(),
                        mode: FOLDER,
                        oid,
                    }])
                    .unwrap();
            }
            repo.write_commit(oid, &[], "m").unwrap()
        };
        let (base, tip) = (leaf_in(0o100644), leaf_in(0o100755));
        let found = walked(&repo, base, tip);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].base, Some((blob, 0o100644)));
        assert_eq!(found[0].tip, Some((blob, 0o100755)));
    }

    /// A leaf under fan-out folders its name does not hash to is no builder's.
    #[test]
    fn a_misplaced_leaf_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = TreeGit::init(tmp.path().join("r.git")).unwrap();
        let base = commit(&repo, &[("dirs/root".to_owned(), b"r".to_vec())]);
        let tip = commit(
            &repo,
            &[("lines/00/00/misplaced".to_owned(), b"x".to_vec())],
        );
        let result = walk(&repo, base, tip, &[Top::Lines], &mut |_| Ok(()));
        assert!(matches!(result, Err(Error::Format)), "{result:?}");
    }
}
