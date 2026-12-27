//! The kept-whole store: a file's bytes as one blob per version at its name
//! in `files/` (`keyed-files/` for a path git refuses, the engine's
//! placing), and an opaque value won or lost whole: a landing, a sync or a
//! collision takes one side's bytes, never a merge of lines. Nothing here
//! aligns or line-maps a file (docs/library/forms.md).

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use agentfs_lines::Image;
use agentfs_referee::{EventNumber, Opaque, OpaqueHistory, Value};
use serde::{Deserialize, Serialize};

use super::{Changed, FileValue, KeptBy, Prior, Store, StoreError};
use crate::Part;
use crate::Ranges;
use crate::ports::{Checkout, Commit, Differ, Entries, Folder, Place};

/// [`agentfs_contracts::forms::Keep::Whole`]'s store.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Whole;

/// The record as the `lines/` leaf's fourth element holds it, and a take's
/// journal record beside its decided value: `{"whole": {}}`. It carries
/// nothing: the opaque value and the blob are the file.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase", deny_unknown_fields)]
pub(super) enum Stored {
    Whole {},
}

/// The version an empty value holds: no step wrote it.
const NO_VERSION: EventNumber = EventNumber::new(0);

/// A file value kept whole.
pub(super) fn value(opaque: Opaque) -> FileValue {
    FileValue {
        landing: Value::Opaque(opaque),
        kept: super::Kept(KeptBy::Whole),
    }
}

/// A value's opaque value: [`StoreError::OtherStore`] for a value this
/// store does not keep.
fn opaque_of(value: &FileValue) -> Result<&Opaque, StoreError> {
    match (&value.landing, &value.kept.0) {
        (Value::Opaque(opaque), KeptBy::Whole) => Ok(opaque),
        _ => Err(StoreError::OtherStore),
    }
}

/// The file's one entry: its bytes at its name in `files/`.
fn entry(name: &str) -> Place<'_> {
    Place {
        folder: Folder::Files,
        name,
        within: None,
    }
}

impl Store for Whole {
    /// The written ranges as they are: the file is kept whole whatever a
    /// step wrote of it.
    fn extent(&self, written: &Ranges) -> Ranges {
        written.clone()
    }

    /// No bytes, no version.
    fn empty(&self) -> FileValue {
        value(Opaque {
            version: NO_VERSION,
            history: OpaqueHistory::default(),
        })
    }

    /// A fresh file's first version is the step's event; a save's, and a
    /// rename's over a fresh file, is written over the prior's version
    /// (the replaced file's for a rename). What changed is not read: the
    /// file is laid out whole.
    fn derive(
        &self,
        event: EventNumber,
        prior: Prior<'_>,
        _: &dyn Image,
        _: Changed<'_>,
        _: &mut dyn Differ,
    ) -> Result<FileValue, StoreError> {
        let opaque = match prior {
            Prior::Fresh => Opaque::first(event),
            Prior::Same(value, _) | Prior::Replaced(value, _) => {
                let old = opaque_of(value)?;
                if old.version == NO_VERSION {
                    Opaque::first(event)
                } else {
                    old.written_over(event)
                }
            }
        };
        Ok(value(opaque))
    }

    /// The bytes as one blob at the name; the leaf is the engine's to place.
    fn lay_out(
        &self,
        name: &str,
        value: &FileValue,
        after: &dyn Image,
        out: &mut dyn Entries,
    ) -> Result<(), StoreError> {
        opaque_of(value)?;
        out.put_image(entry(name), after, 0..after.len())?;
        Ok(())
    }

    /// The bytes given, whole, as [`Store::lay_out`]; without them, the
    /// base's blob at the name.
    fn lay_out_over_base(
        &self,
        name: &str,
        value: &FileValue,
        after: Option<&dyn Image>,
        out: &mut dyn Entries,
    ) -> Result<(), StoreError> {
        match after {
            Some(after) => self.lay_out(name, value, after, out),
            None => {
                opaque_of(value)?;
                out.carry(entry(name));
                Ok(())
            }
        }
    }

    fn remove(&self, name: &str, _: &FileValue, out: &mut dyn Entries) {
        out.delete(entry(name));
    }

    /// Nothing: lines checks out `files/` whole, whole files in it.
    fn check_out(&self, _: &dyn Commit, _: &mut dyn Checkout) -> Result<(), StoreError> {
        Ok(())
    }

    fn bytes(
        &self,
        value: &FileValue,
        name: &str,
        at: &dyn Commit,
    ) -> Result<Box<dyn Image + Send + Sync>, StoreError> {
        opaque_of(value)?;
        at.blob(entry(name))?.ok_or(StoreError::Format)
    }

