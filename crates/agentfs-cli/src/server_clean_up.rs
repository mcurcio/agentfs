//! The chart's git server's clean-up of a repository after a push
//! (docs/runbooks/home-server.md, "The server's disk"), run as git's
//! `pre-auto-gc` hook in place of git's own.
//!
//! git decides when to ask: once two packs are of similar sizes or
//! `maintenance.geometric-repack.auto` loose objects wait. Its own clean-up
//! then merges every pack once the newer ones hold half the objects of the
//! largest, and that merge walks the whole history in random order with every
//! object in memory: on a repository larger than the page cache it reads many
//! times its size, for hours, and may run out of memory and start over at the
//! next push. This one writes the same pack git's would, of the loose objects
//! and the small packs, but never takes a large one
//! ([`is_large`]), and names the packs it leaves alone, where git's walk then
//! stops.
//!
//! The steps, under the `maintenance.lock` git holds while the hook runs:
//! what an interrupted clean-up left goes; the room for the new pack is
//! checked, since a full disk fails every volume's pushes; the pack is
//! written; a multi-pack index goes; the disk is synced ([`Durable`]); only
//! then the packs it took and the loose objects a pack holds go. A stop between any two leaves every
//! object in at least one place, and the next clean-up finishes the work. No
//! object is dropped, reachable or not.
//!
//! A clean-up then adds the new commits to the repository's commit-graph
//! ([`commit_graph`]). Without one, git answers a fetch from a clone that has
//! part of the history by reading every newer commit itself, which on a
//! repository larger than the page cache outlasts the client's wait.

use std::collections::BTreeSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::Instant;

use agentfs_git::commit_graph;
use agentfs_git::geometry::{is_large, object_count, roll_up, stdin_packs};
use agentfs_os::durable::Durable;
use anyhow::Context as _;

/// The part of the filesystem a clean-up leaves free, for the pushes that
/// land while it runs: one part in this many.
const RESERVE: u64 = 20;

/// The hook, run by `git maintenance run --auto` in the repository
/// `git_dir`: always exit 1, so git runs no clean-up of its own. One that
/// fails is asked for again at the next push. A clean-up git runs after a
/// push has no standard error left, so what it did is appended to `log` too.
pub(crate) fn run(git_dir: &Path, log: Option<&Path>, durable: &Durable) -> ExitCode {
    // git names the repository `.`.
    let name = git_dir
        .canonicalize()
        .unwrap_or_else(|_| git_dir.to_owned());
    let say = |line: &str| {
        let line = format!("agentfs: {}: {line}\n", name.display());
        eprint!("{line}");
        if let Some(log) = log
            && let Ok(mut file) = std::fs::OpenOptions::new().append(true).open(log)
        {
            let _ = file.write_all(line.as_bytes());
        }
    };
    if let Err(e) = clean_up(git_dir, durable, &say) {
        say(&format!("clean-up failed: {e:#}"));
    }
    ExitCode::FAILURE
}

