//! Whether a repository of the chart's git server is whole (docs/csi.md,
//! "The git server"; docs/runbooks/home-server.md, "A damaged repository").
//!
//! Whole means every object its refs reach is there and reads as what its
//! name says. A check starts from nothing it has to trust but the packs an
//! earlier one read whole: a pack never changes once it has its name.
//!
//! A bad object no ref needs is moved aside before the repository opens: git
//! keeps a file it finds under an object's name, so a later push of that
//! object would be confirmed over it.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Read as _, Seek as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use agentfs_contracts::identity::ServerPath;
use agentfs_git::commit_graph;
use agentfs_os::durable;
use agentfs_os::file_lock::{FileLock, Mode};
use agentfs_os::fsutil::write_json_atomic;
use serde::{Deserialize, Serialize};

use super::{Gate, Server, is_new};

/// What the last check of a repository read, in the repository.
pub(crate) const PASS: &str = "agentfs-gate.json";

/// Where bad loose objects are moved, in the repository.
const ASIDE: &str = "agentfs-damaged";

/// [`Pass`]'s form.
const VERSION: u32 = 1;

/// How long before a check that could not run is tried again: at first, and
/// at most, which is also how often a closed repository is reported.
const FIRST_RETRY: Duration = Duration::from_secs(5);
const LAST_RETRY: Duration = Duration::from_secs(300);

/// Exit statuses of [`by_hand`].
const DAMAGED: u8 = 1;
const COULD_NOT_RUN: u8 = 2;

/// The packs whose content was read whole.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Pass {
    version: u32,
    /// When, in seconds since 1970.
    at: u64,
    packs: BTreeSet<String>,
}

impl Pass {
    /// The last one; empty when absent or of another form, so every pack is
    /// read again.
    fn read(repo: &Path) -> Self {
        fs::read(repo.join(PASS))
            .ok()
            .and_then(|json| serde_json::from_slice::<Self>(&json).ok())
            .filter(|pass| pass.version == VERSION)
            .unwrap_or_default()
    }

    /// [`Pass::write`], which only spares the next check work: a full disk
    /// closes no repository.
    fn keep(&mut self, repo: &Path, name: &ServerPath) {
        if let Err(e) = self.write(repo) {
            eprintln!("agentfs: {name}: the next check reads every new pack again: {e}");
        }
    }

    fn write(&mut self, repo: &Path) -> io::Result<()> {
        self.version = VERSION;
        self.at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        write_json_atomic(&repo.join(PASS), self)
    }
}

/// What a check found.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Checked {
    Whole(Read),
    /// The repository misses what its refs need: a person decides.
    Damaged(String),
    /// Nothing was learned (no memory, an unreadable disk): tried again.
    CouldNotRun(String),
}

/// How much a check read.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Read {
    pub refs: usize,
    pub loose: usize,
    pub packs: usize,
}

/// Why a check ended before it found the repository whole.
enum Stop {
    Damaged(String),
    CouldNotRun(String),
}

impl From<io::Error> for Stop {
    fn from(e: io::Error) -> Self {
        Self::CouldNotRun(e.to_string())
    }
}

/// Checks every repository, smallest first so that one large one keeps no
/// other closed, and opens each whole one. Ends once all are open: until then
/// a check that could not run is tried again, and a damaged one reported.
pub(crate) fn open_all(server: &Server, git: &Path) -> anyhow::Result<()> {
    let mut left = closed(server)?;
    let mut wait = FIRST_RETRY;
    let mut damaged: Vec<(ServerPath, String)> = Vec::new();
    loop {
        for name in std::mem::take(&mut left) {
            match checked(server, git, &name)? {
                Checked::Whole(_) => {}
                Checked::Damaged(why) => damaged.push((name, why)),
                Checked::CouldNotRun(_) => left.push(name),
            }
        }
        // One opened by hand since is done.
        damaged.retain(|(name, _)| server.gate(name).is_ok_and(|gate| gate != Gate::Open));
        if left.is_empty() && damaged.is_empty() {
            eprintln!("agentfs: every repository is open");
            return Ok(());
        }
        if left.is_empty() {
            wait = LAST_RETRY;
        }
        std::thread::sleep(wait);
        wait = (wait * 2).min(LAST_RETRY);
        for (name, why) in &damaged {
            if server.gate(name)? != Gate::Open {
                report_damage(name, why);
            }
        }
    }
}

/// One repository checked by hand, and opened if whole.
pub(crate) fn by_hand(server: &Server, git: &Path, name: &ServerPath) -> anyhow::Result<u8> {
    anyhow::ensure!(
        server.repo(name).join("HEAD").try_exists()?,
        "no repository {name} under {}",
        server.repos.display()
    );
    if server.gate(name)? == Gate::Open {
        println!("{name} is open: it was found whole at this start of the server");
        return Ok(0);
    }
    Ok(match checked(server, git, name)? {
        Checked::Whole(_) => 0,
        Checked::Damaged(_) => DAMAGED,
        Checked::CouldNotRun(_) => COULD_NOT_RUN,
    })
}

