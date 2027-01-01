//! Which files a list of patterns names, each pattern in `.gitignore`'s
//! syntax (docs/branches.md, "Which files it shows"). One rule: a pattern
//! that matches a folder matches all it holds, and the last pattern that
//! matches decides, `!` naming what is left out. So a later pattern can
//! take back part of a folder an earlier one decided, either way, which a
//! `.gitignore` cannot do beneath an ignored folder.

use alloc::borrow::ToOwned;
use alloc::string::String;
use alloc::vec::Vec;

use bstr::ByteSlice;
use gix_ignore::glob::Pattern;
use gix_ignore::glob::pattern::Case;
use gix_ignore::glob::wildmatch;

/// Patterns that name files, in order. No pattern names every file.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FilePatterns(Vec<Pattern>);

/// A list that names no file, or a value of one that is no pattern.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PatternError {
    #[error("not a pattern: one in .gitignore's syntax, such as skills/ or !*.log")]
    NotAPattern(String),
    #[error("every pattern leaves files out (!), so none is chosen: name some first, such as *")]
    ChoosesNone(String),
}

impl PatternError {
    /// The value to fix.
    pub fn value(&self) -> &str {
        match self {
            Self::NotAPattern(value) | Self::ChoosesNone(value) => value,
        }
    }
}

impl FilePatterns {
    /// Each of `values` is one pattern.
    ///
    /// # Errors
    ///
    /// [`PatternError`]: a value that is empty, a comment or more than one
    /// line; a list of `!` patterns alone.
    pub fn parse(values: &[String]) -> Result<Self, PatternError> {
        let mut patterns = Vec::with_capacity(values.len());
        for value in values {
            let refused = || PatternError::NotAPattern(value.to_owned());
            if value.contains(['\n', '\r', '\0']) {
                return Err(refused());
            }
            let (pattern, ..) = gix_ignore::parse(value.as_bytes(), false)
                .next()
                .filter(|(pattern, ..)| !pattern.text.is_empty())
                .ok_or_else(refused)?;
            patterns.push(pattern);
        }
        match values.last() {
            Some(last) if patterns.iter().all(Pattern::is_negative) => {
                Err(PatternError::ChoosesNone(last.to_owned()))
            }
            _ => Ok(Self(patterns)),
        }
    }

    /// Whether the file at `path`, a tree path (`a/b`), is named.
    pub fn choose(&self, path: &str) -> bool {
        if self.0.is_empty() {
            return true;
        }
        self.0
            .iter()
            .rev()
            .find(|pattern| matches(pattern, path))
            .is_some_and(|pattern| !pattern.is_negative())
    }
}

/// Whether `pattern` matches the file at `path` or a folder above it.
fn matches(pattern: &Pattern, path: &str) -> bool {
    let ends = path.match_indices('/').map(|(at, _)| (at, true));
    ends.chain([(path.len(), false)]).any(|(end, is_dir)| {
        let at = &path.as_bytes()[..end];
        pattern.matches_repo_relative_path(
            at.as_bstr(),
            at.rfind_byte(b'/').map(|slash| slash + 1),
            Some(is_dir),
            Case::Sensitive,
            wildmatch::Mode::NO_MATCH_SLASH_LITERAL,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn patterns(values: &[&str]) -> Result<FilePatterns, PatternError> {
        let values: Vec<String> = values.iter().map(|&v| v.to_owned()).collect();
        FilePatterns::parse(&values)
    }

    /// Mutations: the first match decides → `skills/.hub/x` is chosen; a
    /// folder's match reaches its own entries alone → `skills/a/b` is not.
    #[test]
    fn the_last_match_decides_for_all_a_folder_holds() {
        let chosen = |values: &[&str], path: &str| patterns(values).unwrap().choose(path);
        assert!(chosen(&[], "any/file"));
        let all_but = ["*", "!logs/", "!*.db", "logs/keep"];
        for (path, want) in [
            ("a", true),
            ("d/a", true),
            ("logs/a", false),
            ("d/logs/b/c", false),
            ("logs", true),
            ("d/x.db", false),
            ("logs/keep", true),
            ("d/logs/keep", false),
        ] {
            assert_eq!(chosen(&all_but, path), want, "{path}");
        }
        let some = ["/app.yaml", "skills/", "!skills/.hub/", "*.md"];
        for (path, want) in [
            ("app.yaml", true),
            ("d/app.yaml", false),
            ("skills/a/b", true),
            ("skills/.hub/x", false),
            ("skills/.hub/x.md", true),
            ("Skills/a", false),
            ("other", false),
        ] {
            assert_eq!(chosen(&some, path), want, "{path}");
        }
        assert!(chosen(&["\\!odd", "\\#odd"], "!odd"));
        assert!(chosen(&["\\!odd", "\\#odd"], "#odd"));
    }

    #[test]
    fn a_value_that_names_nothing_is_refused_by_name() {
        for bad in ["", "# all", "!", "a\nb", " "] {
            let refused = patterns(&["*", bad]).unwrap_err();
            assert_eq!(refused, PatternError::NotAPattern(bad.to_owned()));
        }
        let none = patterns(&["!a", "!b"]).unwrap_err();
        assert_eq!(none.value(), "!b");
    }
}
