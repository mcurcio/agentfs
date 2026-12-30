//! A tree commit's layout, its one home (git-model §4; docs/trees.md, "What a
//! commit holds"). Each file has three entries in hashed sub-folders, and each
//! directory one, so a commit that changes one file rewrites only the folders
//! on its paths:
//!
//! ```text
//! files/<aa>/<bb>/<path>      the file's bytes (a link's: its target), in git's mode
//! lines/<aa>/<bb>/<path>      JSON [identity, line map, meta]: the leaf, `agentfs_forms::keep::leaf`'s
//! names/<cc>/<dd>/<id>        JSON name history, one per file identity, ended ones included
//! dirs/<aa>/<bb>/<key>       JSON {path, meta} of one directory
//! dirs/root                   JSON {path: "", meta} of the root directory
//! keyed-<top>/<aa>/<bb>/<key> a file's `files`, `lines` or `pieces` entry
//!                             where git refuses its path (a `.git` spelling)
//! ```
//!
//! A path git refuses (`agentfs_contracts::paths::stored_at`) is keyed as a
//! directory's record is: its entries sit in top folders of their own,
//! named by the path's whole blob id, and its `keyed-lines/` leaf is JSON
//! `{"path": <path>, "leaf": <the leaf>}`, so history passes git's fsck.
//! [`entry_path`] is the one placement of every file entry.
//!
//! `aa` and `bb` are hex digits 1-2 and 3-4 of the path's Git blob id
//! (`git hash-object --stdin`), `cc` and `dd` the same of the identity in
//! decimal: two fixed levels of 256, so an entry's place never changes when
//! siblings come or go. A file's path nests under them (a file and a
//! directory never share a path); a directory's record is one leaf named by
//! its path's whole blob id (`key`, 40 hex digits), so no path, however
//! deep, makes a name longer than a file system allows, and the record holds
//! the path. Object and directory numbers and times
//! are not in history: they are the journal's. The builder writes a commit as
//! edits of its parent's tree; snapshots and checkouts read it. What a file's
//! store writes and reads is its own (`agentfs_forms::keep`): this module
//! places its entries and its leaf, never what is in them.

use std::collections::{BTreeMap, BTreeSet};
use std::slice::from_ref;

use agentfs_contracts::meta::{Kind, Meta};
use agentfs_contracts::paths::{StoredAt, TreeName, stored_at};
use git2::Oid;

use super::Objects;
use super::built::TreeAt;
use super::feed::Edit;
use super::message;
use super::ports::{BlobOf, FeedEntries};
use crate::at_once;
use crate::tree_actor::stages::{Timer, Which};
use crate::tree_actor::tree::Tree;
use crate::tree_actor::{Error, Result};
use crate::tree_git::{TreeEntry, TreeGit};
use agentfs_forms::keep::{FileValue, StoreError, Stores, leaf};
use agentfs_forms::ports::{Folder, PortError};
use agentfs_referee::queue::Key;
use agentfs_referee::{MergeFileIdentity, NameHistory};

/// An event commit's one blob: its chain's row, as the store wrote it.
pub(in crate::tree_actor) const ROW_FILE: &str = "row.json";

/// A tree commit's top folders, each laid out under two fan-out levels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::tree_actor) enum Top {
    /// `files/`: a file's bytes at its path.
    Files,
    /// `keyed-files/`: a keyed file's bytes at its key.
    KeyedFiles,
    /// `lines/`: a file's leaf at its path.
    Lines,
    /// `keyed-lines/`: a keyed file's leaf, with its path, at its key.
    KeyedLines,
    /// `names/`: a name history at its identity.
    Names,
    /// `dirs/`: a directory's record at its key, and `dirs/root`.
    Dirs,
}

impl Top {
    /// Its folder's name in a commit.
    pub(in crate::tree_actor) const fn name(self) -> &'static str {
        match self {
            Self::Files => "files",
            Self::KeyedFiles => "keyed-files",
            Self::Lines => LINES,
            Self::KeyedLines => KEYED_LINES,
            Self::Names => NAMES,
            Self::Dirs => DIRS,
        }
    }

    /// Whether its leaves are named by a key (a path's whole blob id), not
    /// by the path or identity they hold.
    pub(in crate::tree_actor) const fn is_keyed(self) -> bool {
        matches!(self, Self::KeyedFiles | Self::KeyedLines | Self::Dirs)
    }
}

const LINES: &str = "lines";
/// The prefix of a keyed entry's top folder: `keyed-files`, `keyed-lines`,
/// `keyed-pieces`.
const KEYED: &str = "keyed-";
/// The keyed leaves' top folder.
const KEYED_LINES: &str = "keyed-lines";
const NAMES: &str = "names";
const DIRS: &str = "dirs";
/// The root directory's record, beside the fan-out folders of `dirs/`.
pub(in crate::tree_actor) const ROOT_DIR: &str = "root";
/// A tree entry's mode for a folder.
pub(in crate::tree_actor) const FOLDER: u32 = 0o040000;

/// The two fan-out folders of `name`: hex digits 1-2 and 3-4 of its bytes'
/// Git blob id. The one hash of the layout.
pub(in crate::tree_actor) fn fanout(name: &str) -> (String, String) {
    let hex = Oid::hash_object(git2::ObjectType::Blob, name.as_bytes())
        .unwrap_or(Oid::ZERO_SHA1)
        .to_string();
    (hex[..2].to_owned(), hex[2..4].to_owned())
}

/// `name` under `top`'s two fan-out folders: `<top>/<aa>/<bb>/<name>`.
fn hashed(top: &str, name: &str) -> String {
    let (aa, bb) = fanout(name);
    format!("{top}/{aa}/{bb}/{name}")
}

/// Whether history keys tree name `name`'s entries: git refuses one of its
/// components ([`stored_at`]).
pub(in crate::tree_actor) fn keyed(name: &str) -> bool {
    TreeName::new(name).is_ok_and(|name| matches!(stored_at(&name), StoredAt::Keyed(_)))
}

/// Where a file's entry of top folder `top` (`files`, `lines`, `pieces`)
/// lives for tree name `name`: `<top>/<aa>/<bb>/<name>` where git accepts
/// `name`, `keyed-<top>/<aa>/<bb>/<key>` where it refuses it ([`keyed`]),
/// `key` its [`dir_key`] and `aa`, `bb` its [`fanout`]. The one placement
/// of every file entry; `names/` and `dirs/` have their own.
pub(in crate::tree_actor) fn entry_path(top: &str, name: &str) -> String {
    if !keyed(name) {
        return hashed(top, name);
    }
    let key = dir_key(name);
    format!("{KEYED}{top}/{}/{}/{key}", &key[..2], &key[2..4])
}

