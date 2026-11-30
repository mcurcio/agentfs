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
    ///
    /// Skeleton: filled by slice R1.
    pub fn insert(&mut self, range: Range<u64>) {
        let _ = range;
        unimplemented!("slice R1")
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
