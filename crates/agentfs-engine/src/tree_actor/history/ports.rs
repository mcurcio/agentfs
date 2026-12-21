//! The engine's side of the storage forms' ports (docs/library/forms.md): a
//! store derives, lays out, reads back and checks out a file only through
//! these. The alignment's diff writes both images to the state area's
//! `align/` and runs git's histogram diff there; a layout feeds the batch's
//! packer; a commit is read back through Git; a checkout writes the views'
//! private files. This is the one engine module that names the line maps'
//! alignment and versions: every other reaches them through `Stores`.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::Write as _;
use std::ops::Range;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::Arc;

use agentfs_contracts::TreeId;
use agentfs_forms::ports::{
    BlobId, Checkout, Commit, Differ, Entries, Folder, Place, PortError, PortResult,
};
use agentfs_lines::{Hunk, Image, histogram_files_with};
use git2::Oid;

use super::feed::Edit;
use super::format::{self, BlobRef, CheckedOut};
use crate::tree_actor::Error;
use crate::tree_actor::tree::TreeFile;
use crate::tree_git::TreeGit;

/// The histogram diffs each state area's [`AlignDiffer`]s ran in this
/// process: the tests' count of alignments, one volume's alone whatever
/// else runs beside it.
#[cfg(any(test, feature = "test-util"))]
static ALIGNMENTS: std::sync::Mutex<BTreeMap<std::path::PathBuf, u64>> =
    std::sync::Mutex::new(BTreeMap::new());

/// The histogram diffs this process has run for the line alignments of the
/// volume whose state area is `root`.
#[cfg(any(test, feature = "test-util"))]
pub(in crate::tree_actor) fn alignments(root: &Path) -> u64 {
    ALIGNMENTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(root)
        .copied()
        .unwrap_or(0)
}

/// Git's histogram diff of two images, through files in the state area's
/// `align/` (never memory or `/tmp`), removed after. `git diff` starts as
/// every git of `repo` does ([`TreeGit::start`]): it holds the volume's
/// lease, and the end of the lease's children ends it.
pub(in crate::tree_actor) struct AlignDiffer<'a> {
    root: &'a Path,
    repo: &'a TreeGit,
}

impl<'a> AlignDiffer<'a> {
    /// A diff in `root`'s `align/`, its child started by `repo`.
    pub(in crate::tree_actor) fn new(root: &'a Path, repo: &'a TreeGit) -> Self {
        Self { root, repo }
    }
}

/// `image`'s bytes into `path`, read a buffer at a time.
fn write_image(path: &Path, image: &dyn Image) -> std::io::Result<()> {
    let mut file = std::io::BufWriter::new(std::fs::File::create(path)?);
    let mut buf = vec![0; 64 << 10];
    let mut at = 0;
    while at < image.len() {
        let n = image.read_at(&mut buf, at)?;
        if n == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        file.write_all(&buf[..n])?;
        at += n as u64;
    }
    file.flush()
}

impl Differ for AlignDiffer<'_> {
    fn histogram(
        &mut self,
        old: &dyn Image,
        new: &dyn Image,
    ) -> Result<Vec<Hunk>, agentfs_lines::Error> {
        #[cfg(any(test, feature = "test-util"))]
        {
            *ALIGNMENTS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .entry(self.root.to_owned())
                .or_default() += 1;
        }
        let dir = self.root.join("align");
        std::fs::create_dir_all(&dir)?;
        let (a, b) = (dir.join("old"), dir.join("new"));
        let diffed = (|| {
            write_image(&a, old)?;
            write_image(&b, new)?;
            histogram_files_with(&a, &b, |cmd| self.repo.start(cmd))
        })();
        let _ = std::fs::remove_file(&a);
        let _ = std::fs::remove_file(&b);
        diffed
    }
}

/// An entry's path in a commit: under its folder's two fan-out levels of
/// the name, then `within` below it.
/// `range` of `image`, read whole.
fn read_range(image: &dyn Image, range: Range<u64>) -> crate::tree_actor::Result<Vec<u8>> {
    if range.start > range.end || range.end > image.len() {
        return Err(Error::Format);
    }
    let n = usize::try_from(range.end - range.start).map_err(|_| Error::TooLarge)?;
    let mut bytes = vec![0; n];
    let mut done = 0;
    while done < n {
        let read = image.read_at(&mut bytes[done..], range.start + done as u64)?;
        if read == 0 {
            return Err(Error::Format);
        }
        done += read;
    }
    Ok(bytes)
}

fn place_path(at: Place<'_>) -> String {
    let path = format::entry_path(at.folder.name(), at.name);
    match at.within {
        Some(within) => format!("{path}/{within}"),
        None => path,
    }
}

