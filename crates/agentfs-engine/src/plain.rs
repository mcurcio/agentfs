//! Plain files on an ordinary branch (docs/branches.md): the one place that
//! turns a volume's version into the git tree a person expects, one folder
//! of a branch, and a branch's commits into the changes they make to that
//! folder. [`PlainRepo`] is a remote's kept repository, whose objects borrow
//! the volume's `history.git`, so a published file is history's own blob and
//! is never copied. It writes commits and trees, and no ref: what is pushed
//! is named by its commit, and a commit lost with this repository is made
//! again.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};

use agentfs_contracts::branch::{FilesBranch, Since, Unsettled};
use agentfs_contracts::paths::{RepoPath, TreeName};
use agentfs_contracts::replication::CommitId;
use agentfs_rules::{FilePatterns, PatternError};
use git2::{Delta, ObjectType, Oid, Repository, Signature, Time, Tree};

use crate::inbox::PatchChange;
use crate::tree_actor::{self, Recording};

/// Who a publish is written by.
const AUTHOR: (&str, &str) = ("agentfs", "agentfs@localhost");

/// The most commits judged as one that are named, newest first.
const NAMED: usize = 20;

/// The most commits read back from a branch's tip for what agentfs told of
/// others' changes, whatever the branch's length.
const TOLD_BACK: usize = 2_000;

/// The branch's repository could not be read or written.
#[derive(Debug, thiserror::Error)]
#[error("the branch's repository: {0}")]
pub struct PlainError(String);

impl From<git2::Error> for PlainError {
    fn from(e: git2::Error) -> Self {
        Self(e.message().to_owned())
    }
}

type Result<T> = std::result::Result<T, PlainError>;

/// What one commit of a branch changed in the folder from another.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FolderChanges {
    /// Each file or link changed, by its path in the volume.
    pub changes: Vec<PatchChange>,
    /// Paths of the folder no file of a volume can be: a submodule, a name
    /// that is not UTF-8 or that git keeps for itself.
    pub unsupported: Vec<String>,
    /// What the other commit holds at each path of `changes`: what its
    /// author saw there.
    pub seen: BTreeMap<TreeName, (CommitId, u32)>,
}

impl FolderChanges {
    /// Whether the folder is the same in both.
    pub fn is_empty(&self) -> bool {
        self.changes.is_empty() && self.unsupported.is_empty()
    }
}

/// What a branch tells of the changes others made to the folder.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BranchLog {
    /// The volume's own publishes and their messages, newest first.
    pub publishes: Vec<(CommitId, String)>,
    /// The commits of the branch's own line that changed the folder and that
    /// no publish is made on yet, newest first: the newest [`NAMED`], as many
    /// as one verdict names, and none where no publish was found.
    pub waiting: Vec<CommitId>,
}

/// A folder's plain tree, or none for a volume with no file to show: git
/// has no empty directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlainTree(Option<Oid>);

/// The live files a branch shows, those its patterns choose, kept from one
/// version to the next: a later version reads what changed since, never the
/// list of the volume's files, and its tree is made again only where one of
/// them changed.
pub struct Shown {
    patterns: FilePatterns,
    /// The version `files` are of; none before the first.
    version: Option<CommitId>,
    /// Each chosen file's blob and git mode.
    files: BTreeMap<RepoPath, (CommitId, u32)>,
    /// `files` as one tree, once made.
    tree: Option<PlainTree>,
}

impl Shown {
    /// Those `branch`'s patterns choose, none read yet.
    ///
    /// # Errors
    ///
    /// [`PatternError`]: patterns the operator settings refuse.
    pub fn new(branch: &FilesBranch) -> std::result::Result<Self, PatternError> {
        Ok(Self {
            patterns: FilePatterns::parse(&branch.patterns)?,
            version: None,
            files: BTreeMap::new(),
            tree: None,
        })
    }

