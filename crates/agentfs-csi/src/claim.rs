//! A claim's settings (docs/csi.md, "Claim settings"): what a volume
//! records, set by three annotations on its PersistentVolumeClaim under
//! [`ANNOTATION_PREFIX`]. CreateVolume writes them into the PV's volume
//! context; each NodePublish reads the claim again, and an annotation it
//! carries then wins over the context ([`ClaimSettings::with_annotations`]),
//! so an edit takes effect at the pod's next start.
//!
//! | Annotation | Context key | Meaning |
//! |---|---|---|
//! | `agentfs.mcurcio.github.io/exclude` | `exclude` | gitignore lines: `info/exclude` |
//! | `agentfs.mcurcio.github.io/attributes` | `attributes` | gitattributes lines, after the SQLite lines: `info/attributes` |
//! | `agentfs.mcurcio.github.io/sqlite` | `sqlite` | `"true"` (default): the SQLite lines ([`SQLITE_GROUP_ATTRIBUTES`]) first; `"false"`: those names left out (`-agentfs`) |
//!
//! A fourth, `agentfs.mcurcio.github.io/live-patches` ([`live_patches`]),
//! sets no recording: CreateVolume writes it into the volume's
//! repositories on the chart's git server, once, and into the volume context's
//! optional key [`LIVE_PATCHES`], from which each host start writes
//! `agentfs.livePatches` into the volume's own settings.
//!
//! None of them is git-config: nothing in a claim names a remote, a login
//! or a limit. Where history goes is the class's alone (the StorageClass's
//! `homeRemote`, `mirrors` and `patchRemote`, from the remote objects:
//! [`crate::remotes`]).

use std::collections::{BTreeMap, HashMap};

use agentfs_rules::{RuleSet, RuleTexts, RulesError, SQLITE_GROUP_ATTRIBUTES};
use serde::{Deserialize, Serialize};

/// The prefix of the driver's claim annotations.
pub const ANNOTATION_PREFIX: &str = "agentfs.mcurcio.github.io/";
/// The claim's gitignore lines.
pub const EXCLUDE_ANNOTATION: &str = "agentfs.mcurcio.github.io/exclude";
/// The claim's gitattributes lines.
pub const ATTRIBUTES_ANNOTATION: &str = "agentfs.mcurcio.github.io/attributes";
/// The SQLite switch.
pub const SQLITE_ANNOTATION: &str = "agentfs.mcurcio.github.io/sqlite";
/// The live patches switch: not a recording setting, so not in
/// [`ClaimSettings`]; CreateVolume writes it into the volume's
/// repositories on the chart's git server and the volume context
/// ([`live_patches`]).
pub const LIVE_PATCHES_ANNOTATION: &str = "agentfs.mcurcio.github.io/live-patches";

/// The volume context's keys beside `identity`.
pub const MIRRORS: &str = "mirrors";
/// The volume context's optional key: `"true"` when the claim asks for live
/// patches ([`live_patches`]); absent otherwise.
pub const LIVE_PATCHES: &str = "livePatches";
pub const PATCH_REMOTE: &str = "patchRemote";
pub const EXCLUDE: &str = "exclude";
pub const ATTRIBUTES: &str = "attributes";
pub const SQLITE: &str = "sqlite";

/// The CSI spec's limit on a volume context map ("Size Limits"): the sum of
/// every key's and value's bytes.
pub const CONTEXT_LIMIT: usize = 4096;

/// The runbook that changes a volume's settings: a rebind to a static PV.
pub const REBIND_RUNBOOK: &str = "docs/runbooks/moving.md";

/// Where a claim's settings were read from, for messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// The claim's annotations, at CreateVolume and at each NodePublish.
    Annotations,
    /// A volume context (a static PV's, or one CreateVolume wrote).
    Context,
}

impl Source {
    fn attributes(self) -> &'static str {
        match self {
            Self::Annotations => ATTRIBUTES_ANNOTATION,
            Self::Context => ATTRIBUTES,
        }
    }

    fn what(self) -> &'static str {
        match self {
            Self::Annotations => "the claim's annotation",
            Self::Context => "the volume attribute",
        }
    }
}

