//! Nested repositories (MODEL.md rule 17; ledger R17 to R17.4): a git
//! repository inside a tree, its `.git` recorded as any other files are.
//!
//! A file created inside a `.git` is kept whole (R17.1): its bytes are one
//! line, made empty by the create, so each save is one version of it written
//! over the version its writer saw, and rule 3 judges the file as one value: it
//! lands over the upstream's, or loses whole to it, never merged by lines.
//! Where it was created decides it, once, as the rules decide a new name's form
//! ([`kept_whole`]); a file moved into a `.git` keeps its lines.
//!
//! The crossing rules (R17.3, R17.4) say which files of a git directory a
//! landing carries into the upstream and a sync carries into a fork
//! ([`crossing`]): a delete under its `objects/` never crosses, and a lock or a
//! temporary object never crosses at all. A git directory is a `.git` or a bare
//! repository: a directory holding `HEAD`, a directory `objects/` and a
//! directory `refs/` ([`bare_dirs`]). The model reimplements the rules from
//! their words; it depends on no agentfs crate.

use std::collections::BTreeSet;

/// How a file at a tree path crosses between a fork and its upstream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Crossing {
    /// Every change crosses: a path outside a git directory, or inside one
    /// neither under `objects/` nor transient (refs, `HEAD`, the index).
    Crosses,
    /// R17.3: its creates and writes cross, its delete never does: a file
    /// under a git directory's `objects/`.
    KeepsDeletes,
    /// R17.4: nothing of it crosses: a lock (`*.lock`) anywhere in a git
    /// directory, or a temporary file under its `objects/` (`tmp_*`, `.tmp-*`).
    Never,
}

/// The part of `path` inside its first `.git`: what follows the first
/// component that is exactly `.git` (`""` for that component), or `None`.
/// Exact, as git names its directory on Linux.
pub fn within_git_dir(path: &str) -> Option<&str> {
    let mut start = 0;
    for component in path.split('/') {
        let end = start + component.len();
        if component == ".git" {
            return Some(path.get(end + 1..).unwrap_or(""));
        }
        start = end + 1;
    }
    None
}

/// R17.1: whether a file created at `path` is kept whole: it is inside a `.git`.
pub fn kept_whole(path: &str) -> bool {
    within_git_dir(path).is_some()
}

/// How the file at `path` crosses, `bare` the bare repositories of the
/// snapshots judged ([`bare_dirs`]; the root is `""`). The git directory is
/// the innermost directory above the path that is a `.git` or one `bare`
/// holds: a submodule's `.git/modules/<name>` judges its own files.
pub fn crossing(path: &str, bare: &BTreeSet<String>) -> Crossing {
    let mut inside = bare.contains("").then_some(path);
    for (at, _) in path.match_indices('/') {
        let dir = &path[..at];
        if dir.rsplit('/').next() == Some(".git") || bare.contains(dir) {
            inside = Some(&path[at + 1..]);
        }
    }
    let Some(inside) = inside else {
        return Crossing::Crosses;
    };
    let name = inside.rsplit('/').next().unwrap_or(inside);
    let in_objects = inside.starts_with("objects/");
    if name.ends_with(".lock")
        || (in_objects && (name.starts_with("tmp_") || name.starts_with(".tmp-")))
    {
        Crossing::Never
    } else if in_objects {
        Crossing::KeepsDeletes
    } else {
        Crossing::Crosses
    }
}

/// The bare repositories among `files` (live file paths) and `dirs` (directory
/// paths) of the snapshots judged together: each directory one of them holds a
/// file `HEAD`, a directory `objects/` and a directory `refs/` in, the root
/// (`""`) among them. A directory is one `dirs` names or one a file is under.
pub fn bare_dirs<'a>(
    files: impl IntoIterator<Item = &'a str> + Clone,
    dirs: impl IntoIterator<Item = &'a str> + Clone,
) -> BTreeSet<String> {
    let is_dir = |d: &str| {
        let under = format!("{d}/");
        dirs.clone().into_iter().any(|x| x == d)
            || files.clone().into_iter().any(|p| p.starts_with(&under))
    };
    let joined = |d: &str, name: &str| {
        if d.is_empty() {
            name.to_string()
        } else {
            format!("{d}/{name}")
        }
    };
    files
        .clone()
        .into_iter()
        .filter_map(|p| p.strip_suffix("/HEAD").or((p == "HEAD").then_some("")))
        .filter(|d| is_dir(&joined(d, "objects")) && is_dir(&joined(d, "refs")))
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(path: &str) -> Crossing {
        crossing(path, &BTreeSet::new())
    }

    #[test]
    fn each_path_crosses_as_its_place_in_the_git_directory_says() {
        for p in [
            "a",
            "r/src/main.rs",
            "r/.git/HEAD",
            "r/.git/index",
            "r/x.lock",
        ] {
            assert_eq!(plain(p), Crossing::Crosses, "{p}");
        }
        for p in ["r/.git/objects/ab/cd", "r/.git/objects/pack/pack-1.pack"] {
            assert_eq!(plain(p), Crossing::KeepsDeletes, "{p}");
        }
        for p in [
            "r/.git/index.lock",
            "r/.git/refs/heads/main.lock",
            "r/.git/objects/ab/tmp_obj_1",
            "r/.git/objects/pack/.tmp-1-pack-x.pack",
        ] {
            assert_eq!(plain(p), Crossing::Never, "{p}");
        }
        assert_eq!(plain("r/.GIT/index.lock"), Crossing::Crosses);
    }

    #[test]
    fn a_bare_repository_needs_head_objects_and_refs() {
        let files = [
            "c/HEAD",
            "c/objects/ab/cd",
            "c/refs/heads/main",
            "d/HEAD",
            "d/objects/x",
        ];
        let bare = bare_dirs(files.iter().copied(), ["c/refs"].iter().copied());
        assert_eq!(bare, BTreeSet::from(["c".to_string()]));
        assert_eq!(crossing("c/objects/ab/cd", &bare), Crossing::KeepsDeletes);
        assert_eq!(crossing("c/packed-refs.lock", &bare), Crossing::Never);
        assert_eq!(crossing("d/objects/x", &bare), Crossing::Crosses);
        let only_dir = bare_dirs(
            ["e/HEAD", "e/objects/x"].iter().copied(),
            ["e/refs"].iter().copied(),
        );
        assert!(only_dir.contains("e"), "a directory record counts");
    }

    #[test]
    fn the_innermost_git_directory_judges() {
        let module = BTreeSet::from(["r/.git/modules/x".to_string()]);
        assert_eq!(
            crossing("r/.git/modules/x/objects/ab/cd", &module),
            Crossing::KeepsDeletes
        );
        assert_eq!(
            crossing("r/.git/modules/x/objects/ab/tmp_obj_1", &module),
            Crossing::Never
        );
        let root = bare_dirs(
            ["HEAD", "objects/ab/cd", "refs/heads/main"].iter().copied(),
            std::iter::empty(),
        );
        assert_eq!(root, BTreeSet::from([String::new()]));
        assert_eq!(crossing("objects/ab/cd", &root), Crossing::KeepsDeletes);
        assert_eq!(crossing("packed-refs.lock", &root), Crossing::Never);
        assert_eq!(crossing("x/.git/objects/ab", &root), Crossing::KeepsDeletes);
    }
}
