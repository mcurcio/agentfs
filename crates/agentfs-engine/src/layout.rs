//! The volume's history layout as a patch's producer writes it
//! (docs/trees.md, "What a commit holds"; M6 slice S3b): where a file's
//! bytes and a directory's record sit in a commit, so `patch submit` and a
//! library integration build a patch on the published head without knowing
//! the hashed folders. The one home of the layout stays the engine's history
//! format; these name its entries, and nothing here reads or writes a store.

use agentfs_contracts::meta::Meta;
use agentfs_contracts::paths::TreeName;

/// A path a patch may not write: one with a component git refuses
/// (`agentfs_contracts::paths::is_dotgit`), whose entries are keyed. A
/// patch writing one is held `unsupported`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0} is kept as a keyed entry, which a patch may not write")]
pub struct KeyedPath(pub TreeName);

/// `files/<aa>/<bb>/<path>`: where `path`'s bytes (a link's target) sit.
///
/// # Errors
///
/// [`KeyedPath`] for a path history keys.
#[expect(
    unused_variables,
    reason = "the interface of M6 slice S3b; its body lands with the slice"
)]
pub fn file_entry(path: &TreeName) -> Result<String, KeyedPath> {
    unimplemented!("M6 slice S3b: layout::file_entry")
}

/// The git mode of `path`'s `files/` entry for `meta`: `100755` when the
/// owner may execute it, `100644` for another file, `120000` for a link.
#[expect(
    unused_variables,
    reason = "the interface of M6 slice S3b; its body lands with the slice"
)]
pub fn file_mode(meta: &Meta) -> u32 {
    unimplemented!("M6 slice S3b: layout::file_mode")
}

/// `dirs/<aa>/<bb>/<key>`: where the directory `path`'s record sits.
#[expect(
    unused_variables,
    reason = "the interface of M6 slice S3b; its body lands with the slice"
)]
pub fn dir_entry(path: &TreeName) -> String {
    unimplemented!("M6 slice S3b: layout::dir_entry")
}

/// The directory `path`'s record, as history writes it:
/// `{"path":"a/b","kind":"dir","mode":"0755","uid":0,"gid":0}`.
#[expect(
    unused_variables,
    reason = "the interface of M6 slice S3b; its body lands with the slice"
)]
pub fn dir_record(path: &TreeName, meta: &Meta) -> String {
    unimplemented!("M6 slice S3b: layout::dir_record")
}