fn clean_up(git_dir: &Path, durable: &Durable, say: &dyn Fn(&str)) -> anyhow::Result<()> {
    for name in sweep(git_dir)? {
        say(&format!("removed {name}, left by an interrupted clean-up"));
    }
    if !commit_graph::settle(git_dir).context("the commit-graph")? {
        say("removed a damaged commit-graph");
    }
    let store = Store::read(git_dir)?;
    if store.taken.is_empty() && store.loose < loose_limit(git_dir)? {
        // git weighs the large packs too, so it asks though none may merge.
        if !commit_graph::exists(git_dir) {
            index_commits(git_dir, say);
        }
        return Ok(());
    }
    let Room { needed, free } = room(git_dir, &store)?;
    if needed > free {
        say(&format!(
            "clean-up skipped: it needs {needed} bytes free and {free} are"
        ));
        return Ok(());
    }
    say(&format!(
        "clean-up started: {} packs of {} bytes and {} loose objects into one, {} packs left alone",
        store.taken.len(),
        store.taken_bytes,
        store.loose,
        store.alone.len()
    ));
    let started = Instant::now();
    let input = stdin_packs(&store.taken, &store.alone);
    let base = git_dir.join("objects/pack/pack");
    let base = base.to_str().context("the repository's path is no text")?;
    let hash = git(
        git_dir,
        &[
            "pack-objects",
            "--stdin-packs",
            "--unpacked",
            "--local",
            "--non-empty",
            "--delta-base-offset",
            "-q",
            base,
        ],
        &input,
    )?;
    let written = (!hash.is_empty()).then(|| format!("pack-{hash}"));
    let packs = git_dir.join("objects/pack");
    // git's own clean-up, before this one took its place, left an index that
    // names the packs about to go: git fails to read an object it finds
    // there, even one a pack left alone holds too. None is written again.
    remove(&packs.join("multi-pack-index"))?;
    durable.sync(git_dir)?;
    for name in &store.taken {
        if Some(name) != written.as_ref() {
            remove_pack(&packs, name)?;
        }
    }
    git(git_dir, &["prune-packed", "-q"], "")?;
    let bytes = match &written {
        Some(name) => packs.join(format!("{name}.pack")).metadata()?.len(),
        None => 0,
    };
    say(&format!(
        "clean-up ended after {} s: wrote {bytes} bytes",
        started.elapsed().as_secs()
    ));
    index_commits(git_dir, say);
    Ok(())
}

/// Adds the commits no layer of the commit-graph holds yet. A failure is
/// said, no more: git reads the commits themselves, and the next clean-up
/// writes them.
fn index_commits(git_dir: &Path, say: &dyn Fn(&str)) {
    if let Err(e) = git(git_dir, &commit_graph::WRITE, "") {
        say(&format!("the commit-graph was not written: {e:#}"));
    }
}

/// Removes the unfinished packs and the multi-pack index's lock from the
/// store, and returns their names. Only a clean-up writes them there, and
/// this one holds the repository's lock and has not begun: a push writes
/// its own in a quarantine directory.
fn sweep(git_dir: &Path) -> anyhow::Result<Vec<String>> {
    let store = git_dir.join("objects/pack");
    let mut swept = Vec::new();
    for entry in
        std::fs::read_dir(&store).with_context(|| format!("reading {}", store.display()))?
    {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("tmp_") || name.starts_with(".tmp-") || name == "multi-pack-index.lock"
        {
            std::fs::remove_file(entry.path()).with_context(|| format!("removing {name}"))?;
            swept.push(name);
        }
    }
    Ok(swept)
}

/// A repository's objects, as a clean-up sorts them.
struct Store {
    /// The packs to merge (`pack-<hash>`): those `git repack --geometric=2`
    /// picks, by their objects, of those not large ([`is_large`]).
    taken: BTreeSet<String>,
    taken_bytes: u64,
    /// Every other whole pack: the large, those a `.keep` holds (a push's,
    /// until its refs move), and those of unreachable objects (`.mtimes`).
    alone: BTreeSet<String>,
    /// How many objects are loose.
    loose: u64,
}

impl Store {
    fn read(git_dir: &Path) -> anyhow::Result<Self> {
        let objects = git_dir.join("objects");
        let mut small = Vec::new();
        let mut alone = BTreeSet::new();
        for entry in std::fs::read_dir(objects.join("pack"))? {
            let idx = entry?.path();
            let pack = idx.with_extension("pack");
            if idx.extension().is_none_or(|ext| ext != "idx") || !pack.exists() {
                continue;
            }
            let name = idx.file_stem().unwrap_or_default();
            let name = name.to_string_lossy().into_owned();
            let bytes = pack.metadata()?.len();
            let held = ["keep", "mtimes", "promisor"]
                .iter()
                .any(|ext| idx.with_extension(ext).exists());
            let index = || format!("reading the index of {}", pack.display());
            if held || is_large(&idx, bytes).with_context(index)? {
                alone.insert(name);
            } else {
                small.push((object_count(&idx).with_context(index)?, bytes, name));
            }
        }
        small.sort_unstable();
        let counts: Vec<u64> = small.iter().map(|(count, ..)| *count).collect();
        let left = small.split_off(roll_up(&counts));
        alone.extend(left.into_iter().map(|(.., name)| name));
        Ok(Self {
            taken_bytes: small.iter().map(|(_, bytes, _)| bytes).sum(),
            taken: small.into_iter().map(|(.., name)| name).collect(),
            alone,
            loose: count_loose(&objects)?,
        })
    }
}

