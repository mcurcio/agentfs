//! A file's `lines/` leaf, its one codec for every store: JSON
//! `[identity, value, meta]` for lines, as today, and a fourth element naming
//! the store and carrying its record for any other: a member's is
//! `[identity, opaque value, meta, {"pieces": {"piece": 4096, "length": n}}]`,
//! a file kept whole's `[identity, opaque value, meta, {"whole": {}}]`.
//! The engine places the leaf (its path and fan-out); only this module reads
//! or writes what is in it, so History never branches on a store.

use alloc::vec::Vec;

use agentfs_contracts::meta::Meta;
use agentfs_referee::{Lines, MergeFileIdentity, Opaque, Value};

use super::{FileValue, Kept, KeptBy, StoreError};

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
        (Value::Opaque(opaque), KeptBy::Pieces(_) | KeptBy::Whole) => {
            serde_json::to_vec(&(identity, opaque, meta, &value.kept))
                .map_err(|_| StoreError::Format)
        }
        _ => Err(StoreError::Format),
    }
}

/// A leaf read back.
///
/// # Errors
///
/// [`StoreError::Format`] for bytes no store wrote.
pub fn decode(bytes: &[u8]) -> Result<Leaf, StoreError> {
    if let Ok((identity, map, meta)) =
        serde_json::from_slice::<(MergeFileIdentity, Lines, Meta)>(bytes)
    {
        return Ok(Leaf {
            identity,
            value: FileValue::lines(map),
            meta,
        });
    }
    let (identity, opaque, meta, kept): (MergeFileIdentity, Opaque, Meta, Kept) =
        serde_json::from_slice(bytes).map_err(|_| StoreError::Format)?;
    // A fourth element of lines' (`"lines"`) is no store's: lines has three.
    let value =
        FileValue::taken_kept(Value::Opaque(opaque), kept).map_err(|_| StoreError::Format)?;
    Ok(Leaf {
        identity,
        value,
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
        let Value::Lines(map) = value.landing() else {
            panic!("a lines value");
        };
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

    /// A member's leaf is four elements: the opaque value second, the
    /// fourth naming pieces with its piece size and the member's length.
    #[test]
    fn a_members_leaf_is_four_elements_naming_its_store() {
        use crate::keep::{Changed, Pieces, Prior, Store};
        struct NoDiff;
        impl crate::ports::Differ for NoDiff {
            fn histogram(
                &mut self,
                _: &dyn agentfs_lines::Image,
                _: &dyn agentfs_lines::Image,
            ) -> Result<Vec<agentfs_lines::Hunk>, agentfs_lines::Error> {
                unreachable!()
            }
        }
        let image: &[u8] = &[1; 5000];
        let value = Pieces
            .derive(
                EventNumber::new(9),
                Prior::Fresh,
                &image,
                Changed::Unknown,
                &mut NoDiff,
            )
            .unwrap();
        let bytes = encode(MergeFileIdentity(7), &value, &meta()).unwrap();
        let text = String::from_utf8(bytes.clone()).unwrap();
        assert!(
            text.starts_with(r#"[7,{"version":9,"history":{"9":null}},{"#)
                && text.ends_with(r#"},{"pieces":{"piece":4096,"length":5000}}]"#),
            "{text}"
        );
        let leaf = decode(&bytes).unwrap();
        assert_eq!(leaf.value, value);
        assert_eq!(leaf.identity, MergeFileIdentity(7));
        // Another piece size is not this store's.
        let other = text.replace(r#""piece":4096"#, r#""piece":512"#);
        assert!(matches!(decode(other.as_bytes()), Err(StoreError::Format)));
    }

    /// A file kept whole's leaf is four elements: the opaque value second,
    /// the fourth naming the whole store and nothing else.
    #[test]
    fn a_whole_files_leaf_is_four_elements_ending_whole() {
        use crate::keep::{Changed, Prior, Store, Whole};
        struct NoDiff;
        impl crate::ports::Differ for NoDiff {
            fn histogram(
                &mut self,
                _: &dyn agentfs_lines::Image,
                _: &dyn agentfs_lines::Image,
            ) -> Result<Vec<agentfs_lines::Hunk>, agentfs_lines::Error> {
                unreachable!()
            }
        }
        let image: &[u8] = b"\x00binary";
        let value = Whole
            .derive(
                EventNumber::new(9),
                Prior::Fresh,
                &image,
                Changed::Unknown,
                &mut NoDiff,
            )
            .unwrap();
        let bytes = encode(MergeFileIdentity(7), &value, &meta()).unwrap();
        let text = String::from_utf8(bytes.clone()).unwrap();
        assert!(
            text.starts_with(r#"[7,{"version":9,"history":{"9":null}},{"#)
                && text.ends_with(r#"},{"whole":{}}]"#),
            "{text}"
        );
        let leaf = decode(&bytes).unwrap();
        assert_eq!(leaf.value, value);
        assert_eq!(leaf.value.keep(), agentfs_contracts::forms::Keep::Whole);
        // A fourth element naming lines, or whole with more, is no store's.
        for other in [
            text.replace(r#"{"whole":{}}"#, r#""lines""#),
            text.replace(r#"{"whole":{}}"#, r#"{"whole":{"length":1}}"#),
        ] {
            assert!(
                matches!(decode(other.as_bytes()), Err(StoreError::Format)),
                "{other}"
            );
        }
    }

    #[test]
    fn bytes_no_store_wrote_are_a_format_error() {
        for bytes in [&b"[7]"[..], b"{}", b"not json", b"[7,{},{},{}]"] {
            assert!(matches!(decode(bytes), Err(StoreError::Format)));
        }
    }
}
