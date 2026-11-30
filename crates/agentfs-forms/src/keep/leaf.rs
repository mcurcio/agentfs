//! A file's `lines/` leaf, its one codec for every store: JSON
//! `[identity, value, meta]` for lines, as today, and a fourth element naming
//! the store for any other. The engine places the leaf (its path and
//! fan-out); only this module reads or writes what is in it, so History
//! never branches on a store.

use alloc::vec::Vec;

use agentfs_contracts::meta::Meta;
use agentfs_referee::MergeFileIdentity;

use super::{FileValue, StoreError};

/// A `lines/` leaf, decoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Leaf {
    pub identity: MergeFileIdentity,
    pub value: FileValue,
    pub meta: Meta,
}

/// The leaf's bytes; a lines file's are today's, byte for byte.
///
/// # Errors
///
/// [`StoreError::Format`] where the value cannot be written.
///
/// Skeleton: filled by slice R2.
pub fn encode(
    identity: MergeFileIdentity,
    value: &FileValue,
    meta: &Meta,
) -> Result<Vec<u8>, StoreError> {
    let _ = (identity, value, meta);
    unimplemented!("slice R2")
}

/// A leaf read back.
///
/// # Errors
///
/// [`StoreError::Format`] for bytes no store wrote.
///
/// Skeleton: filled by slice R2.
pub fn decode(bytes: &[u8]) -> Result<Leaf, StoreError> {
    let _ = bytes;
    unimplemented!("slice R2")
}