/// A lines file's bytes in a commit, `files/<aa>/<bb>/<name>` (or keyed),
/// for tests that plant or read one: the engine reads them through the
/// store.
#[cfg(test)]
pub(in crate::tree_actor) fn file_path(name: &str) -> String {
    entry_path(Folder::Files.name(), name)
}

/// A file's leaf in a commit: `lines/<aa>/<bb>/<name>`, or keyed.
pub(in crate::tree_actor) fn lines_path(name: &str) -> String {
    entry_path(LINES, name)
}

/// A keyed leaf's text before its path, and between its path and its leaf.
const KEYED_PATH: &[u8] = br#"{"path":"#;
const KEYED_LEAF: &[u8] = br#","leaf":"#;

/// A keyed leaf's bytes: `{"path":<name>,"leaf":<leaf>}`, `leaf` verbatim.
fn keyed_leaf(name: &str, leaf: &[u8]) -> Result<Vec<u8>> {
    let mut bytes = KEYED_PATH.to_vec();
    serde_json::to_writer(&mut bytes, name)?;
    bytes.extend_from_slice(KEYED_LEAF);
    bytes.extend_from_slice(leaf);
    bytes.push(b'}');
    Ok(bytes)
}

/// A keyed leaf read back: its tree name and the leaf's bytes, verbatim.
/// [`Error::Format`] for a path history does not key, or bytes no builder
/// wrote.
fn read_keyed_leaf(bytes: &[u8]) -> Result<(String, Vec<u8>)> {
    let rest = bytes.strip_prefix(KEYED_PATH).ok_or(Error::Format)?;
    let mut path = serde_json::Deserializer::from_slice(rest).into_iter::<String>();
    let name = path
        .next()
        .ok_or(Error::Format)?
        .map_err(|_| Error::Format)?;
    let leaf = rest[path.byte_offset()..]
        .strip_prefix(KEYED_LEAF)
        .and_then(|rest| rest.strip_suffix(b"}"))
        .ok_or(Error::Format)?;
    if !keyed(&name) {
        return Err(Error::Format);
    }
    Ok((name, leaf.to_vec()))
}

/// The leaf a commit's tree `tree` holds for live file `name`: its `lines/`
/// leaf, or its keyed leaf's inner one, whose path must be `name`, read
/// through the forms' codec ([`leaf::decode`]), which alone knows a leaf's
/// shape for every store.
fn leaf_of(repo: &TreeGit, tree: Oid, name: &str) -> Result<Option<leaf::Leaf>> {
    let Some(blob) = lookup_leaf(repo, tree, &lines_path(name))? else {
        return Ok(None);
    };
    let bytes = repo.read_blob(blob)?;
    let bytes = if keyed(name) {
        let (path, leaf) = read_keyed_leaf(&bytes)?;
        if path != name {
            return Err(Error::Format);
        }
        leaf
    } else {
        bytes
    };
    Ok(Some(leaf::decode(&bytes)?))
}

/// The leaf in blob `blob` of the `lines/` (`keyed: false`, at path `name`)
/// or `keyed-lines/` (`keyed: true`, at key `name`) folder: its tree name
/// and its leaf. A keyed leaf whose path is not its key's, a plain one at a
/// path history keys, or a directory's metadata is [`Error::Format`].
pub(in crate::tree_actor) fn read_leaf(
    repo: &TreeGit,
    keyed_leaf: bool,
    name: &str,
    blob: Oid,
) -> Result<(String, leaf::Leaf)> {
    let bytes = repo.read_blob(blob)?;
    let (path, leaf) = if keyed_leaf {
        let (path, leaf) = read_keyed_leaf(&bytes)?;
        if dir_key(&path) != name {
            return Err(Error::Format);
        }
        (path, leaf::decode(&leaf)?)
    } else {
        if keyed(name) {
            return Err(Error::Format);
        }
        (name.to_owned(), leaf::decode(&bytes)?)
    };
    if leaf.meta.kind == Kind::Dir {
        return Err(Error::Format);
    }
    Ok((path, leaf))
}

/// The leaf a commit's tree `tree` holds for tree name `name`, and its blob:
/// one point lookup ([`leaf_of`]'s read, with the blob it came from).
pub(in crate::tree_actor) fn leaf_at(
    repo: &TreeGit,
    tree: Oid,
    name: &str,
) -> Result<Option<(leaf::Leaf, Oid)>> {
    let Some(blob) = lookup_leaf(repo, tree, &lines_path(name))? else {
        return Ok(None);
    };
    Ok(Some((leaf_in(repo, name, blob)?, blob)))
}

/// The leaf of tree name `name` in blob `blob`, keyed or not as `name` is.
pub(in crate::tree_actor) fn leaf_in(repo: &TreeGit, name: &str, blob: Oid) -> Result<leaf::Leaf> {
    let key = if keyed(name) {
        dir_key(name)
    } else {
        name.to_owned()
    };
    let (path, leaf) = read_leaf(repo, keyed(name), &key, blob)?;
    if path != name {
        return Err(Error::Format);
    }
    Ok(leaf)
}

/// The name history in blob `blob`.
pub(in crate::tree_actor) fn read_names(repo: &TreeGit, blob: Oid) -> Result<NameHistory> {
    Ok(serde_json::from_slice(&repo.read_blob(blob)?)?)
}

/// The directory record in blob `blob` of `dirs/` at leaf `name` (a key, or
/// `root`): its path and metadata. A record not at its path's key is
/// [`Error::Format`].
pub(in crate::tree_actor) fn read_dir_at(
    repo: &TreeGit,
    name: &str,
    blob: Oid,
) -> Result<(String, Meta)> {
    let (path, meta) = read_dir_record(repo, blob)?;
    let at_its_key = if name == ROOT_DIR {
        path.is_empty()
    } else {
        !path.is_empty() && dir_key(&path) == name
    };
    if !at_its_key {
        return Err(Error::Format);
    }
    Ok((path, meta))
}

/// The key a keyed path's or a directory's leaf is named by.
pub(in crate::tree_actor) fn key_of(path: &str) -> String {
    dir_key(path)
}