    /// Takes those of `theirs`, changes someone made to the folder of a
    /// commit that stands for `beneath`, that the branch may not make: a
    /// path no pattern chooses, and one where `beneath` holds a file that is
    /// neither what its author saw there nor what they made of it. What is
    /// left is what may land; those taken join its `unsupported`. A removal
    /// of what `beneath` does not hold takes nothing from anyone and stays:
    /// it undoes a change that was refused.
    ///
    /// # Errors
    ///
    /// A failed read of `beneath`.
    pub fn admit(
        &self,
        recording: &Recording,
        beneath: CommitId,
        theirs: FolderChanges,
    ) -> std::result::Result<FolderChanges, tree_actor::Error> {
        let FolderChanges {
            changes,
            mut unsupported,
            seen,
        } = theirs;
        let mut admitted = Vec::with_capacity(changes.len());
        for change in changes {
            let path = change.path();
            let made = match &change {
                PatchChange::File { to, .. } => to.map(|(blob, mode)| (commit_id(blob), mode)),
                PatchChange::Dir { .. } => None,
            };
            let held = recording.plain_file(beneath, path)?;
            let may = match held {
                None if made.is_none() => true,
                Some(held) if seen.get(path) != Some(&held) && made != Some(held) => false,
                _ => self.patterns.choose(path.as_str()),
            };
            if may {
                admitted.push(change);
            } else {
                unsupported.push(path.as_str().to_owned());
            }
        }
        Ok(FolderChanges {
            changes: admitted,
            unsupported,
            seen,
        })
    }

    /// The chosen files of `version` as one plain tree in `repo`.
    ///
    /// # Errors
    ///
    /// [`ShownError`].
    pub fn tree(
        &mut self,
        recording: &Recording,
        repo: &PlainRepo,
        version: CommitId,
    ) -> std::result::Result<PlainTree, ShownError> {
        if self.version != Some(version) {
            for (path, side) in recording.plain_changes(self.version, version)? {
                if !self.patterns.choose(path.as_str()) {
                    continue;
                }
                self.tree = None;
                match side {
                    Some(file) => self.files.insert(path, file),
                    None => self.files.remove(&path),
                };
            }
            self.version = Some(version);
        }
        if let Some(tree) = self.tree {
            return Ok(tree);
        }
        let tree = repo.tree(&self.files)?;
        self.tree = Some(tree);
        Ok(tree)
    }
}

