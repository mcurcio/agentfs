//! Keys deleted from agentfs's git-config settings, the one table both
//! engines refuse (docs/configuration.md, "Deleted keys"). A config that
//! sets one at any value refuses to open, naming the key, so nothing starts
//! or stops recording silently.

/// A key agentfs no longer has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeletedKey {
    /// Lower-cased, as libgit2 reports it.
    pub key: &'static str,
    /// What the operator does instead: one plain sentence.
    pub why: &'static str,
}

/// Every deleted key.
pub const DELETED_KEYS: &[DeletedKey] = &[DeletedKey {
    key: "agentfs.nested",
    why: "a nested repository's files are recorded like any other files; name paths in \
          info/exclude or mark them -agentfs in info/attributes to keep them out",
}];

/// The deleted key `key` names, compared as git compares a key's section
/// and name: without regard to case.
pub fn deleted(key: &str) -> Option<&'static DeletedKey> {
    DELETED_KEYS
        .iter()
        .find(|deleted| key.eq_ignore_ascii_case(deleted.key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_deleted_key_is_found_in_any_case() {
        assert_eq!(
            deleted("agentfs.nested").map(|d| d.key),
            Some("agentfs.nested")
        );
        assert_eq!(
            deleted("AGENTFS.Nested").map(|d| d.key),
            Some("agentfs.nested")
        );
        assert_eq!(deleted("agentfs.volume"), None);
    }

    #[test]
    fn every_deleted_key_is_lower_case() {
        for deleted in DELETED_KEYS {
            assert_eq!(deleted.key, deleted.key.to_ascii_lowercase());
        }
    }
}
