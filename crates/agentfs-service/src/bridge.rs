//! The files bridge's volume side (docs/library/service.md, "The files
//! bridge"): the producer-side client of a volume's history. It reads a
//! volume's root, inbox and Patches row from the volume's remote, builds a
//! request's patch tip on the root's head `H` from history objects only (no
//! view, no state area, no queue run), projects a root onto the files
//! branch, and pushes tips to the inbox through `agentfs_transport::inbox`.
//! Everything runs `git` in one bare repository the bridge owns (its
//! objects: the volume's commits it fetched, the forge's it was given, the
//! tips and projections it made), with that repository's own credentials.
//! What the domain decides (the base rule, the table, the binding, the
//! dedup) is `agentfs_bridge`'s.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use agentfs_bridge::base::{self, CommitNames, MergeBase, Touched};
use agentfs_bridge::moved::{Judged, moved_in_a_row};
use agentfs_contracts::apply::ObjectId;
use agentfs_contracts::bridge::{
    BOUND_TRAILER, BindingDigest, COMMIT_TRAILER, CheckInput, Entry, EntryKind,
    MAX_REQUEST_COMMITS, NameKind, PreviewAsk, PreviewKey, Previewed, REQUEST_TRAILER,
    ROOT_TRAILER, Recorded, Refusal, Slot, VolumeRefs, VolumeSide,
};
use agentfs_contracts::name::VolumeName;
use agentfs_contracts::patches::{LIVE_TRAILER, LIVE_VALUE, PatchNumber, PatchesRow, Verdict};
use agentfs_contracts::paths::{StoredAt, TreeName, stored_at};
use agentfs_contracts::replication::{CarriedRef, CommitId, Prefix, RowRef};
use agentfs_contracts::volume::VOLUME_ID_TRAILER;
use agentfs_engine::layout;
use agentfs_transport::inbox::{InboxError, Lease, Producer, Queued};

/// Where the bridge keeps the root's head it last fetched.
const ROOT_REF: &str = "refs/bridge/root";
/// Where the bridge keeps the Patches row it last fetched.
const ROW_REF: &str = "refs/bridge/rows/patches";
/// Git's empty tree.
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
/// The files branch's names that never project: a workflow on the files
/// branch could run on the forge.
const WORKFLOWS: &str = ".github/workflows/";
/// How many paths one `git ls-tree` names.
const LS_TREE_CHUNK: usize = 256;
/// How far back the `moved` count walks the row's chain at most.
const MOVED_WALK: usize = 1000;
/// A tree entry's mode for a directory: a touched name that became one is
/// gone as a file.
const TREE_MODE: u32 = 0o040000;
/// What the bridge's `commit-tree` runs with, whatever the machine's or the
/// user's git configuration says, so the same inputs make the same commit
/// in any repository.
const COMMIT_ENV: [(&str, &str); 2] = [
    ("GIT_CONFIG_NOSYSTEM", "1"),
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
];

/// The identity the bridge's commits carry, as author and committer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub name: String,
    pub email: String,
}

/// One bridge's settings for its volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeSettings {
    /// The volume, whose prefix its remote names its refs under.
    pub volume: VolumeName,
    /// The volume's id, as its commits' `Agentfs-Volume-Id` trailer names it.
    pub volume_id: String,
    /// The volume's remote, as `git` names it (a URL or a remote of the
    /// bridge's repository): its root, rows and inbox.
    pub remote: String,
    /// The volume's directory the files branch holds at its root (`forge.path`);
    /// `None` for the whole volume.
    pub path: Option<TreeName>,
    pub identity: Identity,
}

/// The volume side failed: `git`, or a row it could not read.
#[derive(Debug, thiserror::Error)]
pub enum BridgeError {
    #[error(transparent)]
    Git(#[from] InboxError),
    #[error("{0}")]
    Format(String),
}

/// The volume side of one bridge, over its bare repository.
pub struct VolumeBridge {
    git: Producer,
    dir: PathBuf,
    settings: BridgeSettings,
    prefix: Prefix,
    /// `None` when the volume's rules could not be read or built: every
    /// request is then refused (`RulesUnreadable`), failing safe.
    rules: Option<Box<dyn Recorded + Send + Sync>>,
    /// The last root `files/` tree projected and its projected tree: every
    /// preview on one `H` starts its check input from it.
    projection: Mutex<Option<(String, ObjectId)>>,
}

/// A tree's file entries: name, mode and blob, read with `git ls-tree`.
type Listing = BTreeMap<String, Entry>;

/// The entries `git ls-tree` read at some paths: files and links, and the
/// paths whose entry is neither, nor a directory (a gitlink, an unusual
/// mode).
struct Read {
    entries: Listing,
    unsupported: Vec<String>,
}

impl VolumeBridge {
    /// The bridge's repository at `dir`, made bare when missing, for the
    /// volume `settings` names, judging names by `rules` (the volume's
    /// `info/exclude` and `info/attributes` as its claim froze them, such as
    /// an `agentfs_rules::RuleSet`; `None` when they could not be read or
    /// built).
    ///
    /// # Errors
    ///
    /// [`BridgeError`]: the repository could not be made.
    pub fn open(
        dir: &Path,
        settings: BridgeSettings,
        rules: Option<Box<dyn Recorded + Send + Sync>>,
    ) -> Result<Self, BridgeError> {
        std::fs::create_dir_all(dir).map_err(|e| BridgeError::Format(e.to_string()))?;
        let git = Producer::new(dir);
        if !dir.join("HEAD").exists() {
            git.git(&["init", "--bare", "--quiet"], None, b"")?;
        }
        let prefix = Prefix::of(&settings.volume);
        Ok(Self {
            git,
            dir: dir.to_path_buf(),
            settings,
            prefix,
            rules,
            projection: Mutex::new(None),
        })
    }

