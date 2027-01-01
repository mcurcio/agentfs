//! Reading, with no lock, a bare repository another program or thread is
//! writing ([`read_shared`]).

use std::path::Path;

/// How many times a read that met a replaced file is tried. Each attempt is
/// beaten only by a replacement in the moment between two system calls.
const ATTEMPTS: u32 = 20;

/// What `read` answers about the bare repository at `store`, which its owner
/// may be writing: the repository is opened with libgit2 and no lock.
///
/// The owner replaces a file (`config`, `HEAD`, a ref) whole, by a rename.
/// libgit2 takes a file's size by its name and then opens it, so a
/// replacement by a shorter file in between is a short read, which it reports
/// as a failure although both files are sound. Such a read is made again, on a
/// repository opened anew; `read` may so run more than once.
///
/// # Errors
///
/// libgit2's, from the opening or from `read`.
pub fn read_shared<T>(
    store: &Path,
    read: impl Fn(&git2::Repository) -> Result<T, git2::Error>,
) -> Result<T, git2::Error> {
    crate::init();
    let once = || read(&git2::Repository::open_bare(store)?);
    for _ in 1..ATTEMPTS {
        match once() {
            Err(e) if is_short_read(&e) => {}
            answer => return answer,
        }
    }
    once()
}

/// Whether `e` is libgit2's word for a file shorter than its size a moment
/// before. Its class says only "filesystem", so the message decides
/// (`git_futils_readbuffer_fd`); the test below fails if it changes.
fn is_short_read(e: &git2::Error) -> bool {
    e.class() == git2::ErrorClass::Filesystem && e.message().starts_with("could not read (expected")
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    /// A reader beside an owner that keeps replacing `config` by a longer and
    /// a shorter one, as a volume's forks come and go, never fails.
    /// Mutation: make the first attempt the only one → red.
    #[test]
    fn a_config_replaced_by_a_shorter_one_never_fails_a_reader() {
        crate::init();
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store.git");
        let repo = git2::Repository::init_bare(&store).unwrap();
        let object = repo.blob(b"row\n").unwrap();
        repo.reference("refs/agentfs/row", object, false, "")
            .unwrap();
        let short = std::fs::read_to_string(store.join("config")).unwrap();
        let long = format!("{short}[branch \"fork\"]\n\tremote = .\n\tmerge = refs/heads/root\n");
        let done = AtomicBool::new(false);
        let (mut reads, mut bare_failures) = (0, 0);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    for text in [&long, &short] {
                        let new = store.join("config.new");
                        std::fs::write(&new, text).unwrap();
                        std::fs::rename(&new, store.join("config")).unwrap();
                    }
                }
            });
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
            // Until the race has been met often enough to prove something.
            let outcome = loop {
                if bare_failures >= 20 || std::time::Instant::now() > deadline {
                    break Ok(());
                }
                if let Err(e) = git2::Repository::open_bare(&store) {
                    assert!(is_short_read(&e), "another failure: {e:?}");
                    bare_failures += 1;
                }
                match read_shared(&store, |repo| repo.refname_to_id("refs/agentfs/row")) {
                    Ok(read) => assert_eq!(read, object),
                    Err(e) => break Err(e),
                }
                reads += 1;
            };
            done.store(true, Ordering::Relaxed);
            outcome.unwrap();
        });
        assert!(bare_failures > 0, "the race was never met in {reads} reads");
    }

    /// Any other failure is answered at once, not tried again.
    #[test]
    fn another_failure_is_answered_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store.git");
        assert!(read_shared(&store, |_| Ok(())).is_err());
        crate::init();
        git2::Repository::init_bare(&store).unwrap();
        let runs = std::cell::Cell::new(0);
        let missing = read_shared(&store, |repo| {
            runs.set(runs.get() + 1);
            repo.refname_to_id("refs/heads/none")
        });
        assert_eq!(missing.unwrap_err().code(), git2::ErrorCode::NotFound);
        assert_eq!(runs.get(), 1);
    }
}