/// The batch's blob of a file's bytes: fed once, or named where stored.
/// What a layout feeds as a blob: a file's whole bytes, or a part of them
/// a store writes as a blob of its own (a piece).
pub(in crate::tree_actor) enum BlobOf<'a> {
    File(&'a Arc<TreeFile>),
    Bytes(&'a [u8]),
}

type FeedBlob<'a> = &'a mut dyn FnMut(BlobOf<'_>) -> crate::tree_actor::Result<BlobRef>;

/// One file's entries being laid out as edits of its commit: its bytes fed
/// to the batch's packer once (or named where already stored), in the git
/// mode of its metadata. A removal's lays out nothing but deletions.
pub(in crate::tree_actor) struct FeedEntries<'a> {
    file: Option<(&'a Arc<TreeFile>, u32, FeedBlob<'a>)>,
    edits: &'a mut Vec<Edit>,
    /// The blobs this layout handed out, by their token.
    blobs: Vec<(BlobRef, u32)>,
}

impl<'a> FeedEntries<'a> {
    /// `file`'s layout into `edits`, in git mode `mode`, its blob from
    /// `blob`.
    pub(in crate::tree_actor) fn new(
        file: &'a Arc<TreeFile>,
        mode: u32,
        edits: &'a mut Vec<Edit>,
        blob: FeedBlob<'a>,
    ) -> Self {
        Self {
            file: Some((file, mode, blob)),
            edits,
            blobs: Vec::new(),
        }
    }

    /// A removed name's deletions into `edits`.
    pub(in crate::tree_actor) fn new_removing(edits: &'a mut Vec<Edit>) -> Self {
        Self {
            file: None,
            edits,
            blobs: Vec::new(),
        }
    }

    fn edit(&mut self, at: Place<'_>, (blob, mode): (BlobRef, u32)) {
        let path = place_path(at);
        self.edits.push(match blob {
            BlobRef::Stored(oid) => Edit::Stored { path, oid, mode },
            BlobRef::Mark(mark) => Edit::Blob { path, mark, mode },
        });
    }
}

impl Entries for FeedEntries<'_> {
    /// The file's whole bytes, the image a store lays out being the file's
    /// own (`lay_out`'s `after`): its one blob. A part of them (a piece) is
    /// read and fed as a blob of its own.
    fn put_image(
        &mut self,
        at: Place<'_>,
        image: &dyn Image,
        range: Range<u64>,
    ) -> PortResult<BlobId> {
        let Some((file, mode, blob)) = &mut self.file else {
            return Err(PortError::new(Error::Format));
        };
        // Laid out bytes are not held: their map reads as zeros. A blob of
        // them would record zeros for the file, silently.
        if file.bytes.is_laid() {
            return Err(PortError::new(Error::Format));
        }
        let len = file.bytes.len();
        let fed = if range == (0..len) && image.len() == len {
            blob(BlobOf::File(file))
        } else {
            read_range(image, range).and_then(|bytes| blob(BlobOf::Bytes(&bytes)))
        };
        let laid = (fed.map_err(PortError::new)?, *mode);
        self.edit(at, laid);
        self.blobs.push(laid);
        Ok(BlobId::new(self.blobs.len() as u64 - 1))
    }

    fn put_blob(&mut self, at: Place<'_>, id: BlobId) {
        if let Some(blob) = usize::try_from(id.get())
            .ok()
            .and_then(|i| self.blobs.get(i))
            .copied()
        {
            self.edit(at, blob);
        }
    }

    fn delete(&mut self, at: Place<'_>) {
        self.edits.push(Edit::Delete {
            path: place_path(at),
        });
    }

    /// Resolved against the commit's first parent before the feed.
    fn carry(&mut self, at: Place<'_>) {
        self.edits.push(Edit::Carry {
            path: place_path(at),
        });
    }
}

/// A blob read through Git, shared by every reader of the same object.
struct Shared(Arc<dyn Image + Send + Sync>);

impl Image for Shared {
    fn len(&self) -> u64 {
        self.0.len()
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
        self.0.read_at(buf, offset)
    }
}

/// A commit read back through Git: each blob read once by its id, however
/// many places name it.
/// The blobs read through [`GitCommit`]s, each read once by its id however
/// many commits and files hold it.
#[derive(Default)]
pub(in crate::tree_actor) struct Blobs(RefCell<BTreeMap<Oid, Arc<dyn Image + Send + Sync>>>);

pub(in crate::tree_actor) struct GitCommit<'a> {
    repo: &'a TreeGit,
    tree: Oid,
    images: &'a Blobs,
}