    /// The bridge's repository.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// `refspecs` fetched from `remote` into the bridge's repository: the
    /// forge's request heads and files branch, as its adapter names them.
    ///
    /// # Errors
    ///
    /// [`BridgeError::Git`].
    pub fn fetch(&self, remote: &str, refspecs: &[&str]) -> Result<(), BridgeError> {
        let mut args = vec!["fetch", "--quiet", "--no-tags", remote];
        args.extend_from_slice(refspecs);
        self.git.git(&args, None, b"")?;
        Ok(())
    }

    /// Whether `name`, a name of the volume, projects: tracked by the
    /// volume's rules as a file or link kept by lines or whole (no database
    /// group's member, nothing untracked, no directory above it untracked),
    /// not keyed, and under the files branch's path. Its name on the files
    /// branch when it does. `dirs` keeps each directory's answer, so a
    /// listing asks once per directory.
    fn projected(
        &self,
        name: &str,
        kind: NameKind,
        dirs: &mut HashMap<String, bool>,
    ) -> Option<String> {
        let rules = self.rules.as_ref()?;
        let under = match &self.settings.path {
            Some(path) => name.strip_prefix(path.as_str())?.strip_prefix('/')?,
            None => name,
        };
        if under.starts_with(WORKFLOWS) {
            return None;
        }
        let tree_name = TreeName::new(name).ok()?;
        if !matches!(stored_at(&tree_name), StoredAt::Named(_)) {
            return None;
        }
        let mut end = 0;
        while let Some(slash) = name[end..].find('/') {
            end += slash;
            let dir = &name[..end];
            let tracked = match dirs.get(dir) {
                Some(tracked) => *tracked,
                None => {
                    let tracked = rules.records(dir, NameKind::Dir);
                    dirs.insert(dir.to_owned(), tracked);
                    tracked
                }
            };
            if !tracked {
                return None;
            }
            end += 1;
        }
        rules.records(name, kind).then(|| under.to_owned())
    }

    /// The volume's name of `name` on the files branch.
    fn volume_name(&self, name: &str) -> String {
        match &self.settings.path {
            Some(path) => format!("{path}/{name}"),
            None => name.to_owned(),
        }
    }

    /// Whether the files branch's `name` projects (a name of a request's
    /// commit; `entry` its kind, where known).
    fn projects(&self, name: &str, entry: Option<&Entry>) -> bool {
        self.projected(&self.volume_name(name), kind_of(entry), &mut HashMap::new())
            .is_some()
    }

    /// `rev`'s commit id.
    fn commit_id(&self, rev: &str) -> Result<CommitId, BridgeError> {
        parse_commit(&self.git.commit(rev)?)
    }

    /// The `files/` entries of `tree` (a commit or tree) at the layout
    /// entries of `names`, keyed by the volume's name.
    fn layout_entries(&self, tree: &str, names: &[String]) -> Result<Listing, BridgeError> {
        let mut paths = Vec::with_capacity(names.len());
        let mut by_entry = HashMap::with_capacity(names.len());
        for name in names {
            let Ok(entry) = TreeName::new(name.as_str()).map(|n| layout::file_entry(&n)) else {
                continue;
            };
            let Ok(entry) = entry else { continue };
            by_entry.insert(entry.clone(), name.clone());
            paths.push(entry);
        }
        let found = self.ls_tree(tree, &paths)?.entries;
        Ok(found
            .into_iter()
            .filter_map(|(path, entry)| by_entry.get(&path).map(|name| (name.clone(), entry)))
            .collect())
    }

