//! Opening a bare repository another program or thread may be writing
//! ([`open_shared`]).

use std::path::Path;

use git2::{Error, ErrorClass, Repository};

/// How many times the opening is tried. Each attempt is beaten only by a
/// replacement in the moment between two system calls.
const ATTEMPTS: u32 = 20;

/// The bare repository at `store`, opened with libgit2 and no lock while its
/// owner may be writing it.
///
/// The owner replaces `config` whole, by a rename, as its forks come and go.
/// libgit2 takes a file's size by its name and then opens it, so a
/// replacement in between is read at the old one's size: a shorter file as a
/// failed read, a longer one cut off, which may not parse. Both files are
/// sound, so the opening is made again. A cut that does parse is taken: it
/// lacks only branch sections, which agentfs never reads through libgit2.
/// Refs keep one length, and objects are never replaced.
///
/// # Errors
///
/// libgit2's. A `config` that is really damaged fails every attempt.
pub fn open_shared(store: &Path) -> Result<Repository, Error> {
    crate::init();
    for _ in 1..ATTEMPTS {
        match Repository::open_bare(store) {
            Err(e) if may_be_replaced(&e) => {}
            answer => return answer,
        }
    }
    Repository::open_bare(store)
}

/// Whether `e` is what a file replaced under the read leaves: a short read
/// (`git_futils_readbuffer_fd`, whose class is only "filesystem", so its
/// message decides), or a `config` that does not parse.
fn may_be_replaced(e: &Error) -> bool {
    match e.class() {
        ErrorClass::Filesystem => e.message().starts_with("could not read (expected"),
        ErrorClass::Config => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use super::*;

    fn section(branch: &str) -> String {
        format!("[branch \"{branch}\"]\n\tremote = .\n\tmerge = refs/heads/root\n")
    }

    /// A reader beside an owner that keeps replacing `config`, as a volume's
    /// forks come and go, never fails, until the race has been met both ways:
    /// a shorter file, and a longer one cut inside a section's header.
    /// Mutations: make the first attempt the only one, or drop either class
    /// → red.
    #[test]
    fn a_config_replaced_under_the_opening_never_fails_a_reader() {
        crate::init();
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store.git");
        let repo = Repository::init_bare(&store).unwrap();
        let object = repo.blob(b"row\n").unwrap();
        repo.reference("refs/agentfs/row", object, false, "")
            .unwrap();
        let base = std::fs::read_to_string(store.join("config")).unwrap();
        let short = format!("{base}{}", section("fork-10"));
        // At the short one's size, this ends one byte into the last header.
        let long = format!("{base}{}{}", section("fork-1"), section("fork-10"));
        let done = AtomicBool::new(false);
        let (mut shorter, mut cut) = (0, 0);
        let outcome = std::thread::scope(|scope| {
            scope.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    for text in [&long, &short] {
                        let new = store.join("config.new");
                        std::fs::write(&new, text).unwrap();
                        std::fs::rename(&new, store.join("config")).unwrap();
                    }
                }
            });
            let deadline = Instant::now() + Duration::from_secs(60);
            let mut outcome = Ok(());
            while outcome.is_ok() && (shorter < 20 || cut < 20) && Instant::now() < deadline {
                match Repository::open_bare(&store) {
                    Ok(_) => {}
                    Err(e) if e.class() == ErrorClass::Config => cut += 1,
                    Err(e) if may_be_replaced(&e) => shorter += 1,
                    Err(e) => outcome = Err(format!("a failure of another kind: {e:?}")),
                }
                let read = open_shared(&store).and_then(|r| r.refname_to_id("refs/agentfs/row"));
                if read.as_ref() != Ok(&object) {
                    outcome = Err(format!("the reader failed: {read:?}"));
                }
            }
            done.store(true, Ordering::Relaxed);
            outcome
        });
        outcome.unwrap();
        assert!(
            shorter > 0 && cut > 0,
            "not met both ways: {shorter}, {cut}"
        );
    }

    /// A `config` that is really damaged, and a missing store, still fail.
    #[test]
    fn a_damaged_config_and_a_missing_store_still_fail() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store.git");
        assert!(open_shared(&store).is_err());
        Repository::init_bare(&store).unwrap();
        std::fs::write(store.join("config"), "[core").unwrap();
        let e = open_shared(&store).err().unwrap();
        assert_eq!(e.class(), ErrorClass::Config);
    }
}