/// How many loose objects there are. git may ask at every push, so none is
/// looked at, only listed.
fn count_loose(objects: &Path) -> anyhow::Result<u64> {
    let mut count = 0;
    for dir in loose_dirs(objects)? {
        for object in std::fs::read_dir(dir)? {
            object?;
            count += 1;
        }
    }
    Ok(count)
}

/// The directories of the loose objects, `00` to `ff`.
fn loose_dirs(objects: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    for entry in std::fs::read_dir(objects)? {
        let entry = entry?;
        if entry.file_name().len() == 2 {
            dirs.push(entry.path());
        }
    }
    Ok(dirs)
}

/// How many loose objects git waits for (homes.gitconfig); below zero, none.
fn loose_limit(git_dir: &Path) -> anyhow::Result<u64> {
    let key = "maintenance.geometric-repack.auto";
    let limit = git(
        git_dir,
        &["config", "--type=int", "--default=10000", key],
        "",
    )?;
    let limit: i64 = limit.parse().with_context(|| format!("{key}: {limit:?}"))?;
    Ok(u64::try_from(limit).unwrap_or(0))
}

/// The bytes a clean-up needs free, and the bytes that are.
struct Room {
    needed: u64,
    free: u64,
}

/// What a clean-up will write at most, the packs it merges and the loose
/// objects, whose copies it removes only once the new pack is whole, with
/// [`RESERVE`] on top.
fn room(git_dir: &Path, store: &Store) -> anyhow::Result<Room> {
    let objects = git_dir.join("objects");
    let mut needed = store.taken_bytes;
    for dir in loose_dirs(&objects)? {
        for object in std::fs::read_dir(dir)? {
            needed += object?.metadata()?.len();
        }
    }
    let disk = rustix::fs::statvfs(&objects)?;
    let reserve = disk.f_blocks.saturating_mul(disk.f_frsize) / RESERVE;
    Ok(Room {
        needed: needed.saturating_add(reserve),
        free: disk.f_bavail.saturating_mul(disk.f_frsize),
    })
}

/// Removes a pack's files in git's own order, its index first: a reader that
/// finds no index looks for the object in the packs listed anew.
fn remove_pack(packs: &Path, name: &str) -> anyhow::Result<()> {
    for ext in ["idx", "pack", "rev", "bitmap"] {
        remove(&packs.join(format!("{name}.{ext}")))?;
    }
    Ok(())
}

/// Removes `file`, if it is there.
fn remove(file: &Path) -> anyhow::Result<()> {
    match std::fs::remove_file(file) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("removing {}", file.display()))
        }
        _ => Ok(()),
    }
}

/// One git command on the repository, with the server's settings
/// (homes.gitconfig bounds its memory) and `input` on its standard input;
/// what it printed, trimmed.
fn git(git_dir: &Path, args: &[&str], input: &str) -> anyhow::Result<String> {
    let what = args.join(" ");
    let mut child = Command::new("git")
        .arg("--git-dir")
        .arg(git_dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting git")?;
    // A git that ended early says why on its standard error.
    let sent = child
        .stdin
        .take()
        .map_or(Ok(()), |mut stdin| stdin.write_all(input.as_bytes()));
    let out = child
        .wait_with_output()
        .with_context(|| format!("waiting for git {what}"))?;
    anyhow::ensure!(
        out.status.success(),
        "git {what} ended with {}: {}",
        out.status,
        String::from_utf8_lossy(&out.stderr).trim()
    );
    sent.with_context(|| format!("writing to git {what}"))?;
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}