    /// The file and link entries of `tree` at `paths`, each its full path,
    /// and the paths whose entry is neither, nor a directory.
    fn ls_tree(&self, tree: &str, paths: &[String]) -> Result<Read, BridgeError> {
        let mut out = Read {
            entries: Listing::new(),
            unsupported: Vec::new(),
        };
        for chunk in paths.chunks(LS_TREE_CHUNK) {
            let mut args = vec![
                "--literal-pathspecs",
                "ls-tree",
                "-z",
                "--full-tree",
                tree,
                "--",
            ];
            args.extend(chunk.iter().map(String::as_str));
            let text = self.git.git(&args, None, b"")?;
            for (path, mode, object) in parse_ls_tree(&text)? {
                match Entry::from_mode(mode, object) {
                    Some(entry) => {
                        out.entries.insert(path, entry);
                    }
                    None if mode == TREE_MODE => {}
                    None => out.unsupported.push(path),
                }
            }
        }
        Ok(out)
    }

    /// The files branch's names of the projected files of `root`'s `files/`
    /// tree, with their entries: its whole listing read once.
    fn projected_files(&self, files: &str) -> Result<Listing, BridgeError> {
        let text = self.git.git(&["ls-tree", "-r", "-z", files], None, b"")?;
        let mut out = Listing::new();
        let mut dirs = HashMap::new();
        for (path, mode, object) in parse_ls_tree(&text)? {
            // Only the engine writes `files/`: files and links.
            let Some(entry) = Entry::from_mode(mode, object) else {
                continue;
            };
            // `<aa>/<bb>/<name>`: only the engine writes `files/`, each name
            // under its own fan-out.
            let mut parts = path.splitn(3, '/');
            let (Some(_), Some(_), Some(name)) = (parts.next(), parts.next(), parts.next()) else {
                continue;
            };
            if let Some(projected) = self.projected(name, kind_of(Some(&entry)), &mut dirs) {
                out.insert(projected, entry);
            }
        }
        Ok(out)
    }

    /// A tree of `entries`, each at its name: one written index, then its
    /// tree.
    fn write_tree<'a>(
        &self,
        entries: impl Iterator<Item = (&'a str, &'a Entry)>,
    ) -> Result<ObjectId, BridgeError> {
        let mut info = String::new();
        for (name, entry) in entries {
            info.push_str(&format!("{:o} {}\t{name}\0", entry.mode(), entry.blob));
        }
        let index = self.index("tree");
        let written = self
            .git
            .git(
                &["update-index", "-z", "--add", "--index-info"],
                Some(&index),
                info.as_bytes(),
            )
            .and_then(|_| self.git.git(&["write-tree"], Some(&index), b""));
        let _ = std::fs::remove_file(&index);
        parse_object(&written?)
    }

    /// A scratch index of the bridge's repository.
    fn index(&self, what: &str) -> PathBuf {
        let path = self.dir.join(format!("bridge-{what}-index"));
        let _ = std::fs::remove_file(&path);
        path
    }

    /// The check input of a root's `files/` tree: its projected files laid
    /// out as the files branch holds them. Listed and judged once per tree:
    /// the last one is kept.
    fn projected_tree(&self, files: &str) -> Result<ObjectId, BridgeError> {
        let mut kept = self
            .projection
            .lock()
            .map_err(|_| BridgeError::Format("the kept projection is poisoned".to_owned()))?;
        if let Some((tree, projected)) = kept.as_ref()
            && tree == files
        {
            return Ok(*projected);
        }
        let listing = self.projected_files(files)?;
        let projected =
            self.write_tree(listing.iter().map(|(name, entry)| (name.as_str(), entry)))?;
        *kept = Some((files.to_owned(), projected));
        Ok(projected)
    }

    /// The check input P of a tip: `H`'s projected tree (`h_files` its
    /// `files/` tree) with the tip's `writes` applied, each written where it
    /// projects and removed where it does not.
    fn check_input(
        &self,
        h_files: &str,
        writes: &[(TreeName, Option<Entry>)],
    ) -> Result<ObjectId, BridgeError> {
        let base = self.projected_tree(h_files)?;
        if writes.is_empty() {
            return Ok(base);
        }
        let mut dirs = HashMap::new();
        let mut info = String::new();
        for (name, entry) in writes {
            let projected = entry
                .as_ref()
                .and_then(|e| self.projected(name.as_str(), kind_of(Some(e)), &mut dirs));
            match (projected, entry) {
                (Some(path), Some(entry)) => {
                    info.push_str(&format!("{:o} {}\t{path}\0", entry.mode(), entry.blob));
                }
                _ => {
                    let path = self.projected_name(name.as_str());
                    info.push_str(&format!("0 {}\t{path}\0", "0".repeat(40)));
                }
            }
        }
        let index = self.index("input");
        let written = self
            .git
            .git(&["read-tree", &base.to_string()], Some(&index), b"")
            .and_then(|_| {
                self.git.git(
                    &["update-index", "-z", "--index-info"],
                    Some(&index),
                    info.as_bytes(),
                )
            })
            .and_then(|_| self.git.git(&["write-tree"], Some(&index), b""));
        let _ = std::fs::remove_file(&index);
        parse_object(&written?)
    }

