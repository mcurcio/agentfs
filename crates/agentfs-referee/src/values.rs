//! The values the landing rules read beside line versions: a file's merge
//! identity, its value and its name history
//! (docs/target-architecture/git-model.md §7; docs/library/referee.md).

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use serde::{Deserialize, Serialize};

use crate::{Error, EventNumber, Lines, Result};

/// A file's value as the landing rules judge it: lines that merge line by
/// line, or an opaque value won or lost whole (a database group's member;
/// docs/library/referee.md). Stored under its kind's key, `"lines": ...` or
/// `"opaque": ...`, so a lines file's JSON keeps today's bytes. Land, sync
/// and the undecided versions refuse an opaque file ([`Error::Format`])
/// until the landing rules decide one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Value<L = Lines> {
    /// Merged line by line, as today.
    Lines(L),
    /// One version, won or lost whole.
    Opaque(Opaque),
}

impl Value {
    /// R6.1's fast-forward test: the same content, any ancestry (lines: the
    /// same runs, whatever each version was written over; opaque: the same
    /// version).
    pub fn shows_the_same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Lines(a), Self::Lines(b)) => a.runs() == b.runs(),
            (Self::Opaque(a), Self::Opaque(b)) => a.version == b.version,
            (Self::Lines(_), Self::Opaque(_)) | (Self::Opaque(_), Self::Lines(_)) => false,
        }
    }
}

/// An opaque file's value: the version that wrote its bytes, and every
/// version it descends from, so a landing can tell whether one was written
/// over the other.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Opaque {
    /// The step that wrote the bytes.
    pub version: EventNumber,
    /// Each version and the one it was written over.
    pub history: OpaqueHistory,
}

impl Opaque {
    /// The first version of a file: written over nothing.
    pub fn first(version: EventNumber) -> Self {
        let mut history = OpaqueHistory::default();
        history.insert(version, None);
        Self { version, history }
    }

    /// The version `version` written over this one.
    #[must_use]
    pub fn written_over(&self, version: EventNumber) -> Self {
        let mut history = self.history.clone();
        history.insert(version, Some(self.version));
        Self { version, history }
    }

    /// Whether this value's version is `ancestor` or was written over it,
    /// at any remove.
    pub fn descends_from(&self, ancestor: EventNumber) -> bool {
        let mut at = Some(self.version);
        while let Some(version) = at {
            if version == ancestor {
                return true;
            }
            at = self.history.over(version);
        }
        false
    }
}

/// An opaque value's versions, each with the version it was written over
/// (`None` for the first), in event order. Stored as the map it stands for.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OpaqueHistory(Vec<(EventNumber, Option<EventNumber>)>);

impl OpaqueHistory {
    /// The version `version` was written over: `None` for the first or one
    /// not on record.
    pub fn over(&self, version: EventNumber) -> Option<EventNumber> {
        let at = self.0.binary_search_by_key(&version, |(e, _)| *e).ok()?;
        self.0[at].1
    }

    /// Records `version` written over `over`, replacing the one there.
    pub fn insert(&mut self, version: EventNumber, over: Option<EventNumber>) {
        match self.0.binary_search_by_key(&version, |(e, _)| *e) {
            Ok(at) => self.0[at].1 = over,
            Err(at) => self.0.insert(at, (version, over)),
        }
    }

    /// Every version in event order, with the one it was written over.
    pub fn iter(&self) -> impl Iterator<Item = (EventNumber, Option<EventNumber>)> + '_ {
        self.0.iter().copied()
    }
}

impl Serialize for OpaqueHistory {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> core::result::Result<S::Ok, S::Error> {
        serializer.collect_map(self.0.iter().map(|(e, o)| (e, o)))
    }
}

impl<'de> Deserialize<'de> for OpaqueHistory {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> core::result::Result<Self, D::Error> {
        let map = BTreeMap::<HistoryKey, Option<EventNumber>>::deserialize(deserializer)?;
        Ok(Self(map.into_iter().map(|(k, v)| (k.0, v)).collect()))
    }
}

/// A history's key as JSON holds it: a number written as an object key, a
/// string, which a buffered read (a flattened [`crate::File`] in a journal
/// record) hands over as a string rather than a number.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct HistoryKey(EventNumber);

impl<'de> Deserialize<'de> for HistoryKey {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> core::result::Result<Self, D::Error> {
        struct Visit;
        impl serde::de::Visitor<'_> for Visit {
            type Value = HistoryKey;
            fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str("an event number")
            }
            fn visit_u64<E: serde::de::Error>(self, v: u64) -> core::result::Result<HistoryKey, E> {
                Ok(HistoryKey(EventNumber::new(v)))
            }
            fn visit_str<E: serde::de::Error>(
                self,
                v: &str,
            ) -> core::result::Result<HistoryKey, E> {
                v.parse()
                    .map(|v| HistoryKey(EventNumber::new(v)))
                    .map_err(|_| E::invalid_value(serde::de::Unexpected::Str(v), &self))
            }
        }
        deserializer.deserialize_any(Visit)
    }
}