/// Why a claim's settings, or a context's, are refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ClaimError {
    /// A rule the Rules domain refuses; its line counts lines of the
    /// claim's own text.
    #[error("{what} {annotation}: {error}")]
    Rules {
        what: &'static str,
        annotation: &'static str,
        error: RulesError,
    },
    #[error("{annotation} {value:?}: expected \"true\" or \"false\"")]
    BadSwitch {
        annotation: &'static str,
        value: String,
    },
    #[error(
        "the volume context is {bytes} bytes, over the CSI spec's limit of {CONTEXT_LIMIT} bytes \
         for all its keys and values: shorten the claim's {EXCLUDE_ANNOTATION} and \
         {ATTRIBUTES_ANNOTATION}"
    )]
    TooLarge { bytes: usize },
    #[error(
        "a fork claim records with its source's rules (claim {of}): remove its \
         {ANNOTATION_PREFIX}* annotations"
    )]
    OnForkClaim { of: String },
    #[error(
        "the volume attribute {key:?} is missing: a static PV carries every key (identity, \
         mirrors, patchRemote, exclude, attributes, sqlite), an empty one included \
         ({REBIND_RUNBOOK})"
    )]
    MissingKey { key: &'static str },
    #[error(
        "unknown claim annotation {key:?} (known: {EXCLUDE_ANNOTATION}, {ATTRIBUTES_ANNOTATION}, \
         {SQLITE_ANNOTATION}, {LIVE_PATCHES_ANNOTATION})"
    )]
    UnknownAnnotation { key: String },
}

/// What a claim sets: its rule texts and the SQLite switch. In a claim
/// record (`csi.json`) as written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaimSettings {
    /// gitignore lines, the claim's own.
    pub exclude: String,
    /// gitattributes lines, the claim's own (never composed).
    pub attributes: String,
    /// Whether the SQLite lines come first; else those names are left out.
    pub sqlite: bool,
}

impl Default for ClaimSettings {
    /// No annotations: everything recorded, SQLite files as database
    /// groups.
    fn default() -> Self {
        Self {
            exclude: String::new(),
            attributes: String::new(),
            sqlite: true,
        }
    }
}

/// The `sqlite` switch's text.
pub fn parse_switch(value: &str) -> Result<bool, ClaimError> {
    switch(SQLITE_ANNOTATION, value)
}

/// A switch annotation's text: `"true"` or `"false"`.
fn switch(annotation: &'static str, value: &str) -> Result<bool, ClaimError> {
    match value {
        "true" => Ok(true),
        "false" => Ok(false),
        other => Err(ClaimError::BadSwitch {
            annotation,
            value: other.to_owned(),
        }),
    }
}

/// Whether a claim asks for live patches ([`LIVE_PATCHES_ANNOTATION`],
/// default `"false"`; docs/patches.md, "Live patches"): its volume's
/// producer logins on the chart's git server may push a patch that lands
/// while the volume is served.
///
/// # Errors
///
/// [`ClaimError::BadSwitch`].
pub fn live_patches(annotations: &BTreeMap<String, String>) -> Result<bool, ClaimError> {
    annotations
        .get(LIVE_PATCHES_ANNOTATION)
        .map_or(Ok(false), |value| switch(LIVE_PATCHES_ANNOTATION, value))
}

/// The volume context's `livePatches` text: `"true"` or `"false"`.
///
/// # Errors
///
/// [`ClaimError::BadSwitch`].
pub fn parse_live_switch(value: &str) -> Result<bool, ClaimError> {
    switch(LIVE_PATCHES_ANNOTATION, value)
}

impl ClaimSettings {
    /// From a claim's annotations: only keys under [`ANNOTATION_PREFIX`]
    /// are read, and an unknown one is refused. Checked ([`Self::check`]).
    ///
    /// # Errors
    ///
    /// [`ClaimError::UnknownAnnotation`], [`ClaimError::BadSwitch`],
    /// [`ClaimError::Rules`].
    pub fn from_annotations(annotations: &BTreeMap<String, String>) -> Result<Self, ClaimError> {
        Self::default().with_annotations(annotations)
    }

    /// These settings with each annotation the claim carries in place of
    /// its own value: one the claim does not carry changes nothing, so a
    /// static PV's rules hold for a claim that names none. Only keys under
    /// [`ANNOTATION_PREFIX`] are read, and an unknown one is refused.
    /// Checked ([`Self::check`]).
    ///
    /// # Errors
    ///
    /// As [`Self::from_annotations`].
    pub fn with_annotations(
        &self,
        annotations: &BTreeMap<String, String>,
    ) -> Result<Self, ClaimError> {
        let mut settings = self.clone();
        for (key, value) in annotations {
            match key.as_str() {
                EXCLUDE_ANNOTATION => settings.exclude = value.clone(),
                ATTRIBUTES_ANNOTATION => settings.attributes = value.clone(),
                SQLITE_ANNOTATION => settings.sqlite = parse_switch(value)?,
                LIVE_PATCHES_ANNOTATION => {}
                k if k.starts_with(ANNOTATION_PREFIX) => {
                    return Err(ClaimError::UnknownAnnotation { key: k.to_owned() });
                }
                _ => {}
            }
        }
        settings.check(Source::Annotations)?;
        Ok(settings)
    }