    /// `commit`'s `files/` tree, or the empty tree when it has none.
    fn files_of(&self, commit: &str) -> Result<String, BridgeError> {
        let out = self.git.output(
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{commit}^{{tree}}:files"),
            ],
            None,
            b"",
        )?;
        Ok(if out.status.success() {
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        } else {
            EMPTY_TREE.to_owned()
        })
    }

    /// The check input of `root`: the tree of its projected files, as the
    /// files branch holds them.
    ///
    /// # Errors
    ///
    /// [`BridgeError`].
    pub fn projection_tree(&self, root: CommitId) -> Result<ObjectId, BridgeError> {
        self.projected_tree(&self.files_of(&root.to_string())?)
    }

    /// `commit`'s raw date as `git` reads it back (`<seconds> <zone>`).
    fn committer_date(&self, commit: &str) -> Result<String, BridgeError> {
        Ok(self.git.git(
            &["show", "-s", "--format=%cd", "--date=raw", commit],
            None,
            b"",
        )?)
    }

    /// A commit of `tree` with `parents` and `message`, by the bridge's
    /// identity at `date`: the same inputs make the same commit.
    fn commit_tree(
        &self,
        tree: &str,
        parents: &[String],
        message: &str,
        date: &str,
    ) -> Result<CommitId, BridgeError> {
        let mut args = vec!["commit-tree", tree];
        for parent in parents {
            args.push("-p");
            args.push(parent);
        }
        args.extend(["-F", "-"]);
        let identity = &self.settings.identity;
        let env = [
            ("GIT_AUTHOR_NAME", identity.name.as_str()),
            ("GIT_AUTHOR_EMAIL", identity.email.as_str()),
            ("GIT_AUTHOR_DATE", date),
            ("GIT_COMMITTER_NAME", identity.name.as_str()),
            ("GIT_COMMITTER_EMAIL", identity.email.as_str()),
            ("GIT_COMMITTER_DATE", date),
            COMMIT_ENV[0],
            COMMIT_ENV[1],
        ];
        let out = self
            .git
            .output_with(&args, None, &env, message.as_bytes())?;
        if !out.status.success() {
            return Err(InboxError::Git {
                command: args.join(" "),
                stderr: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            }
            .into());
        }
        parse_commit(String::from_utf8_lossy(&out.stdout).trim())
    }

    /// Whether `commit` is on `tip`'s first-parent chain: `tip` itself, or
    /// the first parent of the oldest commit on the first-parent walk from
    /// `tip` that descends from `commit` (`--ancestry-path`), which reads
    /// only the commits since `commit`, never the whole chain.
    fn on_first_parent_chain(&self, commit: &str, tip: &str) -> Result<bool, BridgeError> {
        if commit == tip {
            return Ok(true);
        }
        let walked = self.git.git(
            &[
                "rev-list",
                "--first-parent",
                "--ancestry-path",
                &format!("{commit}..{tip}"),
            ],
            None,
            b"",
        )?;
        let Some(oldest) = walked.lines().last() else {
            return Ok(false);
        };
        let out = self.git.output(
            &["rev-parse", "--verify", "--quiet", &format!("{oldest}^1")],
            None,
            b"",
        )?;
        Ok(out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == commit)
    }

    /// Whether `commit` is a projection of this volume: by the bridge's
    /// identity, with this volume's id, on the first-parent chain of
    /// `files_tip`. The root it names when it is.
    fn projection_root(
        &self,
        commit: &str,
        files_tip: &str,
    ) -> Result<Option<CommitId>, BridgeError> {
        if !self.on_first_parent_chain(commit, files_tip)? {
            return Ok(None);
        }
        let raw = self.git.git(&["cat-file", "commit", commit], None, b"")?;
        let (head, message) = raw.split_once("\n\n").unwrap_or((&raw, ""));
        let by_bridge = head
            .lines()
            .find_map(|line| line.strip_prefix("author "))
            .is_some_and(|author| author.contains(&format!("<{}>", self.settings.identity.email)));
        let trailers = trailers(message);
        let volume = trailers.get(VOLUME_ID_TRAILER).map(String::as_str);
        if !by_bridge || volume != Some(self.settings.volume_id.as_str()) {
            return Ok(None);
        }
        Ok(trailers
            .get(ROOT_TRAILER)
            .and_then(|root| root.parse().ok()))
    }

    /// Every commit in `base..head`, oldest first, each with the names its
    /// diff against its first parent touches (a root commit's against the
    /// empty tree); refused past [`MAX_REQUEST_COMMITS`] commits, which are
    /// counted before any is read.
    fn commits_between(
        &self,
        base: &str,
        head: &str,
    ) -> Result<Result<Vec<CommitNames>, Refusal>, BridgeError> {
        let range = format!("{base}..{head}");
        let count: u64 = self
            .git
            .git(&["rev-list", "--count", &range], None, b"")?
            .parse()
            .map_err(|_| BridgeError::Format("git rev-list --count said no number".to_owned()))?;
        if count > MAX_REQUEST_COMMITS as u64 {
            return Ok(Err(Refusal::TooManyCommits { commits: count }));
        }
        let list = self
            .git
            .git(&["rev-list", "--reverse", "--parents", &range], None, b"")?;
        let mut commits = Vec::new();
        for line in list.lines() {
            let mut ids = line.split_whitespace();
            let Some(commit) = ids.next() else { continue };
            let parent = ids.next().unwrap_or(EMPTY_TREE);
            commits.push(CommitNames {
                commit: parse_commit(commit)?,
                names: self.changed(parent, commit)?,
            });
        }
        Ok(Ok(commits))
    }

    /// The names `to` changes from `from` (commits or trees).
    fn changed(&self, from: &str, to: &str) -> Result<Vec<String>, BridgeError> {
        let text = self.git.git(
            &[
                "diff-tree",
                "-r",
                "-z",
                "--name-only",
                "--no-commit-id",
                from,
                to,
            ],
            None,
            b"",
        )?;
        Ok(text
            .split('\0')
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect())
    }

    /// The textual diff of the touched names, before (in `H`) and after (in
    /// `R`), as the files branch names them: two trees of those names only.
    fn diff(&self, touched: &[Touched]) -> Result<String, BridgeError> {
        let strip = |name: &TreeName| self.projected_name(name.as_str());
        let before: Vec<(String, Entry)> = touched
            .iter()
            .filter_map(|t| Some((strip(&t.name), t.now?)))
            .collect();
        let after: Vec<(String, Entry)> = touched
            .iter()
            .filter_map(|t| Some((strip(&t.name), t.head?)))
            .collect();
        let before = self.write_tree(before.iter().map(|(n, e)| (n.as_str(), e)))?;
        let after = self.write_tree(after.iter().map(|(n, e)| (n.as_str(), e)))?;
        Ok(self.git.git(
            &[
                "diff-tree",
                "-r",
                "-p",
                "--no-color",
                "--no-commit-id",
                &before.to_string(),
                &after.to_string(),
            ],
            None,
            b"",
        )?)
    }

    /// A volume name as the files branch names it.
    fn projected_name(&self, name: &str) -> String {
        match &self.settings.path {
            Some(path) => name
                .strip_prefix(path.as_str())
                .and_then(|rest| rest.strip_prefix('/'))
                .unwrap_or(name)
                .to_owned(),
            None => name.to_owned(),
        }
    }

    /// The digest of a binding's canonical text: its git blob id.
    fn digest(&self, text: &str) -> Result<BindingDigest, BridgeError> {
        let id = self
            .git
            .git(&["hash-object", "--stdin"], None, text.as_bytes())?;
        Ok(BindingDigest(parse_object(&id)?))
    }

    /// The preview of `ask`, or the refusal; [`VolumeSide::preview`].
    fn preview_of(&self, ask: &PreviewAsk) -> Result<Result<Previewed, Refusal>, BridgeError> {
        if self.rules.is_none() {
            return Ok(Err(Refusal::RulesUnreadable));
        }
        let head = ask.head.to_string();
        let files_tip = ask.files_tip.to_string();
        let root = ask.root.to_string();
        let bases = self.merge_bases(&head, &files_tip)?;
        let mut candidates = Vec::new();
        for commit in &bases {
            candidates.push(MergeBase {
                commit: parse_commit(commit)?,
                root: self.projection_root(commit, &files_tip)?,
            });
        }
        let base_root = match base::base(&candidates) {
            Ok(root) => root,
            Err(refusal) => return Ok(Err(refusal)),
        };
        let base_commit = &bases[0];
        let head_tree = self
            .git
            .git(&["rev-parse", &format!("{head}^{{tree}}")], None, b"")?;
        // Every commit is checked, then the net change.
        let commits = match self.commits_between(base_commit, &head)? {
            Ok(commits) => commits,
            Err(refusal) => return Ok(Err(refusal)),
        };
        for commit in &commits {
            let read = self.ls_tree(&commit.commit.to_string(), &commit.names)?;
            if !read.unsupported.is_empty() {
                return Ok(Err(Refusal::UnsupportedEntry {
                    commit: commit.commit,
                    paths: read.unsupported,
                }));
            }
            let checked = base::every_commit(std::slice::from_ref(commit), |name| {
                self.projects(name, read.entries.get(name))
            });
            if let Err(refusal) = checked {
                return Ok(Err(refusal));
            }
        }
        let net = self.changed(base_commit, &head)?;
        let head_read = self.ls_tree(&head_tree, &net)?;
        if !head_read.unsupported.is_empty() {
            return Ok(Err(Refusal::UnsupportedEntry {
                commit: ask.head,
                paths: head_read.unsupported,
            }));
        }
        let head_entries = head_read.entries;
        let volume_names: Vec<String> = net.iter().map(|name| self.volume_name(name)).collect();
        let base_entries = self.layout_entries(&base_root.to_string(), &volume_names)?;
        let now_entries = self.layout_entries(&root, &volume_names)?;
        let mut touched = Vec::with_capacity(net.len());
        for (name, volume_name) in net.iter().zip(&volume_names) {
            let Ok(tree_name) = TreeName::new(volume_name.as_str()) else {
                return Ok(Err(Refusal::NotProjected {
                    commit: ask.head,
                    paths: vec![name.clone()],
                }));
            };
            touched.push(Touched {
                name: tree_name,
                base: base_entries.get(volume_name).copied(),
                now: now_entries.get(volume_name).copied(),
                head: head_entries.get(name).copied(),
            });
        }
        let change = match base::change(&touched) {
            Ok(change) => change,
            Err(refusal) => return Ok(Err(refusal)),
        };
        // The tip: `H`'s tree with only those `files/` entries written.
        let index = self.index("tip");
        let mut info = String::new();
        for (name, entry) in &change.writes {
            let path = layout::file_entry(name).map_err(|e| BridgeError::Format(e.to_string()))?;
            match entry {
                Some(entry) => {
                    info.push_str(&format!("{:o} {}\t{path}\0", entry.mode(), entry.blob))
                }
                None => info.push_str(&format!("0 {}\t{path}\0", "0".repeat(40))),
            }
        }
        let tree = self
            .git
            .git(&["read-tree", &root], Some(&index), b"")
            .and_then(|_| {
                self.git.git(
                    &["update-index", "-z", "--index-info"],
                    Some(&index),
                    info.as_bytes(),
                )
            })
            .and_then(|_| self.git.git(&["write-tree"], Some(&index), b""));
        let _ = std::fs::remove_file(&index);
        let tree = tree?;
        let files = self.files_of(&tree)?;
        let bound = parse_object(&files)?;
        let message = format!(
            "agentfs bridge: request {}\n\n{REQUEST_TRAILER}: {}\n{COMMIT_TRAILER}: {head}\n\
             {BOUND_TRAILER}: {files}\n{LIVE_TRAILER}: {LIVE_VALUE}\n",
            ask.request, ask.request
        );
        let date = self.committer_date(&root)?;
        let tip = self.commit_tree(&tree, std::slice::from_ref(&root), &message, &date)?;
        let input = CheckInput(self.check_input(&self.files_of(&root)?, &change.writes)?);
        let binding = self.digest(&change.binding.canonical())?;
        let diff = self.diff(&touched)?;
        Ok(Ok(Previewed {
            tip,
            root: ask.root,
            bound,
            binding: change.binding,
            key: PreviewKey { binding, input },
            diff,
        }))
    }

    /// Every merge base of `a` and `b`: none when they share no history.
    fn merge_bases(&self, a: &str, b: &str) -> Result<Vec<String>, BridgeError> {
        let out = self.git.output(&["merge-base", "--all", a, b], None, b"")?;
        let text = String::from_utf8_lossy(&out.stdout);
        if !out.status.success() && !text.trim().is_empty() {
            return Err(InboxError::Git {
                command: format!("merge-base --all {a} {b}"),
                stderr: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            }
            .into());
        }
        Ok(text.lines().map(str::to_owned).collect())
    }

    /// The Patches row the bridge's repository holds at `rev`.
    fn row_at(&self, rev: &str) -> Result<Option<PatchesRow>, BridgeError> {
        let out = self
            .git
            .output(&["cat-file", "blob", &format!("{rev}:row.json")], None, b"")?;
        if !out.status.success() {
            return Ok(None);
        }
        PatchesRow::from_row_json(&String::from_utf8_lossy(&out.stdout))
            .map(Some)
            .map_err(|e| BridgeError::Format(e.to_string()))
    }

    /// Whether the bridge's repository holds `tip` and it carries the
    /// bridge's request trailer: only the bridge made such a tip here.
    fn is_bridge_tip(&self, tip: CommitId) -> bool {
        let Ok(out) = self
            .git
            .output(&["cat-file", "commit", &tip.to_string()], None, b"")
        else {
            return false;
        };
        out.status.success()
            && trailers(&String::from_utf8_lossy(&out.stdout)).contains_key(REQUEST_TRAILER)
    }

    /// The `moved` holds of the bridge's tips in a row, from the Patches
    /// row's chain as last fetched ([`VolumeSide::refs`]): each step's
    /// judgements (the records that differ from its parent's row), newest
    /// first, walked back at most `MOVED_WALK` steps.
    ///
    /// # Errors
    ///
    /// [`BridgeError`]: the chain could not be read.
    pub fn moved_in_a_row(&self) -> Result<u32, BridgeError> {
        let out = self.git.output(
            &[
                "rev-list",
                "--first-parent",
                &format!("--max-count={MOVED_WALK}"),
                ROW_REF,
            ],
            None,
            b"",
        )?;
        if !out.status.success() {
            return Ok(0);
        }
        let steps: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_owned)
            .collect();
        let mut judged = Vec::new();
        for step in &steps {
            let Some(row) = self.row_at(step)? else {
                continue;
            };
            let parent = self.row_at(&format!("{step}^"))?.unwrap_or_default();
            let mut ended = false;
            for (number, record) in &row.patches {
                if parent.patches.get(number) != Some(record) {
                    let one = Judged {
                        verdict: record.verdict.clone(),
                        bridge: self.is_bridge_tip(record.tip),
                    };
                    // The count ends at a bridge tip's other verdict: no
                    // older step is read.
                    ended |= one.bridge && moved_in_a_row(std::slice::from_ref(&one)) == 0;
                    judged.push(one);
                }
            }
            if ended {
                break;
            }
        }
        Ok(moved_in_a_row(&judged))
    }

    /// The empty live patch that withdraws `number` on the root's head as
    /// last fetched (the caller fetches it first).
    fn skip_tip(&self, number: PatchNumber) -> Result<CommitId, BridgeError> {
        let root = self.git.commit(ROOT_REF)?;
        let tree = self
            .git
            .git(&["rev-parse", &format!("{root}^{{tree}}")], None, b"")?;
        let message = format!("skip patch {number}\n\n{LIVE_TRAILER}: {LIVE_VALUE}\n");
        let date = self.committer_date(&root)?;
        self.commit_tree(&tree, std::slice::from_ref(&root), &message, &date)
    }
}