/// The repositories not open, the fewest bytes of packs first.
fn closed(server: &Server) -> io::Result<Vec<ServerPath>> {
    let mut found = Vec::new();
    for install in dirs(&server.repos)? {
        for repo in dirs(&install)? {
            let name = repo
                .strip_prefix(&server.repos)
                .ok()
                .and_then(Path::to_str)
                .filter(|path| path.ends_with(".git"))
                .and_then(super::repository);
            if let Some(name) = name
                && repo.join("HEAD").try_exists()?
                && server.gate(&name)? != Gate::Open
            {
                let bytes: u64 = packs(&repo)?
                    .iter()
                    .filter_map(|pack| pack.metadata().ok())
                    .map(|pack| pack.len())
                    .sum();
                found.push((bytes, name));
            }
        }
    }
    found.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    Ok(found.into_iter().map(|(_, name)| name).collect())
}

/// `name` checked with no other check of it running, the outcome kept and
/// reported.
fn checked(server: &Server, git: &Path, name: &ServerPath) -> anyhow::Result<Checked> {
    let lock = server.state(name, "lock");
    if let Some(dir) = lock.parent() {
        fs::create_dir_all(dir)?;
    }
    let _alone = FileLock::wait(FileLock::open(&lock)?, Mode::Exclusive)?;
    if server.gate(name)? == Gate::Open {
        return Ok(Checked::Whole(Read::default()));
    }
    let begun = Instant::now();
    let repo = server.repo(name);
    let checked = match check(server, git, &repo, name) {
        Ok(read) => Checked::Whole(read),
        Err(Stop::Damaged(why)) => Checked::Damaged(why),
        Err(Stop::CouldNotRun(why)) => Checked::CouldNotRun(why),
    };
    match &checked {
        Checked::Whole(read) => {
            server.open(name)?;
            eprintln!(
                "agentfs: {name} is whole and open: {} refs, {} loose objects and {} new packs \
                 read in {:.1} s",
                read.refs,
                read.loose,
                read.packs,
                begun.elapsed().as_secs_f64()
            );
        }
        Checked::Damaged(why) => {
            server.close(name, "it is damaged, and a person must act")?;
            report_damage(name, why);
        }
        Checked::CouldNotRun(why) => {
            server.close(name, "its check could not run, and is tried again")?;
            eprintln!("agentfs: repository not checked: {name}: {why}");
        }
    }
    Ok(checked)
}

/// The line an alert on the server's log matches (docs/runbooks/home-server.md).
fn report_damage(name: &ServerPath, why: &str) {
    eprintln!(
        "agentfs: repository damaged: {name}: {why}; it stays closed until `agentfs server-gate \
         check {name}` finds it whole (docs/runbooks/home-server.md)"
    );
}

/// The check itself. Nothing else writes the repository: it is not open, and
/// what served it before is gone.
fn check(server: &Server, git: &Path, repo: &Path, name: &ServerPath) -> Result<Read, Stop> {
    // What is read next can then be dropped from memory and read from the
    // disk ([`durable::forget`]).
    server
        .durable
        .sync(repo)
        .map_err(|e| Stop::CouldNotRun(e.to_string()))?;
    if is_new(repo)? {
        return Ok(Read::default());
    }
    // The front opens a new repository before its first push writes to it:
    // what is there now may be that push's.
    if server.gate(name)? == Gate::Open {
        return Ok(Read::default());
    }
    let locks = ref_locks(repo)?;
    for lock in &locks {
        fs::remove_file(lock)?;
        eprintln!(
            "agentfs: {name}: removed {}, a ref lock a stopped push left",
            lock.display()
        );
    }
    let tips = tips(git, repo)?;
    if tips.is_empty()
        && let Some(lost) = moved_ref(repo, &locks)?
    {
        return Err(Stop::Damaged(format!(
            "it has no ref, and its reflog says {lost} was one"
        )));
    }
    let (loose, bad) = read_loose(repo)?;
    for id in &bad {
        set_aside(repo, id)?;
        eprintln!(
            "agentfs: {name}: the loose object {id} does not read as its name says; it was \
             moved to {ASIDE}/{id}"
        );
    }
    // git would trust what it says of a commit over the commit.
    if !commit_graph::settle(repo)? {
        eprintln!("agentfs: {name}: removed a damaged commit-graph");
    }
    let read = read_packs(git, repo, name)?;
    reach(git, repo, &tips)?;
    // While nothing else writes the repository, and for one whose only writer
    // waits for a fetch: no push of its would ask for a clean-up, which keeps
    // the graph from here on. git answers without one, only slower.
    if !commit_graph::exists(repo)
        && let Err(Stop::Damaged(why) | Stop::CouldNotRun(why)) =
            run(git, repo, &commit_graph::WRITE, None)
    {
        eprintln!("agentfs: {name}: the commit-graph was not written: {why}");
    }
    Ok(Read {
        refs: tips.len(),
        loose,
        packs: read,
    })
}

