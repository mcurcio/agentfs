//! Byte ranges of one file: what a point copies, or what a step changed.

use alloc::vec::Vec;
use core::ops::Range;

/// Byte ranges of one file, sorted, disjoint and non-empty; adjacent ranges
/// are joined, so two sets of the same bytes are equal.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ranges(Vec<Range<u64>>);

impl Ranges {
    /// No bytes.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds `range`, joining it to the ranges it overlaps or touches. An
    /// empty range adds nothing.
    pub fn insert(&mut self, range: Range<u64>) {
        if range.start >= range.end {
            return;
        }
        // The first range that ends at or after `range` starts, and the
        // first that starts after it ends: every range between them
        // overlaps or touches `range` and is joined into it.
        let from = self.0.partition_point(|r| r.end < range.start);
        let to = self.0.partition_point(|r| r.start <= range.end);
        let mut joined = range;
        if from < to {
            joined.start = joined.start.min(self.0[from].start);
            joined.end = joined.end.max(self.0[to - 1].end);
        }
        self.0.splice(from..to, core::iter::once(joined));
    }

    /// The ranges in order.
    pub fn iter(&self) -> impl Iterator<Item = Range<u64>> + '_ {
        self.0.iter().cloned()
    }

    /// True for no bytes.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::Ranges;

    fn of(ranges: &[core::ops::Range<u64>]) -> Ranges {
        let mut r = Ranges::new();
        for range in ranges {
            r.insert(range.clone());
        }
        r
    }

    #[test]
    fn empty_ranges_add_nothing() {
        #[expect(clippy::reversed_empty_ranges, reason = "an empty range is the case")]
        let reversed = 5..2;
        assert!(of(&[3..3, reversed]).is_empty());
    }

    #[test]
    fn disjoint_ranges_stay_sorted() {
        let r = of(&[10..12, 0..2, 5..6]);
        assert_eq!(r.iter().collect::<Vec<_>>(), vec![0..2, 5..6, 10..12]);
    }

    #[test]
    fn touching_and_overlapping_ranges_join() {
        let r = of(&[0..2, 4..6, 2..4]);
        assert_eq!(r.iter().collect::<Vec<_>>(), vec![0..6]);
        let r = of(&[0..2, 5..6, 8..9, 1..8]);
        assert_eq!(r.iter().collect::<Vec<_>>(), vec![0..9]);
    }

    #[test]
    fn the_same_bytes_are_equal_in_any_order() {
        assert_eq!(of(&[0..4, 6..8, 3..7]), of(&[6..8, 0..8]));
    }
}