impl VolumeSide for VolumeBridge {
    type Error = BridgeError;

    /// The root's head, the Patches row and the inbox as the volume's remote
    /// lists them; the root and the row fetched into the bridge's
    /// repository.
    fn refs(&mut self) -> Result<VolumeRefs, BridgeError> {
        let listed = self
            .git
            .listed(&self.settings.remote, &format!("{}*", self.prefix.refs()))?;
        let root_ref = self.prefix.carried(CarriedRef::Root);
        let row_ref = self.prefix.carried(CarriedRef::Row(RowRef::Patches));
        let inbox = self.prefix.inbox_refs();
        let mut refs = VolumeRefs::default();
        let mut fetch = Vec::new();
        for (name, oid) in &listed {
            if name == root_ref.as_str() {
                refs.root = Some(parse_commit(oid)?);
                fetch.push(format!("+{name}:{ROOT_REF}"));
            } else if name == row_ref.as_str() {
                refs.patches_row = Some(parse_commit(oid)?);
                fetch.push(format!("+{name}:{ROW_REF}"));
            } else if let Some(number) = name
                .strip_prefix(&inbox)
                .and_then(|n| n.parse::<PatchNumber>().ok())
            {
                refs.inbox.insert(number, parse_commit(oid)?);
            }
        }
        if !fetch.is_empty() {
            let refspecs: Vec<&str> = fetch.iter().map(String::as_str).collect();
            self.fetch(&self.settings.remote, &refspecs)?;
        }
        Ok(refs)
    }