/// Every ref lock in `repo`: one a killed `receive-pack` left refuses every
/// later write.
fn ref_locks(repo: &Path) -> io::Result<Vec<PathBuf>> {
    let is_lock = |path: &PathBuf| path.extension().is_some_and(|e| e == "lock");
    let mut found = all_files(&repo.join("refs"))?;
    found.retain(is_lock);
    for top in ["packed-refs.lock", "HEAD.lock"] {
        let lock = repo.join(top);
        if lock.try_exists()? {
            found.push(lock);
        }
    }
    Ok(found)
}

/// A ref the reflog says moved, so that a client may have heard it did; none
/// in a repository whose first push was cut. The server's git writes a ref's
/// reflog just before it moves the ref, so one whose lock was still held may
/// not have moved.
fn moved_ref(repo: &Path, locks: &[PathBuf]) -> io::Result<Option<String>> {
    let logs = repo.join("logs");
    Ok(all_files(&logs.join("refs"))?
        .iter()
        .filter_map(|log| Some(log.strip_prefix(&logs).ok()?.to_str()?.to_owned()))
        .find(|name| !locks.contains(&repo.join(format!("{name}.lock")))))
}

/// The bad loose object `id` moved out of git's sight.
fn set_aside(repo: &Path, id: &str) -> io::Result<()> {
    let aside = repo.join(ASIDE);
    fs::create_dir_all(&aside)?;
    fs::rename(
        repo.join("objects").join(&id[..2]).join(&id[2..]),
        aside.join(id),
    )
}

/// What every ref names. A ref whose own file is broken is damage: git
/// passes over it with a warning.
fn tips(git: &Path, repo: &Path) -> Result<Vec<String>, Stop> {
    for file in all_files(&repo.join("refs"))? {
        durable::forget(&File::open(file)?)?;
    }
    match File::open(repo.join("packed-refs")) {
        Ok(packed) => durable::forget(&packed)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let out = run(git, repo, &["for-each-ref", "--format=%(objectname)"], None)?;
    let said = String::from_utf8_lossy(&out.stderr);
    if !said.trim().is_empty() {
        return Err(blame(said.trim().to_owned()));
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_owned)
        .collect())
}

/// Every loose object read and hashed: how many, and those that are not
/// what their names say.
fn read_loose(repo: &Path) -> io::Result<(usize, BTreeSet<String>)> {
    let mut count = 0;
    let mut bad = BTreeSet::new();
    for dir in dirs(&repo.join("objects"))? {
        let Some(first) = dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if first.len() != 2 {
            continue;
        }
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let id = format!("{first}{}", entry.file_name().to_string_lossy());
            // Not `tmp_obj_*`, which a killed push left.
            if id.len() != 40 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
                continue;
            }
            count += 1;
            if !reads_as(&entry.path(), &id)? {
                bad.insert(id);
            }
        }
    }
    Ok((count, bad))
}

/// Whether the loose object `file` inflates to what `id` names.
fn reads_as(file: &Path, id: &str) -> io::Result<bool> {
    let file = File::open(file)?;
    durable::forget(&file)?;
    let mut file = Lossless { file, failed: None };
    let mut hash = sha1_smol::Sha1::new();
    let mut inflated = flate2::read::ZlibDecoder::new(&mut file);
    let mut chunk = [0; 64 * 1024];
    let whole = loop {
        match inflated.read(&mut chunk) {
            Ok(0) => break true,
            Ok(n) => hash.update(&chunk[..n]),
            Err(_) => break false,
        }
    };
    match file.failed {
        Some(e) => Err(e),
        None => Ok(whole && hash.digest().to_string() == id),
    }
}

/// A file that keeps its own read error, which the inflater would report as
/// the content's.
struct Lossless {
    file: File,
    failed: Option<io::Error>,
}

impl io::Read for Lossless {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.file.read(buf).inspect_err(|e| {
            self.failed = Some(e.raw_os_error().map_or_else(
                || io::Error::other(e.to_string()),
                io::Error::from_raw_os_error,
            ));
        })
    }
}

