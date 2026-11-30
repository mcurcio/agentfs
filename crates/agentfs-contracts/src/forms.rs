//! A tracked file's form, Rules' answer for its name: when it is recorded
//! (the trigger half) and how history keeps it (the store half); and where a
//! name's bytes are served between steps, the views' only answer
//! (docs/target-architecture/future/storage-forms.md).
//!
//! Skeleton: the bodies marked `unimplemented!` are filled by slice R1
//! (`.claude/handoff/forms-pages.md`). Database groups add `When::Points`,
//! `Keep::Pieces` and `Serving::Reported` in slice DB2, with every match.

use serde::{Deserialize, Serialize};

/// A tracked file's form: Rules' answer for its name, asked whenever a name
/// is placed and kept in the object's state. Directories and links are
/// always [`Form::LINES`]. Stored as
/// `{"when":"close","keep":"lines"}`, and skipped where it is
/// [`Form::LINES`], so today's records keep their bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Form {
    /// The trigger half: when a step records the file.
    pub when: When,
    /// The store half: how history keeps the file.
    pub keep: Keep,
}

impl Form {
    /// Every tracked file's form before database groups: recorded at its last
    /// close, kept as lines.
    pub const LINES: Self = Self {
        when: When::Close,
        keep: Keep::Lines,
    };

    /// [`Form::LINES`], for serde's `default`.
    ///
    /// Skeleton: filled by slice R1.
    pub fn lines() -> Self {
        unimplemented!("slice R1")
    }

    /// Whether this is [`Form::LINES`], for serde's `skip_serializing_if`.
    ///
    /// Skeleton: filled by slice R1.
    pub fn is_lines(&self) -> bool {
        unimplemented!("slice R1")
    }
}

/// When a tracked file is recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum When {
    /// At the last close of a write-open: every tracked file today.
    Close,
}

/// How history keeps a tracked file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Keep {
    /// A blob and a line map: merged line by line.
    Lines,
}

/// Where a name's bytes live between steps: the views route a call by it and
/// never ask Rules or see a form.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Serving {
    /// Close-to-open through the journal ([`When::Close`]).
    Journal,
    /// The tree's untracked area.
    Untracked,
}