    fn preview(&mut self, ask: &PreviewAsk) -> Result<Result<Previewed, Refusal>, BridgeError> {
        self.preview_of(ask)
    }

    /// `tip` pushed at `slot`, leased; a tip the inbox or the row already
    /// holds is not pushed again, and its number is the answer. For
    /// [`Slot::Skip`], `tip` is the patch withdrawn: the root's head is
    /// fetched fresh, and an empty live patch on it is pushed, leased on
    /// `tip`; the answer's tip is that skip.
    fn submit(
        &mut self,
        tip: CommitId,
        slot: Slot,
    ) -> Result<(PatchNumber, CommitId), BridgeError> {
        let remote = self.settings.remote.clone();
        let queued = Queued::list(&self.git, &remote, &self.prefix)?;
        match slot {
            Slot::Skip(number) => {
                self.refs()?;
                let skip = self.skip_tip(number)?;
                let lease = Lease::on(number, &tip.to_string());
                let number = queued.push(&self.git, &skip.to_string(), Some(&lease))?;
                Ok((number, skip))
            }
            Slot::Next | Slot::Replace(_) => {
                let refs = self.refs()?;
                let row = self.row_at(ROW_REF)?.unwrap_or_default();
                if let Some(number) = agentfs_bridge::machine::already_queued(tip, &refs, &row) {
                    return Ok((number, tip));
                }
                let lease = match slot {
                    Slot::Replace(number) => Some(queued.lease(number.get())?),
                    _ => None,
                };
                let number = queued.push(&self.git, &tip.to_string(), lease.as_ref())?;
                Ok((number, tip))
            }
        }
    }

