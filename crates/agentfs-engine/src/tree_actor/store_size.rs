//! The lengths of the files a tree volume's history and journal have now
//! ([`StoreSize`]): a file deleted while something holds it open keeps its
//! space on the disk and is not here. Measurements only.

use std::io;
use std::path::Path;

use super::history::repack::indexed_objects;

/// The size of a tree volume's store and journal, part by part.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StoreSize {
    /// Bytes of history's packs.
    pub packs: u64,
    /// Bytes of the packs' own indexes and reverse indexes.
    pub pack_indexes: u64,
    /// Bytes of the one index over every pack, which a repack rewrites whole.
    pub multi_pack_index: u64,
    /// Bytes of the journal's directory: segments, checkpoint, carry files.
    pub journal: u64,
    pub pack_count: u64,
    /// Objects the multi-pack index names; none with no index.
    pub objects: Option<u64>,
}

impl StoreSize {
    /// Reads the sizes under the repository `store` and the directory
    /// `journal`; none when either cannot be listed.
    pub(super) fn read(store: &Path, journal: &Path) -> Option<Self> {
        let mut size = Self {
            objects: indexed_objects(store),
            ..Self::default()
        };
        each_file(&store.join("objects").join("pack"), |name, bytes| {
            if name == "multi-pack-index" {
                size.multi_pack_index = bytes;
            } else if name.ends_with(".pack") {
                size.packs += bytes;
                size.pack_count += 1;
            } else if name.ends_with(".idx") || name.ends_with(".rev") {
                size.pack_indexes += bytes;
            }
        })
        .ok()?;
        each_file(journal, |_, bytes| size.journal += bytes).ok()?;
        Some(size)
    }
}

/// Each file of `dir`, its name and size. One removed since the directory
/// was listed is left out: packs and segments go while the volume runs.
fn each_file(dir: &Path, mut visit: impl FnMut(&str, u64)) -> io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        match entry.metadata() {
            Ok(meta) if meta.is_file() => {
                visit(&entry.file_name().to_string_lossy(), meta.len());
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