/// A file identity's name history in a commit: `names/<cc>/<dd>/<id>`.
pub(in crate::tree_actor) fn names_path(identity: MergeFileIdentity) -> String {
    hashed(NAMES, &identity.0.to_string())
}

/// A directory path's leaf name: its bytes' whole Git blob id, of which
/// [`fanout`] is the first four digits.
fn dir_key(path: &str) -> String {
    Oid::hash_object(git2::ObjectType::Blob, path.as_bytes())
        .unwrap_or(Oid::ZERO_SHA1)
        .to_string()
}

/// A directory's record in a commit: `dirs/<aa>/<bb>/<key>`, the root's
/// (`""`) `dirs/root`.
pub(in crate::tree_actor) fn dir_path(path: &str) -> String {
    if path.is_empty() {
        return format!("{DIRS}/{ROOT_DIR}");
    }
    let (aa, bb) = fanout(path);
    format!("{DIRS}/{aa}/{bb}/{}", dir_key(path))
}

/// A directory record's JSON: its path beside its metadata's fields.
#[derive(serde::Serialize, serde::Deserialize)]
struct DirRecord<'a> {
    #[serde(borrow)]
    path: std::borrow::Cow<'a, str>,
    #[serde(flatten)]
    meta: Meta,
}

fn dir_record(path: &str, meta: &Meta) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(&DirRecord {
        path: path.into(),
        meta: *meta,
    })?)
}

/// A directory record's path and metadata; [`Error::Format`] for a record of
/// another kind.
fn read_dir_record(repo: &TreeGit, blob: Oid) -> Result<(String, Meta)> {
    let bytes = repo.read_blob(blob)?;
    let record: DirRecord<'_> = serde_json::from_slice(&bytes)?;
    if record.meta.kind != Kind::Dir {
        return Err(Error::Format);
    }
    Ok((record.path.into_owned(), record.meta))
}

/// The Root commit's tree: the root directory's record alone.
pub(in crate::tree_actor) fn root_tree(repo: &TreeGit, root: &Meta) -> Result<Oid> {
    let record = repo.write_blob(&dir_record("", root)?)?;
    let dirs = repo.write_tree(&[TreeEntry {
        name: ROOT_DIR.as_bytes().to_vec(),
        mode: 0o100644,
        oid: record,
    }])?;
    Ok(repo.write_tree(&[TreeEntry {
        name: DIRS.as_bytes().to_vec(),
        mode: FOLDER,
        oid: dirs,
    }])?)
}

/// Git's own mode for an entry: `0o120000` a link; `0o100755` a file whose
/// owner may execute it (`S_IXUSR`), else `0o100644`; `0o040000` a directory
/// (never a `files/` entry).
pub(in crate::tree_actor) const fn git_mode(meta: &Meta) -> u32 {
    match meta.kind {
        Kind::Symlink => 0o120000,
        Kind::Dir => 0o040000,
        Kind::File if meta.mode.bits() & 0o100 != 0 => 0o100755,
        Kind::File => 0o100644,
    }
}

/// Where a file's bytes are for a commit: a blob already stored, or one this
/// batch fed.
#[derive(Clone, Copy)]
pub(in crate::tree_actor) enum BlobRef {
    Stored(Oid),
    Mark(u64),
}

/// A store's failure as the engine's: a port's own error taken back out.
impl From<StoreError> for Error {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::Port(e) => port_error(e),
            StoreError::Lines(e) => Self::Lines(e),
            StoreError::Format | StoreError::OtherStore => Self::Format,
        }
    }
}

/// The engine's error a port boxed, or an I/O error carrying another.
fn port_error(e: PortError) -> Error {
    match e.into_inner().downcast::<Error>() {
        Ok(e) => *e,
        Err(other) => Error::Io(std::io::Error::other(other)),
    }
}

