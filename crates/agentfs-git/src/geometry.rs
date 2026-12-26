//! Which packs `git repack --geometric=2` merges: the tree history's
//! roll-up picks its packs by it, and the chart's git server's clean-up
//! hook knows from it what a merge will write (agentfs-cli's
//! `server_hook`).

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
}
