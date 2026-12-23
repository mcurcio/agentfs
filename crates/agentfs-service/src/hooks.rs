//! The two `pre-receive` hooks a volume's repository runs, each judging a
//! whole push before git keeps it (docs/patches.md, "Serving the queue over
//! git"; docs/csi.md). The judges are the domains'
//! (`agentfs_replication::admit`, `agentfs_patches::admit`); this module
//! reads what they judge: the hook's input (`ProposedUpdate`), the pushed
//! objects in quarantine with `git cat-file` (fact E1), the repository's
//! volume and role from its git config (`agentfs.volume`, `agentfs.volumeId`,
//! `agentfs.role`, written once by the server's admin), and the verdicts
//! from the Patches row the home's line carries, or the state area's.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::atomic::{AtomicU64, Ordering};

use agentfs_contracts::identity::{LoginKind, LoginUser, Role};
use agentfs_contracts::name::VolumeName;
use agentfs_contracts::patches::{InboxPatch, PatchNumber, PatchesRow, ProducerRights};
use agentfs_contracts::ports::{Found, StateArea as _};
use agentfs_contracts::remote::{LineReadError, LocalFailure, ProposedUpdate};
use agentfs_contracts::replication::line::{LineCommit, LineValue, NotALine};
use agentfs_contracts::replication::{CarriedRef, CommitId, Prefix, RowRef};
use agentfs_contracts::volume::{VolumeId, VolumeIdentity};
use agentfs_engine::inbox::InboxRepo;
use agentfs_engine::patch_store;
use agentfs_engine::state_area::TreeStateArea;
use agentfs_git::git_cli;
use agentfs_patches::admit::PatchReader;
use agentfs_replication::admit::{self, PushedObjects};

/// Why a push is refused whole: the line git relays to the pusher.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct HookRefusal(pub String);

fn refused(why: impl Into<String>) -> HookRefusal {
    HookRefusal(why.into())
}

/// The chart's git server's hook in the repository `git_dir`, for the login
/// `user` (nginx's `REMOTE_USER`), over the hook's `input`: refused with no
/// user, a user that is not `<id>-<kind>.<generation>` of this repository's
/// volume, or a push its kind may not make (a writer's by the repository's
/// role, a producer's by the inbox's one judge with `offer` only).
///
/// # Errors
///
/// [`HookRefusal`].
pub fn server_pre_receive(
    git_dir: &Path,
    user: Option<&str>,
    input: &str,
) -> Result<(), HookRefusal> {
    let user = user
        .filter(|user| !user.is_empty())
        .ok_or_else(|| refused("no login: the server passed no REMOTE_USER"))?;
    let login = LoginUser::parse(user)
        .map_err(|_| refused(format!("{user} is not a login of this server")))?;
    // Absolute, so the scratch repository's alternates name real paths.
    let git_dir = &std::path::absolute(git_dir)
        .map_err(|e| refused(format!("{}: {e}", git_dir.display())))?;
    let quarantine = Quarantine::from_env(git_dir)?;
    let repo = quarantine.repository()?;
    if login.volume != repo.volume.id {
        return Err(refused(format!(
            "{user} is not a login of this repository's volume {}",
            repo.volume.id.0.hyphenated()
        )));
    }
    let updates = parse(input)?;
    let prefix = Prefix::of(&repo.volume.name);
    match login.kind {
        LoginKind::Writer => {
            let mut objects = quarantine;
            match repo.role {
                Role::Home => admit::home(&repo.volume, &updates, &mut objects),
                Role::Plain => admit::plain(&repo.volume, &updates, &mut objects),
            }
            .map_err(|refusal| refused(refusal.to_string()))
        }
        LoginKind::Producer => {
            let row = quarantine.row(&prefix, repo.role)?;
            let root = quarantine
                .read(&[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    &format!("{}^{{commit}}", prefix.carried(CarriedRef::Root).as_str()),
                ])?
                .map(|root| root.parse::<CommitId>())
                .transpose()
                .map_err(|e| refused(format!("the root: {e}")))?;
            let mut reader = Scratch::reader(git_dir, quarantine.dirs(), &prefix).with_root(root);
            // `live` only where the repository allows live landing: the
            // claim's `live-patches` annotation, written at its ensure.
            let rights = ProducerRights {
                offer: true,
                barrier: false,
                live: quarantine
                    .read(&[
                        "config",
                        "--bool",
                        "--get",
                        agentfs_contracts::identity::LIVE_PATCHES_KEY,
                    ])?
                    .as_deref()
                    == Some("true"),
            };
            agentfs_patches::admit::inbox(&prefix, &updates, rights, &row, &mut reader)
                .map_err(|refusal| refused(refusal.to_string()))
        }
    }
}