    /// The one source whose value shows the decided version, whole: one
    /// part of its bytes, none for an empty file. [`StoreError::Format`]
    /// where no source kept whole holds the version;
    /// [`StoreError::OtherStore`] for a decided value of lines.
    fn assemble(
        &self,
        decided: &Value,
        sources: &[(&FileValue, &dyn Image)],
    ) -> Result<(FileValue, Vec<Part>), StoreError> {
        let Value::Opaque(opaque) = decided else {
            return Err(StoreError::OtherStore);
        };
        let (source, image) = sources
            .iter()
            .enumerate()
            .find_map(|(at, (value, image))| {
                opaque_of(value)
                    .ok()
                    .filter(|_| value.landing.shows_the_same(decided))
                    .map(|_| (at, *image))
            })
            .ok_or(StoreError::Format)?;
        let parts = if image.is_empty() {
            Vec::new()
        } else {
            vec![Part {
                source,
                offset: 0,
                len: image.len(),
            }]
        };
        Ok((value(opaque.clone()), parts))
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::string::String;

    use super::*;
    use crate::keep::{Lines, Pieces};
    use crate::ports::{BlobId, PortResult};

    struct NoDiff;

    impl Differ for NoDiff {
        fn histogram(
            &mut self,
            _: &dyn Image,
            _: &dyn Image,
        ) -> Result<Vec<agentfs_lines::Hunk>, agentfs_lines::Error> {
            panic!("a whole file never diffs");
        }
    }

    /// A commit's entries as a fake port lays them out, by place.
    #[derive(Default)]
    struct Tree(BTreeMap<String, Vec<u8>>);

    fn key(at: &Place<'_>) -> String {
        let mut key = std::format!("{}/{}", at.folder.name(), at.name);
        if let Some(within) = at.within {
            key = std::format!("{key}/{within}");
        }
        key
    }

    impl Entries for Tree {
        fn put_image(
            &mut self,
            at: Place<'_>,
            image: &dyn Image,
            range: core::ops::Range<u64>,
        ) -> PortResult<BlobId> {
            let mut buf = vec![0; usize::try_from(range.end - range.start).unwrap()];
            image.read_at(&mut buf, range.start).unwrap();
            self.0.insert(key(&at), buf);
            Ok(BlobId::new(self.0.len() as u64))
        }

        fn put_blob(&mut self, _: Place<'_>, _: BlobId) {
            unreachable!("a whole file is one new blob")
        }

        fn delete(&mut self, at: Place<'_>) {
            self.0.remove(&key(&at));
        }

        fn carry(&mut self, _: Place<'_>) {
            unreachable!("these tests hold every file's bytes")
        }
    }

    struct Read<'a>(&'a RefCell<Tree>);