/// The chosen files could not be read, or their tree not made.
#[derive(Debug, thiserror::Error)]
pub enum ShownError {
    #[error(transparent)]
    Engine(#[from] tree_actor::Error),
    #[error(transparent)]
    Plain(#[from] PlainError),
}

/// `tip` and what is beneath it in `near`, each commit before its parents,
/// whatever their dates.
fn newest_first(near: &BTreeMap<Oid, Vec<Oid>>, tip: Oid) -> Vec<Oid> {
    let mut children: BTreeMap<Oid, usize> = BTreeMap::new();
    let mut next = vec![tip];
    let mut seen = BTreeSet::from([tip]);
    while let Some(commit) = next.pop() {
        for parent in near.get(&commit).into_iter().flatten() {
            *children.entry(*parent).or_default() += 1;
            if near.contains_key(parent) && seen.insert(*parent) {
                next.push(*parent);
            }
        }
    }
    let mut order = Vec::with_capacity(seen.len());
    next.push(tip);
    while let Some(commit) = next.pop() {
        order.push(commit);
        for parent in near.get(&commit).into_iter().flatten() {
            if let Some(left) = children.get_mut(parent) {
                *left -= 1;
                if *left == 0 && near.contains_key(parent) {
                    next.push(*parent);
                }
            }
        }
    }
    order
}

/// A remote's kept repository, read and written as an ordinary one.
pub struct PlainRepo {
    path: PathBuf,
    repo: Repository,
}

impl PlainRepo {
    /// The bare repository at `path`, its alternates naming the volume's
    /// objects.
    ///
    /// # Errors
    ///
    /// [`PlainError`].
    pub fn open(path: &Path) -> Result<Self> {
        agentfs_git::init();
        Ok(Self {
            path: path.to_owned(),
            repo: Repository::open_bare(path)?,
        })
    }

    /// Where a change's blobs are read from.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether it holds the commit `commit`.
    pub fn holds(&self, commit: CommitId) -> bool {
        self.repo.find_commit(oid(commit)).is_ok()
    }

    /// `files` written as one tree.
    ///
    /// # Errors
    ///
    /// [`PlainError`].
    pub fn tree(&self, files: &BTreeMap<RepoPath, (CommitId, u32)>) -> Result<PlainTree> {
        let mut root = Dir::default();
        for (path, (blob, mode)) in files {
            let mut at = &mut root;
            let mut parts = path.as_str().split('/').peekable();
            while let Some(part) = parts.next() {
                if parts.peek().is_some() {
                    at = at.dirs.entry(part).or_default();
                } else {
                    at.files.insert(part, (oid(*blob), *mode));
                }
            }
        }
        Ok(PlainTree(if files.is_empty() {
            None
        } else {
            Some(root.write(&self.repo)?)
        }))
    }

    /// Whether `commit`'s folder holds exactly `tree`.
    ///
    /// # Errors
    ///
    /// [`PlainError`].
    pub fn shows(&self, commit: CommitId, folder: &TreeName, tree: PlainTree) -> Result<bool> {
        Ok(match self.folder(oid(commit), folder)? {
            Folder::Free => tree.0.is_none(),
            Folder::Tree(at) => tree.0 == Some(at),
            Folder::Taken => false,
        })
    }

    /// Whether anything stands at `folder` in `commit`, or in its way.
    ///
    /// # Errors
    ///
    /// [`PlainError`].
    pub fn has(&self, commit: CommitId, folder: &TreeName) -> Result<bool> {
        Ok(self.folder(oid(commit), folder)? != Folder::Free)
    }

    /// A commit on `on` whose folder is exactly `tree` and whose other files
    /// are `on`'s, by agentfs at `at` (Unix seconds). The same arguments
    /// make the same commit.
    ///
    /// # Errors
    ///
    /// [`PlainError`].
    pub fn publish(
        &self,
        on: CommitId,
        folder: &TreeName,
        tree: PlainTree,
        message: &str,
        at: i64,
    ) -> Result<CommitId> {
        let parent = self.repo.find_commit(oid(on))?;
        let parts: Vec<&str> = folder.as_str().split('/').collect();
        let root = match self.replaced(Some(&parent.tree()?), &parts, tree.0)? {
            Some(root) => root,
            None => self.repo.treebuilder(None)?.write()?,
        };
        let by = Signature::new(AUTHOR.0, AUTHOR.1, &Time::new(at, 0))?;
        let root = self.repo.find_tree(root)?;
        let made = self
            .repo
            .commit(None, &by, &by, message, &root, &[&parent])?;
        Ok(commit_id(made))
    }

    /// `commit`'s files again on `on`, by the people and at the times of
    /// `commit`: what a retry branch holds. The same arguments make the same
    /// commit.
    ///
    /// # Errors
    ///
    /// [`PlainError`].
    pub fn again(&self, commit: CommitId, on: CommitId) -> Result<CommitId> {
        let theirs = self.repo.find_commit(oid(commit))?;
        let made = self.repo.commit(
            None,
            &theirs.author(),
            &theirs.committer(),
            &String::from_utf8_lossy(theirs.message_bytes()),
            &theirs.tree()?,
            &[&self.repo.find_commit(oid(on))?],
        )?;
        Ok(commit_id(made))
    }

    /// Whether `of` is `tip` or beneath it.
    ///
    /// # Errors
    ///
    /// [`PlainError`].
    pub fn reaches(&self, tip: CommitId, of: CommitId) -> Result<bool> {
        if tip == of {
            return Ok(true);
        }
        // A read brings all that is beneath the tip: one not here is not.
        Ok(self.holds(of) && self.repo.graph_descendant_of(oid(tip), oid(of))?)
    }

    /// What `tip` holds after `settled`: the next commit of the branch's own
    /// line, its first parents, or, where that line does not pass through
    /// `settled` (a branch that merged `settled` and took the branch's
    /// place), `tip` with every commit it brought that touched `folder`.
    ///
    /// # Errors
    ///
    /// [`PlainError`].
    pub fn since(&self, settled: CommitId, tip: CommitId, folder: &TreeName) -> Result<Since> {
        if settled == tip {
            return Ok(Since::Nothing);
        }
        if !self.reaches(tip, settled)? {
            return Ok(Since::Gone);
        }
        let mut at = self.repo.find_commit(oid(tip))?;
        while let Ok(parent) = at.parent(0) {
            if parent.id() == oid(settled) {
                return Ok(Since::Commit(Unsettled {
                    commit: commit_id(at.id()),
                    also: Vec::new(),
                }));
            }
            at = parent;
        }
        let mut walk = self.repo.revwalk()?;
        walk.push(oid(tip))?;
        walk.hide(oid(settled))?;
        let mut also = Vec::new();
        for commit in walk {
            let commit = commit?;
            if commit != oid(tip) && also.len() < NAMED && self.touches(commit, folder)? {
                also.push(commit_id(commit));
            }
        }
        Ok(Since::Commit(Unsettled {
            commit: commit_id(oid(tip)),
            also,
        }))
    }

    /// What the branch at `tip` tells of others' changes to `folder`, read
    /// from the [`TOLD_BACK`] commits nearest to it. The volume's own
    /// publishes are agentfs's commits (known by their committer: a host
    /// that merges or rebases is its own) whose message is `own`.
    ///
    /// # Errors
    ///
    /// [`PlainError`].
    pub fn told(
        &self,
        tip: CommitId,
        folder: &TreeName,
        own: impl Fn(&str) -> bool,
    ) -> Result<BranchLog> {
        let near = self.near(oid(tip))?;
        let mut log = BranchLog::default();
        for commit in newest_first(&near, oid(tip)) {
            let commit = self.repo.find_commit(commit)?;
            if commit.committer().email_bytes() != AUTHOR.1.as_bytes() {
                continue;
            }
            let message = String::from_utf8_lossy(commit.message_bytes()).into_owned();
            if own(&message) {
                log.publishes.push((commit_id(commit.id()), message));
            }
        }
        // Each publish is made on the branch as it was: the newest stands
        // on all the others.
        let Some((newest, _)) = log.publishes.first() else {
            return Ok(log);
        };
        let published: BTreeSet<Oid> = newest_first(&near, oid(*newest)).into_iter().collect();
        let mut at = Some(oid(tip));
        while let Some(commit) = at.filter(|at| !published.contains(at)) {
            let Some(parents) = near.get(&commit) else {
                break;
            };
            if log.waiting.len() < NAMED && self.touches(commit, folder)? {
                log.waiting.push(commit_id(commit));
            }
            at = parents.first().copied();
        }
        Ok(log)
    }

    /// The [`TOLD_BACK`] commits nearest to `tip`, each with its parents.
    fn near(&self, tip: Oid) -> Result<BTreeMap<Oid, Vec<Oid>>> {
        let mut near = BTreeMap::new();
        let mut next = VecDeque::from([tip]);
        while let Some(commit) = next.pop_front() {
            if near.len() == TOLD_BACK {
                break;
            }
            if near.contains_key(&commit) {
                continue;
            }
            let parents: Vec<Oid> = self.repo.find_commit(commit)?.parent_ids().collect();
            next.extend(&parents);
            near.insert(commit, parents);
        }
        Ok(near)
    }

    /// Whether `commit` itself changed `folder`, from its first parent.
    ///
    /// # Errors
    ///
    /// [`PlainError`].
    pub fn changed(&self, commit: CommitId, folder: &TreeName) -> Result<bool> {
        self.touches(oid(commit), folder)
    }

    /// What `to` changed in `folder` from `from`, by each file's path in the
    /// volume. A file that became a link, or the reverse, is one change.
    ///
    /// # Errors
    ///
    /// [`PlainError`].
    pub fn changes(
        &self,
        from: CommitId,
        to: CommitId,
        folder: &TreeName,
    ) -> Result<FolderChanges> {
        let (old, new) = (
            self.folder(oid(from), folder)?,
            self.folder(oid(to), folder)?,
        );
        if old == new {
            return Ok(FolderChanges::default());
        }
        if new == Folder::Taken {
            return Ok(FolderChanges {
                changes: Vec::new(),
                unsupported: vec![folder.as_str().to_owned()],
                seen: BTreeMap::new(),
            });
        }
        let tree = |folder: Folder| match folder {
            Folder::Tree(at) => self.repo.find_tree(at).map(Some),
            Folder::Free | Folder::Taken => Ok(None),
        };
        let diff = self
            .repo
            .diff_tree_to_tree(tree(old)?.as_ref(), tree(new)?.as_ref(), None)?;
        let mut files: BTreeMap<TreeName, Option<(Oid, u32)>> = BTreeMap::new();
        let (mut unsupported, mut seen) = (Vec::new(), BTreeMap::new());
        for delta in diff.deltas() {
            let status = git2::DiffDelta::status(&delta);
            let removed = status == Delta::Deleted;
            let side = if removed {
                delta.old_file()
            } else {
                delta.new_file()
            };
            let mode = u32::from(side.mode());
            let bytes = side.path_bytes().unwrap_or_default();
            let name = std::str::from_utf8(bytes)
                .ok()
                .filter(|path| RepoPath::new(*path).is_ok())
                .and_then(|path| TreeName::new(path).ok())
                .filter(|_| matches!(mode, 0o100644 | 0o100755 | 0o120000));
            match name {
                // Gone again: nothing of it was ever recorded.
                None if removed => {}
                None => unsupported.push(String::from_utf8_lossy(bytes).into_owned()),
                Some(name) if removed => {
                    seen.insert(name.clone(), (commit_id(side.id()), mode));
                    files.entry(name).or_insert(None);
                }
                Some(name) => {
                    if status != Delta::Added {
                        let old = delta.old_file();
                        seen.insert(name.clone(), (commit_id(old.id()), old.mode().into()));
                    }
                    files.insert(name, Some((side.id(), mode)));
                }
            }
        }
        Ok(FolderChanges {
            changes: files
                .into_iter()
                .map(|(path, to)| PatchChange::File { path, to })
                .collect(),
            unsupported,
            seen,
        })
    }

    /// Whether `commit` changed `folder` from its first parent.
    fn touches(&self, commit: Oid, folder: &TreeName) -> Result<bool> {
        let before = match self.repo.find_commit(commit)?.parent_id(0) {
            Ok(parent) => self.folder(parent, folder)?,
            Err(_) => Folder::Free,
        };
        Ok(before != self.folder(commit, folder)?)
    }

    fn folder(&self, commit: Oid, folder: &TreeName) -> Result<Folder> {
        let mut at = self.repo.find_commit(commit)?.tree()?;
        for part in folder.as_str().split('/') {
            at = match at.get_name(part).map(|entry| (entry.kind(), entry.id())) {
                None => return Ok(Folder::Free),
                Some((Some(ObjectType::Tree), id)) => self.repo.find_tree(id)?,
                Some(_) => return Ok(Folder::Taken),
            };
        }
        Ok(Folder::Tree(at.id()))
    }

    /// `at` with the tree at `parts` made `tree`, or removed; none where
    /// nothing is left.
    fn replaced(
        &self,
        at: Option<&Tree<'_>>,
        parts: &[&str],
        tree: Option<Oid>,
    ) -> Result<Option<Oid>> {
        let Some((name, rest)) = parts.split_first() else {
            return Ok(tree);
        };
        let below = match at.and_then(|at| at.get_name(name).map(|e| (e.kind(), e.id()))) {
            Some((Some(ObjectType::Tree), id)) => Some(self.repo.find_tree(id)?),
            _ => None,
        };
        let stands = at.is_some_and(|at| at.get_name(name).is_some());
        let made = self.replaced(below.as_ref(), rest, tree)?;
        let mut builder = self.repo.treebuilder(at)?;
        match made {
            Some(made) => {
                builder.insert(name, made, 0o040000)?;
            }
            // A file someone put in the folder's place goes too.
            None if stands => builder.remove(name)?,
            None => {}
        }
        Ok(if builder.is_empty() {
            None
        } else {
            Some(builder.write()?)
        })
    }
}

/// What stands at a folder's path in a commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Folder {
    Free,
    Tree(Oid),
    /// A file, a link or a submodule, there or above it.
    Taken,
}

/// A directory being written.
#[derive(Default)]
struct Dir<'a> {
    dirs: BTreeMap<&'a str, Dir<'a>>,
    files: BTreeMap<&'a str, (Oid, u32)>,
}

impl Dir<'_> {
    fn write(&self, repo: &Repository) -> Result<Oid> {
        let mut builder = repo.treebuilder(None)?;
        for (name, dir) in &self.dirs {
            builder.insert(name, dir.write(repo)?, 0o040000)?;
        }
        for (name, (blob, mode)) in &self.files {
            builder.insert(name, *blob, i32::try_from(*mode).unwrap_or(0o100644))?;
        }
        Ok(builder.write()?)
    }
}

fn oid(commit: CommitId) -> Oid {
    Oid::from_bytes(commit.as_bytes()).unwrap_or(Oid::ZERO_SHA1)
}

fn commit_id(oid: Oid) -> CommitId {
    let mut bytes = [0; 20];
    bytes.copy_from_slice(oid.as_bytes());
    CommitId::from_bytes(bytes)
}