impl<'a> GitCommit<'a> {
    /// `commit` of `repo`, its blobs read once into `images`.
    ///
    /// # Errors
    ///
    /// The commit's read.
    pub(in crate::tree_actor) fn new(
        repo: &'a TreeGit,
        commit: Oid,
        images: &'a Blobs,
    ) -> crate::tree_actor::Result<Self> {
        Ok(Self {
            repo,
            tree: repo.read_commit(commit)?.tree,
            images,
        })
    }

    fn read(
        &self,
        at: Place<'_>,
    ) -> crate::tree_actor::Result<Option<Box<dyn Image + Send + Sync>>> {
        let Some(oid) = format::lookup(self.repo, self.tree, &place_path(at))? else {
            return Ok(None);
        };
        if let Some(image) = self.images.0.borrow().get(&oid) {
            return Ok(Some(Box::new(Shared(Arc::clone(image)))));
        }
        let image: Arc<dyn Image + Send + Sync> =
            Arc::from(super::take::blob_image(self.repo, oid)?);
        self.images.0.borrow_mut().insert(oid, Arc::clone(&image));
        Ok(Some(Box::new(Shared(image))))
    }
}

impl Commit for GitCommit<'_> {
    fn blob(&self, at: Place<'_>) -> PortResult<Option<Box<dyn Image + Send + Sync>>> {
        self.read(at).map_err(PortError::new)
    }
}

/// One file of a commit read back with its `files/` (or keyed) blob already
/// known from a walk: a store's read of that entry names the blob with no
/// lookup, and any other entry it reads (a member's pieces) is looked up in
/// the commit as [`GitCommit`] does. Nothing is cached past the file.
pub(in crate::tree_actor) struct KnownFile<'a> {
    commit: GitCommit<'a>,
    name: &'a str,
    blob: Option<Oid>,
}

impl<'a> KnownFile<'a> {
    /// File `name` of `commit` (its tree `tree`), its bytes' blob `blob` where known.
    pub(in crate::tree_actor) fn new(
        repo: &'a TreeGit,
        tree: Oid,
        images: &'a Blobs,
        name: &'a str,
        blob: Option<Oid>,
    ) -> Self {
        Self {
            commit: GitCommit { repo, tree, images },
            name,
            blob,
        }
    }
}

impl Commit for KnownFile<'_> {
    fn blob(&self, at: Place<'_>) -> PortResult<Option<Box<dyn Image + Send + Sync>>> {
        match self.blob {
            Some(oid)
                if at.folder == Folder::Files && at.name == self.name && at.within.is_none() =>
            {
                super::take::blob_image(self.commit.repo, oid)
                    .map(Some)
                    .map_err(PortError::new)
            }
            _ => self.commit.blob(at),
        }
    }
}

/// A tree's private checkout under the state area's `trees/<tree>/`, which
/// the views read: made `head`'s, rewriting only what differs from
/// `previous`, what it holds now.
pub(in crate::tree_actor) struct PrivateCheckout<'a> {
    repo: &'a TreeGit,
    root: &'a Path,
    tree: TreeId,
    head: Oid,
    previous: Option<CheckedOut>,
    /// What the checkout holds once written.
    files: Option<CheckedOut>,
}

impl<'a> PrivateCheckout<'a> {
    pub(in crate::tree_actor) fn new(
        repo: &'a TreeGit,
        root: &'a Path,
        tree: TreeId,
        head: Oid,
        previous: Option<CheckedOut>,
    ) -> Self {
        Self {
            repo,
            root,
            tree,
            head,
            previous,
            files: None,
        }
    }

    /// What the checkout holds: the one written, else the one it held.
    pub(in crate::tree_actor) fn files(&self) -> crate::tree_actor::Result<CheckedOut> {
        self.files
            .or(self.previous)
            .map_or_else(|| format::checked_out(self.repo, self.head), Ok)
    }

    fn dir(&self) -> std::path::PathBuf {
        self.root.join("trees").join(self.tree.to_string())
    }