    impl Commit for Read<'_> {
        fn blob(&self, at: Place<'_>) -> PortResult<Option<Box<dyn Image + Send + Sync>>> {
            Ok(self
                .0
                .borrow()
                .0
                .get(&key(&at))
                .map(|b| Box::new(b.clone()) as Box<dyn Image + Send + Sync>))
        }
    }

    fn derive(event: u64, prior: Prior<'_>, after: &[u8]) -> FileValue {
        Whole
            .derive(
                EventNumber::new(event),
                prior,
                &after,
                Changed::Unknown,
                &mut NoDiff,
            )
            .unwrap()
    }

    fn opaque(value: &FileValue) -> &Opaque {
        let Value::Opaque(opaque) = value.landing() else {
            panic!("an opaque value");
        };
        opaque
    }

    /// A fresh file's first version is its step's; each save, and a rename
    /// over a fresh file, writes a version over the prior's; a create's
    /// empty value is written over by nothing.
    #[test]
    fn each_save_is_a_version_written_over_the_last() {
        let first = derive(3, Prior::Fresh, b"a\nb\n");
        assert_eq!(*opaque(&first), Opaque::first(EventNumber::new(3)));
        let before: &[u8] = b"a\nb\n";
        let second = derive(5, Prior::Same(&first, &before), b"a\nc\n");
        assert_eq!(opaque(&second).version, EventNumber::new(5));
        assert!(opaque(&second).descends_from(EventNumber::new(3)));
        let renamed = derive(8, Prior::Replaced(&second, &before), b"x\n");
        assert_eq!(opaque(&renamed).version, EventNumber::new(8));
        assert!(opaque(&renamed).descends_from(EventNumber::new(5)));
        let empty = Whole.empty();
        let after_empty = derive(9, Prior::Same(&empty, &&b""[..]), b"y");
        assert_eq!(*opaque(&after_empty), Opaque::first(EventNumber::new(9)));
        assert_eq!(second.keep(), agentfs_contracts::forms::Keep::Whole);
        assert_eq!(second.length(), None, "the length is a member's alone");
        // Another store's prior is refused: the builder derives such a
        // step fresh.
        let lines = Lines.empty();
        assert!(matches!(
            Whole.derive(
                EventNumber::new(10),
                Prior::Same(&lines, &&b""[..]),
                &&b""[..],
                Changed::Unknown,
                &mut NoDiff
            ),
            Err(StoreError::OtherStore)
        ));
    }

    /// One blob at the name in `files/`, replaced at each save, read back
    /// whole; a remove deletes it; a value of another store is refused.
    #[test]
    fn a_whole_file_is_one_blob_at_its_name() {
        let tree = RefCell::new(Tree::default());
        let one = derive(1, Prior::Fresh, b"one\n");
        Whole
            .lay_out("d/a.bin", &one, &&b"one\n"[..], &mut *tree.borrow_mut())
            .unwrap();
        let two = derive(2, Prior::Same(&one, &&b"one\n"[..]), b"two\n");
        Whole
            .lay_out("d/a.bin", &two, &&b"two\n"[..], &mut *tree.borrow_mut())
            .unwrap();
        assert_eq!(
            tree.borrow().0.keys().collect::<Vec<_>>(),
            ["files/d/a.bin"]
        );
        let image = Whole.bytes(&two, "d/a.bin", &Read(&tree)).unwrap();
        let mut back = vec![0; usize::try_from(image.len()).unwrap()];
        image.read_at(&mut back, 0).unwrap();
        assert_eq!(back, b"two\n");
        assert!(
            Whole
                .holds(&two, "d/a.bin", &Read(&tree), &&b"two\n"[..], None)
                .unwrap()
        );
        assert!(
            !Whole
                .holds(&two, "d/a.bin", &Read(&tree), &&b"two!"[..], None)
                .unwrap()
        );
        Whole.remove("d/a.bin", &two, &mut *tree.borrow_mut());
        assert!(tree.borrow().0.is_empty());
        assert!(matches!(
            Whole.bytes(&two, "d/a.bin", &Read(&tree)),
            Err(StoreError::Format)
        ));
        let lines = Lines.empty();
        assert!(matches!(
            Whole.lay_out("x", &lines, &&b""[..], &mut *tree.borrow_mut()),
            Err(StoreError::OtherStore)
        ));
        assert!(matches!(
            Whole.bytes(&Pieces.empty(), "x", &Read(&tree)),
            Err(StoreError::OtherStore)
        ));
    }

    /// The decided value is one source's version, and the file is that
    /// source's bytes whole, one part; a version no source holds is a
    /// format error, a lines value another store's.
    #[test]
    fn a_decided_whole_file_is_one_sources_bytes() {
        let old = derive(1, Prior::Fresh, b"base\n");
        let new = derive(4, Prior::Same(&old, &&b"base\n"[..]), b"newer\n");
        let (old_bytes, new_bytes): (&[u8], &[u8]) = (b"base\n", b"newer\n");
        let sources: [(&FileValue, &dyn Image); 2] = [(&old, &old_bytes), (&new, &new_bytes)];
        let (value, parts) = Whole.assemble(new.landing(), &sources).unwrap();
        assert_eq!(value, new);
        assert_eq!(
            parts,
            vec![Part {
                source: 1,
                offset: 0,
                len: 6
            }]
        );
        let unknown = Value::Opaque(Opaque::first(EventNumber::new(99)));
        assert!(matches!(
            Whole.assemble(&unknown, &sources),
            Err(StoreError::Format)
        ));
        assert!(matches!(
            Whole.assemble(Lines.empty().landing(), &sources),
            Err(StoreError::OtherStore)
        ));
        // A member's value of the same version is not this store's source.
        let member: (&FileValue, &dyn Image) = (&Pieces.empty(), &old_bytes);
        assert!(matches!(
            Whole.assemble(Pieces.empty().landing(), &[member]),
            Err(StoreError::Format)
        ));
        let empty = derive(2, Prior::Fresh, b"");
        let none: &[u8] = b"";
        let (_, parts) = Whole
            .assemble(empty.landing(), &[(&empty, &none as &dyn Image)])
            .unwrap();
        assert!(parts.is_empty());
    }

    /// A take's journal record carries the whole record beside the decided
    /// value, and only an opaque value takes it.
    #[test]
    fn a_takes_record_names_the_whole_store() {
        let value = derive(4, Prior::Fresh, b"x");
        let text = serde_json::to_string(value.kept()).unwrap();
        assert_eq!(text, r#"{"whole":{}}"#);
        let kept: super::super::Kept = serde_json::from_str(&text).unwrap();
        assert_eq!(kept.keep(), agentfs_contracts::forms::Keep::Whole);
        let back = FileValue::taken_kept(value.landing().clone(), kept.clone()).unwrap();
        assert_eq!(back, value);
        assert!(matches!(
            FileValue::taken_kept(Lines.empty().landing().clone(), kept),
            Err(StoreError::OtherStore)
        ));
        assert!(serde_json::from_str::<super::super::Kept>(r#"{"whole":{"x":1}}"#).is_err());
    }
}
