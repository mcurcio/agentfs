//! Which packs `git repack --geometric=2` merges: the tree history's
//! roll-up picks its packs by it, and the chart's git server's clean-up
//! picks its by it too (agentfs-cli's `server_clean_up`).

use std::fs::File;
use std::io::{self, Read as _};
use std::path::Path;

/// How many of `sizes`, sorted smallest first, `git repack --geometric=2`
/// rolls up (git's `split_pack_geometry`): the smallest packs, up to where
/// each larger pack is at least twice the one before it and twice all the
/// packs rolled up together. Fewer than two is none. A size is whatever the
/// caller weighs a pack by: git itself weighs by objects.
pub fn roll_up(sizes: &[u64]) -> usize {
    const FACTOR: u64 = 2;
    let mut split = sizes.len().saturating_sub(1);
    while split > 0 && sizes[split] >= FACTOR.saturating_mul(sizes[split - 1]) {
        split -= 1;
    }
    if split > 0 {
        split += 1;
    }
    let mut total: u64 = sizes[..split].iter().sum();
    while split < sizes.len() && sizes[split] < FACTOR.saturating_mul(total) {
        total = total.saturating_add(sizes[split]);
        split += 1;
    }
    if split < 2 { 0 } else { split }
}

/// The size from which a pack is large ([`is_large`]).
pub const LARGE_BYTES: u64 = 512 << 20;

/// The number of objects from which a pack is large ([`is_large`]): git
/// holds up to about 500 bytes of memory for each object it packs, so a merge
/// of the packs under it, some two million objects at most, takes about 1 GiB. Small records make a pack of
/// many more objects than its size tells.
pub const LARGE_OBJECTS: u64 = 1 << 20;

/// Whether the pack of `bytes` whose index is `idx` is left alone for good,
/// as git's `gc.bigPackThreshold`, where it is set, keeps one. Merging every
/// pack walks the whole history with each of its objects in memory, and reads
/// a store larger than the page cache many times over. The cost is disk: no
/// deltas between these packs, so a batch that large, such as a rewrite of
/// most of a large volume, stays a full copy.
pub fn is_large(idx: &Path, bytes: u64) -> io::Result<bool> {
    Ok(bytes >= LARGE_BYTES || object_count(idx)? >= LARGE_OBJECTS)
}

/// How many objects a version 2 pack index holds: the last entry of its
/// fan-out table.
pub fn object_count(idx: &Path) -> io::Result<u64> {
    let mut head = [0; 8 + 256 * 4];
    File::open(idx)?.read_exact(&mut head)?;
    if !head.starts_with(b"\xfftOc\0\0\0\x02") {
        let why = "no version 2 pack index";
        return Err(io::Error::new(io::ErrorKind::InvalidData, why));
    }
    let [.., a, b, c, d] = head;
    Ok(u32::from_be_bytes([a, b, c, d]).into())
}

/// What `git pack-objects --stdin-packs` reads to write the packs `taken`
/// into one, without the objects of the packs `alone`: every other pack of
/// the store. git walks from every commit it packs to give its files names,
/// which its deltas are picked by, and stops only at an object of a pack
/// named here. Packs are named `pack-<hash>`.
pub fn stdin_packs<'a>(
    taken: impl IntoIterator<Item = &'a String>,
    alone: impl IntoIterator<Item = &'a String>,
) -> String {
    let taken = taken.into_iter().map(|name| format!("{name}.pack\n"));
    let alone = alone.into_iter().map(|name| format!("^{name}.pack\n"));
    taken.chain(alone).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The packs picked are the ones `git repack --geometric=2` rolls up.
    #[test]
    fn a_roll_up_picks_as_geometric_repack_does() {
        assert_eq!(roll_up(&[]), 0);
        assert_eq!(roll_up(&[5]), 0);
        assert_eq!(roll_up(&[1, 1]), 2);
        // Already a progression: nothing.
        assert_eq!(roll_up(&[1, 2, 4, 8]), 0);
        assert_eq!(roll_up(&[10, 100, 1000]), 0);
        // Small packs under a large one: the small ones only.
        assert_eq!(roll_up(&[1, 1, 1, 100]), 3);
        // The large one is under twice the small ones together: all.
        assert_eq!(roll_up(&[3, 3, 10]), 3);
        // A broken progression in the middle takes everything below it.
        assert_eq!(roll_up(&[1, 2, 3, 100, 1000]), 3);
    }

    /// A pack is large by its bytes or by the objects its index counts.
    #[test]
    fn a_pack_is_large_by_bytes_or_objects() {
        let dir = tempfile::tempdir().unwrap();
        let idx = dir.path().join("pack-1.idx");
        let of = |objects: u64| {
            let mut head = b"\xfftOc\0\0\0\x02".to_vec();
            head.resize(8 + 255 * 4, 0);
            head.extend(u32::try_from(objects).unwrap().to_be_bytes());
            std::fs::write(&idx, head).unwrap();
        };
        of(LARGE_OBJECTS - 1);
        assert_eq!(object_count(&idx).unwrap(), LARGE_OBJECTS - 1);
        assert!(!is_large(&idx, LARGE_BYTES - 1).unwrap());
        assert!(is_large(&idx, LARGE_BYTES).unwrap());
        of(LARGE_OBJECTS);
        assert!(is_large(&idx, 1).unwrap());
        std::fs::write(&idx, [0; 2000]).unwrap();
        assert!(object_count(&idx).is_err());
    }
}