/// `agentfs serve-git`'s hook for the tree volume at `state`, for a pusher
/// with `rights`: the inbox's one judge, the verdicts read from the state
/// area's Patches row.
///
/// # Errors
///
/// [`HookRefusal`].
pub fn inbox_pre_receive(
    state: &Path,
    rights: ProducerRights,
    input: &str,
) -> Result<(), HookRefusal> {
    let identity = match TreeStateArea::at(state).inspect() {
        Ok(Found::Volume(identity)) => identity,
        Ok(_) => return Err(refused(format!("{} holds no tree volume", state.display()))),
        Err(e) => return Err(refused(format!("reading {}: {e}", state.display()))),
    };
    let prefix = Prefix::of(&identity.name);
    let updates = parse(input)?;
    let row = patch_store::read_built(state)
        .map_err(|e| refused(format!("reading the patch queue's row: {e}")))?
        .map(|row| row.value)
        .unwrap_or_default();
    // receive-pack runs the hook in the inbox; its quarantine, the inbox's
    // objects, then history.git's.
    let inbox = state.join("inbox.git");
    let mut dirs: Vec<PathBuf> = quarantine_dirs(&inbox);
    dirs.push(inbox.join("objects"));
    dirs.push(state.join("history.git").join("objects"));
    let root_ref = prefix.carried(CarriedRef::Root);
    let root = agentfs_engine::inbox::producer_refs(state, &prefix)
        .map_err(|e| refused(format!("reading the root: {e}")))?
        .into_iter()
        .find_map(|(name, tip)| (name == root_ref).then_some(tip));
    let mut reader = Scratch::reader(&state.join("serve-git"), dirs, &prefix).with_root(root);
    agentfs_patches::admit::inbox(&prefix, &updates, rights, &row, &mut reader)
        .map_err(|refusal| refused(refusal.to_string()))
}

/// The hook's input, one update per line.
fn parse(input: &str) -> Result<Vec<ProposedUpdate>, HookRefusal> {
    input
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            ProposedUpdate::parse(line).ok_or_else(|| refused(format!("bad hook input {line:?}")))
        })
        .collect()
}

/// The object directories receive-pack gives its hooks (`GIT_QUARANTINE_PATH`
/// or `GIT_OBJECT_DIRECTORY`, then `GIT_ALTERNATE_OBJECT_DIRECTORIES`), each
/// made absolute against `git_dir`, where the hook runs.
fn quarantine_dirs(git_dir: &Path) -> Vec<PathBuf> {
    let absolute = |dir: PathBuf| {
        if dir.is_absolute() {
            dir
        } else {
            git_dir.join(dir)
        }
    };
    let mut dirs = Vec::new();
    if let Some(quarantine) =
        std::env::var_os("GIT_QUARANTINE_PATH").or_else(|| std::env::var_os("GIT_OBJECT_DIRECTORY"))
    {
        dirs.push(absolute(PathBuf::from(quarantine)));
    }
    if let Some(alternates) = std::env::var_os("GIT_ALTERNATE_OBJECT_DIRECTORIES") {
        dirs.extend(std::env::split_paths(&alternates).map(absolute));
    }
    dirs
}

/// What a server repository is, from its config.
struct Repository {
    volume: VolumeIdentity,
    role: Role,
}

/// A server repository during a push: its config, its refs and the pushed
/// objects, read with the `git` program in an environment of its own, the
/// quarantine's object directories passed on.
#[derive(Clone)]
struct Quarantine {
    git: PathBuf,
    git_dir: PathBuf,
    objects: Option<OsString>,
    alternates: Option<OsString>,
}

impl Quarantine {
    fn from_env(git_dir: &Path) -> Result<Self, HookRefusal> {
        Ok(Self {
            git: git_cli::find_git().ok_or_else(|| refused("the git program is missing"))?,
            git_dir: git_dir.to_owned(),
            objects: std::env::var_os("GIT_OBJECT_DIRECTORY"),
            alternates: std::env::var_os("GIT_ALTERNATE_OBJECT_DIRECTORIES"),
        })
    }

    fn git(&self, args: &[&str]) -> std::io::Result<Output> {
        let mut command = git_cli::command(&self.git, &self.git_dir);
        if let Some(objects) = &self.objects {
            command.env("GIT_OBJECT_DIRECTORY", objects);
        }
        if let Some(alternates) = &self.alternates {
            command.env("GIT_ALTERNATE_OBJECT_DIRECTORIES", alternates);
        }
        command.args(args).output()
    }