    /// The row's verdict for `number` at `tip`, as last fetched
    /// ([`VolumeSide::refs`]), a duplicate's followed
    /// (`agentfs_bridge::machine::verdict_of`): a landed number keeps its
    /// landing whatever replaced it after, so a withdrawn tip that landed
    /// reads landed.
    fn verdict(
        &mut self,
        number: PatchNumber,
        tip: CommitId,
    ) -> Result<Option<Verdict>, BridgeError> {
        let row = self.row_at(ROW_REF)?.unwrap_or_default();
        Ok(agentfs_bridge::machine::verdict_of(&row, number, tip))
    }

    /// One deterministic commit: the tree of `root`'s projected files, first
    /// parent `previous`, second `merged`, by the bridge's identity at
    /// `root`'s committer date, with the trailers `Agentfs-Root` and
    /// `Agentfs-Volume-Id`.
    fn project(
        &mut self,
        root: CommitId,
        previous: Option<CommitId>,
        merged: Option<CommitId>,
    ) -> Result<CommitId, BridgeError> {
        let tree = self.projection_tree(root)?;
        let parents: Vec<String> = previous
            .into_iter()
            .chain(merged)
            .map(|c| c.to_string())
            .collect();
        let message = format!(
            "agentfs: the volume at {root}\n\n{ROOT_TRAILER}: {root}\n{VOLUME_ID_TRAILER}: {}\n",
            self.settings.volume_id
        );
        let date = self.committer_date(&root.to_string())?;
        self.commit_tree(&tree.to_string(), &parents, &message, &date)
    }
}

