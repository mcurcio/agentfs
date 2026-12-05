//! The lines store, every tracked file's today: a blob in `files/` and a
//! line map that merges line by line. Appended bytes take new versions after
//! the old ones; any other change is one histogram alignment through the
//! engine's [`Differ`]; a link's target is one line.

use alloc::boxed::Box;
use alloc::vec::Vec;

use agentfs_lines::{Image, Window};
use agentfs_referee::{EventNumber, Value, Versions};

use super::{Changed, FileValue, Prior, Store, StoreError};
use crate::Part;
use crate::Ranges;
use crate::ports::{Checkout, Commit, Differ, Entries, Folder, Place};

/// [`agentfs_contracts::forms::Keep::Lines`]'s store.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Lines;

/// A value's line map: [`StoreError::OtherStore`] for a value lines does
/// not keep.
fn map_of(value: &FileValue) -> Result<&agentfs_referee::Lines, StoreError> {
    match (&value.landing, &value.kept.0) {
        (Value::Lines(map), super::KeptBy::Lines) => Ok(map),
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

impl Store for Lines {
    /// The written ranges as they are: a line map reads whole lines of
    /// whatever bytes a step recorded.
    fn extent(&self, written: &Ranges) -> Ranges {
        written.clone()
    }

    /// No line.
    fn empty(&self) -> FileValue {
        FileValue::lines(agentfs_referee::Lines::default())
    }

    /// From no prior, or the file's own: bytes that only extend it take new
    /// versions after the old ones, with no diff. Any other change, and a
    /// rename over a fresh file (the replaced file's lines over the new
    /// bytes), is one alignment.
    fn derive(
        &self,
        event: EventNumber,
        prior: Prior<'_>,
        after: &dyn Image,
        changed: Changed<'_>,
        diff: &mut dyn Differ,
    ) -> Result<FileValue, StoreError> {
        let empty = agentfs_referee::Lines::default();
        let none: &[u8] = &[];
        let (old, before, appended) = match prior {
            Prior::Fresh => (
                &empty,
                &none as &dyn Image,
                matches!(changed, Changed::Appended),
            ),
            Prior::Same(value, before) => {
                (map_of(value)?, before, matches!(changed, Changed::Appended))
            }
            Prior::Replaced(value, before) => (map_of(value)?, before, false),
        };
        let mut versions = Versions::of(event);
        let map = if appended {
            let start = before.len();
            let added = Window::new(after, start, after.len().saturating_sub(start));
            old.append(&added, |n| versions.take(n))?
        } else {
            old.align(
                before,
                after,
                || diff.histogram(before, after),
                |n| versions.take(n),
            )?
        };
        Ok(FileValue::lines(map))
    }

    /// The bytes as one blob at the name; the leaf is the engine's to place.
    fn lay_out(
        &self,
        name: &str,
        value: &FileValue,
        after: &dyn Image,
        out: &mut dyn Entries,
    ) -> Result<(), StoreError> {
        map_of(value)?;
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
                map_of(value)?;
                out.carry(entry(name));
                Ok(())
            }
        }
    }

    fn remove(&self, name: &str, _: &FileValue, out: &mut dyn Entries) {
        out.delete(entry(name));
    }

    /// `files/`, whole, as today: the port writes the folder of the commit
    /// it checks out, what differs from what it holds.
    fn check_out(&self, _: &dyn Commit, out: &mut dyn Checkout) -> Result<(), StoreError> {
        out.tree(Folder::Files)?;
        Ok(())
    }

    fn bytes(
        &self,
        value: &FileValue,
        name: &str,
        at: &dyn Commit,
    ) -> Result<Box<dyn Image + Send + Sync>, StoreError> {
        map_of(value)?;
        at.blob(entry(name))?.ok_or(StoreError::Format)
    }

    /// Where each live line of the decided map is in the sources, as
    /// [`agentfs_lines::pieces`] finds it.
    fn assemble(
        &self,
        decided: &Value,
        sources: &[(&FileValue, &dyn Image)],
    ) -> Result<(FileValue, Vec<Part>), StoreError> {
        let Value::Lines(map) = decided else {
            return Err(StoreError::OtherStore);
        };
        let held = sources
            .iter()
            .map(|(value, image)| Ok((map_of(value)?, *image)))
            .collect::<Result<Vec<_>, StoreError>>()?;
        let parts = agentfs_lines::pieces(map, &held)?;
        Ok((FileValue::lines(map.clone()), parts))
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::BTreeMap;

    use agentfs_lines::Hunk;

    use super::*;

    /// A diff that counts its calls and answers git's hunks for small
    /// images: each differing line replaced, by position.
    struct Counting<'a>(&'a Cell<u32>);

    impl Differ for Counting<'_> {
        fn histogram(
            &mut self,
            old: &dyn Image,
            new: &dyn Image,
        ) -> Result<Vec<Hunk>, agentfs_lines::Error> {
            self.0.set(self.0.get() + 1);
            let read = |image: &dyn Image| {
                let mut buf = vec![0; usize::try_from(image.len()).unwrap()];
                image.read_at(&mut buf, 0).unwrap();
                buf.split_inclusive(|b| *b == b'\n')
                    .map(<[u8]>::to_vec)
                    .collect::<Vec<_>>()
            };
            let (a, b) = (read(old), read(new));
            let mut hunks = Vec::new();
            for i in 0..a.len().max(b.len()) {
                if a.get(i) != b.get(i) {
                    hunks.push(Hunk {
                        old_start: i.min(a.len()),
                        old_count: usize::from(i < a.len()),
                        new_start: i.min(b.len()),
                        new_count: usize::from(i < b.len()),
                    });
                }
            }
            Ok(hunks)
        }
    }

    /// Each call a step of its own: a new event numbers its versions.
    fn derive(
        prior: Prior<'_>,
        after: &[u8],
        changed: Changed<'_>,
        calls: &Cell<u32>,
    ) -> FileValue {
        static EVENT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Lines
            .derive(
                EventNumber::new(EVENT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)),
                prior,
                &after,
                changed,
                &mut Counting(calls),
            )
            .unwrap()
    }

    fn runs(value: &FileValue) -> usize {
        map_of(value).unwrap().runs().len()
    }

    #[test]
    fn appended_bytes_take_new_versions_with_no_diff() {
        let calls = Cell::new(0);
        let first = derive(Prior::Fresh, b"a\nb\n", Changed::Appended, &calls);
        let before: &[u8] = b"a\nb\n";
        let next = derive(
            Prior::Same(&first, &before),
            b"a\nb\nc\n",
            Changed::Appended,
            &calls,
        );
        assert_eq!(calls.get(), 0);
        assert_eq!(map_of(&next).unwrap().live_lines(), 3);
        assert_eq!(runs(&next), 2);
    }

    #[test]
    fn any_other_change_is_one_alignment() {
        let calls = Cell::new(0);
        let first = derive(Prior::Fresh, b"a\nb\n", Changed::Appended, &calls);
        let before: &[u8] = b"a\nb\n";
        let next = derive(
            Prior::Same(&first, &before),
            b"a\nB\n",
            Changed::Unknown,
            &calls,
        );
        assert_eq!(calls.get(), 1);
        assert_eq!(map_of(&next).unwrap().live_lines(), 2);
        // The same bytes need no diff.
        let again = derive(
            Prior::Same(&first, &before),
            b"a\nb\n",
            Changed::Unknown,
            &calls,
        );
        assert_eq!(calls.get(), 1);
        assert_eq!(
            map_of(&again).unwrap().runs(),
            map_of(&first).unwrap().runs()
        );
    }

    #[test]
    fn a_rename_over_a_fresh_file_aligns_the_replaced_lines() {
        let calls = Cell::new(0);
        let replaced = derive(Prior::Fresh, b"a\nb\n", Changed::Appended, &calls);
        let before: &[u8] = b"a\nb\n";
        let over = derive(
            Prior::Replaced(&replaced, &before),
            b"a\nb\nc\n",
            Changed::Appended,
            &calls,
        );
        assert_eq!(calls.get(), 1, "a rename's prior is always aligned");
        // The kept lines keep the replaced file's versions.
        let (old, new) = (map_of(&replaced).unwrap(), map_of(&over).unwrap());
        assert_eq!(old.runs()[0].version, new.runs()[0].version);
    }

    #[test]
    fn a_fresh_unknown_change_aligns_over_nothing() {
        let calls = Cell::new(0);
        let fresh = derive(Prior::Fresh, b"x\ny", Changed::Unknown, &calls);
        assert_eq!(calls.get(), 0, "against no bytes every line is an insert");
        let appended = derive(Prior::Fresh, b"x\ny", Changed::Appended, &calls);
        // The same map but for the step's own versions.
        let shape = |v: &FileValue| {
            map_of(v)
                .unwrap()
                .runs()
                .iter()
                .map(|r| (r.count, r.dead, r.open))
                .collect::<Vec<_>>()
        };
        assert_eq!(shape(&fresh), shape(&appended));
    }

    /// The entries a layout writes, by place.
    #[derive(Default)]
    struct Laid(BTreeMap<String, Vec<u8>>, Vec<String>);

    impl Entries for Laid {
        fn put_image(
            &mut self,
            at: Place<'_>,
            image: &dyn Image,
            range: core::ops::Range<u64>,
        ) -> crate::ports::PortResult<crate::ports::BlobId> {
            let mut buf = vec![0; usize::try_from(range.end - range.start).unwrap()];
            image.read_at(&mut buf, range.start).unwrap();
            self.0
                .insert(format!("{}/{}", at.folder.name(), at.name), buf);
            Ok(crate::ports::BlobId::new(1))
        }
        fn put_blob(&mut self, _: Place<'_>, _: crate::ports::BlobId) {}
        fn delete(&mut self, at: Place<'_>) {
            self.1.push(format!("{}/{}", at.folder.name(), at.name));
        }
        fn carry(&mut self, _: Place<'_>) {
            unreachable!("these tests hold every file's bytes")
        }
    }

    #[test]
    fn a_layout_is_the_bytes_at_the_name_in_files() {
        let calls = Cell::new(0);
        let value = derive(Prior::Fresh, b"a\n", Changed::Appended, &calls);
        let mut laid = Laid::default();
        Lines
            .lay_out("d/x", &value, &&b"a\n"[..], &mut laid)
            .unwrap();
        assert_eq!(
            laid.0,
            BTreeMap::from([("files/d/x".to_owned(), b"a\n".to_vec())])
        );
        Lines.remove("d/x", &value, &mut laid);
        assert_eq!(laid.1, vec!["files/d/x".to_owned()]);
    }

    #[test]
    fn assembled_parts_are_the_decided_lines_in_their_sources() {
        let calls = Cell::new(0);
        let a = derive(Prior::Fresh, b"one\ntwo\n", Changed::Appended, &calls);
        let before: &[u8] = b"one\ntwo\n";
        let b = derive(
            Prior::Same(&a, &before),
            b"one\ntwo\nthree\n",
            Changed::Appended,
            &calls,
        );
        let image: &[u8] = b"one\ntwo\nthree\n";
        let (value, parts) = Lines
            .assemble(b.landing(), &[(&b, &image as &dyn Image)])
            .unwrap();
        assert_eq!(value, b);
        let bytes = agentfs_lines::render(&[&image], &parts).unwrap();
        assert_eq!(bytes, b"one\ntwo\nthree\n");
    }

    #[test]
    fn the_extent_is_the_written_ranges() {
        let mut written = Ranges::new();
        written.insert(3..9);
        assert_eq!(Lines.extent(&written), written);
    }

    /// The dispatch, not the engine, decides a value's store: a removed
    /// name is removed by every store, a decided value is assembled by
    /// its own kind's store, and a take's value is kept by it.
    #[test]
    fn the_dispatch_answers_for_every_store() {
        use super::super::Stores;
        let stores = Stores::new();
        let mut laid = Laid::default();
        stores.remove_gone("d/x", &mut laid);
        assert_eq!(
            laid.1,
            vec![
                "files/d/x".to_owned(),
                "pieces/d/x".to_owned(),
                "files/d/x".to_owned()
            ],
            "lines, pieces and whole each remove their own"
        );
        let empty = Lines.empty();
        assert_eq!(
            empty.landing(),
            &Value::Lines(agentfs_referee::Lines::default())
        );
        assert_eq!(
            stores.of_decided(empty.landing(), &[]).unwrap().empty(),
            empty,
            "a lines value is assembled by lines"
        );
        let taken = FileValue::taken(empty.landing().clone()).unwrap();
        assert_eq!(taken, empty);
        assert_eq!(taken.keep(), agentfs_contracts::forms::Keep::Lines);
    }
}
