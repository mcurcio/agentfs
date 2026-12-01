//! A file's `lines/` leaf, its one codec for every store: JSON
//! `[identity, value, meta]` for lines, as today, and a fourth element naming
//! the store for any other. The engine places the leaf (its path and
//! fan-out); only this module reads or writes what is in it, so History
//! never branches on a store.

use alloc::vec::Vec;

use agentfs_contracts::meta::Meta;
use agentfs_referee::{Lines, MergeFileIdentity, Value};

use super::{FileValue, KeptBy, StoreError};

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
pub fn encode(
    identity: MergeFileIdentity,
    value: &FileValue,
    meta: &Meta,
) -> Result<Vec<u8>, StoreError> {
    match (&value.landing, &value.kept.0) {
        (Value::Lines(map), KeptBy::Lines) => {
            serde_json::to_vec(&(identity, map, meta)).map_err(|_| StoreError::Format)
        }
    }
}

/// A leaf read back.
///
/// # Errors
///
/// [`StoreError::Format`] for bytes no store wrote.
pub fn decode(bytes: &[u8]) -> Result<Leaf, StoreError> {
    let (identity, map, meta): (MergeFileIdentity, Lines, Meta) =
        serde_json::from_slice(bytes).map_err(|_| StoreError::Format)?;
    Ok(Leaf {
        identity,
        value: FileValue::lines(map),
        meta,
    })
}

#[cfg(test)]
mod tests {
    use agentfs_contracts::clients::FileOwner;
    use agentfs_contracts::meta::{Attrs, Kind, Perm};
    use agentfs_referee::{EventNumber, Versions};

    use super::*;

    fn meta() -> Meta {
        Meta::new(
            Kind::File,
            Attrs {
                perm: Perm::from_mode(0o644),
                owner: FileOwner { uid: 1, gid: 2 },
            },
        )
    }

    fn value() -> FileValue {
        let mut versions = Versions::of(EventNumber::new(4));
        let image: &[u8] = b"a\nb";
        FileValue::lines(
            Lines::default()
                .append(&image, |n| versions.take(n))
                .unwrap(),
        )
    }

    /// A lines leaf is today's three elements, the line map's own JSON
    /// second, byte for byte.
    #[test]
    fn a_lines_leaf_is_todays_three_elements() {
        let (id, value, meta) = (MergeFileIdentity(7), value(), meta());
        let bytes = encode(id, &value, &meta).unwrap();
        let Value::Lines(map) = value.landing();
        assert_eq!(bytes, serde_json::to_vec(&(id, map, meta)).unwrap());
        let text = String::from_utf8(bytes.clone()).unwrap();
        assert!(text.starts_with("[7,{"), "{text}");
        assert_eq!(
            decode(&bytes).unwrap(),
            Leaf {
                identity: id,
                value,
                meta
            }
        );
    }

    #[test]
    fn bytes_no_store_wrote_are_a_format_error() {
        for bytes in [&b"[7]"[..], b"{}", b"not json", b"[7,{},{},{}]"] {
            assert!(matches!(decode(bytes), Err(StoreError::Format)));
        }
    }
}
