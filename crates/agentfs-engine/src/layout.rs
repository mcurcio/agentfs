//! The volume's history layout as a patch's producer writes it
//! (docs/trees.md, "What a commit holds"): where a file's bytes and a
//! directory's record sit in a commit, so `patch submit` and a library
//! integration build a patch on the published head without knowing the
//! hashed folders, and the inbox's reader reads one back. The one home of
//! the layout stays the engine's history format; these name its entries
//! (a test there compares both), and nothing here reads or writes a store.

use agentfs_contracts::meta::{Kind, Meta};
use agentfs_contracts::paths::{StoredAt, TreeName, stored_at};

/// A path a patch may not write: one with a component git refuses
/// (`agentfs_contracts::paths::is_dotgit`), whose entries are keyed. A
/// patch writing one is held `unsupported`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0} is kept as a keyed entry, which a patch may not write")]
pub struct KeyedPath(pub TreeName);

/// The top folder of a file's bytes.
pub(crate) const FILES: &str = "files";
/// The top folder of the directories' records.
pub(crate) const DIRS: &str = "dirs";

/// `name`'s Git blob id in hex (`git hash-object --stdin`): its first four
/// digits are the two fan-out folders, the whole a directory record's leaf.
fn blob_hex(name: &str) -> String {
    git2::Oid::hash_object(git2::ObjectType::Blob, name.as_bytes())
        .unwrap_or(git2::Oid::ZERO_SHA1)
        .to_string()
}

/// `files/<aa>/<bb>/<path>`: where `path`'s bytes (a link's target) sit.
///
/// # Errors
///
/// [`KeyedPath`] for a path history keys.
pub fn file_entry(path: &TreeName) -> Result<String, KeyedPath> {
    if let StoredAt::Keyed(keyed) = stored_at(path) {
        return Err(KeyedPath(keyed));
    }
    let hex = blob_hex(path.as_str());
    Ok(format!("{FILES}/{}/{}/{path}", &hex[..2], &hex[2..4]))
}

/// The git mode of `path`'s `files/` entry for `meta`: `100755` when the
/// owner may execute it, `100644` for another file, `120000` for a link.
pub fn file_mode(meta: &Meta) -> u32 {
    match meta.kind {
        Kind::Symlink => 0o120000,
        Kind::Dir => 0o040000,
        Kind::File if meta.mode.bits() & 0o100 != 0 => 0o100755,
        Kind::File => 0o100644,
    }
}

/// `dirs/<aa>/<bb>/<key>`: where the directory `path`'s record sits.
pub fn dir_entry(path: &TreeName) -> String {
    let hex = blob_hex(path.as_str());
    format!("{DIRS}/{}/{}/{hex}", &hex[..2], &hex[2..4])
}

/// A directory record's JSON: its path beside its metadata's fields.
#[derive(serde::Serialize, serde::Deserialize)]
struct DirRecord {
    path: String,
    #[serde(flatten)]
    meta: Meta,
}

/// The directory `path`'s record, as history writes it:
/// `{"path":"a/b","kind":"dir","mode":"0755","uid":0,"gid":0}`.
pub fn dir_record(path: &TreeName, meta: &Meta) -> String {
    serde_json::to_string(&DirRecord {
        path: path.as_str().to_owned(),
        meta: *meta,
    })
    .unwrap_or_default()
}

/// A directory record read back: its path and metadata; `None` for bytes
/// that are no directory's record.
pub(crate) fn read_dir_record(bytes: &[u8]) -> Option<(TreeName, Meta)> {
    let record: DirRecord = serde_json::from_slice(bytes).ok()?;
    if record.meta.kind != Kind::Dir {
        return None;
    }
    Some((TreeName::new(&record.path).ok()?, record.meta))
}

/// The tree name a `files/` entry path names, if it is one this layout
/// places there: `files/<aa>/<bb>/<path>` with `aa`, `bb` the path's own
/// fan-out and `path` one history does not key.
pub(crate) fn file_of_entry(entry: &str) -> Option<TreeName> {
    let rest = entry.strip_prefix(FILES)?.strip_prefix('/')?;
    let mut parts = rest.splitn(3, '/');
    let (_, _, path) = (parts.next()?, parts.next()?, parts.next()?);
    let name = TreeName::new(path).ok()?;
    (file_entry(&name).ok()? == entry).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentfs_contracts::meta::Perm;

    fn name(path: &str) -> TreeName {
        TreeName::new(path).unwrap()
    }

    #[test]
    fn a_files_entry_reads_back_and_nothing_misplaced_does() {
        let entry = file_entry(&name("a/b.txt")).unwrap();
        assert_eq!(file_of_entry(&entry), Some(name("a/b.txt")));
        assert_eq!(file_of_entry("files/00/00/a/b.txt"), None);
        assert_eq!(file_of_entry("dirs/00/00/a"), None);
        assert!(matches!(
            file_entry(&name("x/.git/config")),
            Err(KeyedPath(_))
        ));
    }

    #[test]
    fn a_dir_record_reads_back() {
        let meta = Meta {
            kind: Kind::Dir,
            mode: Perm::from_mode(0o755),
            uid: 1,
            gid: 2,
        };
        let record = dir_record(&name("a/b"), &meta);
        assert_eq!(
            record,
            r#"{"path":"a/b","kind":"dir","mode":"0755","uid":1,"gid":2}"#
        );
        assert_eq!(
            read_dir_record(record.as_bytes()),
            Some((name("a/b"), meta))
        );
        let file = Meta {
            kind: Kind::File,
            ..meta
        };
        assert_eq!(
            read_dir_record(dir_record(&name("a"), &file).as_bytes()),
            None
        );
    }
}