    /// Each keyed file changed since `previous` (every one without it)
    /// written from its `keyed-files/` entry at its checkout path, and each
    /// one gone removed: `files/`' checkout never reaches them, as they
    /// live in a folder of their own ([`super::checkout_path`]).
    fn keyed(&self, previous: Option<Oid>, now: Oid) -> crate::tree_actor::Result<()> {
        let old = previous.unwrap_or_else(format::empty_tree);
        for change in format::keyed_changes(self.repo, old, now)? {
            // A key is its path's hash: a key in both trees is one path.
            let Some((path, leaf)) = &change.new else {
                if let Some((path, _)) = &change.old {
                    let at = super::checkout_path(self.root, self.tree, path);
                    match std::fs::remove_file(&at) {
                        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                            return Err(e.into());
                        }
                        _ => {}
                    }
                }
                continue;
            };
            // A member is a file of the untracked area, never checked out.
            if leaf.value.length().is_some() {
                continue;
            }
            let (blob, mode) = format::keyed_file(self.repo, self.head, path)?
                .ok_or(crate::tree_actor::Error::Format)?;
            let at = super::checkout_path(self.root, self.tree, path);
            if let Some(parent) = at.parent() {
                std::fs::create_dir_all(parent)?;
            }
            // Written beside and renamed over, as `files/`' are: a reader
            // holding the file it replaces keeps reading the old bytes.
            let scratch = at.with_extension("agentfs-checkout");
            // A large blob streams from `git cat-file`, as `files/`' do.
            if self.repo.blob_size(blob)? > crate::tree_git::STREAMED_BLOB {
                self.repo.blob_to(blob, &std::fs::File::create(&scratch)?)?;
            } else {
                std::fs::write(&scratch, self.repo.read_blob(blob)?)?;
            }
            // A link is a regular file holding its target, as `files/`' are.
            let mode = if mode == 0o120000 {
                0o600
            } else {
                mode & 0o777
            };
            std::fs::set_permissions(&scratch, std::fs::Permissions::from_mode(mode))?;
            std::fs::rename(&scratch, &at)?;
        }
        Ok(())
    }
}

impl Checkout for PrivateCheckout<'_> {
    fn tree(&mut self, folder: Folder) -> PortResult<()> {
        let written = (|| {
            let dir = self.dir();
            std::fs::create_dir_all(&dir)?;
            let now = match folder {
                Folder::Files => format::checked_out(self.repo, self.head)?,
                // A member is a file of the untracked area, never checked out.
                Folder::Pieces => return Err(Error::Invalid),
            };
            let previous = self.previous.map(|p| p.files);
            self.repo.checkout_tree(now.files, &dir, previous)?;
            // Without a previous checkout, `checkout_tree` replaced the
            // directory whole: every keyed file is written again.
            self.keyed(self.previous.map(|p| p.keyed_lines), now.keyed_lines)?;
            Ok::<_, Error>(now)
        })();
        self.files = Some(written.map_err(PortError::new)?);
        Ok(())
    }

    fn file(&mut self, name: &str, image: &dyn Image) -> PortResult<()> {
        let path = super::checkout_path(self.root, self.tree, name);
        (|| {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            write_image(&path, image)
        })()
        .map_err(|e| PortError::new(Error::Io(e)))
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, reason = "a test makes a store of its own")]
mod tests {
    use agentfs_contracts::forms::Form;
    use agentfs_forms::keep::{StoreError, Stores};

    use super::*;
    use crate::tree_actor::recording::FileMap;
    use crate::tree_git::TreeEntry;

    /// A tree holding `blob` at the slash-separated `path`, folders made on
    /// the way.
    fn tree_with(repo: &TreeGit, path: &str, blob: Oid) -> Oid {
        let (name, rest) = path
            .split_once('/')
            .map_or((path, None), |(a, b)| (a, Some(b)));
        let (mode, oid) = match rest {
            Some(rest) => (0o040000, tree_with(repo, rest, blob)),
            None => (0o100644, blob),
        };
        repo.write_tree(&[TreeEntry {
            name: name.as_bytes().to_vec(),
            mode,
            oid,
        }])
        .unwrap()
    }

    /// A store reads a file's bytes back through a commit: the lines
    /// store's are its `files/` blob, read once however often asked.
    #[test]
    fn a_commits_file_is_read_back_through_its_store() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = TreeGit::init(tmp.path().join("r.git")).unwrap();
        let blob = repo.write_blob(b"one\ntwo\n").unwrap();
        let tree = tree_with(&repo, &format::file_path("d/a"), blob);
        let commit = repo.write_commit(tree, &[], "c").unwrap();
        let blobs = Blobs::default();
        let at = GitCommit::new(&repo, commit, &blobs).unwrap();
        let value = TreeFile::fresh(FileMap::empty(), Form::LINES).value;
        let stores = Stores::new();
        let store = stores.store(value.keep());
        let image = store.bytes(&value, "d/a", &at).unwrap();
        let mut buf = vec![0; 8];
        assert_eq!(image.read_at(&mut buf, 0).unwrap(), 8);
        assert_eq!(buf, b"one\ntwo\n");
        store.bytes(&value, "d/a", &at).unwrap();
        assert_eq!(blobs.0.borrow().len(), 1);
        assert!(matches!(
            store.bytes(&value, "d/missing", &at),
            Err(StoreError::Format)
        ));
    }
}