/// The edits that take a commit of the tree before a step to one of `after`:
/// for each path in `changed`, its file's entries (its store's layout) and
/// leaf written or deleted, and for each identity, its name history. With no
/// `changed` (the parent's tree is not known to match) the whole tree.
pub(in crate::tree_actor) fn edits(
    after: &Tree,
    changed: Option<&BTreeSet<Key>>,
    mut blob: impl FnMut(BlobOf<'_>) -> Result<BlobRef>,
) -> Result<Vec<Edit>> {
    let _timer = Timer::start(Which::Objects);
    let stores = Stores::new();
    let mut edits = Vec::new();
    let whole = changed.is_none();
    let mut file = |edits: &mut Vec<Edit>, name: &str, object: u64| -> Result<()> {
        let file = after.files.get(&object).ok_or(Error::Format)?;
        let id = after.identity_of(object).ok_or(Error::Format)?;
        let meta = after.meta_of(object).ok_or(Error::Format)?;
        let mut entries = FeedEntries::new(file, git_mode(meta), edits, &mut blob);
        let store = stores.store(file.value.keep());
        // A whole commit empties its parent's entries first: each file's go
        // over the base's, which hold what the file's own step did not
        // write. Bytes laid out are never read: their entries are carried.
        if whole || file.bytes.is_laid() {
            let held = (!file.bytes.is_laid()).then_some(&*file.bytes as &dyn agentfs_lines::Image);
            store.lay_out_over_base(name, &file.value, held, &mut entries)?;
        } else {
            store.lay_out(name, &file.value, &*file.bytes, &mut entries)?;
        }
        let bytes = leaf::encode(id, &file.value, meta)?;
        let bytes = if keyed(name) {
            keyed_leaf(name, &bytes)?
        } else {
            bytes
        };
        edits.push(Edit::Inline {
            path: lines_path(name),
            bytes,
        });
        Ok(())
    };
    let dir = |edits: &mut Vec<Edit>, path: &str, meta: &Meta| -> Result<()> {
        edits.push(Edit::Inline {
            path: dir_path(path),
            bytes: dir_record(path, meta)?,
        });
        Ok(())
    };
    let names = |edits: &mut Vec<Edit>, id: MergeFileIdentity, history: &NameHistory| {
        edits.push(Edit::Inline {
            path: names_path(id),
            bytes: serde_json::to_vec(history)?,
        });
        Ok::<_, Error>(())
    };
    let Some(changed) = changed else {
        edits.push(Edit::DeleteAll);
        for (name, object) in after.names.iter() {
            file(&mut edits, name, *object)?;
        }
        for (path, state) in after.dirs.iter() {
            dir(&mut edits, path, &state.meta)?;
        }
        for (id, history) in &after.namespace {
            names(&mut edits, *id, history)?;
        }
        return Ok(edits);
    };
    for key in changed {
        match key {
            Key::Name(name) => {
                match after.names.get(name.as_str()) {
                    Some(object) => file(&mut edits, name, *object)?,
                    None if !name.is_empty() => {
                        // `after` no longer holds the file: every store
                        // removes its entries for the name.
                        stores.remove_gone(name, &mut FeedEntries::new_removing(&mut edits));
                        edits.push(Edit::Delete {
                            path: lines_path(name),
                        });
                    }
                    None => {}
                }
                match after.dirs.get(name.as_str()) {
                    Some(state) => dir(&mut edits, name, &state.meta)?,
                    None => edits.push(Edit::Delete {
                        path: dir_path(name),
                    }),
                }
            }
            Key::File(id) => match after.namespace.get(id) {
                Some(history) => names(&mut edits, *id, history)?,
                None => edits.push(Edit::Delete {
                    path: names_path(*id),
                }),
            },
            // A lock, no record: a member's step names each of its paths
            // and identities too.
            Key::Group(_) => {}
        }
    }
    Ok(edits)
}

/// The edits of an event commit: its tree is `row.json` alone, whatever its
/// parent's held.
pub(in crate::tree_actor) fn row_edits(row: &str) -> Vec<Edit> {
    vec![
        Edit::DeleteAll,
        Edit::Inline {
            path: ROW_FILE.to_owned(),
            bytes: row.as_bytes().to_vec(),
        },
    ]
}

/// A built event commit's row: its `row.json`.
///
/// # Errors
///
/// [`Error::Format`] for a commit with no `row.json` or one that is not UTF-8.
pub(in crate::tree_actor) fn read_row(repo: &TreeGit, commit: Oid) -> Result<String> {
    let tree = repo.read_commit(commit)?.tree;
    let blob = entry(&repo.list_tree(tree)?, ROW_FILE).ok_or(Error::Format)?;
    String::from_utf8(repo.read_blob(blob)?).map_err(|_| Error::Format)
}

/// The entry `name` of a listing.
fn entry(entries: &[TreeEntry], name: &str) -> Option<Oid> {
    entries
        .iter()
        .find(|e| e.name == name.as_bytes())
        .map(|e| e.oid)
}

/// Every leaf under a top folder's two fan-out levels, its path nesting
/// under them: `decode` of what the tree names it and its blob, a path and a
/// value. A leaf in a folder its path does not hash to cannot come from the
/// builder: [`Error::Format`]. A blob beside the fan-out folders (`dirs/root`)
/// is left to the caller. Each of `readers` reads top folders of its own at
/// the same time, and gives itself to `decode`; the leaves are in the tree's
/// order all the same.
fn leaves<T: Send>(
    readers: &[TreeGit],
    top: Option<Oid>,
    decode: impl Fn(&TreeGit, &str, Oid) -> Result<(String, T)> + Sync,
) -> Result<Vec<(String, T)>> {
    fn nested(
        repo: &TreeGit,
        folder: Oid,
        prefix: &str,
        leaves: &mut Vec<(String, Oid)>,
    ) -> Result<()> {
        for entry in repo.list_tree(folder)? {
            let name = String::from_utf8(entry.name).map_err(|_| Error::Format)?;
            let path = format!("{prefix}{name}");
            if entry.mode == FOLDER {
                nested(repo, entry.oid, &format!("{path}/"), leaves)?;
            } else {
                leaves.push((path, entry.oid));
            }
        }
        Ok(())
    }
    let Some(top) = top else {
        return Ok(Vec::new());
    };
    let repo = readers.first().ok_or(Error::Invalid)?;
    let folders: Vec<TreeEntry> = repo
        .list_tree(top)?
        .into_iter()
        .filter(|entry| entry.mode == FOLDER)
        .collect();
    let read = at_once::each(readers, &folders, |_, repo, aa| {
        let mut leaves = Vec::new();
        for bb in repo.list_tree(aa.oid)? {
            let mut found = Vec::new();
            nested(repo, bb.oid, "", &mut found)?;
            for (name, oid) in found {
                let (path, value) = decode(repo, &name, oid)?;
                let (a, b) = fanout(&path);
                if a.as_bytes() != aa.name || b.as_bytes() != bb.name {
                    return Err(Error::Format);
                }
                leaves.push((path, value));
            }
        }
        Ok(leaves)
    })?;
    Ok(read.into_iter().flatten().collect())
}

/// Each directory record of a commit's top tree, by path (`""` the root).
/// A record not at its path's key, or a root record naming a path, is
/// [`Error::Format`].
fn read_dirs(readers: &[TreeGit], entries: &[TreeEntry]) -> Result<BTreeMap<String, Meta>> {
    let repo = readers.first().ok_or(Error::Invalid)?;
    let Some(top) = entry(entries, DIRS) else {
        return Ok(BTreeMap::new());
    };
    let mut dirs: BTreeMap<String, Meta> = leaves(readers, Some(top), |repo, name, blob| {
        let (path, meta) = read_dir_record(repo, blob)?;
        if path.is_empty() || dir_key(&path) != name {
            return Err(Error::Format);
        }
        Ok((path, meta))
    })?
    .into_iter()
    .collect();
    if let Some(root) = entry(&repo.list_tree(top)?, ROOT_DIR) {
        let (path, meta) = read_dir_record(repo, root)?;
        if !path.is_empty() {
            return Err(Error::Format);
        }
        dirs.insert(path, meta);
    }
    Ok(dirs)
}

/// A tree's head as built: each file on the object `at` gives it (docs/trees.md,
/// "Takes"). A named file `at` lacks is [`Error::Format`].
pub(in crate::tree_actor) fn read_tree(
    repo: &TreeGit,
    at: TreeAt<'_>,
) -> Result<agentfs_referee::Snapshot> {
    Ok(read_snapshot(from_ref(repo), at.head(), Some(at.objects()))?.0)
}

/// [`read_tree`], with the value of each file whose store keeps a record
/// beside its landing value (a member's length): what installing the tree
/// needs to keep it. A start's: its folders are read several at once.
pub(in crate::tree_actor) fn read_tree_kept(
    repo: &TreeGit,
    at: TreeAt<'_>,
) -> Result<(agentfs_referee::Snapshot, Records)> {
    read_snapshot(&repo.readers(), at.head(), Some(at.objects()))
}

/// Each file's value whose store keeps a record beside its landing value,
/// by identity.
pub(in crate::tree_actor) type Records = BTreeMap<MergeFileIdentity, FileValue>;

/// The snapshot any commit holds, with no tree's objects: each file carries
/// its identity's number, which the landing rules carry and no take reads
/// (a take's new files are numbered by the tree it lands in).
pub(in crate::tree_actor) fn read_commit_snapshot(
    repo: &TreeGit,
    commit: Oid,
) -> Result<agentfs_referee::Snapshot> {
    Ok(read_snapshot(from_ref(repo), commit, None)?.0)
}

/// [`read_commit_snapshot`], with the value of each file whose store keeps a
/// record beside its landing value (whole, pieces), by identity: what a
/// lay-out reads each file's form from.
pub(in crate::tree_actor) fn read_commit_kept(
    repo: &TreeGit,
    commit: Oid,
) -> Result<(agentfs_referee::Snapshot, Records)> {
    read_snapshot(from_ref(repo), commit, None)
}

/// The snapshot a commit holds; the Root commit's is empty. Each file's object
/// is the one `objects` gives its identity, a file it lacks [`Error::Format`];
/// with none, its identity's number. Each of `readers`, all of one store, reads
/// folders of its own at the same time.
fn read_snapshot(
    readers: &[TreeGit],
    commit: Oid,
    objects: Option<&Objects>,
) -> Result<(agentfs_referee::Snapshot, Records)> {
    let _timer = Timer::start(Which::SnapshotRead);
    let repo = readers.first().ok_or(Error::Invalid)?;
    let commit = repo.read_commit(commit)?;
    let entries = repo.list_tree(commit.tree)?;
    let dirs = read_dirs(readers, &entries)?;
    if !message::is_envelope(&commit.message) {
        // The Root commit alone has no envelope, and the root directory's
        // record alone.
        if entries.iter().all(|e| e.name == DIRS.as_bytes()) && dirs.contains_key("") {
            return Ok((
                agentfs_referee::Snapshot {
                    dirs,
                    ..agentfs_referee::Snapshot::default()
                },
                Records::new(),
            ));
        }
        return Err(Error::Format);
    }
    let mut kept = Records::new();
    let mut names = BTreeMap::new();
    let histories = leaves(readers, entry(&entries, NAMES), |repo, id, blob| {
        let history: NameHistory = serde_json::from_slice(&repo.read_blob(blob)?)?;
        Ok((id.to_owned(), history))
    })?;
    for (id, history) in histories {
        let id = MergeFileIdentity(id.parse().map_err(|_| Error::Format)?);
        names.insert(id, history);
    }
    let mut files = BTreeMap::new();
    // A named leaf at a path git refuses, or a keyed one at a path it
    // accepts, cannot come from the builder: each path has one place.
    let named = leaves(readers, entry(&entries, LINES), |repo, name, blob| {
        if keyed(name) {
            return Err(Error::Format);
        }
        Ok((name.to_owned(), repo.read_blob(blob)?))
    })?;
    let keyed_leaves = leaves(readers, entry(&entries, KEYED_LINES), |repo, key, blob| {
        let (path, leaf) = read_keyed_leaf(&repo.read_blob(blob)?)?;
        if dir_key(&path) != key {
            return Err(Error::Format);
        }
        Ok((path, leaf))
    })?;
    for (name, bytes) in named.into_iter().chain(keyed_leaves) {
        let leaf::Leaf {
            identity: id,
            value,
            meta,
        } = leaf::decode(&bytes)?;
        if meta.kind == Kind::Dir {
            return Err(Error::Format);
        }
        // A file's line map is at the path its name history's head names.
        let history = names.get(&id).ok_or(Error::Format)?;
        if history.path()? != Some(name.as_str()) {
            return Err(Error::Format);
        }
        let object = match objects {
            Some(objects) => *objects.get(&id.0).ok_or(Error::Format)?,
            None => id.0,
        };
        if files
            .insert(
                id,
                agentfs_referee::File {
                    object,
                    value: value.landing().clone(),
                    meta,
                },
            )
            .is_some()
        {
            return Err(Error::Format);
        }
        if value.needs_record() {
            kept.insert(id, value);
        }
    }
    Ok((agentfs_referee::Snapshot { files, names, dirs }, kept))
}

/// The object at `path` (slash-separated) under tree `tree`, if any.
pub(in crate::tree_actor) fn lookup(repo: &TreeGit, tree: Oid, path: &str) -> Result<Option<Oid>> {
    Ok(lookup_entry(repo, tree, path)?.map(|(oid, _)| oid))
}

/// The leaf at `path` under tree `tree`: a blob, never a folder. A file's
/// path nests under its fan-out folders, so a folder at a file's entry
/// path is a deeper file's (`d/HEAD/x` beside `d/HEAD`, whose fan-outs
/// agree), never a file there.
pub(in crate::tree_actor) fn lookup_leaf(
    repo: &TreeGit,
    tree: Oid,
    path: &str,
) -> Result<Option<Oid>> {
    Ok(lookup_entry(repo, tree, path)?
        .filter(|(_, mode)| *mode != FOLDER)
        .map(|(oid, _)| oid))
}

/// The object at `path` (slash-separated) under tree `tree` and its git
/// mode, if any.
pub(in crate::tree_actor) fn lookup_entry(
    repo: &TreeGit,
    tree: Oid,
    path: &str,
) -> Result<Option<(Oid, u32)>> {
    Ok(repo.entry_at(tree, path)?)
}

/// One live file of a commit, by identity: its value and its name, which
/// its store reads its bytes by ([`agentfs_forms::keep::Store::bytes`]);
/// none where the commit has no live file of that identity. Two paths
/// read, never the whole snapshot.
pub(in crate::tree_actor) fn file_of(
    repo: &TreeGit,
    commit: Oid,
    identity: MergeFileIdentity,
) -> Result<Option<(FileValue, String)>> {
    let commit = repo.read_commit(commit)?;
    if !message::is_envelope(&commit.message) {
        return Ok(None);
    }
    let Some(names) = lookup_leaf(repo, commit.tree, &names_path(identity))? else {
        return Ok(None);
    };
    let history: NameHistory = serde_json::from_slice(&repo.read_blob(names)?)?;
    let Some(path) = history.path()? else {
        return Ok(None);
    };
    let Some(leaf) = leaf_of(repo, commit.tree, path)? else {
        return Err(Error::Format);
    };
    if leaf.identity != identity {
        return Err(Error::Format);
    }
    Ok(Some((leaf.value, path.to_owned())))
}

/// A record's value in `commit`: a directory's record, or a live file's
/// metadata from its leaf, whatever store keeps the file. A few paths read,
/// never the whole snapshot. A failure names the record and the commit
/// ([`Error::RecordUnread`]).
pub(in crate::tree_actor) fn meta_of(
    repo: &TreeGit,
    commit: Oid,
    record: agentfs_referee::Record<'_>,
) -> Result<Option<Meta>> {
    let mut named = match record {
        agentfs_referee::Record::Dir(path) => format!("directory {path:?}"),
        agentfs_referee::Record::Meta(id) => format!("file identity {}", id.0),
    };
    record_meta(repo, commit, record, &mut named).map_err(|source| Error::RecordUnread {
        record: named,
        commit,
        source: Box::new(source),
    })
}

/// [`meta_of`]'s read, naming the file's path in `named` once its name
/// history gives it.
fn record_meta(
    repo: &TreeGit,
    commit: Oid,
    record: agentfs_referee::Record<'_>,
    named: &mut String,
) -> Result<Option<Meta>> {
    let tree = repo.read_commit(commit)?.tree;
    match record {
        agentfs_referee::Record::Dir(path) => {
            let Some(blob) = lookup_leaf(repo, tree, &dir_path(path))? else {
                return Ok(None);
            };
            let (at, meta) = read_dir_record(repo, blob)?;
            if at != path {
                return Err(Error::Format);
            }
            Ok(Some(meta))
        }
        agentfs_referee::Record::Meta(id) => {
            let Some(names) = lookup_leaf(repo, tree, &names_path(id))? else {
                return Ok(None);
            };
            let history: NameHistory = serde_json::from_slice(&repo.read_blob(names)?)?;
            let Some(path) = history.path()? else {
                return Ok(None);
            };
            *named = format!("file {path:?} (identity {})", id.0);
            let leaf = leaf_of(repo, tree, path)?.ok_or(Error::Format)?;
            Ok(Some(leaf.meta))
        }
    }
}

/// What a private checkout holds: the `files/` tree and the `keyed-lines/`
/// tree it was written from, each the empty tree where the commit has none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tree_actor) struct CheckedOut {
    pub files: Oid,
    pub keyed_lines: Oid,
}