    /// Whether any of the driver's annotations is set.
    pub fn has_annotations(annotations: &BTreeMap<String, String>) -> bool {
        annotations.keys().any(|k| k.starts_with(ANNOTATION_PREFIX))
    }

    /// The claim's texts checked by the Rules domain as a volume reads
    /// them, the claim's own attributes alone, so a line number counts
    /// lines of the claim's text.
    ///
    /// # Errors
    ///
    /// [`ClaimError::Rules`], naming the annotation (or context key).
    pub fn check(&self, source: Source) -> Result<(), ClaimError> {
        // The exclude text is gitignore: nothing in it is refused.
        RuleSet::build(&RuleTexts {
            exclude: self.exclude.as_bytes().to_vec(),
            attributes: self.attributes.as_bytes().to_vec(),
        })
        .map(|_| ())
        .map_err(|error| ClaimError::Rules {
            what: source.what(),
            annotation: source.attributes(),
            error,
        })
    }

    /// `info/exclude`: the claim's lines.
    pub fn exclude_file(&self) -> String {
        self.exclude.clone()
    }

    /// `info/attributes`: the SQLite lines, or with the switch off a
    /// `-agentfs` line for each of their patterns, then the claim's own
    /// lines, so a claim's line wins attribute by attribute.
    pub fn attributes_file(&self) -> String {
        let mut text = if self.sqlite {
            SQLITE_GROUP_ATTRIBUTES.to_owned()
        } else {
            SQLITE_GROUP_ATTRIBUTES
                .lines()
                .filter_map(|line| line.split_whitespace().next())
                .map(|pattern| format!("{pattern} -agentfs\n"))
                .collect()
        };
        if !self.attributes.is_empty() {
            if !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&self.attributes);
            if !text.ends_with('\n') {
                text.push('\n');
            }
        }
        text
    }
}

/// The bytes of a volume context: every key and value.
pub fn context_size(context: &HashMap<String, String>) -> usize {
    context.iter().map(|(k, v)| k.len() + v.len()).sum()
}

