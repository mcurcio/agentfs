//! The crossing rules of a nested repository's git directory: which of its
//! files a landing carries into the upstream and a sync carries into a fork
//! (docs/trees.md, "Nested repositories"). Git's objects are immutable and
//! union-safe, so each tree prunes its own: a delete under `objects/` never
//! crosses. A lock or a temporary object is one process's, in one tree:
//! it never crosses at all. Every other path crosses as any file does.
//!
//! Only [`crossing`] judges a path; `land` and `sync` apply its answer.

use agentfs_contracts::paths::within_git_dir;

/// How a file at a tree path crosses between a fork and its upstream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Crossing {
    /// Every change crosses: a path outside a git directory, or one inside
    /// it that is neither under `objects/` nor transient (refs, `HEAD`,
    /// `packed-refs`, the index, `config`, logs).
    Crosses,
    /// Its creates and writes cross; its delete never lands or syncs: a
    /// file under a git directory's `objects/`, loose objects and packs
    /// alike.
    KeepsDeletes,
    /// Never lands or syncs, neither its writes nor its delete: a lock
    /// (`*.lock`) anywhere in a git directory, or a temporary file under
    /// its `objects/` (git's `tmp_*`, `git repack`'s `.tmp-*`).
    Never,
}

/// How the file at `path` crosses. Pure and total: judged from the path
/// alone (its first exact `.git` component, [`within_git_dir`]), never from
/// a file's bytes or form.
pub fn crossing(path: &str) -> Crossing {
    let Some(inside) = within_git_dir(path) else {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_path_crosses_as_its_place_in_the_git_directory_says() {
        for path in [
            "notes.md",
            "r/src/main.rs",
            "r/.git/HEAD",
            "r/.git/index",
            "r/.git/refs/heads/main",
            "r/.git/packed-refs",
            "r/.git/logs/HEAD",
            "r/x.lock",
            "r/.GIT/objects/ab/cd",
        ] {
            assert_eq!(crossing(path), Crossing::Crosses, "{path}");
        }
        for path in [
            "r/.git/objects/ab/cdef",
            "r/.git/objects/pack/pack-1.pack",
            "r/.git/objects/info/packs",
        ] {
            assert_eq!(crossing(path), Crossing::KeepsDeletes, "{path}");
        }
        for path in [
            "r/.git/index.lock",
            "r/.git/refs/heads/main.lock",
            "r/.git/objects/ab/tmp_obj_x1",
            "r/.git/objects/pack/tmp_pack_x2",
            "r/.git/objects/pack/.tmp-12-pack-x3.pack",
        ] {
            assert_eq!(crossing(path), Crossing::Never, "{path}");
        }
    }
}