impl VolumeBridge {
    /// The commit id `rev` names in the bridge's repository.
    ///
    /// # Errors
    ///
    /// [`BridgeError`]: it names none.
    pub fn resolve(&self, rev: &str) -> Result<CommitId, BridgeError> {
        self.commit_id(rev)
    }
}

/// The kind a rule judges an entry as: a link, else a file.
fn kind_of(entry: Option<&Entry>) -> NameKind {
    match entry.map(|e| e.kind) {
        Some(EntryKind::Link) => NameKind::Link,
        _ => NameKind::File,
    }
}

/// `git ls-tree -z`'s entries, `<mode> <type> <object>\t<path>\0` each: path,
/// mode and object.
fn parse_ls_tree(text: &str) -> Result<Vec<(String, u32, ObjectId)>, BridgeError> {
    let mut out = Vec::new();
    for record in text.split('\0').filter(|r| !r.is_empty()) {
        let bad = || BridgeError::Format(format!("git ls-tree said {record:?}"));
        let (meta, path) = record.split_once('\t').ok_or_else(bad)?;
        let mut fields = meta.split(' ');
        let (Some(mode), Some(_), Some(object)) = (fields.next(), fields.next(), fields.next())
        else {
            return Err(bad());
        };
        let mode = u32::from_str_radix(mode, 8).map_err(|_| bad())?;
        out.push((path.to_owned(), mode, parse_object(object)?));
    }
    Ok(out)
}

fn parse_commit(text: &str) -> Result<CommitId, BridgeError> {
    text.trim()
        .parse()
        .map_err(|e: agentfs_contracts::replication::NotACommitId| {
            BridgeError::Format(e.to_string())
        })
}

fn parse_object(text: &str) -> Result<ObjectId, BridgeError> {
    parse_commit(text).map(|id| ObjectId::from_bytes(*id.as_bytes()))
}

/// The `Key: value` trailers of a commit message's last paragraph.
fn trailers(message: &str) -> HashMap<String, String> {
    let body = message.trim_end();
    let last = body.rsplit("\n\n").next().unwrap_or("");
    last.lines()
        .filter_map(|line| line.split_once(": "))
        .map(|(key, value)| (key.trim().to_owned(), value.trim().to_owned()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ls_tree_records_read_with_their_modes() {
        let blob = "0123456789012345678901234567890123456789";
        let text = format!(
            "100644 blob {blob}\ta b\0100755 blob {blob}\tx\0040000 tree {blob}\td\0120000 blob {blob}\tl\0160000 commit {blob}\tm\0"
        );
        let entries = parse_ls_tree(&text).unwrap();
        let names: Vec<_> = entries.iter().map(|(n, m, _)| (n.as_str(), *m)).collect();
        assert_eq!(
            names,
            [
                ("a b", 0o100644),
                ("x", 0o100755),
                ("d", 0o040000),
                ("l", 0o120000),
                ("m", 0o160000)
            ]
        );
        assert!(parse_ls_tree("garbage\0").is_err());
    }

    #[test]
    fn a_message_reads_its_last_paragraphs_trailers() {
        let t = trailers("subject\n\nbody: no\n\nAgentfs-Root: abc\nAgentfs-Volume-Id: v\n");
        assert_eq!(t.get(ROOT_TRAILER).map(String::as_str), Some("abc"));
        assert_eq!(t.get(VOLUME_ID_TRAILER).map(String::as_str), Some("v"));
        assert!(!t.contains_key("body"));
    }
}