/// [`ClaimError::TooLarge`] for a context over [`CONTEXT_LIMIT`].
///
/// # Errors
///
/// [`ClaimError::TooLarge`].
pub fn check_size(context: &HashMap<String, String>) -> Result<(), ClaimError> {
    let bytes = context_size(context);
    if bytes > CONTEXT_LIMIT {
        return Err(ClaimError::TooLarge { bytes });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentfs_rules::{NewKind, PathFacts, Placement, Untracked};

    fn annotations(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    fn rules(settings: &ClaimSettings) -> RuleSet {
        RuleSet::build(&RuleTexts {
            exclude: settings.exclude_file().into_bytes(),
            attributes: settings.attributes_file().into_bytes(),
        })
        .unwrap()
    }

    fn place(rules: &RuleSet, path: &str) -> Placement {
        rules.place(path, NewKind::File, PathFacts::default())
    }

    #[test]
    fn no_annotations_records_everything_with_sqlite_groups() {
        let s = ClaimSettings::from_annotations(&BTreeMap::new()).unwrap();
        assert_eq!(s, ClaimSettings::default());
        assert!(s.sqlite);
        assert_eq!(s.attributes_file(), SQLITE_GROUP_ATTRIBUTES);
        assert_eq!(s.exclude_file(), "");
    }

    #[test]
    fn other_prefixes_are_ignored_and_an_unknown_key_refused() {
        let s = ClaimSettings::from_annotations(&annotations(&[
            ("example.com/note", "x"),
            ("volume.kubernetes.io/selected-node", "n"),
            (EXCLUDE_ANNOTATION, "*.log\n"),
        ]))
        .unwrap();
        assert_eq!(s.exclude, "*.log\n");
        let e = ClaimSettings::from_annotations(&annotations(&[(
            "agentfs.mcurcio.github.io/exlcude",
            "x",
        )]))
        .unwrap_err();
        assert!(matches!(e, ClaimError::UnknownAnnotation { .. }));
        assert!(e.to_string().contains("exlcude"), "{e}");
    }

    #[test]
    fn the_switch_is_true_or_false() {
        for (value, on) in [("true", true), ("false", false)] {
            let s = ClaimSettings::from_annotations(&annotations(&[(SQLITE_ANNOTATION, value)]))
                .unwrap();
            assert_eq!(s.sqlite, on);
        }
        for value in ["yes", "True", ""] {
            let e = ClaimSettings::from_annotations(&annotations(&[(SQLITE_ANNOTATION, value)]))
                .unwrap_err();
            assert_eq!(
                e,
                ClaimError::BadSwitch {
                    annotation: SQLITE_ANNOTATION,
                    value: value.into()
                }
            );
        }
    }

    #[test]
    fn live_patches_are_a_switch_beside_the_settings() {
        assert!(!live_patches(&BTreeMap::new()).unwrap());
        let on = annotations(&[(LIVE_PATCHES_ANNOTATION, "true")]);
        assert!(live_patches(&on).unwrap());
        assert_eq!(
            ClaimSettings::from_annotations(&on).unwrap(),
            ClaimSettings::default()
        );
        assert_eq!(
            live_patches(&annotations(&[(LIVE_PATCHES_ANNOTATION, "yes")])).unwrap_err(),
            ClaimError::BadSwitch {
                annotation: LIVE_PATCHES_ANNOTATION,
                value: "yes".into()
            }
        );
    }

    #[test]
    fn a_bad_rule_names_the_annotation_and_its_own_line() {
        let e = ClaimSettings::from_annotations(&annotations(&[(
            ATTRIBUTES_ANNOTATION,
            "secrets/** -agentfs\nx.bin agentfs.lfs=1\n",
        )]))
        .unwrap_err();
        let text = e.to_string();
        assert!(text.contains(ATTRIBUTES_ANNOTATION), "{text}");
        assert!(
            text.contains("line 2"),
            "the claim's line, not the composed file's: {text}"
        );
        // As a static PV's context key.
        let s = ClaimSettings {
            attributes: "x agentfs.lfs=1".into(),
            ..ClaimSettings::default()
        };
        let text = s.check(Source::Context).unwrap_err().to_string();
        assert!(text.contains("volume attribute attributes"), "{text}");
        assert!(text.contains("line 1"), "{text}");
    }

    #[test]
    fn the_sqlite_lines_come_first_and_a_claims_line_wins() {
        let s = ClaimSettings {
            attributes: "x.db -agentfs".into(),
            ..ClaimSettings::default()
        };
        let file = s.attributes_file();
        assert!(file.starts_with(SQLITE_GROUP_ATTRIBUTES), "{file}");
        assert!(file.ends_with("x.db -agentfs\n"), "{file}");
        let r = rules(&s);
        assert_eq!(
            place(&r, "x.db"),
            Placement::Untracked(Untracked::NeverRecord)
        );
        assert!(matches!(place(&r, "y.db"), Placement::Tracked(_)));
    }

    #[test]
    fn the_switch_off_leaves_the_databases_out() {
        let s = ClaimSettings {
            sqlite: false,
            attributes: "notes/** binary\n".into(),
            ..ClaimSettings::default()
        };
        let file = s.attributes_file();
        assert_eq!(file.lines().count(), 7, "{file}");
        assert!(
            file.starts_with("*.db -agentfs\n*.db-* -agentfs\n"),
            "{file}"
        );
        let r = rules(&s);
        for path in ["state.db", "state.db-wal", "a.sqlite3"] {
            assert_eq!(
                place(&r, path),
                Placement::Untracked(Untracked::NeverRecord),
                "{path}"
            );
        }
        assert!(matches!(place(&r, "notes.txt"), Placement::Tracked(_)));
    }

    #[test]
    fn an_excluded_name_stays_untracked() {
        let s = ClaimSettings::from_annotations(&annotations(&[(EXCLUDE_ANNOTATION, "*.log")]))
            .unwrap();
        let r = rules(&s);
        assert!(matches!(place(&r, "app.log"), Placement::Untracked(_)));
        assert!(matches!(place(&r, "state.db"), Placement::Tracked(_)));
    }

    #[test]
    fn the_context_limit_is_4_kib() {
        let at = |n: usize| HashMap::from([("k".to_owned(), "v".repeat(n - 1))]);
        assert_eq!(context_size(&at(CONTEXT_LIMIT)), CONTEXT_LIMIT);
        assert!(check_size(&at(CONTEXT_LIMIT)).is_ok());
        let e = check_size(&at(CONTEXT_LIMIT + 1)).unwrap_err();
        assert_eq!(
            e,
            ClaimError::TooLarge {
                bytes: CONTEXT_LIMIT + 1
            }
        );
        assert!(e.to_string().contains("4096"), "{e}");
    }
}