    /// `args`' standard output, trimmed; none when git exits 1 (a key or
    /// a ref that is not there).
    fn read(&self, args: &[&str]) -> Result<Option<String>, HookRefusal> {
        let out = self
            .git(args)
            .map_err(|e| refused(format!("running git: {e}")))?;
        match out.status.code() {
            Some(0) => Ok(Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())),
            Some(1) => Ok(None),
            _ => Err(refused(format!(
                "git {}: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            ))),
        }
    }

    fn repository(&self) -> Result<Repository, HookRefusal> {
        let config = |key: &str| -> Result<String, HookRefusal> {
            self.read(&["config", "--get", key])?.ok_or_else(|| {
                refused(format!(
                    "this repository's config names no {key}: it is no volume's"
                ))
            })
        };
        let name = config("agentfs.volume")?;
        let id = config("agentfs.volumeId")?;
        let role = config("agentfs.role")?;
        Ok(Repository {
            volume: VolumeIdentity {
                name: VolumeName::parse(&name)
                    .map_err(|e| refused(format!("agentfs.volume {name:?}: {e}")))?,
                id: id
                    .parse::<VolumeId>()
                    .map_err(|_| refused(format!("agentfs.volumeId {id:?} is no volume id")))?,
            },
            role: Role::parse(&role).map_err(|e| refused(e.to_string()))?,
        })
    }

    /// The verdicts a producer is judged against: the Patches row at the
    /// home's `line` tips, or a plain repository's own `rows/patches`; an
    /// empty row when there is none yet.
    fn row(&self, prefix: &Prefix, role: Role) -> Result<PatchesRow, HookRefusal> {
        let at = |name: &str| {
            self.read(&[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{name}^{{commit}}"),
            ])
        };
        let tip = match role {
            Role::Plain => at(prefix.carried(CarriedRef::Row(RowRef::Patches)).as_str())?,
            Role::Home => match at(prefix.line().as_str())? {
                None => None,
                Some(line) => {
                    let line = line
                        .parse::<CommitId>()
                        .map_err(|e| refused(format!("the line: {e}")))?;
                    let mut objects = self.clone();
                    let (_, line) = objects
                        .read_line(line)
                        .map_err(|e| refused(format!("the line: {e}")))?;
                    line.tips()
                        .rows
                        .iter()
                        .find(|(row, _)| *row == RowRef::Patches)
                        .map(|(_, tip)| tip.to_string())
                }
            },
        };
        let Some(tip) = tip else {
            return Ok(PatchesRow::default());
        };
        let text = self
            .read(&["cat-file", "blob", &format!("{tip}:row.json")])?
            .ok_or_else(|| refused(format!("the patches row {tip} holds no row.json")))?;
        PatchesRow::from_row_json(&text).map_err(|e| refused(e.to_string()))
    }

    /// Every object directory a pushed object may be in: the quarantine's,
    /// then the repository's.
    fn dirs(&self) -> Vec<PathBuf> {
        let mut dirs = quarantine_dirs(&self.git_dir);
        dirs.push(self.git_dir.join("objects"));
        dirs
    }
}

impl PushedObjects for Quarantine {
    fn read_line(&mut self, at: CommitId) -> Result<(LineValue, LineCommit), LineReadError> {
        let local = |message: String| LineReadError::Local(LocalFailure { message });
        let out = self
            .git(&["cat-file", "commit", &at.to_string()])
            .map_err(|e| local(format!("running git: {e}")))?;
        if !out.status.success() {
            return Err(NotALine(format!("{at} is not a commit")).into());
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let message = text.split_once("\n\n").map_or("", |(_, message)| message);
        Ok(LineValue::decoded(at, message)?)
    }

    fn reaches(&mut self, tip: CommitId, of: CommitId) -> Result<bool, LocalFailure> {
        let out = self
            .git(&[
                "merge-base",
                "--is-ancestor",
                &of.to_string(),
                &tip.to_string(),
            ])
            .map_err(|e| LocalFailure {
                message: format!("running git: {e}"),
            })?;
        match out.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(LocalFailure {
                message: format!(
                    "git merge-base --is-ancestor {of} {tip}: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
            }),
        }
    }
}

/// A bare repository made for one push's admission, whose alternates are
/// the push's quarantine and the repository's objects, so the inbox's
/// reader (`InboxRepo::read_patch`, libgit2) reads a pushed tip git has
/// not kept yet. Made under a new name in its parent (`admit-<pid>-<n>`,
/// a kind `serve-git` sweeps) when the first patch is read, removed when
/// dropped.
struct Scratch {
    parent: PathBuf,
    dirs: Vec<PathBuf>,
    prefix: Prefix,
    made: Option<PathBuf>,
    /// The root's head the repository holds: a live patch's parent must be
    /// in its history.
    root: Option<CommitId>,
}

impl Scratch {
    fn reader(parent: &Path, dirs: Vec<PathBuf>, prefix: &Prefix) -> Self {
        Self {
            parent: parent.to_owned(),
            dirs,
            prefix: prefix.clone(),
            made: None,
            root: None,
        }
    }

    fn with_root(mut self, root: Option<CommitId>) -> Self {
        self.root = root;
        self
    }

    fn path(&mut self) -> Result<&Path, String> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        if self.made.is_none() {
            let failed = |e: std::io::Error| format!("a scratch repository: {e}");
            let dir = self.parent.join(format!(
                "admit-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&self.parent).map_err(failed)?;
            std::fs::create_dir(&dir).map_err(failed)?;
            self.made = Some(dir.clone());
            let info = dir.join("objects").join("info");
            std::fs::create_dir_all(&info).map_err(failed)?;
            std::fs::create_dir(dir.join("refs")).map_err(failed)?;
            std::fs::write(dir.join("HEAD"), "ref: refs/heads/main\n").map_err(failed)?;
            let mut alternates = String::new();
            for alternate in &self.dirs {
                alternates.push_str(&alternate.to_string_lossy());
                alternates.push('\n');
            }
            std::fs::write(info.join("alternates"), alternates).map_err(failed)?;
        }
        Ok(self.made.as_deref().unwrap_or(&self.parent))
    }
}

impl PatchReader for Scratch {
    fn read_patch(&mut self, number: PatchNumber, tip: CommitId) -> Result<InboxPatch, String> {
        let prefix = self.prefix.clone();
        let path = self.path()?;
        InboxRepo::reading(path, &prefix)
            .read_patch(number, tip)
            .map_err(|e| e.to_string())
    }

    /// On the root's line: the root's head or a first-parent ancestor of
    /// it (no root yet: nothing is). A commit reached only through a merge's
    /// second parent, such as a fork's own commit landed by a merge, is not:
    /// nothing could land a live patch made on it.
    fn on_root_line(&mut self, commit: CommitId) -> Result<bool, String> {
        let Some(root) = self.root else {
            return Ok(false);
        };
        if root == commit {
            return Ok(true);
        }
        let path = self.path()?.to_owned();
        let git = git_cli::find_git().ok_or("the git program is missing")?;
        let out = git_cli::command(&git, &path)
            .args(["rev-list", "--first-parent", &root.to_string()])
            .output()
            .map_err(|e| format!("running git: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "git rev-list: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        let commit = commit.to_string();
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .any(|line| line == commit))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Some(dir) = &self.made {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    /// The root's line is its first-parent chain: a merge's second parent
    /// is in the root's history but not on its line.
    #[test]
    fn a_merges_second_parent_is_not_on_the_root_line() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("w");
        std::fs::create_dir(&work).unwrap();
        git(&work, &["init", "-q", "-b", "main"]);
        git(&work, &["commit", "-q", "--allow-empty", "-m", "a"]);
        let a = git(&work, &["rev-parse", "HEAD"]);
        git(&work, &["checkout", "-q", "-b", "side"]);
        git(&work, &["commit", "-q", "--allow-empty", "-m", "b"]);
        let b = git(&work, &["rev-parse", "HEAD"]);
        git(&work, &["checkout", "-q", "main"]);
        git(&work, &["commit", "-q", "--allow-empty", "-m", "c"]);
        let c = git(&work, &["rev-parse", "HEAD"]);
        git(&work, &["merge", "-q", "--no-ff", "-m", "m", "side"]);
        let m = git(&work, &["rev-parse", "HEAD"]);
        let prefix = Prefix::of(&agentfs_contracts::name::VolumeName::parse("v").unwrap());
        let id = |s: &str| s.parse::<CommitId>().unwrap();
        let mut scratch = Scratch::reader(
            &dir.path().join("scratch"),
            vec![work.join(".git").join("objects")],
            &prefix,
        )
        .with_root(Some(id(&m)));
        for (commit, on) in [(&m, true), (&c, true), (&a, true), (&b, false)] {
            assert_eq!(scratch.on_root_line(id(commit)).unwrap(), on, "{commit}");
        }
    }
}