/// The checkout a commit's files make: its `files/` and `keyed-lines/`,
/// each the empty tree where it has none (the Root commit, a commit with
/// no file: git keeps no empty tree).
pub(in crate::tree_actor) fn checked_out(repo: &TreeGit, commit: Oid) -> Result<CheckedOut> {
    let commit = repo.read_commit(commit)?;
    let entries = repo.list_tree(commit.tree)?;
    Ok(CheckedOut {
        files: entry(&entries, Folder::Files.name()).unwrap_or_else(empty_tree),
        keyed_lines: entry(&entries, KEYED_LINES).unwrap_or_else(empty_tree),
    })
}

/// Each keyed file `old` and `new` (`keyed-lines/` trees) differ in, by
/// key: its leaf in each, `None` where that tree lacks it. Only folders
/// whose ids differ are read: a checkout costs the keyed files it changes.
pub(in crate::tree_actor) fn keyed_changes(
    repo: &TreeGit,
    old: Oid,
    new: Oid,
) -> Result<Vec<KeyedChange>> {
    fn walk(
        repo: &TreeGit,
        old: Option<Oid>,
        new: Option<Oid>,
        depth: usize,
        prefix: &str,
        out: &mut Vec<KeyedChange>,
    ) -> Result<()> {
        if old == new {
            return Ok(());
        }
        let list = |tree: Option<Oid>| -> Result<BTreeMap<Vec<u8>, Oid>> {
            Ok(match tree {
                Some(tree) => repo
                    .list_tree(tree)?
                    .into_iter()
                    .map(|e| (e.name, e.oid))
                    .collect(),
                None => BTreeMap::new(),
            })
        };
        let (was, now) = (list(old)?, list(new)?);
        let names: BTreeSet<&Vec<u8>> = was.keys().chain(now.keys()).collect();
        for name in names {
            let text = std::str::from_utf8(name).map_err(|_| Error::Format)?;
            let (a, b) = (was.get(name).copied(), now.get(name).copied());
            if a == b {
                continue;
            }
            if depth < 2 {
                walk(repo, a, b, depth + 1, &format!("{prefix}{text}/"), out)?;
            } else {
                // A key under fan-out folders not its own is no builder's.
                if text.len() < 4 || prefix != format!("{}/{}/", &text[..2], &text[2..4]) {
                    return Err(Error::Format);
                }
                out.push(KeyedChange {
                    old: a.map(|blob| read_keyed(repo, blob, text)).transpose()?,
                    new: b.map(|blob| read_keyed(repo, blob, text)).transpose()?,
                });
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(repo, Some(old), Some(new), 0, "", &mut out)?;
    Ok(out)
}

/// One keyed file a checkout changes ([`keyed_changes`]).
pub(in crate::tree_actor) struct KeyedChange {
    /// Its path and leaf in the old tree, if it held one.
    pub old: Option<(String, leaf::Leaf)>,
    /// Its path and leaf in the new tree, if it holds one.
    pub new: Option<(String, leaf::Leaf)>,
}

/// A keyed leaf at `key`: its path, which must be the key's, and its leaf.
fn read_keyed(repo: &TreeGit, blob: Oid, key: &str) -> Result<(String, leaf::Leaf)> {
    let (path, bytes) = read_keyed_leaf(&repo.read_blob(blob)?)?;
    if dir_key(&path) != key {
        return Err(Error::Format);
    }
    Ok((path, leaf::decode(&bytes)?))
}

/// The keyed `files/` entry of tree name `name` in commit `commit`: its
/// blob and git mode, if any.
pub(in crate::tree_actor) fn keyed_file(
    repo: &TreeGit,
    commit: Oid,
    name: &str,
) -> Result<Option<(Oid, u32)>> {
    let tree = repo.read_commit(commit)?.tree;
    let path = entry_path(Folder::Files.name(), name);
    let Some((folder, leaf)) = path.rsplit_once('/') else {
        return Ok(None);
    };
    let Some(folder) = lookup(repo, tree, folder)? else {
        return Ok(None);
    };
    Ok(repo
        .list_tree(folder)?
        .into_iter()
        .find(|e| e.name == leaf.as_bytes())
        .map(|e| (e.oid, e.mode)))
}

/// The empty tree's id; written at create, so always stored.
pub(in crate::tree_actor) fn empty_tree() -> Oid {
    Oid::hash_object(git2::ObjectType::Tree, b"").unwrap_or(Oid::ZERO_SHA1)
}

#[cfg(test)]
mod tests {
    use agentfs_contracts::clients::FileOwner;
    use agentfs_contracts::meta::{Attrs, Perm};
    use agentfs_referee::EventNumber;

    use super::*;

    /// A tree of `files`, each a slash-separated path and its blob's bytes.
    fn tree_of(repo: &TreeGit, files: &[(&str, Vec<u8>)]) -> Oid {
        let mut here = Vec::new();
        let mut below: BTreeMap<&str, Vec<(&str, Vec<u8>)>> = BTreeMap::new();
        for (path, bytes) in files {
            match path.split_once('/') {
                Some((top, rest)) => below.entry(top).or_default().push((rest, bytes.clone())),
                None => here.push(TreeEntry {
                    name: path.as_bytes().to_vec(),
                    mode: 0o100644,
                    oid: repo.write_blob(bytes).unwrap(),
                }),
            }
        }
        for (top, files) in below {
            here.push(TreeEntry {
                name: top.as_bytes().to_vec(),
                mode: FOLDER,
                oid: tree_of(repo, &files),
            });
        }
        repo.write_tree(&here).unwrap()
    }

    /// A start reads a head's folders at once, and reads what one reader does.
    #[test]
    #[allow(clippy::disallowed_methods, reason = "a test makes a store of its own")]
    fn a_heads_folders_are_read_at_once_by_the_readers_given() {
        use crate::at_once::{AT_ONCE, STARTED};
        let tmp = tempfile::tempdir().unwrap();
        let repo = TreeGit::init(tmp.path().join("history.git")).unwrap();
        let meta = Meta::new(Kind::File, crate::tree_actor::test_support::ATTRS);
        let meta = serde_json::to_string(&meta).unwrap();
        let mut files = Vec::new();
        for id in 0..60 {
            let path = format!("file-{id}");
            let history = NameHistory::created(EventNumber::new(9), path.clone());
            files.push((
                names_path(MergeFileIdentity(id)),
                serde_json::to_vec(&history).unwrap(),
            ));
            let leaf =
                format!(r#"[{id},{{"version":9,"history":{{"9":null}}}},{meta},{{"whole":{{}}}}]"#);
            files.push((lines_path(&path), leaf.into_bytes()));
        }
        let files: Vec<(&str, Vec<u8>)> =
            files.iter().map(|(p, b)| (p.as_str(), b.clone())).collect();
        let commit = repo
            .write_commit(
                tree_of(&repo, &files),
                &[],
                &format!("Add\n\n{}\n", message::Envelope::Lines.trailer()),
            )
            .unwrap();
        let before = STARTED.get();
        let one = read_snapshot(std::slice::from_ref(&repo), commit, None).unwrap();
        assert_eq!(STARTED.get(), before);
        assert_eq!(one.0.files.len(), 60);
        let many = read_snapshot(&repo.readers(), commit, None).unwrap();
        // The names' folders, then the lines'.
        assert_eq!(STARTED.get() - before, 2 * (AT_ONCE - 1));
        assert_eq!(format!("{one:?}"), format!("{many:?}"));
    }

    /// A file kept whole and one kept in pieces carry four-element leaves:
    /// a landing reads each one's metadata through the forms' codec, as it
    /// reads a lines file's three.
    #[test]
    #[allow(clippy::disallowed_methods, reason = "a test makes a store of its own")]
    fn a_files_metadata_is_read_whatever_store_keeps_it() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = TreeGit::init(tmp.path().join("history.git")).unwrap();
        let meta = Meta::new(Kind::File, crate::tree_actor::test_support::ATTRS);
        let meta_json = serde_json::to_string(&meta).unwrap();
        let opaque = r#"{"version":9,"history":{"9":null}}"#;
        let kept = [
            (7, "a.bin", r#"{"whole":{}}"#),
            (8, "b.db", r#"{"pieces":{"piece":4096,"length":5000}}"#),
        ];
        let mut files = Vec::new();
        for (id, path, store) in kept {
            let history = NameHistory::created(EventNumber::new(9), path.to_owned());
            files.push((
                names_path(MergeFileIdentity(id)),
                serde_json::to_vec(&history).unwrap(),
            ));
            let leaf = format!("[{id},{opaque},{meta_json},{store}]").into_bytes();
            assert_eq!(
                leaf::decode(&leaf).unwrap().meta,
                meta,
                "a leaf a store writes"
            );
            files.push((lines_path(path), leaf));
        }
        let files: Vec<(&str, Vec<u8>)> =
            files.iter().map(|(p, b)| (p.as_str(), b.clone())).collect();
        let commit = repo
            .write_commit(tree_of(&repo, &files), &[], "test")
            .unwrap();
        for (id, path, _) in kept {
            let record = agentfs_referee::Record::Meta(MergeFileIdentity(id));
            assert_eq!(
                meta_of(&repo, commit, record).unwrap(),
                Some(meta),
                "{path}"
            );
        }
        // A leaf no store wrote names its file and commit.
        let bad = [
            (names_path(MergeFileIdentity(7)), files[0].1.clone()),
            (lines_path("a.bin"), b"[7,{},{},{}]".to_vec()),
        ];
        let bad: Vec<(&str, Vec<u8>)> = bad.iter().map(|(p, b)| (p.as_str(), b.clone())).collect();
        let commit = repo
            .write_commit(tree_of(&repo, &bad), &[], "test")
            .unwrap();
        let error = meta_of(
            &repo,
            commit,
            agentfs_referee::Record::Meta(MergeFileIdentity(7)),
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("\"a.bin\"") && error.contains(&commit.to_string()),
            "{error}"
        );
    }

    #[test]
    fn git_modes_follow_the_owners_execute_bit() {
        let attrs = Attrs {
            perm: Perm::from_mode(0o100755),
            owner: FileOwner {
                uid: 1000,
                gid: 1001,
            },
        };
        assert_eq!(git_mode(&Meta::new(Kind::File, attrs)), 0o100755);
        let plain = Attrs {
            perm: Perm::from_mode(0o655),
            ..attrs
        };
        assert_eq!(git_mode(&Meta::new(Kind::File, plain)), 0o100644);
        assert_eq!(git_mode(&Meta::new(Kind::Symlink, attrs)), 0o120000);
        assert_eq!(git_mode(&Meta::new(Kind::Dir, attrs)), 0o040000);
    }

    #[test]
    fn each_path_is_the_layouts_literal_text() {
        // `printf a | git hash-object --stdin` is 2e65efe2a145dda7ee51d1741299f848e5bf752e.
        assert_eq!(fanout("a"), ("2e".to_owned(), "65".to_owned()));
        assert_eq!(file_path("a"), "files/2e/65/a");
        assert_eq!(lines_path("a"), "lines/2e/65/a");
        // `printf 7 | git hash-object --stdin` is c7930257dfef505fd996e1d6f22f2f35149990d0.
        assert_eq!(names_path(MergeFileIdentity(7)), "names/c7/93/7");
        let (aa, bb) = fanout("a/b");
        assert_eq!(file_path("a/b"), format!("files/{aa}/{bb}/a/b"));
        // `printf a/b | git hash-object --stdin`.
        let key = Oid::hash_object(git2::ObjectType::Blob, b"a/b").unwrap();
        assert_eq!(dir_path("a/b"), format!("dirs/{aa}/{bb}/{key}"));
        assert_eq!(dir_path(""), "dirs/root");
    }

    /// A path git refuses is placed under its key in a `keyed-` folder; a
    /// path it accepts where it always was.
    #[test]
    fn a_path_git_refuses_is_placed_by_its_key() {
        for name in [".GIT", "r/.git/HEAD", "git~1/x", "a\\.git\\b"] {
            let key = dir_key(name);
            let (aa, bb) = fanout(name);
            assert_eq!(
                entry_path("files", name),
                format!("keyed-files/{aa}/{bb}/{key}")
            );
            assert_eq!(lines_path(name), format!("keyed-lines/{aa}/{bb}/{key}"));
            assert!(keyed(name), "{name}");
        }
        assert_eq!(entry_path("pieces", "a"), "pieces/2e/65/a");
        assert!(!keyed(".gitignore"));
    }

    /// A keyed leaf holds its path and the leaf verbatim; bytes no builder
    /// wrote, or a path history does not key, are no keyed leaf.
    #[test]
    fn a_keyed_leaf_round_trips_and_refuses_what_no_builder_wrote() {
        let leaf = br#"[3,{"lines":{"lines":[],"ancestors":[]}},{"kind":"file"}]"#;
        let bytes = keyed_leaf("r/.git/HEAD", leaf).unwrap();
        assert_eq!(
            bytes,
            [
                br#"{"path":"r/.git/HEAD","leaf":"#.as_slice(),
                leaf.as_slice(),
                b"}"
            ]
            .concat()
        );
        let (path, back) = read_keyed_leaf(&bytes).unwrap();
        assert_eq!(
            (path.as_str(), back.as_slice()),
            ("r/.git/HEAD", leaf.as_slice())
        );
        let quoted = keyed_leaf("a\\.git\\\"b", b"[]").unwrap();
        assert_eq!(read_keyed_leaf(&quoted).unwrap().0, "a\\.git\\\"b");
        for bad in [
            keyed_leaf("r/HEAD", leaf).unwrap(),
            br#"{"leaf":[],"path":"r/.git/HEAD"}"#.to_vec(),
            br#"{"path":"r/.git/HEAD","leaf":[]"#.to_vec(),
            br#"{"path":7,"leaf":[]}"#.to_vec(),
            b"[]".to_vec(),
        ] {
            assert!(
                matches!(read_keyed_leaf(&bad), Err(Error::Format)),
                "{}",
                String::from_utf8_lossy(&bad)
            );
        }
    }

    /// A directory's leaf name is 40 hex digits however deep its path: a
    /// clone or checkout of history never meets a name past `NAME_MAX`.
    #[test]
    fn a_directory_record_is_one_short_leaf_whatever_its_path_holds() {
        let deep = vec!["d".repeat(200); 20].join("/");
        for path in ["a", "a/b", "50%/x", "%2F", deep.as_str()] {
            let leaf = dir_path(path).rsplit('/').next().unwrap().to_owned();
            assert_eq!(leaf.len(), 40, "{path}");
            assert_eq!(leaf, dir_key(path));
            let meta = Meta::new(Kind::Dir, crate::tree_actor::test_support::ATTRS);
            let bytes = dir_record(path, &meta).unwrap();
            let record: DirRecord<'_> = serde_json::from_slice(&bytes).unwrap();
            assert_eq!((&*record.path, record.meta), (path, meta));
        }
    }

    /// The producer's spelling of the layout (`crate::layout`) is this
    /// module's, entry for entry: a patch built with it is read back here.
    #[test]
    fn the_producers_layout_is_this_one() {
        let meta = Meta::new(Kind::Dir, crate::tree_actor::test_support::ATTRS);
        for path in ["a", "a/b", "50%/x", "d/.gitignore", "x y/z"] {
            let name = TreeName::new(path).unwrap();
            assert_eq!(
                crate::layout::file_entry(&name).unwrap(),
                entry_path(Folder::Files.name(), path),
                "{path}"
            );
            assert_eq!(crate::layout::dir_entry(&name), dir_path(path), "{path}");
            assert_eq!(
                crate::layout::dir_record(&name, &meta).into_bytes(),
                dir_record(path, &meta).unwrap(),
                "{path}"
            );
        }
        for kind in [Kind::File, Kind::Symlink, Kind::Dir] {
            for perm in [0o644, 0o755, 0o700, 0o655] {
                let meta = Meta {
                    kind,
                    mode: agentfs_contracts::meta::Perm::from_mode(perm),
                    uid: 0,
                    gid: 0,
                };
                assert_eq!(crate::layout::file_mode(&meta), git_mode(&meta));
            }
        }
        for path in [".GIT", "r/.git/HEAD"] {
            let name = TreeName::new(path).unwrap();
            assert!(crate::layout::file_entry(&name).is_err(), "{path}");
            assert!(keyed(path), "{path}");
        }
    }
}