// Merge identity follows an atomic replacement; the object number follows an
// open handle. Keep the types distinct even though both are allocated from
// the same durable event sequence.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MergeFileIdentity(pub u64);

/// A file's name versions, including deletion, travel in the same commit as
/// its content. Each history is keyed by event number, which is volume-wide.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NameHistory {
    pub head: EventNumber,
    pub versions: NameVersions,
}

/// A name history's versions by event number, in order: a vector, because
/// most files have one version and a map's node costs hundreds of bytes for
/// it. Stored as the map it stands for, so the commit's bytes are the same.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NameVersions(Vec<(EventNumber, NameVersion)>);

impl NameVersions {
    pub fn get(&self, event: &EventNumber) -> Option<&NameVersion> {
        let at = self.0.binary_search_by_key(event, |(e, _)| *e).ok()?;
        Some(&self.0[at].1)
    }

    /// Records `version` at `event`, replacing the one there.
    pub fn insert(&mut self, event: EventNumber, version: NameVersion) {
        match self.0.binary_search_by_key(&event, |(e, _)| *e) {
            Ok(at) => self.0[at].1 = version,
            Err(at) => self.0.insert(at, (event, version)),
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = (&EventNumber, &NameVersion)> {
        self.0.iter().map(|(e, v)| (e, v))
    }

    #[cfg(test)]
    pub(crate) fn keys(&self) -> impl Iterator<Item = &EventNumber> {
        self.0.iter().map(|(e, _)| e)
    }
}

impl Serialize for NameVersions {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> core::result::Result<S::Ok, S::Error> {
        serializer.collect_map(self.iter())
    }
}

impl<'de> Deserialize<'de> for NameVersions {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> core::result::Result<Self, D::Error> {
        let map = BTreeMap::<EventNumber, NameVersion>::deserialize(deserializer)?;
        Ok(Self(map.into_iter().collect()))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NameVersion {
    pub path: Option<String>,
    pub over: Option<EventNumber>,
    pub replaced_by: Option<MergeFileIdentity>,
}

impl NameHistory {
    pub fn created(event: EventNumber, path: String) -> Self {
        Self {
            head: event,
            versions: NameVersions(vec![(
                event,
                NameVersion {
                    path: Some(path),
                    over: None,
                    replaced_by: None,
                },
            )]),
        }
    }

    pub fn advance(
        &mut self,
        event: EventNumber,
        path: Option<String>,
        replaced_by: Option<MergeFileIdentity>,
    ) {
        self.versions.insert(
            event,
            NameVersion {
                path,
                over: Some(self.head),
                replaced_by,
            },
        );
        self.head = event;
    }

    /// The head's version: [`Error::Format`] if it is not on record.
    pub fn head_version(&self) -> Result<&NameVersion> {
        self.versions.get(&self.head).ok_or(Error::Format)
    }

    /// The head's path: None once the file is ended.
    pub fn path(&self) -> Result<Option<&str>> {
        Ok(self.head_version()?.path.as_deref())
    }

    /// Whether the head ends the file: an unlink or a rename-over.
    pub(crate) fn is_ended(&self) -> Result<bool> {
        Ok(self.path()?.is_none())
    }

    /// Whether this history's head is not `base`'s: the change it belongs to moved the name.
    /// A file `base` has no history of moved.
    pub(crate) fn moved_since(&self, base: Option<&NameHistory>) -> bool {
        base.is_none_or(|old| old.head != self.head)
    }

    /// Both histories' versions, keeping `self.head`; [`Error::Format`] where they record one
    /// version differently.
    pub(crate) fn combine(&self, other: &NameHistory) -> Result<NameHistory> {
        let mut combined = self.clone();
        for (event, version) in other.versions.iter() {
            match combined.versions.get(event) {
                Some(existing) if existing != version => return Err(Error::Format),
                Some(_) => {}
                None => {
                    combined.versions.insert(*event, version.clone());
                }
            }
        }
        Ok(combined)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// R6.1: two values show the same when their runs of versions are the
    /// same, whatever their ancestry holds.
    /// An opaque file's history reads back from a flattened file, whose
    /// buffered read hands its keys over as strings (a take's record).
    #[test]
    fn an_opaque_files_history_reads_back_flattened() {
        let file = crate::File::<Lines> {
            object: 7,
            value: Value::Opaque(
                Opaque::first(EventNumber::new(5)).written_over(EventNumber::new(11)),
            ),
            meta: crate::TEST_FILE,
        };
        let text = serde_json::to_string(&file).unwrap();
        assert!(text.contains(r#""history":{"5":null,"11":5}"#), "{text}");
        assert_eq!(serde_json::from_str::<crate::File>(&text).unwrap(), file);
    }

    #[test]
    fn a_value_shows_the_same_as_its_runs_whatever_its_ancestry() {
        let a = crate::test_bytes::save(&Lines::default(), b"a\nb\n", 1);
        // The same runs, with a version of another step in its ancestry.
        let mut ancestors = a.ancestors().to_vec();
        ancestors.push(agentfs_lines::Over {
            version: crate::Versions::of(EventNumber::new(9)).take(1),
            count: 1,
            over: None,
        });
        let other_ancestry = Lines::from_runs(a.runs().to_vec(), ancestors).unwrap();
        assert_ne!(a, other_ancestry);
        assert!(Value::Lines(a.clone()).shows_the_same(&Value::Lines(other_ancestry)));
        let later = crate::test_bytes::save(&a, b"a\nB\n", 2);
        assert!(!Value::Lines(a).shows_the_same(&Value::Lines(later)));
    }

    /// An opaque value shows the same as another of its version only, and
    /// is never the same as lines.
    #[test]
    fn an_opaque_value_shows_the_same_as_its_version_only() {
        let first = Opaque::first(EventNumber::new(3));
        let later = first.written_over(EventNumber::new(8));
        assert!(Value::Opaque(later.clone()).shows_the_same(&Value::Opaque(later.clone())));
        assert!(!Value::Opaque(first.clone()).shows_the_same(&Value::Opaque(later.clone())));
        assert!(!Value::Opaque(first).shows_the_same(&Value::Lines(Lines::default())));
        assert!(later.descends_from(EventNumber::new(3)));
        assert!(!Opaque::first(EventNumber::new(9)).descends_from(EventNumber::new(3)));
    }

    /// Stored under its kind's key, its history as a map of each version to
    /// the one it was written over.
    #[test]
    fn an_opaque_value_is_stored_under_its_key() {
        let value = Value::<Lines>::Opaque(
            Opaque::first(EventNumber::new(3)).written_over(EventNumber::new(8)),
        );
        let text = serde_json::to_string(&value).unwrap();
        assert_eq!(
            text,
            r#"{"opaque":{"version":8,"history":{"3":null,"8":3}}}"#
        );
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), value);
    }

    #[test]
    fn name_versions_keep_event_order() {
        let mut name = NameHistory::created(EventNumber::new(5), "a".into());
        name.advance(EventNumber::new(9), Some("b".into()), None);
        let mut older = NameHistory::created(EventNumber::new(5), "a".into());
        older.advance(EventNumber::new(7), None, None);
        let both = name.combine(&older).unwrap();
        assert_eq!(
            both.versions.keys().map(|e| e.get()).collect::<Vec<_>>(),
            [5, 7, 9]
        );
        let stored = serde_json::to_string(&both).unwrap();
        assert_eq!(serde_json::from_str::<NameHistory>(&stored).unwrap(), both);
    }

    #[test]
    fn combine_keeps_its_head_and_refuses_a_version_recorded_twice_differently() {
        let mut ours = NameHistory::created(EventNumber::new(1), "a".into());
        let mut theirs = ours.clone();
        ours.advance(EventNumber::new(5), Some("b".into()), None);
        theirs.advance(EventNumber::new(6), Some("c".into()), None);
        let combined = ours.combine(&theirs).unwrap();
        assert_eq!(combined.head, EventNumber::new(5));
        assert_eq!(
            combined
                .versions
                .keys()
                .map(|e| e.get())
                .collect::<Vec<_>>(),
            [1, 5, 6]
        );

        let mut other = NameHistory::created(EventNumber::new(1), "a".into());
        other.advance(EventNumber::new(5), Some("elsewhere".into()), None);
        assert!(matches!(ours.combine(&other), Err(Error::Format)));
    }

    #[test]
    fn a_name_is_ended_by_a_head_with_no_path_and_moved_by_a_new_head() {
        let created = NameHistory::created(EventNumber::new(1), "a".into());
        assert!(!created.is_ended().unwrap());
        assert!(created.moved_since(None));
        assert!(!created.moved_since(Some(&created)));
        let mut unlinked = created.clone();
        unlinked.advance(EventNumber::new(2), None, None);
        assert!(unlinked.is_ended().unwrap());
        assert!(unlinked.moved_since(Some(&created)));
    }
}