/// Every pack no earlier check read, read whole: how many.
fn read_packs(git: &Path, repo: &Path, name: &ServerPath) -> Result<usize, Stop> {
    let mut pass = Pass::read(repo);
    let mut there = BTreeSet::new();
    let mut read = 0;
    for pack in packs(repo)? {
        let index = pack.with_extension("idx");
        // git does not see a pack without an index: a clean-up was killed
        // before it gave it one, and still has every object elsewhere.
        if !index.try_exists()? {
            continue;
        }
        let Some(file) = pack.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            continue;
        };
        if !pass.packs.contains(&file) {
            durable::forget(&File::open(&pack)?)?;
            durable::forget(&File::open(&index)?)?;
            let index = index.to_string_lossy();
            run(
                git,
                repo,
                &["-c", "pack.threads=1", "verify-pack", &index],
                None,
            )?;
            read += 1;
            // Kept at once: a check cut short goes on from here.
            pass.packs.insert(file.clone());
            pass.keep(repo, name);
        }
        there.insert(file);
    }
    if pass.packs != there {
        pass.packs = there;
        pass.keep(repo, name);
    }
    Ok(read)
}

/// Every object `tips` reach is there.
fn reach(git: &Path, repo: &Path, tips: &[String]) -> Result<(), Stop> {
    let mut asked = File::from(
        rustix::fs::memfd_create("tips", rustix::fs::MemfdFlags::CLOEXEC)
            .map_err(io::Error::from)?,
    );
    asked.write_all((tips.join("\n") + "\n").as_bytes())?;
    asked.rewind()?;
    // `--quiet` looks each object up all the same, and lists none.
    // Each commit is read itself: a commit-graph speaks for one that is gone.
    let args = [
        "-c",
        "core.commitGraph=false",
        "rev-list",
        "--objects",
        "--stdin",
        "--quiet",
    ];
    run(git, repo, &args, Some(asked)).map(drop)
}

/// `git <args>` in `repo`, a failure judged.
fn run(git: &Path, repo: &Path, args: &[&str], stdin: Option<File>) -> Result<Output, Stop> {
    let mut command = agentfs_git::git_cli::command(git, repo);
    command.args(args);
    if let Some(stdin) = stdin {
        command.stdin(stdin);
    }
    let out = command.output()?;
    judge(args, &out)?;
    Ok(out)
}

/// A git that was killed, or had no memory or no disk to read, says nothing
/// of the repository. Any other failure is what it found.
fn judge(args: &[&str], out: &Output) -> Result<(), Stop> {
    if out.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&out.stderr);
    let said = said.trim();
    let why = format!("git {}: {}: {said}", args.join(" "), out.status);
    if out.status.code().is_none() {
        return Err(Stop::CouldNotRun(why));
    }
    Err(blame(why))
}

/// Whose failure git's words `why` tell of: the machine's, or the
/// repository's.
fn blame(why: String) -> Stop {
    let machine = [
        "out of memory",
        "Cannot allocate memory",
        "Input/output error",
        "No space left on device",
        "Too many open files",
        "Resource temporarily unavailable",
        // A git that git started, killed: `verify-pack`'s `index-pack`.
        "died of signal",
    ];
    if machine.iter().any(|m| why.contains(m)) {
        Stop::CouldNotRun(why)
    } else {
        Stop::Damaged(why)
    }
}

/// The packs in `repo`.
fn packs(repo: &Path) -> io::Result<Vec<PathBuf>> {
    let mut found = files(&repo.join("objects/pack"))?;
    found.retain(|path| path.extension().is_some_and(|e| e == "pack"));
    Ok(found)
}

/// Every file under `dir`, at any depth.
fn all_files(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut found = files(dir)?;
    for dir in dirs(dir)? {
        found.extend(all_files(&dir)?);
    }
    Ok(found)
}

/// The files in `dir`, none when it is absent.
fn files(dir: &Path) -> io::Result<Vec<PathBuf>> {
    entries(dir, |kind| !kind.is_dir())
}

/// The directories in `dir`, none when it is absent.
fn dirs(dir: &Path) -> io::Result<Vec<PathBuf>> {
    entries(dir, fs::FileType::is_dir)
}

fn entries(dir: &Path, wanted: impl Fn(&fs::FileType) -> bool) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    match fs::read_dir(dir) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry?;
                if wanted(&entry.file_type()?) {
                    found.push(entry.path());
                }
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    found.sort();
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_machine_that_failed_says_nothing_of_the_repository() {
        for (why, machine) in [
            ("error: index-pack died of signal 9", true),
            ("fatal: out of memory, malloc failed", true),
            (
                "error: unable to open refs/heads/main: Input/output error",
                true,
            ),
            ("warning: ignoring broken ref refs/heads/main", false),
            ("fatal: missing blob object 'e69de29b'", false),
        ] {
            let blamed = matches!(blame(why.to_owned()), Stop::CouldNotRun(_));
            assert_eq!(blamed, machine, "{why}");
        }
    }
}
